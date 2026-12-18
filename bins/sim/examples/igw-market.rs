// SPDX-License-Identifier: AGPL-3.0-or-later
//! IGW Market: optional, explicitly authorized virtual market liquidity for a private world.
//! Native transaction APIs are used for writes; all direct queries are SELECTs.
use clap::{Parser, Subcommand};
use serde_json::json;
use sim::{config::load_sim_config, igw_market::{self, Result}};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value = "config/sim.toml")]
    config: PathBuf,
    #[arg(long, default_value = "local-data/igw-market.json")]
    market: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Read-only database state, including candidates for the merchant.
    Status,
    /// Resolve a settlement from coordinates beside its trading post.
    Site { #[arg(long)] x: f32, #[arg(long)] y: f32 },
    /// Preview proposed orders. Does not publish any order.
    Plan,
    /// Publish this cycle's proposed orders (requires config permission and --confirm).
    Apply { #[arg(long)] confirm: bool },
    /// Cancel one order owned by the configured virtual merchant.
    Cancel { id: Uuid, #[arg(long)] confirm: bool },
}
async fn run() -> Result<()> {
    let cli = Cli::parse();
    let sim = load_sim_config(&cli.config)?;
    let value = if let Command::Site {x,y} = &cli.command {
        json!({"outpost":igw_market::site(&sim,*x,*y)?.to_string()})
    } else {
        let password = std::env::var(&sim.world_database_password_env)
            .map_err(|_| format!("Variable {} absente. Charger l'environnement du serveur.", sim.world_database_password_env))?;
        let db = nw_db::connect(&sim.world_database,&password).await?;
        if matches!(&cli.command, Command::Status) {
            nw_db::market_admin_status(&db).await?
        } else {
            let cfg = igw_market::load_settings(&cli.market)?;
            match cli.command {
                Command::Plan => igw_market::cycle(&db,&sim,&cfg,false,None).await?,
                Command::Apply {confirm:true} => igw_market::cycle(&db,&sim,&cfg,true,None).await?,
                Command::Cancel {id,confirm:true} => igw_market::cancel(&db,&cfg,id).await?,
                _ => return Err("Ajouter --confirm pour autoriser cette action.".into()),
            }
        }
    };
    println!("{}",serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("IGW Market: {err}");
        std::process::exit(1);
    }
}
