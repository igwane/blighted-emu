// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared IGW virtual market operations for the CLI and the staff administration site.
//! The native transactions handle market writes. The direct queries are read-only.

use nw_content::{ContentBundle, client_build::load_client_build, layout::{ContentLayout, content_dir}};
use nw_db::{NewOrder, OrderKind, SavedItemRolls};
use nw_world::WorldFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use crate::{config::SimConfig, trading_post::{Settlements, TradeItem, TradingCatalog}};
use sqlx::{PgPool, Postgres, Transaction};
use std::{collections::HashSet, error::Error, fs, path::Path, time::{SystemTime, UNIX_EPOCH}};
use uuid::Uuid;

/// Error type safe to use in both the CLI and async admin handlers.
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MERCHANT: &str = "IGWMarket";
const MAX_SELL_DAY: i64 = 200;
const MAX_BUY_DAY: i64 = 5_000;
const MAX_OPEN: i64 = 20;
const LOCK: i64 = 0x4947_574d_4152_4b54;
const DAY: u64 = 86_400_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// On-disk and web configuration of the bounded virtual market.
pub struct Settings {
    /// Pinned UUID of the offline service merchant.
    pub merchant_id: Option<Uuid>,
    /// Settlement wire ID, stored as a decimal string to preserve all 64 bits.
    pub outpost: Option<String>,
    /// Explicit opt-in to publish synthetic stock or funds.
    pub allow_virtual_issuance: bool,
    /// Allow the virtual merchant to create buy orders.
    pub enable_buy_orders: bool,
    /// Order duration in days, constrained by world rules.
    pub duration_days: u32,
    /// Maximum resource units listed in a rolling 24-hour period.
    pub daily_sell_units: i64,
    /// Maximum gold cents committed to purchases in a rolling 24-hour period.
    pub daily_buy_cents: i64,
    /// Maximum simultaneously open orders for the merchant.
    pub max_open_orders: i64,
    /// Resource rules.
    pub rules: Vec<Rule>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Desired quantities and unit prices for a resource.
pub struct Rule {
    /// Native trading catalog item ID.
    pub item_id: String,
    /// Desired available sell units across the whole world.
    pub sell_target: u32,
    /// Fixed sell unit price, in hundredths of gold.
    pub sell_price_cents: u64,
    /// Desired open buy units across the whole world.
    pub buy_target: u32,
    /// Fixed buy unit price, in hundredths of gold.
    pub buy_price_cents: u64,
}
#[derive(Debug, Clone, Serialize)]
struct Proposal {
    item_id: String,
    side: &'static str,
    quantity: u32,
    price_cents: u64,
    market_open_units: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            merchant_id: None, outpost: None, allow_virtual_issuance: false,
            enable_buy_orders: false, duration_days: 1, daily_sell_units: 40,
            daily_buy_cents: 500, max_open_orders: 6,
            rules: vec![Rule { item_id: "FlintT1".to_owned(), sell_target: 20,
                sell_price_cents: 20, buy_target: 0, buy_price_cents: 10 }],
        }
    }
}

fn fail<T>(message: impl Into<String>) -> Result<T> { let message: String = message.into(); Err(message.into()) }
fn now_ms() -> Result<u64> { Ok(u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?) }
fn layout(sim: &SimConfig) -> Result<ContentLayout> {
    let build = load_client_build(&sim.client_build_config)?;
    Ok(ContentLayout::open(content_dir(), &build)?)
}
fn site_id(s: &str) -> Result<u64> {
    if let Ok(n) = s.parse::<u64>() { return Ok(n); }
    // PostgreSQL keeps the wire identifier as a signed bit pattern.
    Ok(u64::from_ne_bytes(s.parse::<i64>()?.to_ne_bytes()))
}
/// Loads settings from the fixed local configuration file.
pub fn load_settings(path: &Path) -> Result<Settings> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
/// Uses the safe default if no file has been created yet.
pub fn load_or_default(path: &Path) -> Result<Settings> {
    match fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(err) => Err(err.into()),
    }
}
/// Validates and atomically saves the configuration (never contains passwords).
pub fn save_settings(path: &Path, cfg: &Settings) -> Result<()> {
    validate(cfg)?;
    nw_content::layout::write_atomic(path, &serde_json::to_vec_pretty(cfg)?)?;
    Ok(())
}
/// Validates the hard economic caps and rule parameters.
pub fn validate(cfg: &Settings) -> Result<()> {
    if !(0..=MAX_SELL_DAY).contains(&cfg.daily_sell_units)
        || !(0..=MAX_BUY_DAY).contains(&cfg.daily_buy_cents)
        || !(1..=MAX_OPEN).contains(&cfg.max_open_orders)
        || cfg.rules.len() > 20 || !(1..=14).contains(&cfg.duration_days) {
        return fail("Plafonds V1: 200 ressources et 50 pièces d'or par 24 h, 20 ordres et 20 règles au maximum.");
    }
    let mut ids = HashSet::new();
    for r in &cfg.rules {
        if r.item_id.is_empty() || r.item_id.len() > 100 || !ids.insert(r.item_id.to_lowercase()) {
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
/// Verifies the pinned merchant has never entered the world.
pub async fn merchant(db: &PgPool, cfg: &Settings) -> Result<Uuid> {
    let id = cfg.merchant_id.ok_or("Renseigner merchant_id (voir status).")?;
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM player_character p WHERE p.character_id=$1 AND p.name=$2
           AND p.level_name IS NULL AND p.position_saved_at IS NULL
           AND (SELECT count(*) FROM player_character q WHERE q.account_id=p.account_id)=1)")
        .bind(id).bind(MERCHANT).fetch_one(db).await?;
    if !ok { return fail("Le marchand doit être IGWMarket, seul personnage de son compte dans ce monde, jamais entré en jeu."); }
    Ok(id)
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

/// Resolves the wire ID of the settlement beside the coordinates.
pub fn site(sim: &SimConfig, x: f32, y: f32) -> Result<u64> {
    if !x.is_finite() || !y.is_finite() { return fail("Coordonnées invalides."); }
    let world = WorldFile::load(&layout(sim)?, &sim.level)?;
    Ok(Settlements::from_capitals(&world.capitals).nearest(x,y)
        .ok_or("Aucune colonie à moins de 100 mètres.")?)
}

/// A transaction-scoped lock shared by every CLI and web market writer.
/// Dropping the transaction on cancellation also releases its lock.
async fn writer_lock(db: &PgPool) -> Result<Transaction<'static, Postgres>> {
    if db.options().get_max_connections() < 2 { return fail("Le pool doit permettre au moins deux connexions."); }
    let mut transaction = db.begin().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(LOCK).fetch_one(&mut *transaction).await?;
    if !locked { return fail("Une autre opération IGW Market est en cours."); }
    Ok(transaction)
}

/// The same eligibility predicate used by the preview, publication and web catalog.
pub fn eligible_item(item: &TradeItem) -> bool {
    item.category.eq_ignore_ascii_case("Resources")
        && item.family.eq_ignore_ascii_case("RawResources")
        && item.tier == 1
}

fn prepare_catalog(sim: &SimConfig, cfg: &Settings) -> Result<(u64, TradingCatalog)> {
    if !sim.trading_post.allows(cfg.duration_days) { return fail("Durée non autorisée par le serveur."); }
    let outpost = site_id(cfg.outpost.as_deref().ok_or("Sélectionner une colonie.")?)?;
    let layout = layout(sim)?;
    let world = WorldFile::load(&layout, &sim.level)?;
    if !Settlements::from_capitals(&world.capitals).contains(outpost) { return fail("Colonie inconnue dans ce niveau."); }
    drop(world);
    let bundle = ContentBundle::load(&layout)?;
    let catalog = TradingCatalog::from_tables(&bundle.tables);
    drop(bundle);
    for rule in &cfg.rules {
        let item = catalog.by_id(&rule.item_id).ok_or_else(|| format!("Item absent/non négociable: {}",rule.item_id))?;
        if !eligible_item(item) || !item.item_id.eq_ignore_ascii_case(&rule.item_id) {
            return fail(format!("Ressource non éligible: {} (catégorie={}, famille={}, tier={}). Seules Resources / RawResources / tier 1 sont actuellement autorisées.",
                rule.item_id,item.category,item.family,item.tier));
        }
    }
    Ok((outpost, catalog))
}

/// Runs a read-only preview or a single bounded replenishment cycle.
/// When applying from the browser, the expected proposals must match the fresh plan.
pub async fn cycle(db: &PgPool, sim: &SimConfig, cfg: &Settings, apply: bool, expected: Option<&Value>) -> Result<Value> {
    validate(cfg)?;
    if apply && !cfg.allow_virtual_issuance { return fail("Publication désactivée dans la configuration."); }
    let id = merchant(db,cfg).await?;
    let cloned_sim = sim.clone();
    let cloned_cfg = cfg.clone();
    let (outpost, catalog) = tokio::task::spawn_blocking(move || prepare_catalog(&cloned_sim,&cloned_cfg)).await??;
    let _lock = if apply { Some(writer_lock(db).await?) } else { None };
    merchant(db,cfg).await?;
    let max_open = cfg.max_open_orders.min(i64::from(sim.trading_post.max_open_orders));
    let plan = propose(db,cfg,id,max_open).await?;
    let mut orders = Vec::new();
    let now = now_ms()?;
    for p in &plan {
        let kind = if p.side == "sell" {OrderKind::Sell} else {OrderKind::Buy};
        let total = p.price_cents * u64::from(p.quantity);
        if sim.trading_post.posting_fee(kind,cfg.duration_days,total) != Some(0) {
            return fail("Les frais de publication non nuls ne sont pas pris en charge.");
        }
        let item = catalog.by_id(&p.item_id).ok_or("Item absent")?;
        orders.push(NewOrder { id:Uuid::new_v4(), kind, creator:id, outpost,
            item:item.order_item(0,Vec::new(),0,SavedItemRolls::default()),
            price:p.price_cents, quantity:p.quantity, tax_rate:sim.trading_post.tax_at(outpost),
            created_ms:now, expires_ms:now+DAY*u64::from(cfg.duration_days), posting_fee:0,
            max_open:u32::try_from(max_open)? });
    }
    let preview = json!({"mode":"simulation","publication_enabled":cfg.allow_virtual_issuance,
        "outpost":outpost.to_string(),"duration_days":cfg.duration_days,"merchant_id":id,
        "tax_rate":sim.trading_post.tax_at(outpost).to_string(),"proposals":plan});
    if !apply { return Ok(preview); }
    if let Some(expected) = expected && expected != &preview {
        return fail("Le marché ou sa configuration a changé depuis la simulation. Relancer Plan avant de publier.");
    }
    merchant(db,cfg).await?;
    let mut published = Vec::new();
    for order in orders {
        match nw_db::post_order(db,&order,None).await {
            Ok(Ok(saved)) => { published.push(saved.id.to_string()); }
            Ok(Err(refusal)) => return fail(format!("Ordre refusé après {} publication(s): {refusal:?}; relancer status.",published.len())),
            Err(err) => return fail(format!("Erreur après {} publication(s): {err}; relancer status.",published.len())),
        }
    }
    Ok(json!({"mode":"applied","published":published,"proposals":plan}))
}

/// Cancels only an order owned by the configured, offline virtual merchant.
pub async fn cancel(db: &PgPool, cfg: &Settings, order: Uuid) -> Result<Value> {
    let _lock = writer_lock(db).await?;
    let id = merchant(db,cfg).await?;
    let done = nw_db::cancel_order(db,order,id,now_ms()?).await?
        .map_err(|r| format!("Annulation refusée: {r:?}"))?;
    Ok(json!({"cancelled":done.id.to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn replenishes_only_deficit() { assert_eq!(quantity(20,12,0,100,1),8); }
    #[test] fn respects_cap() { assert_eq!(quantity(20,0,0,3,1),3); }
    #[test] fn no_duplicate_or_excess() { assert_eq!(quantity(20,0,1,100,1),0); assert_eq!(quantity(20,30,0,100,1),0); assert_eq!(quantity(20,0,0,100,0),0); }
    #[test]
    fn config_defaults_do_not_issue_goods_or_gold() {
        let cfg = Settings::default();
        assert!(!cfg.allow_virtual_issuance);
        assert!(!cfg.enable_buy_orders);
        assert!(validate(&cfg).is_ok());
    }
    #[test]
    fn invalid_caps_and_duplicate_rules_are_refused() {
        let mut cfg = Settings::default();
        cfg.daily_sell_units = MAX_SELL_DAY + 1;
        assert!(validate(&cfg).is_err());
        cfg.daily_sell_units = MAX_SELL_DAY;
        cfg.rules.push(cfg.rules[0].clone());
        assert!(validate(&cfg).is_err());
    }
    #[test] fn signed_wire_id() { assert_eq!(site_id("-1").unwrap(),u64::MAX); }
}
