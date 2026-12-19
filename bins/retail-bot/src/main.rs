// SPDX-License-Identifier: AGPL-3.0-or-later
//! `retail-bot`: the retail bot's tools. `census` checks the recorded client fields over retail
//! ledgers (which are session-bound, which hold an identity value). `windows` lists the windows
//! of a retail ledger the bot can play, `setup` the GM lines of a window's start. `run` logs in
//! to a server, plays one window there and judges the answers. `judge` compares the bot's own
//! states with those of a retail window, field by field.

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use nw_capture::{ConnectionId, LedgerWriter, connection_messages, connections};
use nw_common::time::unix_ms;
use nw_dtls::{DtlsClientConfig, DtlsError};
use nw_rep_client::login::{
    CHARACTER_CREATION_PARAMS, WalkError, WalkSettings, host_overrides, login_token, walk,
};
use nw_rep_client::own_state::own_states;
use nw_rep_client::rep::{OwnLedger, RepClient, RepError};
use nw_rep_client::udp::{Hold, RunError, run_rep_with};
use retail_bot::census::Census;
use retail_bot::judge::{Window, judge, weapon_difference};
use retail_bot::report::render;
use retail_bot::run::{
    BOT_LEDGER_FILE, LOGIN_ALLOWANCE, REPORT_FILE, RetailConnection, RunFileError, SideData,
    SlotsFrom, ledger_error, parse_window, pick, read, read_retail, run_report,
};
use retail_bot::send::Player;
use retail_bot::setup::{StartReader, damage_difference};
use retail_bot::window::candidates;

/// Environment variable with the bot account's password.
const PASSWORD_ENV: &str = "NW_SECRET_RETAIL_BOT_PASSWORD";
/// The DTLS record size: the `mtu` of `config/rep-gateway.toml`.
const DEFAULT_MTU: u32 = 1200;
/// How long the bot waits for its registration response (the test client's
/// `registration_timeout_seconds` in `config/client-bot.toml`).
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(
    name = "retail-bot",
    about = "Plays recorded retail client messages to the server and judges its answers."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Prints the census of the recorded client fields of retail ledgers.
    Census {
        /// Retail ledgers (`ledger.bin`).
        #[arg(required = true)]
        ledgers: Vec<PathBuf>,
    },
    /// Lists the candidate windows of a retail ledger and why the bot cannot play a window.
    Windows {
        /// The retail ledger.
        ledger: PathBuf,
    },
    /// Prints the GM lines of the character at the start of a retail window, and what they
    /// cannot match.
    Setup {
        /// The retail ledger.
        ledger: PathBuf,
        /// The retail connection, `context:number`.
        connection: ConnectionId,
        /// The window's start (Unix milliseconds).
        start_ms: u64,
        #[command(flatten)]
        slots: SlotsFrom,
    },
    /// Logs in to a server, plays one retail window there, and judges the server's answers.
    Run(Box<RunArgs>),
    /// Judges the bot's own states against those of a retail window.
    Judge {
        /// The retail ledger.
        retail_ledger: PathBuf,
        /// The retail connection, `context:number`.
        connection: ConnectionId,
        /// The retail window, `from_ms..to_ms` (Unix milliseconds, both included).
        #[arg(value_parser = parse_window)]
        window: Window,
        /// The bot's ledger.
        bot_ledger: PathBuf,
        /// The bot's connection, `context:number`; needed when its ledger holds more than one.
        #[arg(long)]
        bot_connection: Option<ConnectionId>,
        /// The bot's window, `from_ms..to_ms`; its whole connection when not given.
        #[arg(long, value_parser = parse_window)]
        bot_window: Option<Window>,
        /// Writes the report here instead of to the standard output.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// The arguments of `run`.
#[derive(clap::Args)]
struct RunArgs {
    /// The retail ledger.
    retail_ledger: PathBuf,
    /// The retail connection, `context:number`.
    connection: ConnectionId,
    /// The retail window, `from_ms..to_ms` (Unix milliseconds, both included; see `windows`).
    #[arg(value_parser = parse_window)]
    window: Window,
    /// `https://login.<domain>`.
    #[arg(long)]
    login_url: String,
    /// `https://game.<domain>`.
    #[arg(long)]
    game_url: String,
    /// Sends the hosts of both URLs to this address instead of their DNS address.
    #[arg(long)]
    connect_address: Option<IpAddr>,
    /// The bot account (it needs GM rights for the setup lines).
    #[arg(long)]
    account: String,
    /// The account's password.
    #[arg(long, env = PASSWORD_ENV, hide_env_values = true)]
    password: String,
    /// The character.
    #[arg(long)]
    character: String,
    /// The REP gateway's certificate (PEM).
    #[arg(long)]
    certificate: PathBuf,
    /// The DTLS record size.
    #[arg(long, default_value_t = DEFAULT_MTU)]
    mtu: u32,
    /// The output directory: the bot's ledger and the report.
    #[arg(long)]
    out: PathBuf,
    #[command(flatten)]
    slots: SlotsFrom,
}

/// Why a tool run failed.
#[derive(Debug, thiserror::Error)]
enum BotError {
    /// A ledger, the window or a file of the run.
    #[error(transparent)]
    Files(#[from] RunFileError),
    /// A host override does not read.
    #[error("host override: {0}")]
    Hosts(String),
    /// The HTTPS client cannot be built.
    #[error("HTTPS client: {0}")]
    Http(#[from] reqwest::Error),
    /// The gateway certificate does not read.
    #[error("certificate: {0}")]
    Dtls(#[from] DtlsError),
    /// The login failed.
    #[error(transparent)]
    Walk(#[from] WalkError),
    /// The client cannot start.
    #[error(transparent)]
    Rep(#[from] RepError),
    /// The connection failed; the report holds what the run did.
    #[error("the run stopped: {0}")]
    Run(#[from] RunError),
    /// The async runtime cannot start.
    #[error("runtime: {0}")]
    Runtime(std::io::Error),
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), BotError> {
    match cli.command {
        Command::Census { ledgers } => {
            let mut census = Census::default();
            for path in &ledgers {
                let ledger = read_retail(path)?;
                census
                    .add_ledger(&path.display().to_string(), &ledger)
                    .map_err(|source| ledger_error(path, source))?;
            }
            print!("{}", census.render());
            Ok(())
        }
        Command::Windows { ledger: path } => {
            let ledger = read_retail(&path)?;
            let name = path.display().to_string();
            let spans = connections(&ledger).map_err(|source| ledger_error(&path, source))?;
            let mut found = Vec::new();
            for span in spans {
                let read = connection_messages(&ledger, span.id)
                    .map_err(|source| ledger_error(&path, source))?;
                let states = own_states(&read.messages).states;
                found.extend(candidates(span.id, &read.messages, &states));
            }
            print!("{}", retail_bot::window::render(&name, &found));
            Ok(())
        }
        Command::Setup {
            ledger: path,
            connection,
            start_ms,
            slots,
        } => {
            let ledger = read_retail(&path)?;
            let span = pick(&path, &ledger, Some(connection))?;
            let read = connection_messages(&ledger, span.id)
                .map_err(|source| ledger_error(&path, source))?;
            print!(
                "{}",
                StartReader::read(&read.messages, start_ms)
                    .with_slots_of(slots.read()?.as_ref())
                    .setup()
                    .render()
            );
            Ok(())
        }
        Command::Run(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(BotError::Runtime)?
            .block_on(play(*args)),
        Command::Judge {
            retail_ledger,
            connection,
            window,
            bot_ledger,
            bot_connection,
            bot_window,
            out,
        } => {
            let retail_bytes = read_retail(&retail_ledger)?;
            let retail_span = pick(&retail_ledger, &retail_bytes, Some(connection))?;
            let bot_bytes = read(&bot_ledger)?;
            let bot_span = pick(&bot_ledger, &bot_bytes, bot_connection)?;
            let bot_window = bot_window.unwrap_or(Window {
                from_ms: bot_span.first_ms,
                to_ms: bot_span.last_ms,
            });
            let retail = SideData::read(&retail_ledger, &retail_bytes, retail_span.id, window)?;
            let ours = SideData::read(&bot_ledger, &bot_bytes, bot_span.id, bot_window)?;
            let judgement = judge(retail.side(), ours.side());
            let differs = damage_difference(retail.damage, ours.damage)
                .into_iter()
                .chain(weapon_difference(retail.side(), ours.side()))
                .map(|line| format!("START DIFFERS\t{line}\tnot judged (design 2.4)\n"))
                .collect::<String>();
            let text = differs + &render(&retail.source, &ours.source, &judgement);
            match out {
                Some(path) => {
                    std::fs::write(&path, text)
                        .map_err(|source| RunFileError::File { path, source })?;
                    Ok(())
                }
                None => {
                    print!("{text}");
                    Ok(())
                }
            }
        }
    }
}

/// `run`: plays the window and writes the bot's ledger and the report into the output
/// directory.
async fn play(args: RunArgs) -> Result<(), BotError> {
    let retail = RetailConnection::open(&args.retail_ledger, args.connection)?;
    let script = retail.script(args.window, args.slots.read()?.as_ref())?;
    let hold = Hold::For(Duration::from_millis(script.play_ms()) + LOGIN_ALLOWANCE);
    std::fs::create_dir_all(&args.out).map_err(|source| RunFileError::File {
        path: args.out.clone(),
        source,
    })?;
    let bot_path = args.out.join(BOT_LEDGER_FILE);
    let file = std::fs::File::create(&bot_path).map_err(|source| RunFileError::File {
        path: bot_path.clone(),
        source,
    })?;
    let ledger: OwnLedger = LedgerWriter::new(Box::new(std::io::BufWriter::new(file)));
    // The HTTPS client takes the process's default provider; an error only says that one is
    // installed already.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let overrides = match args.connect_address {
        Some(address) => {
            host_overrides(&[&args.login_url, &args.game_url], address).map_err(BotError::Hosts)?
        }
        None => Vec::new(),
    };
    let http = overrides
        .into_iter()
        .fold(reqwest::Client::builder(), |builder, (host, address)| {
            builder.resolve(&host, address)
        })
        .build()?;
    let trusted = DtlsClientConfig::new(&read(&args.certificate)?)?;
    let settings = WalkSettings {
        login_url: args.login_url,
        game_url: args.game_url,
        account: args.account,
        password: args.password,
        character_name: args.character,
        creation_params: CHARACTER_CREATION_PARAMS.to_owned(),
    };
    let admission = walk(&http, &settings, |line| println!("{line}")).await?;
    let client =
        RepClient::new(&trusted, args.mtu, login_token(&admission.token), 0)?.with_ledger(ledger);
    let mut player = Player::new(script);
    let ran = run_rep_with(
        admission.rep_address,
        client,
        hold,
        REGISTRATION_TIMEOUT,
        |client, outcome, _| player.tick(client, std::mem::take(&mut outcome.messages), unix_ms()),
    )
    .await;
    let text = run_report(
        &retail,
        player,
        &bot_path,
        ran.as_ref().err().map(ToString::to_string),
    )?;
    let report = args.out.join(REPORT_FILE);
    std::fs::write(&report, text).map_err(|source| RunFileError::File {
        path: report.clone(),
        source,
    })?;
    println!("report: {}", report.display());
    ran?;
    Ok(())
}
