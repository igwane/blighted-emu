// SPDX-License-Identifier: AGPL-3.0-or-later
//! Accounts and their logins in the global database. Names and passwords are checked and hashed
//! by `nw-login`; this module only stores what it gets.

use sqlx::PgPool;
use uuid::Uuid;

use crate::contact::Sealed;
use crate::error::{DbError, is_unique_violation};
use crate::{Account, DiscordProfile};

const PASSWORD_LOGIN_PKEY: &str = "password_login_pkey";
const DISCORD_LOGIN_PKEY: &str = "discord_login_pkey";
/// One Discord login per account (`discord_login.account_id UNIQUE`).
const DISCORD_LOGIN_ACCOUNT_KEY: &str = "discord_login_account_id_key";

/// Columns of [`Account`], in this order, for `query_as`. An account is banned while its
/// permanent ban is on or its temporary ban has not ended (global migration 0011).
const ACCOUNT_COLUMNS: &str = "account.account_id, account.display_name, \
     CAST(EXTRACT(EPOCH FROM account.created_at) AS BIGINT), \
     (account.banned OR COALESCE(account.banned_until > now(), false))";

type AccountRow = (Uuid, String, i64, bool);

fn account_from_row((id, display_name, created_at_unix, banned): AccountRow) -> Account {
    Account {
        id,
        display_name,
        created_at_unix,
        banned,
    }
}

/// Creates an account with a password login. `username` must already be in lower case.
pub async fn create_password_account(
    pool: &PgPool,
    username: &str,
    password_hash: &str,
) -> Result<Account, DbError> {
    let mut transaction = pool.begin().await?;
    let account = insert_account(&mut transaction, username).await?;
    let inserted = sqlx::query(
        "INSERT INTO password_login (username, account_id, password_hash) VALUES ($1, $2, $3)",
    )
    .bind(username)
    .bind(account.id)
    .bind(password_hash)
    .execute(&mut *transaction)
    .await;
    match inserted {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error, PASSWORD_LOGIN_PKEY) => {
            return Err(DbError::DuplicateUsername);
        }
        Err(error) => return Err(error.into()),
    }
    transaction.commit().await?;
    Ok(account)
}

/// Creates the permanent non-login service account and reserves the market character
/// name in one global transaction. No password, Discord identity or session is created.
pub(crate) async fn create_market_service_account(
    global: &PgPool,
    world_id: Uuid,
    character_id: Uuid,
) -> Result<Uuid, DbError> {
    let mut transaction = global.begin().await?;
    let account = insert_account(&mut transaction, "IGWMarket").await?;
    sqlx::query("UPDATE account SET banned = TRUE WHERE account_id = $1")
        .bind(account.id).execute(&mut *transaction).await?;
    let reserved = sqlx::query(
        "INSERT INTO character_name (name_key, world_id, character_id) VALUES ($1, $2, $3)",
    ).bind("igwmarket").bind(world_id).bind(character_id).execute(&mut *transaction).await;
    match reserved {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error, "character_name_pkey") => {
            return Err(DbError::DuplicateCharacterName);
        }
        Err(error) => return Err(error.into()),
    }
    transaction.commit().await?;
    Ok(account.id)
}

/// Verifies that an account is the dedicated service account and cannot authenticate.
pub(crate) async fn market_service_account_is_locked(
    global: &PgPool,
    id: Uuid,
) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account a WHERE a.account_id=$1
            AND a.display_name='IGWMarket' AND a.banned=TRUE
            AND NOT EXISTS(SELECT 1 FROM password_login p WHERE p.account_id=a.account_id)
            AND NOT EXISTS(SELECT 1 FROM discord_login d WHERE d.account_id=a.account_id))"
    ).bind(id).fetch_one(global).await?)
}

/// The account and stored password hash of a lower-case username.
pub async fn password_login(
    pool: &PgPool,
    username: &str,
) -> Result<Option<(Account, String)>, DbError> {
    let row: Option<(Uuid, String, i64, bool, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS}, password_login.password_hash FROM password_login \
             JOIN account ON account.account_id = password_login.account_id \
             WHERE password_login.username = $1"
        )))
        .bind(username)
        .fetch_optional(pool)
        .await?;
    Ok(
        row.map(|(id, display_name, created_at_unix, banned, hash)| {
            (
                account_from_row((id, display_name, created_at_unix, banned)),
                hash,
            )
        }),
    )
}

/// Finds the account of a Discord user, or creates it with the display name of `profile`. Each
/// login writes the Discord username, the sealed email (`email`, the sealed form of
/// `profile.email`; the plain email is never stored) and the server role ids again, so staff see
/// the newest ones and a Play is checked against the newest roles.
pub async fn discord_account(
    pool: &PgPool,
    profile: &DiscordProfile,
    email: Option<&Sealed>,
) -> Result<Account, DbError> {
    if let Some(account) = account_by_discord(pool, &profile.user_id).await? {
        update_discord_contact(pool, profile, email).await?;
        return Ok(account);
    }
    let mut transaction = pool.begin().await?;
    let account = insert_account(&mut transaction, &profile.display_name).await?;
    let inserted = sqlx::query(
        "INSERT INTO discord_login \
         (discord_user_id, account_id, discord_username, email_sealed, email_key, \
         email_verified, guild_role_ids, last_login_at) VALUES ($1, $2, $3, $4, $5, $6, $7, now())",
    )
    .bind(&profile.user_id)
    .bind(account.id)
    .bind(&profile.username)
    .bind(email.map(|sealed| &sealed.sealed))
    .bind(email.map(|sealed| &sealed.key))
    .bind(profile.email_verified)
    .bind(&profile.guild_role_ids)
    .execute(&mut *transaction)
    .await;
    match inserted {
        Ok(_) => {
            transaction.commit().await?;
            Ok(account)
        }
        // Another request created the account first; use that one.
        Err(error) if is_unique_violation(&error, DISCORD_LOGIN_PKEY) => {
            drop(transaction);
            let account = account_by_discord(pool, &profile.user_id)
                .await?
                .ok_or(DbError::Database(Box::new(error)))?;
            update_discord_contact(pool, profile, email).await?;
            Ok(account)
        }
        Err(error) => Err(error.into()),
    }
}

async fn update_discord_contact(
    pool: &PgPool,
    profile: &DiscordProfile,
    email: Option<&Sealed>,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE discord_login SET discord_username = $2, email_sealed = $3, email_key = $4, \
         email_verified = $5, guild_role_ids = $6, last_login_at = now() \
         WHERE discord_user_id = $1",
    )
    .bind(&profile.user_id)
    .bind(&profile.username)
    .bind(email.map(|sealed| &sealed.sealed))
    .bind(email.map(|sealed| &sealed.key))
    .bind(profile.email_verified)
    .bind(&profile.guild_role_ids)
    .execute(pool)
    .await?;
    Ok(())
}

/// Points the Discord user `discord_user_id` at `account_id`, so its next Discord login opens
/// that account and its characters. A Discord login of another account moves over; the caller
/// checks first that the other account has nothing to lose. The Discord username and sealed
/// email are written at the next login.
pub async fn link_discord_login(
    pool: &PgPool,
    discord_user_id: &str,
    account_id: Uuid,
) -> Result<(), DbError> {
    let linked = sqlx::query(
        "INSERT INTO discord_login (discord_user_id, account_id) VALUES ($1, $2) \
         ON CONFLICT (discord_user_id) DO UPDATE SET account_id = EXCLUDED.account_id",
    )
    .bind(discord_user_id)
    .bind(account_id)
    .execute(pool)
    .await;
    match linked {
        Ok(_) => Ok(()),
        Err(error) if is_unique_violation(&error, DISCORD_LOGIN_ACCOUNT_KEY) => {
            Err(DbError::AccountHasDiscordLogin)
        }
        Err(error) => Err(error.into()),
    }
}

/// Loads one account.
pub async fn account_by_id(pool: &PgPool, account_id: Uuid) -> Result<Option<Account>, DbError> {
    let row: Option<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ACCOUNT_COLUMNS} FROM account WHERE account.account_id = $1"
    )))
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(account_from_row))
}

/// The account that staff name by `name`: a password login name (any case), else a Discord user
/// id, else a Discord username (any case; the newest login when an old name is stored twice).
pub async fn account_by_login_name(pool: &PgPool, name: &str) -> Result<Option<Account>, DbError> {
    let row: Option<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ACCOUNT_COLUMNS} FROM account WHERE account.account_id = COALESCE( \
         (SELECT account_id FROM password_login WHERE username = lower($1)), \
         (SELECT account_id FROM discord_login WHERE discord_user_id = $1), \
         (SELECT account_id FROM discord_login WHERE lower(discord_username) = lower($1) \
          ORDER BY last_login_at DESC NULLS LAST LIMIT 1))"
    )))
    .bind(name.trim())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(account_from_row))
}

/// Sets or clears the permanent ban. Clearing it also ends a temporary ban
/// ([`crate::ban_account_until`]). Returns false when the account does not exist.
pub async fn set_banned(pool: &PgPool, account_id: Uuid, banned: bool) -> Result<bool, DbError> {
    let result = sqlx::query(
        "UPDATE account SET banned = $2, \
         banned_until = CASE WHEN $2 THEN banned_until ELSE NULL END WHERE account_id = $1",
    )
    .bind(account_id)
    .bind(banned)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// An account's Discord login: who it is and its server roles at the last login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordLogin {
    /// The Discord user id.
    pub user_id: String,
    /// The role ids in the Discord server that logins need, as of the last login.
    pub guild_role_ids: Vec<String>,
}

/// The Discord login of an account, if it has one.
pub async fn discord_login(
    pool: &PgPool,
    account_id: Uuid,
) -> Result<Option<DiscordLogin>, DbError> {
    let row: Option<(String, Vec<String>)> = sqlx::query_as(
        "SELECT discord_user_id, guild_role_ids FROM discord_login WHERE account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(user_id, guild_role_ids)| DiscordLogin {
        user_id,
        guild_role_ids,
    }))
}

/// The account of a Discord user.
pub async fn account_by_discord(
    pool: &PgPool,
    discord_user_id: &str,
) -> Result<Option<Account>, DbError> {
    let row: Option<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ACCOUNT_COLUMNS} FROM discord_login \
         JOIN account ON account.account_id = discord_login.account_id \
         WHERE discord_login.discord_user_id = $1"
    )))
    .bind(discord_user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(account_from_row))
}

async fn insert_account(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    display_name: &str,
) -> Result<Account, DbError> {
    let row: AccountRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO account (account_id, display_name) VALUES ($1, $2) \
         RETURNING {ACCOUNT_COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(display_name)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(account_from_row(row))
}

#[cfg(all(test, feature = "infra"))]
mod tests {
    use super::*;
    use crate::migrate::GLOBAL_MIGRATOR;
    use crate::test_db::with_test_schema;

    const USERNAME: &str = "ada";
    const HASH: &str = "$argon2id$stored";
    const DISCORD_ID: &str = "80351110224678912";
    const DISCORD_NAME: &str = "Nelly";
    const DISCORD_USERNAME: &str = "nelly";
    const DISCORD_EMAIL: &str = "nelly@example.org";
    /// Made-up sealed bytes and look-up key of [`DISCORD_EMAIL`].
    const SEALED_EMAIL: &[u8] = b"sealed email";
    const EMAIL_KEY: &[u8] = b"email key";
    /// A Discord role id of the user in the login server (a made-up snowflake).
    const DISCORD_ROLE: &str = "1000000000000000001";

    #[tokio::test]
    async fn virtual_market_account_is_locked_without_login_and_reserves_name() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let id = create_market_service_account(pool, Uuid::new_v4(), Uuid::new_v4()).await.expect("provision");
            assert!(market_service_account_is_locked(pool,id).await.expect("locked"));
            assert!(account_by_id(pool,id).await.expect("account").expect("exists").banned);
            assert!(password_login(pool,"igwmarket").await.expect("lookup").is_none());
            assert!(crate::character_name_taken(pool,"IGWMarket").await.expect("reserved"));
            assert!(matches!(
                create_market_service_account(pool, Uuid::new_v4(), Uuid::new_v4()).await,
                Err(DbError::DuplicateCharacterName)
            ));
        }).await;
    }

    #[tokio::test]
    async fn password_accounts_are_unique_and_found_by_username() {
        let (created, found, duplicate, missing) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let created = create_password_account(pool, USERNAME, HASH)
                .await
                .expect("create");
            let found = password_login(pool, USERNAME).await.expect("find");
            let duplicate = create_password_account(pool, USERNAME, HASH).await;
            let missing = password_login(pool, "nobody").await.expect("missing");
            (created, found, duplicate, missing)
        })
        .await;
        assert_eq!(created.display_name, USERNAME);
        assert!(!created.banned);
        assert!(created.created_at_unix > 0);
        assert_eq!(found, Some((created, HASH.to_owned())));
        assert!(matches!(duplicate, Err(DbError::DuplicateUsername)));
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn staff_find_an_account_by_login_name_discord_id_or_discord_username() {
        let profile = DiscordProfile {
            user_id: DISCORD_ID.to_owned(),
            username: DISCORD_USERNAME.to_owned(),
            display_name: DISCORD_NAME.to_owned(),
            email: None,
            email_verified: false,
            guild_role_ids: Vec::new(),
        };
        let (password, discord, by_id, by_name, missing) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let password = create_password_account(pool, USERNAME, HASH)
                .await
                .expect("password");
            let discord = discord_account(pool, &profile, None)
                .await
                .expect("discord");
            let found = async |name: &str| {
                account_by_login_name(pool, name)
                    .await
                    .expect("lookup")
                    .map(|account| account.id)
            };
            (
                (password.id, found("ADA").await),
                discord.id,
                found(DISCORD_ID).await,
                found("Nelly").await,
                found("ghost").await,
            )
        })
        .await;
        assert_eq!(password.1, Some(password.0));
        assert_eq!(by_id, Some(discord));
        assert_eq!(by_name, Some(discord));
        assert_eq!(missing, None);
    }

    #[tokio::test]
    async fn discord_account_is_created_once_and_keeps_the_newest_contact() {
        let first_login = DiscordProfile {
            user_id: DISCORD_ID.to_owned(),
            username: DISCORD_USERNAME.to_owned(),
            display_name: DISCORD_NAME.to_owned(),
            email: None,
            email_verified: false,
            guild_role_ids: Vec::new(),
        };
        let second_login = DiscordProfile {
            username: "nelly_new".to_owned(),
            display_name: "renamed".to_owned(),
            email: Some(DISCORD_EMAIL.to_owned()),
            email_verified: true,
            guild_role_ids: vec![DISCORD_ROLE.to_owned()],
            ..first_login.clone()
        };
        let sealed_email = Sealed {
            sealed: SEALED_EMAIL.to_vec(),
            key: EMAIL_KEY.to_vec(),
        };
        let (first, second, contact, rank, login) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let first = discord_account(pool, &first_login, None)
                .await
                .expect("first");
            let second = discord_account(pool, &second_login, Some(&sealed_email))
                .await
                .expect("second");
            let rank = crate::admin_rank(pool, first.id).await.expect("rank");
            let login = discord_login(pool, first.id).await.expect("login");
            let contact: (String, Option<Vec<u8>>, bool, bool) = sqlx::query_as(
                "SELECT discord_username, email_sealed, email_verified, last_login_at IS NOT NULL \
                 FROM discord_login WHERE discord_user_id = $1",
            )
            .bind(DISCORD_ID)
            .fetch_one(pool)
            .await
            .expect("contact");
            (first, second, contact, rank, login)
        })
        .await;
        assert_eq!(first, second);
        assert_eq!(rank, None, "a new Discord account is a normal player");
        assert_eq!(
            login,
            Some(DiscordLogin {
                user_id: DISCORD_ID.to_owned(),
                guild_role_ids: vec![DISCORD_ROLE.to_owned()],
            }),
            "the newest login's server roles"
        );
        assert_eq!(first.display_name, DISCORD_NAME);
        assert_eq!(
            contact,
            (
                "nelly_new".to_owned(),
                Some(sealed_email.sealed.clone()),
                true,
                true
            )
        );
    }

    #[tokio::test]
    async fn a_linked_discord_login_opens_the_old_account_and_moves_from_a_new_one() {
        let profile = DiscordProfile {
            user_id: DISCORD_ID.to_owned(),
            username: DISCORD_USERNAME.to_owned(),
            display_name: DISCORD_NAME.to_owned(),
            email: Some(DISCORD_EMAIL.to_owned()),
            email_verified: true,
            guild_role_ids: Vec::new(),
        };
        let (local, first_discord, linked, login, other_user) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let local = create_password_account(pool, USERNAME, HASH)
                .await
                .expect("create");
            let first_discord = discord_account(pool, &profile, None)
                .await
                .expect("new account");
            link_discord_login(pool, DISCORD_ID, local.id)
                .await
                .expect("link");
            let linked = account_by_discord(pool, DISCORD_ID).await.expect("linked");
            let login = discord_account(pool, &profile, None).await.expect("login");
            let other_user = link_discord_login(pool, "175928847299117063", local.id).await;
            (local, first_discord, linked, login, other_user)
        })
        .await;
        assert_ne!(first_discord.id, local.id);
        assert_eq!(linked.as_ref(), Some(&local));
        assert_eq!(login, local);
        assert!(matches!(other_user, Err(DbError::AccountHasDiscordLogin)));
    }

    #[tokio::test]
    async fn ban_flag_is_stored() {
        let (banned, loaded, unknown) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let account = create_password_account(pool, USERNAME, HASH)
                .await
                .expect("create");
            let banned = set_banned(pool, account.id, true).await.expect("ban");
            let loaded = account_by_id(pool, account.id).await.expect("load");
            let unknown = set_banned(pool, Uuid::new_v4(), true)
                .await
                .expect("unknown");
            (banned, loaded, unknown)
        })
        .await;
        assert!(banned);
        assert!(loaded.expect("row").banned);
        assert!(!unknown);
    }
}
