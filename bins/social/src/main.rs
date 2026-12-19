// SPDX-License-Identifier: AGPL-3.0-or-later
//! `social`: the social service of one world.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

/// The committed example configuration.
const DEFAULT_CONFIG: &str = "config/social.toml";

#[derive(Parser)]
#[command(
    name = "social",
    about = "Social service of the Blighted New World emulator."
)]
struct Cli {
    /// Configuration file. The world database password comes from the variable it names.
    #[arg(long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    /// Prepare (or validate and reuse) the local dictionary cache, then exit; no DB or NATS.
    #[arg(long)]
    prepare_profanity_cache: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = if cli.prepare_profanity_cache {
        social::run::prepare_profanity_cache(&cli.config)
    } else {
        social::run::serve(&cli.config)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            let mut cause = std::error::Error::source(&error);
            while let Some(inner) = cause {
                eprintln!("  caused by: {inner}");
                cause = inner.source();
            }
            ExitCode::FAILURE
        }
    }
}
