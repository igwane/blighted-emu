// SPDX-License-Identifier: AGPL-3.0-or-later
//! IGW Market: optional, explicitly authorized virtual market liquidity for a private world.
//! Native transaction APIs are used for writes; all direct queries are SELECTs.
use clap::{Parser, Subcommand};
use nw_content::{ContentBundle, client_build::load_client_build, layout::{ContentLayout, content_dir}};
use nw_db::{NewOrder, OrderKind, SavedItemRolls};
use nw_world::WorldFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sim::{config::{SimConfig, load_sim_config}, trading_post::{Settlements, TradingCatalog}};
use sqlx::PgPool;
use std::{collections::HashSet, error::Error, fs, path::PathBuf, time::{SystemTime, UNIX_EPOCH}};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const MERCHANT: &str = "IGWMarket";
const MAX_SELL_DAY: i64 = 200;
const MAX_BUY_DAY: i64 = 5_000; // 50 gold
const MAX_OPEN: i64 = 20;
const LOCK: i64 = 0x4947_574d_4152_4b54;
const DAY: u64 = 86_400_000;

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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    merchant_id: Option<Uuid>,
    outpost: Option<String>,
    allow_virtual_issuance: bool,
    enable_buy_orders: bool,
    duration_days: u32,
    daily_sell_units: i64,
    daily_buy_cents: i64,
    max_open_orders: i64,
    rules: Vec<Rule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    item_id: String,
    sell_target: u32,
    sell_price_cents: u64,
    buy_target: u32,
    buy_price_cents: u64,
}
#[derive(Serialize)]
struct Proposal {
    item_id: String,
    side: &'static str,
    quantity: u32,
    price_cents: u64,
    market_open_units: i64,
}
fn fail<T>(message: impl Into<String>) -> Result<T> { let message: String = message.into(); Err(message.into()) }
fn now_ms() -> Result<u64> { Ok(u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?) }
fn print_json(value: &impl Serialize) -> Result<()> { println!("{}", serde_json::to_string_pretty(value)?); Ok(()) }
fn layout(sim: &SimConfig) -> Result<ContentLayout> {
    let build = load_client_build(&sim.client_build_config)?;
    Ok(ContentLayout::open(content_dir(), &build)?)
}
fn site_id(s: &str) -> Result<u64> {
    if let Ok(n) = s.parse::<u64>() { return Ok(n); }
    // PostgreSQL keeps the wire identifier as a signed bit pattern.
    Ok(u64::from_ne_bytes(s.parse::<i64>()?.to_ne_bytes()))
}
fn settings(path: &PathBuf) -> Result<Settings> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn validate(cfg: &Settings) -> Result<()> {
    if !(0..=MAX_SELL_DAY).contains(&cfg.daily_sell_units)
        || !(0..=MAX_BUY_DAY).contains(&cfg.daily_buy_cents)
        || !(1..=MAX_OPEN).contains(&cfg.max_open_orders)
        || cfg.rules.len() > 20 {
        return fail("Plafonds V1: 200 ressources et 50 pièces d'or par 24 h, 20 ordres et 20 règles au maximum.");
    }
    let mut ids = HashSet::new();
    for r in &cfg.rules {
        if r.item_id.is_empty() || !ids.insert(r.item_id.to_lowercase()) {
            return fail("ID de ressource vide ou en double.");
        }
        if r.sell_target > 100 || r.buy_target > 100
            || !(1..=1000).contains(&r.sell_price_cents)
            || !(1..=1000).contains(&r.buy_price_cents)
            || (r.buy_target > 0 && r.sell_target > 0 && r.buy_price_cents >= r.sell_price_cents) {
            return fail(format!("Règle invalide: {} (quantité <= 100, prix 1–1000 centimes; achat < vente).", r.item_id));
        }
    }
    Ok(())
}
async fn merchant(db: &PgPool, cfg: &Settings) -> Result<Uuid> {
    let id = cfg.merchant_id.ok_or("Renseigner merchant_id (voir status).")?;
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM player_character p WHERE p.character_id=$1 AND p.name=$2
           AND p.level_name IS NULL AND p.position_saved_at IS NULL
           AND (SELECT count(*) FROM player_character q WHERE q.account_id=p.account_id)=1)")
        .bind(id).bind(MERCHANT).fetch_one(db).await?;
    if !ok { return fail("Le marchand doit être IGWMarket, seul personnage de son compte dans ce monde, jamais entré en jeu."); }
    Ok(id)
}
async fn status(db: &PgPool) -> Result<Value> {
    let totals: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('open_orders', count(*),
         'sell_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0),
         'buy_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0),
         'buy_value_cents', COALESCE(sum(price::numeric*quantity_open) FILTER (WHERE kind=0),0))
         FROM trading_post_contract WHERE status=0 AND expires_at>now()"
    ).fetch_one(db).await?;
    let candidates: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v), '[]'::jsonb) FROM
         (SELECT character_id::text AS id, name, (level_name IS NULL AND position_saved_at IS NULL) AS never_played,
          ((SELECT count(*) FROM player_character q WHERE q.account_id=p.account_id)=1) AS sole_character
          FROM player_character p WHERE p.name=$1) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    let orders: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.created_at DESC), '[]'::jsonb) FROM
         (SELECT c.contract_id::text AS id, c.kind, c.status, c.outpost::text AS outpost, c.item_id,
          c.quantity_open, c.quantity_posted, c.price AS price_cents, c.created_at, c.expires_at,
          COALESCE(p.name=$1,false) AS virtual_merchant
          FROM trading_post_contract c LEFT JOIN player_character p ON p.character_id=c.creator_id
          WHERE c.status=0 AND c.expires_at>now() ORDER BY c.created_at DESC LIMIT 200) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    let rollup: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.item_id), '[]'::jsonb) FROM
         (SELECT item_id, COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0) AS sell_units,
         COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0) AS buy_units,
         min(price) FILTER (WHERE kind=1) AS lowest_sell_cents,
         max(price) FILTER (WHERE kind=0) AS highest_buy_cents
         FROM trading_post_contract WHERE status=0 AND expires_at>now()
         GROUP BY item_id ORDER BY item_id LIMIT 200) v"
    ).fetch_one(db).await?;
    Ok(json!({"totals": totals, "merchants": candidates, "orders": orders, "items": rollup}))
}
fn quantity(target: u32, market: i64, already_open: i64, daily_left: i64, slots: i64) -> u32 {
    if already_open > 0 || slots <= 0 { return 0; }
    u32::try_from((i64::from(target) - market.max(0)).max(0).min(daily_left.max(0))).unwrap_or(0)
}
async fn propose(db: &PgPool, cfg: &Settings, id: Uuid, max_open: i64) -> Result<Vec<Proposal>> {
    let (issued, funded): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(quantity_posted) FILTER (WHERE kind=1),0)::bigint,
         COALESCE(sum(price::numeric*quantity_posted) FILTER (WHERE kind=0),0)::bigint
         FROM trading_post_contract WHERE creator_id=$1 AND created_at>=now()-interval '24 hours'"
    ).bind(id).fetch_one(db).await?;
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM trading_post_contract WHERE creator_id=$1 AND status=0")
        .bind(id).fetch_one(db).await?;
    let mut slots = (max_open-open).max(0);
    let mut sell_left = (cfg.daily_sell_units-issued).max(0);
    let mut buy_left = (cfg.daily_buy_cents-funded).max(0);
    let mut result = Vec::new();
    for rule in &cfg.rules {
        for (kind, side, target, price) in [(1_i16,"sell",rule.sell_target,rule.sell_price_cents),
                                            (0_i16,"buy",rule.buy_target,rule.buy_price_cents)] {
            if target == 0 || (kind == 0 && !cfg.enable_buy_orders) { continue; }
            let (market, own): (i64,i64) = sqlx::query_as(
                "SELECT COALESCE(sum(quantity_open) FILTER (WHERE expires_at>now()),0)::bigint,
                 count(*) FILTER (WHERE creator_id=$2)
                 FROM trading_post_contract WHERE status=0 AND kind=$1 AND lower(item_id)=lower($3)"
            ).bind(kind).bind(id).bind(&rule.item_id).fetch_one(db).await?;
            let limit = if kind == 1 { sell_left } else { buy_left / i64::try_from(price)? };
            let n = quantity(target, market, own, limit, slots);
            if n == 0 { continue; }
            if kind == 1 { sell_left -= i64::from(n); }
            else { buy_left -= i64::from(n)*i64::try_from(price)?; }
            slots -= 1;
            result.push(Proposal { item_id: rule.item_id.clone(), side, quantity:n, price_cents:price, market_open_units:market });
        }
    }
    Ok(result)
}
async fn run() -> Result<()> {
    let cli = Cli::parse();
    let sim = load_sim_config(&cli.config)?;
    if let Command::Site {x,y} = &cli.command {
        if !x.is_finite() || !y.is_finite() { return fail("Coordonnées invalides."); }
        let world = WorldFile::load(&layout(&sim)?, &sim.level)?;
        let outpost = Settlements::from_capitals(&world.capitals).nearest(*x,*y)
            .ok_or("Aucune colonie à moins de 100 mètres.")?;
        return print_json(&json!({"outpost":outpost.to_string()}));
    }
    let password = std::env::var(&sim.world_database_password_env)
        .map_err(|_| format!("Variable {} absente. Charger l'environnement du serveur.", sim.world_database_password_env))?;
    let db = nw_db::connect(&sim.world_database, &password).await?;
    if matches!(&cli.command, Command::Status) { return print_json(&status(&db).await?); }
    let cfg = settings(&cli.market)?;
    let id = merchant(&db,&cfg).await?;
    let write = matches!(&cli.command, Command::Apply{..}|Command::Cancel{..});
    // A held session lock serializes all IGW writers even across hosts; the pool also
    // needs a second connection for the native transaction and subsequent reads.
    let mut lock = if write {
        if sim.world_database.max_connections < 2 { return fail("Le pool doit permettre au moins deux connexions."); }
        let mut connection = db.acquire().await?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(LOCK).fetch_one(&mut *connection).await?;
        if !locked { return fail("Une autre opération IGW Market est en cours."); }
        Some(connection)
    } else { None };
    let outcome = async {
        if let Command::Cancel{id: order,confirm} = &cli.command {
            if !confirm { return fail("Annulation: ajouter --confirm."); }
            merchant(&db,&cfg).await?;
            let done = nw_db::cancel_order(&db,*order,id,now_ms()?).await?
                .map_err(|r| format!("Annulation refusée: {r:?}"))?;
            return print_json(&json!({"cancelled":done.id.to_string()}));
        }
        validate(&cfg)?;
        if let Command::Apply{confirm} = &cli.command {
            if !confirm || !cfg.allow_virtual_issuance { return fail("Publication désactivée: --confirm ET allow_virtual_issuance=true nécessaires."); }
        }
        if !sim.trading_post.allows(cfg.duration_days) { return fail("Durée non autorisée par le serveur."); }
        let outpost = site_id(cfg.outpost.as_deref().ok_or("Renseigner outpost: commande site ou status.")?)?;
        let layout = layout(&sim)?;
        let world = WorldFile::load(&layout, &sim.level)?;
        if !Settlements::from_capitals(&world.capitals).contains(outpost) { return fail("Colonie inconnue dans ce niveau."); }
        drop(world);
        let bundle = ContentBundle::load(&layout)?;
        let catalog = TradingCatalog::from_tables(&bundle.tables);
        drop(bundle);
        // Current scope intentionally restricted to unmodified tier-1 raw resources.
        for rule in &cfg.rules {
            let item = catalog.by_id(&rule.item_id).ok_or_else(|| format!("Item absent/non négociable: {}",rule.item_id))?;
            if !item.category.eq_ignore_ascii_case("Resources") || !item.family.eq_ignore_ascii_case("RawResources") || item.tier != 1
                || !item.item_id.eq_ignore_ascii_case(&rule.item_id) {
                return fail(format!("Seules les ressources brutes de tier 1 sont autorisées: {}",rule.item_id));
            }
        }
        let max_open = cfg.max_open_orders.min(i64::from(sim.trading_post.max_open_orders));
        let plan = propose(&db,&cfg,id,max_open).await?;
        let mut orders = Vec::new();
        let now = now_ms()?;
        for p in &plan {
            let kind = if p.side == "sell" {OrderKind::Sell} else {OrderKind::Buy};
            let total = p.price_cents * u64::from(p.quantity);
            if sim.trading_post.posting_fee(kind,cfg.duration_days,total) != Some(0) {
                return fail("Les frais de publication non nuls ne sont pas pris en charge en V1.");
            }
            let item = catalog.by_id(&p.item_id).ok_or("Item absent")?;
            orders.push(NewOrder { id:Uuid::new_v4(), kind, creator:id, outpost,
                item:item.order_item(0,Vec::new(),0,SavedItemRolls::default()),
                price:p.price_cents, quantity:p.quantity, tax_rate:sim.trading_post.tax_at(outpost),
                created_ms:now, expires_ms:now+DAY*u64::from(cfg.duration_days), posting_fee:0,
                max_open:u32::try_from(max_open)? });
        }
        if !matches!(&cli.command, Command::Apply{..}) {
            return print_json(&json!({"mode":"simulation","publication_enabled":cfg.allow_virtual_issuance,"outpost":outpost.to_string(),"proposals":plan}));
        }
        // Confirm dedicated account before any issuance. Never withdraw virtual proceeds.
        merchant(&db,&cfg).await?;
        let mut published = Vec::new();
        for order in orders {
            match nw_db::post_order(&db,&order,None).await {
                Ok(Ok(saved)) => { eprintln!("Ordre publié: {}", saved.id); published.push(saved.id.to_string()); }
                Ok(Err(refusal)) => return fail(format!("Ordre refusé après {} publication(s): {refusal:?}; relancer status.",published.len())),
                Err(err) => return fail(format!("Erreur après {} publication(s): {err}; relancer status.",published.len())),
            }
        }
        print_json(&json!({"mode":"applied","published":published,"proposals":plan}))
    }.await;
    if let Some(ref mut connection) = lock {
        let _: std::result::Result<bool,_> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(LOCK).fetch_one(&mut **connection).await;
    }
    outcome
}
#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("IGW Market: {err}");
        std::process::exit(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn replenishes_only_deficit() { assert_eq!(quantity(20,12,0,100,1),8); }
    #[test] fn respects_cap() { assert_eq!(quantity(20,0,0,3,1),3); }
    #[test] fn no_duplicate_or_excess() { assert_eq!(quantity(20,0,1,100,1),0); assert_eq!(quantity(20,30,0,100,1),0); assert_eq!(quantity(20,0,0,100,0),0); }
    #[test] fn signed_wire_id() { assert_eq!(site_id("-1").unwrap(),u64::MAX); }
}
