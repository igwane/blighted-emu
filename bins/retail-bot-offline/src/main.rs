// SPDX-License-Identifier: AGPL-3.0-or-later
//! `retail-bot-offline`: plays one retail window as `retail-bot run` does, with the same player
//! and the same judge ([`retail_bot::run`]), on a world of the level of a sim configuration in
//! this process ([`sim::offline`]): no login, no network, no database and no wall clock. A
//! stepped clock starts at the retail window's start; the bot steps every [`TICK`] (the live
//! bot's longest wait for a datagram) and the world ticks every sim tick. It writes only its
//! output directory: the bot's ledger and the report, as a live run does.

mod pipe;

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use nw_capture::{ConnectionId, LedgerWriter};
use nw_rep_client::udp::TICK;
use nw_sim_core::Position;
use retail_bot::judge::Window;
use retail_bot::run::{
    BOT_LEDGER_FILE, LOGIN_ALLOWANCE, REPORT_FILE, RetailConnection, RunFileError, SlotsFrom,
    parse_window, run_report,
};
use retail_bot::send::Player;
use sim::offline::{OfflineError, OfflineSim};
use sim::run::RunError;
use sim::world::Outgoing;

use crate::pipe::Pipe;

/// The sim configuration whose level the world runs, from the repository root.
const DEFAULT_SIM_CONFIG: &str = "config/sim.toml";

#[derive(Parser)]
#[command(
    name = "retail-bot-offline",
    about = "Plays a retail window on a world in this process and judges it as retail-bot does."
)]
struct Args {
    /// The retail ledger.
    retail_ledger: PathBuf,
    /// The retail connection, `context:number`.
    connection: ConnectionId,
    /// The retail window, `from_ms..to_ms` (Unix milliseconds, both included).
    #[arg(value_parser = parse_window)]
    window: Window,
    /// The sim configuration whose level the world runs.
    #[arg(long, default_value = DEFAULT_SIM_CONFIG)]
    config: PathBuf,
    /// The level of the offline character; a new character's when not given.
    #[arg(long)]
    level: Option<u32>,
    /// The output directory: the bot's ledger and the report.
    #[arg(long)]
    out: PathBuf,
    #[command(flatten)]
    slots: SlotsFrom,
}

/// Why an offline run failed.
#[derive(Debug, thiserror::Error)]
enum OfflineRunError {
    /// A ledger, the window or a file of the run.
    #[error(transparent)]
    Files(#[from] RunFileError),
    /// The world cannot be built.
    #[error("world: {0}")]
    World(#[from] RunError),
    /// The player cannot join the world.
    #[error(transparent)]
    Join(#[from] OfflineError),
    /// The retail own player has no place before the window: the world has nowhere to put ours.
    #[error("the retail own player has no place before the window")]
    NoStartPlace,
    /// The bot's ledger cannot be written.
    #[error("{path}: {source}")]
    Ledger {
        /// The ledger.
        path: PathBuf,
        /// Cause.
        source: pipe::PipeError,
    },
}

fn main() -> ExitCode {
    match play(&Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Plays the window and writes the bot's ledger and the report into the output directory.
fn play(args: &Args) -> Result<(), OfflineRunError> {
    let wall = Instant::now();
    let retail = RetailConnection::open(&args.retail_ledger, args.connection)?;
    let script = retail.script(args.window, args.slots.read()?.as_ref())?;
    let place = script
        .retail_start
        .own()
        .and_then(|own| own.place)
        .ok_or(OfflineRunError::NoStartPlace)?;
    let start_ms = args.window.from_ms;
    let allowance = u64::try_from(LOGIN_ALLOWANCE.as_millis()).unwrap_or(u64::MAX);
    let end_ms = start_ms
        .saturating_add(script.play_ms())
        .saturating_add(allowance);
    let mut sim = OfflineSim::open(&args.config, start_ms)?;
    let login = sim.admit(
        Position {
            x: place.x,
            y: place.y,
            z: place.z(),
        },
        args.level,
    )?;
    std::fs::create_dir_all(&args.out).map_err(|source| RunFileError::File {
        path: args.out.clone(),
        source,
    })?;
    let bot_path = args.out.join(BOT_LEDGER_FILE);
    let file = std::fs::File::create(&bot_path).map_err(|source| RunFileError::File {
        path: bot_path.clone(),
        source,
    })?;
    let mut pipe = Pipe::new(start_ms, LedgerWriter::new(BufWriter::new(file)));
    let mut player = Player::new(script);
    let (stopped, ended_ms) = drive(&mut sim, &mut pipe, &mut player, login, start_ms, end_ms);
    pipe.into_ledger()
        .and_then(|mut file| Ok(file.flush()?))
        .map_err(|source| OfflineRunError::Ledger {
            path: bot_path.clone(),
            source,
        })?;
    let mut text = run_report(&retail, player, &bot_path, stopped)?;
    let unanswered: Vec<String> = sim
        .unanswered()
        .iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect();
    if !unanswered.is_empty() {
        text.push_str(&format!(
            "offline note\tno answer offline: {}\n",
            unanswered.join(", ")
        ));
    }
    let report = args.out.join(REPORT_FILE);
    std::fs::write(&report, text).map_err(|source| RunFileError::File {
        path: report.clone(),
        source,
    })?;
    println!(
        "report: {} ({} ms of game time in {} ms)",
        report.display(),
        ended_ms - start_ms,
        wall.elapsed().as_millis()
    );
    Ok(())
}

/// Runs the world and the bot from `start_ms` until the bot is done, a side closes or `end_ms`;
/// `login` waits for the connection. Returns why the run stopped, when it failed, and its end.
fn drive<W: Write>(
    sim: &mut OfflineSim,
    pipe: &mut Pipe<W>,
    player: &mut Player,
    login: Vec<Outgoing>,
    start_ms: u64,
    end_ms: u64,
) -> (Option<String>, u64) {
    let step_ms = u64::try_from(TICK.as_millis()).unwrap_or(u64::MAX);
    let mut waiting = login;
    let mut now_ms = start_ms;
    while !player.finished() && !pipe.is_closed() && now_ms <= end_ms {
        while sim.next_tick_unix_ms() <= now_ms {
            waiting.extend(sim.tick());
        }
        if pipe.is_connected() {
            for outgoing in waiting.drain(..) {
                if let Err(error) =
                    pipe.send_server(outgoing.channel, outgoing.reliable, &outgoing.envelopes)
                {
                    return (Some(error.to_string()), now_ms);
                }
            }
        } else {
            // As the gateway: before the connection only reliable messages wait.
            waiting.retain(|outgoing| outgoing.reliable);
        }
        let delivered = match pipe.exchange(now_ms) {
            Ok(delivered) => delivered,
            Err(error) => return (Some(error.to_string()), now_ms),
        };
        for envelope in &delivered.to_server {
            sim.client_message(envelope);
        }
        if delivered.closed {
            return (Some("the server closed the connection".to_owned()), now_ms);
        }
        if pipe.is_connected()
            && let Err(error) = player.tick(&mut pipe.client(), delivered.to_client, now_ms)
        {
            return (Some(error.to_string()), now_ms);
        }
        now_ms += step_ms;
    }
    // The bot's close goes out.
    let ended = pipe.exchange(now_ms).err().map(|error| error.to_string());
    (ended, now_ms)
}
