// SPDX-License-Identifier: AGPL-3.0-or-later
//! `serve`, `migrate`, `link-discord` and `delete-account`.

use nw_protocol::store_api::{StoreTable, StoreTableError};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use metrics_exporter_prometheus::PrometheusBuilder;
use nw_common::logging::{LoggingError, init_logging};
use nw_content::client_build::load_client_build;
use nw_content::layout::{ContentLayout, STORE, content_dir};

use nw_db::{
    AuditEntry, DbError, GLOBAL_MIGRATOR, WORLD_MIGRATOR, account_by_discord,
    account_by_login_name, characters_for_account, check_schema, delete_account_from_global,
    delete_account_from_world, insert_audit, link_discord_login, migrate_global, password_login,
    set_banned,
};
use nw_login::cms::{CmsError, CmsObjects};
use nw_login::config::{EdgeConfig, EdgeConfigError, load_edge_config};
use nw_login::contact_keys::{ContactKeyError, ContactKeys, write_new_key_file};
use nw_login::discord::{DiscordError, DiscordHttp, is_discord_id};
use nw_login::game::GameState;
use nw_login::host::{ServiceRouters, edge_router};
use nw_login::install_crypto_provider;
use nw_login::launcher::LauncherState;
use nw_login::motd_pull::{MotdPull, motd_client};
use nw_login::names::{NameError, normalize_username};
use nw_login::password::{PasswordError, PasswordHasher};
use nw_login::pg::{PgAccounts, PgCharacters};
use nw_login::region_ping::plain_router;
use nw_login::remote_config::{RemoteConfigError, RemoteConfigSets};
use nw_login::secrets::{SecretError, Secrets, load_database_passwords, load_secrets};
use nw_login::store::StoreError;
use nw_login::valkey::Valkey;
use nw_login::voice::VoiceConfig;
use uuid::Uuid;

use crate::database::{EnsureDatabaseError, connect_all, ensure_database};
use crate::layers::with_limits;
use crate::tls::{TlsError, mirror_certificate_pem, server_config, write_mirror_certificate};

/// Seconds to finish open requests after Ctrl-C.
const SHUTDOWN_GRACE_SECONDS: u64 = 10;
/// Path of the Prometheus scrape route on the metrics listener.
const METRICS_PATH: &str = "/metrics";
/// The user agent of this server's requests to the website.
const USER_AGENT: &str = concat!("blighted-edge-http/", env!("CARGO_PKG_VERSION"));

/// Failure while starting or running `edge-http`.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The configuration file is missing or not valid.
    #[error(transparent)]
    Config(#[from] EdgeConfigError),
    /// A secret is missing or not valid.
    #[error(transparent)]
    Secret(#[from] SecretError),
    /// The contact key file cannot be made or read.
    #[error(transparent)]
    ContactKey(#[from] ContactKeyError),
    /// The folder of a new contact key file cannot be made.
    #[error("folder {0} cannot be made")]
    KeyFolder(String, #[source] std::io::Error),
    /// Logging could not start.
    #[error(transparent)]
    Logging(#[from] LoggingError),
    /// The async runtime could not start.
    #[error("runtime failed")]
    Runtime(#[source] std::io::Error),
    /// PostgreSQL could not be reached.
    #[error("database connection failed")]
    Database(#[source] sqlx::Error),
    /// A database schema check or migration failed.
    #[error(transparent)]
    Schema(#[from] DbError),
    /// Valkey could not be reached.
    #[error("Valkey connection failed")]
    Valkey(#[source] StoreError),
    /// The password worker pool could not start.
    #[error(transparent)]
    Password(#[from] PasswordError),
    /// The Discord client could not start.
    #[error(transparent)]
    Discord(#[from] DiscordError),
    /// A certificate file cannot be read, used or written.
    #[error(transparent)]
    Tls(#[from] TlsError),
    /// The remote config sets cannot be loaded.
    #[error(transparent)]
    RemoteConfig(#[from] RemoteConfigError),
    /// The news files cannot be loaded.
    #[error(transparent)]
    Cms(#[from] CmsError),
    /// The HTTP client of the message of the day pull could not start.
    #[error("website client")]
    WebsiteClient(#[source] reqwest::Error),
    /// The store table cannot be loaded.
    #[error(transparent)]
    StoreTable(#[from] StoreTableError),
    /// The pinned client build of the store table cannot be read.
    #[error("client build: {0}")]
    ClientBuild(#[source] nw_common::config::ConfigError),
    /// The content folder of the store table does not open.
    #[error(transparent)]
    Content(#[from] nw_content::layout::LayoutError),
    /// A listener failed.
    #[error("listener failed")]
    Listen(#[source] std::io::Error),
    /// A database could not be created.
    #[error(transparent)]
    EnsureDatabase(#[from] EnsureDatabaseError),
    /// The Prometheus recorder could not be installed.
    #[error("metrics recorder failed: {0}")]
    Metrics(String),
    /// The username of `link-discord` breaks the username rules.
    #[error(transparent)]
    Username(#[from] NameError),
    /// No password login has the username of `link-discord`.
    #[error("no account has the username {0}")]
    NoSuchUsername(String),
    /// The Discord user id of `link-discord` is not a Discord user id.
    #[error("{0} is not a Discord user id (17 to 20 digits: Discord, Copy User ID)")]
    DiscordUserId(String),
    /// The Discord user already opens another account that has characters.
    #[error(
        "Discord user {discord_user_id} already opens account {account_id} with {characters} \
         characters; it is not moved"
    )]
    DiscordAccountPlayed {
        /// The Discord user.
        discord_user_id: String,
        /// The account it opens now.
        account_id: Uuid,
        /// Characters of that account over all worlds.
        characters: usize,
    },
    /// The two names of `delete-account` differ.
    #[error("the account is not removed: --confirm must repeat the name {0}")]
    NotConfirmed(String),
    /// No account has the name of `delete-account`.
    #[error("no account has the login name, Discord user id or Discord username {0}")]
    NoSuchAccount(String),
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn runtime() -> Result<tokio::runtime::Runtime, RunError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(RunError::Runtime)
}

/// Creates missing databases, then applies the migrations of the global and every world
/// database. The plain Discord emails of an older global database are sealed with the contact
/// key on the way ([`migrate_global`]).
pub fn migrate(config_path: &Path) -> Result<(), RunError> {
    let config = load_edge_config(config_path)?;
    let passwords = load_database_passwords(&config, env_lookup)?;
    let keys = ContactKeys::load(&config.auth.contact_key_file)?;
    let _log_flush = init_logging(&config.log_filter)?;
    runtime()?.block_on(async {
        ensure_database(&config.global_database, &passwords.global).await?;
        for (world, password) in config.worlds.iter().zip(&passwords.worlds) {
            ensure_database(&world.database, password).await?;
        }
        let (global, worlds) = connect_all(&config, &passwords)
            .await
            .map_err(RunError::Database)?;
        let sealed = migrate_global(&global, |email| Ok(keys.email(email)?)).await?;
        if sealed > 0 {
            tracing::info!(sealed, "plain emails sealed");
        }
        for world in &worlds {
            WORLD_MIGRATOR.run(world).await.map_err(DbError::from)?;
        }
        tracing::info!(worlds = worlds.len(), "migrations applied");
        Ok(())
    })
}

/// Points a Discord user at the account of a password login (`link-discord`), so that Discord
/// login opens that account with its characters, ranks and account items; nothing is copied.
/// The password login stays (the admin site uses it). A Discord login that already opens a new
/// account without characters moves over; one whose account has characters is refused.
pub fn link_discord(
    config_path: &Path,
    username: &str,
    discord_user_id: &str,
) -> Result<(), RunError> {
    let username = normalize_username(username)?;
    check_discord_user_id(discord_user_id)?;
    let config = load_edge_config(config_path)?;
    let passwords = load_database_passwords(&config, env_lookup)?;
    let _log_flush = init_logging(&config.log_filter)?;
    runtime()?.block_on(async {
        let (global, worlds) = connect_all(&config, &passwords)
            .await
            .map_err(RunError::Database)?;
        check_schema(&global, &GLOBAL_MIGRATOR).await?;
        for world in &worlds {
            check_schema(world, &WORLD_MIGRATOR).await?;
        }
        let (account, _) = password_login(&global, &username)
            .await?
            .ok_or_else(|| RunError::NoSuchUsername(username.clone()))?;
        if let Some(current) = account_by_discord(&global, discord_user_id).await? {
            if current.id == account.id {
                tracing::info!(%username, account = %account.id, "Discord user already linked");
                return Ok(());
            }
            let mut characters = 0;
            for world in &worlds {
                characters += characters_for_account(world, current.id).await?.len();
            }
            if characters > 0 {
                return Err(RunError::DiscordAccountPlayed {
                    discord_user_id: discord_user_id.to_owned(),
                    account_id: current.id,
                    characters,
                });
            }
        }
        link_discord_login(&global, discord_user_id, account.id).await?;
        tracing::info!(%username, account = %account.id, "Discord user linked");
        Ok(())
    })
}

/// The audit command and result of a removed account (`admin_audit`).
const DELETE_ACCOUNT_COMMAND: &str = "delete-account";
const AUDIT_DONE: &str = "done";

/// Whether `confirm` repeats `name`: the removal of an account cannot be undone.
fn confirmed(name: &str, confirm: &str) -> Result<(), RunError> {
    if name.is_empty() || name != confirm.trim() {
        return Err(RunError::NotConfirmed(name.to_owned()));
    }
    Ok(())
}

/// Removes the account named `name` (a login name, a Discord user id or a Discord username) for
/// good (`delete-account`): its characters with all they own in every world, then the account
/// with its logins, ranks, store items and names (`nw_db::delete_account_from_world`,
/// `nw_db::delete_account_from_global`). `confirm` must repeat the name. The account is banned
/// first, so no login starts while its rows go; an audit row records the removal. A removal
/// that stops part way leaves the account, and the same command finishes it.
///
/// Run it while the account is not in the game: a sim that still holds one of its characters
/// cannot save it. The social service keeps the characters it read at its start, so start it
/// again after a removal.
pub fn delete_account(config_path: &Path, name: &str, confirm: &str) -> Result<(), RunError> {
    let name = name.trim();
    confirmed(name, confirm)?;
    let config = load_edge_config(config_path)?;
    let passwords = load_database_passwords(&config, env_lookup)?;
    let _log_flush = init_logging(&config.log_filter)?;
    runtime()?.block_on(async {
        let (global, worlds) = connect_all(&config, &passwords)
            .await
            .map_err(RunError::Database)?;
        check_schema(&global, &GLOBAL_MIGRATOR).await?;
        for world in &worlds {
            check_schema(world, &WORLD_MIGRATOR).await?;
        }
        let account = account_by_login_name(&global, name)
            .await?
            .ok_or_else(|| RunError::NoSuchAccount(name.to_owned()))?;
        set_banned(&global, account.id, true).await?;
        let mut characters = Vec::new();
        let mut companies = 0;
        for world in &worlds {
            let removed = delete_account_from_world(world, account.id).await?;
            characters.extend(removed.characters);
            companies += removed.companies;
        }
        delete_account_from_global(&global, account.id, &characters).await?;
        insert_audit(
            &global,
            &AuditEntry {
                account: None,
                rank: None,
                command: DELETE_ACCOUNT_COMMAND.to_owned(),
                target: format!("account {}", account.id),
                detail: serde_json::json!({
                    "characters": characters,
                    "companies_removed": companies,
                }),
                result: AUDIT_DONE.to_owned(),
            },
        )
        .await?;
        tracing::info!(
            account = %account.id,
            characters = characters.len(),
            companies_removed = companies,
            "account removed"
        );
        Ok(())
    })
}

fn check_discord_user_id(discord_user_id: &str) -> Result<(), RunError> {
    if is_discord_id(discord_user_id) {
        Ok(())
    } else {
        Err(RunError::DiscordUserId(discord_user_id.to_owned()))
    }
}

/// Makes the contact key file of `[auth] contact_key_file` (`make-contact-key`): 32 random
/// bytes as hex, mode 600. Never replaces a file and never prints the key.
pub fn make_contact_key(config_path: &Path) -> Result<(), RunError> {
    let config = load_edge_config(config_path)?;
    let path = &config.auth.contact_key_file;
    if let Some(folder) = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        std::fs::create_dir_all(folder)
            .map_err(|error| RunError::KeyFolder(folder.display().to_string(), error))?;
    }
    write_new_key_file(path)?;
    println!("contact key file written: {}", path.display());
    Ok(())
}

/// Makes the self-signed certificate of the `[aws_mirror]` hosts (`aws-mirror-certificate`).
pub fn make_mirror_certificate(config_path: &Path) -> Result<(), RunError> {
    let config = load_edge_config(config_path)?;
    write_mirror_certificate(&config.aws_mirror)?;
    Ok(())
}

/// Serves HTTPS until Ctrl-C.
pub fn serve(config_path: &Path) -> Result<(), RunError> {
    let config = load_edge_config(config_path)?;
    let secrets = load_secrets(&config, env_lookup)?;
    let contact_keys = ContactKeys::load(&config.auth.contact_key_file)?;
    let _log_flush = init_logging(&config.log_filter)?;
    install_crypto_provider();
    runtime()?.block_on(serve_async(config, secrets, contact_keys))
}

async fn serve_async(
    config: EdgeConfig,
    secrets: Secrets,
    contact_keys: ContactKeys,
) -> Result<(), RunError> {
    let remote_config = RemoteConfigSets::load(&config)?;
    let cms = CmsObjects::load(&config)?;
    if let Some(website) = &config.website {
        let http = motd_client(USER_AGENT).map_err(RunError::WebsiteClient)?;
        tokio::spawn(MotdPull::new(http, website, cms.documents()).run());
        tracing::info!(url = %website.motd_url(), "pulling the message of the day");
    }
    let build =
        load_client_build(&config.shop.client_build_config).map_err(RunError::ClientBuild)?;
    let store = Arc::new(StoreTable::load(
        &ContentLayout::open(content_dir(), &build)?.file(STORE),
    )?);
    if store.mounts.is_empty() {
        tracing::warn!("the store table has no mounts: the store sells nothing");
    }
    let tls = RustlsConfig::from_config(Arc::new(server_config(&config)?));
    let aws_mirror_certificate_pem = mirror_certificate_pem(&config.aws_mirror)?.into();
    let (global, worlds) = connect_all(&config, &secrets.database_passwords)
        .await
        .map_err(RunError::Database)?;
    check_schema(&global, &GLOBAL_MIGRATOR).await?;
    for world in &worlds {
        check_schema(world, &WORLD_MIGRATOR).await?;
    }
    let valkey = Valkey::connect(&config.valkey.url)
        .await
        .map_err(RunError::Valkey)?;
    let discord = match &secrets.discord_client_secret {
        Some(secret) => Some(DiscordHttp::new(
            config.discord.client_id.clone(),
            secret.clone(),
        )?),
        None => None,
    };
    let world_pools: HashMap<_, _> = config
        .worlds
        .iter()
        .map(|world| world.id)
        .zip(worlds)
        .collect();
    let shared_config = Arc::new(config.clone());
    let launcher = LauncherState {
        config: Arc::clone(&shared_config),
        accounts: PgAccounts::new(global.clone()),
        game_sessions: valkey.clone(),
        limits: valkey.clone(),
        discord_states: valkey.clone(),
        discord,
        hasher: PasswordHasher::new(config.auth.argon2_parallel)?,
        aws_mirror_certificate_pem,
        contact_keys: contact_keys.clone(),
    };
    let services = ServiceRouters::on_postgres(
        &global,
        store,
        Arc::new(config.shop.clone()),
        config.analytics.clone(),
        crate::igw_events::router(&config, remote_config),
        cms.routers(),
        config.voice.clone(),
    );
    let game = GameState {
        config: shared_config,
        game_sessions: valkey.clone(),
        characters: PgCharacters::new(global, world_pools),
        limits: valkey.clone(),
        queue: valkey,
        signing_key: secrets.signing_key,
        contact_keys,
    };
    let app = with_limits(
        edge_router(launcher, game, services),
        Duration::from_secs(config.request_timeout_seconds),
        config.max_connections,
    );
    spawn_metrics(config.metrics_listen).await?;
    spawn_region_ping(
        config.ping_listen,
        config.voice.clone(),
        Duration::from_secs(config.request_timeout_seconds),
        config.max_connections,
    )
    .await?;
    let handle = Handle::new();
    let shutdown = handle.clone();
    tokio::spawn(async move {
        if nw_common::shutdown::stop_signal().await.is_ok() {
            shutdown.graceful_shutdown(Some(Duration::from_secs(SHUTDOWN_GRACE_SECONDS)));
        }
    });
    tracing::info!(address = %config.https_listen, "serving HTTPS");
    axum_server::bind_rustls(config.https_listen, tls)
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(RunError::Listen)
}

/// Serves the plain HTTP routes ([`plain_router`]): the client's region ping, and the voice
/// prelogin of `voice`.
async fn spawn_region_ping(
    address: SocketAddr,
    voice: Option<VoiceConfig>,
    time_limit: Duration,
    max_in_flight: usize,
) -> Result<(), RunError> {
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(RunError::Listen)?;
    let app = with_limits(plain_router(voice), time_limit, max_in_flight);
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "region ping listener stopped");
        }
    });
    tracing::info!(%address, "serving the region ping");
    Ok(())
}

/// Installs the Prometheus recorder and serves it on the internal address (review finding I1).
async fn spawn_metrics(address: SocketAddr) -> Result<(), RunError> {
    let handle = PrometheusBuilder::new()
        .install_recorder()
        .map_err(|error| RunError::Metrics(error.to_string()))?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(RunError::Listen)?;
    let app = Router::new().route(
        METRICS_PATH,
        get(move || std::future::ready(handle.render())),
    );
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "metrics listener stopped");
        }
    });
    tracing::info!(%address, "serving metrics");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn committed_config() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/edge.toml")
    }

    #[test]
    fn committed_example_config_is_valid() {
        let config = load_edge_config(&committed_config()).expect("config/edge.toml");
        assert!(config.metrics_listen.ip().is_loopback());
        assert!(!config.worlds.is_empty());
    }

    #[test]
    fn committed_remote_config_sets_load() {
        let mut config = load_edge_config(&committed_config()).expect("config/edge.toml");
        config.remote_config.directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&config.remote_config.directory);
        let sets = RemoteConfigSets::load(&config).expect("config/remote-config");
        assert!(!sets.keys().is_empty());
    }

    #[test]
    fn committed_news_files_load() {
        let mut config = load_edge_config(&committed_config()).expect("config/edge.toml");
        config.cms.directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&config.cms.directory);
        CmsObjects::load(&config).expect("config/cms");
    }

    #[test]
    fn link_discord_refuses_a_bad_discord_user_id_before_connecting() {
        assert!(check_discord_user_id("80351110224678912").is_ok());
        assert!(matches!(
            check_discord_user_id("nelly"),
            Err(RunError::DiscordUserId(id)) if id == "nelly"
        ));
    }

    #[test]
    fn delete_account_needs_the_name_twice_before_it_connects() {
        assert!(confirmed("leaver", " leaver ").is_ok());
        for (name, confirm) in [("leaver", "stayer"), ("leaver", ""), ("", "")] {
            assert!(
                matches!(confirmed(name, confirm), Err(RunError::NotConfirmed(asked)) if asked == name),
                "{name:?} {confirm:?}"
            );
        }
    }

    #[test]
    fn serve_refuses_to_start_without_secrets() {
        let config = load_edge_config(&committed_config()).expect("config");
        assert!(matches!(
            load_secrets(&config, |_| None),
            Err(SecretError::Missing(_))
        ));
    }
}
