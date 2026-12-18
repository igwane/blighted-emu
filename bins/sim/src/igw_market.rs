// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared IGW virtual market operations for the CLI and the staff administration site.
//! The native transactions handle market writes. The direct queries are read-only.

use nw_content::{ContentBundle, client_build::load_client_build, layout::{ContentLayout, content_dir}};
use nw_content::item_catalog::{CatalogItem, ItemCatalog};
use nw_db::{NewOrder, OrderItem, OrderKind, SavedItemRolls};
use nw_formats::objectstream::lowercase_crc32;
use nw_world::WorldFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use crate::{config::SimConfig, trading_post::{Settlements, TradeItem, TradingCatalog}};
use sqlx::{PgPool, Postgres, Transaction};
use std::{collections::{HashMap, HashSet}, error::Error, fs, path::Path, time::{SystemTime, UNIX_EPOCH}};
use uuid::Uuid;

/// Error type safe to use in both the CLI and async admin handlers.
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MERCHANT: &str = "IGWMarket";
const MAX_SELL_DAY: i64 = 50_000;
const MAX_BUY_DAY: i64 = 10_000_000;
const MAX_OPEN: i64 = 500;
const MAX_RULES: usize = 400;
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
    /// Buy existing player sell orders at their asking price, subject to the daily budget.
    #[serde(default)]
    pub auto_buy_player_offers: bool,
    /// Limit direct purchases to this character; None means all players.
    #[serde(default)]
    pub buyer_seller_id: Option<Uuid>,
    /// Run the admin's periodic replenishment and purchase cycle without a browser.
    #[serde(default)]
    pub automatic_cycle: bool,
    /// Order duration in days, constrained by world rules.
    pub duration_days: u32,
    /// Maximum resource units listed in a rolling 24-hour period.
    pub daily_sell_units: i64,
    /// Maximum gold cents committed to purchases in a rolling 24-hour period.
    pub daily_buy_cents: i64,
    /// Maximum simultaneously open orders for the merchant.
    pub max_open_orders: i64,
    /// Assortment rules.
    pub rules: Vec<Rule>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Desired quantities and unit prices for a resource.
pub struct Rule {
    /// Native trading catalog item ID.
    pub item_id: String,
    /// Desired available sell units in the virtual merchant's own orders.
    pub sell_target: u32,
    /// Fixed sell unit price, in hundredths of gold.
    pub sell_price_cents: u64,
    /// Desired open buy units in the virtual merchant's own orders.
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
            enable_buy_orders: false, auto_buy_player_offers: false, buyer_seller_id: None,
            automatic_cycle: false, duration_days: 1, daily_sell_units: 40,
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
        || cfg.rules.len() > MAX_RULES || !(1..=14).contains(&cfg.duration_days) {
        return fail("Plafonds: 50 000 unités et 100 000 pièces d'or par 24 h, 500 ordres et 400 règles au maximum.");
    }
    if cfg.automatic_cycle && !cfg.allow_virtual_issuance { return fail("Enable virtual issuance before the automatic cycle."); }
    if cfg.buyer_seller_id.is_some() && cfg.buyer_seller_id == cfg.merchant_id { return fail("Cannot buy from the virtual merchant itself."); }
    let mut ids = HashSet::new();
    for r in &cfg.rules {
        if r.item_id.is_empty() || r.item_id.len() > 100 || !ids.insert(r.item_id.to_lowercase()) {
            return fail("ID de ressource vide ou en double.");
        }
        if r.sell_target > 100 || r.buy_target > 100
            || !(1..=1_000_000).contains(&r.sell_price_cents)
            || !(1..=1_000_000).contains(&r.buy_price_cents)
            || (r.buy_target > 0 && r.sell_target > 0 && r.buy_price_cents >= r.sell_price_cents) {
            return fail(format!("Règle invalide: {} (quantité <= 100, prix 1–1 000 000 centimes; achat < vente).", r.item_id));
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
async fn budget(db: &PgPool, id: Uuid) -> Result<(i64,i64)> {
    let (issued, funded): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(quantity_posted) FILTER (WHERE kind=1),0)::bigint,
         COALESCE(sum(price::numeric*quantity_posted) FILTER (WHERE kind=0),0)::bigint
         FROM trading_post_contract WHERE creator_id=$1 AND created_at>=now()-interval '24 hours'"
    ).bind(id).fetch_one(db).await?;
    let direct: i64 = sqlx::query_scalar("SELECT COALESCE(sum(-coins::numeric),0)::bigint FROM economy_audit WHERE character_id=$1 AND kind='trading_post_buy' AND coins<0 AND at>=now()-interval '24 hours'")
        .bind(id).fetch_one(db).await?;
    Ok((issued, funded.saturating_add(direct)))
}

#[derive(Debug, Clone, Serialize)]
struct Purchase {
    order_id: Uuid,
    seller: Uuid,
    item_id: String,
    quantity: u32,
    price_cents: u64,
    tax_cents: u64,
    cost_cents: u64,
}

// Find the largest affordable quantity including the native buyer tax, without overflow.
fn affordable_units(price: u64, available: u32, rate: f64, remaining: u64) -> u32 {
    if price == 0 { return 0; }
    let mut lo = 0_u32;
    let mut hi = available.min(u32::try_from(remaining / price).unwrap_or(u32::MAX));
    while lo < hi {
        let mid = lo + (hi-lo)/2 + 1;
        let total = price * u64::from(mid); // bounded above by remaining
        if total.saturating_add(nw_db::tax_of(total,rate)) <= remaining { lo=mid; } else { hi=mid-1; }
    }
    lo
}
async fn purchases(db: &PgPool, cfg: &Settings, id: Uuid, rate: f64, mut remaining: u64) -> Result<(Vec<Purchase>,u64)> {
    let mut plan = Vec::new();
    if !cfg.auto_buy_player_offers || remaining == 0 { return Ok((plan,remaining)); }
    let rows: Vec<(Uuid,Uuid,String,i64,i32)> = sqlx::query_as(
        "SELECT contract_id, creator_id, item_id, price, quantity_open FROM trading_post_contract
         WHERE kind=1 AND status=0 AND expires_at>now() AND creator_id<>$1 AND price>0 AND price<=$2
         AND ($3::uuid IS NULL OR creator_id=$3) AND quantity_open>0
         ORDER BY created_at, contract_id LIMIT 500"
    ).bind(id).bind(i64::try_from(remaining)?).bind(cfg.buyer_seller_id).fetch_all(db).await?;
    for (order_id,seller,item_id,price,open) in rows {
        let price_cents = u64::try_from(price)?;
        let quantity = affordable_units(price_cents,u32::try_from(open)?,rate,remaining);
        if quantity == 0 { continue; }
        let total = price_cents * u64::from(quantity);
        let tax_cents = nw_db::tax_of(total,rate);
        let cost_cents = total + tax_cents;
        remaining -= cost_cents;
        plan.push(Purchase {order_id,seller,item_id,quantity,price_cents,tax_cents,cost_cents});
        if remaining == 0 { break; }
    }
    Ok((plan,remaining))
}
async fn propose(db: &PgPool, cfg: &Settings, id: Uuid, max_open: i64, issued: i64, mut buy_left: i64) -> Result<Vec<Proposal>> {
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM trading_post_contract WHERE creator_id=$1 AND status=0")
        .bind(id).fetch_one(db).await?;
    let mut slots = (max_open-open).max(0);
    let mut sell_left = (cfg.daily_sell_units-issued).max(0);
    let mut result = Vec::new();
    for rule in &cfg.rules {
        for (kind, side, target, price) in [(1_i16,"sell",rule.sell_target,rule.sell_price_cents),
                                            (0_i16,"buy",rule.buy_target,rule.buy_price_cents)] {
            if target == 0 || (kind == 0 && !cfg.enable_buy_orders) { continue; }
            let (market, own): (i64,i64) = sqlx::query_as(
                "SELECT COALESCE(sum(quantity_open) FILTER (WHERE expires_at>now() AND creator_id=$2),0)::bigint,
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
pub fn eligible_item(item: &TradeItem, info: &CatalogItem) -> bool {
    if info.housing || !item.item_id.eq_ignore_ascii_case(&info.id) { return false; }
    let category = item.category.to_ascii_lowercase();
    let item_type = info.item_type.as_deref().unwrap_or("").to_ascii_lowercase();
    if category == "resources" || category == "consumables" || item_type == "consumable" {
        return (1..=5).contains(&item.tier) && info.max_stack.unwrap_or(0)>1;
    }
    matches!(category.as_str(),"weapons"|"armor"|"armors"|"tools"|"apparel"|"jewelry")
        && (1..=5).contains(&item.tier) && info.gear_score.unwrap_or(0)>0
}

/// Maximum units in a virtual order (non-stackable gear is listed individually).
pub fn item_limit(info: &CatalogItem) -> u32 {
    if info.gear_score.unwrap_or(0)>0 { 1 } else { info.max_stack.unwrap_or(1).clamp(1,100) }
}

fn prepare_catalog(sim: &SimConfig, cfg: &Settings) -> Result<(u64, HashMap<String,OrderItem>)> {
    if !sim.trading_post.allows(cfg.duration_days) { return fail("Durée non autorisée par le serveur."); }
    let outpost = site_id(cfg.outpost.as_deref().ok_or("Sélectionner une colonie.")?)?;
    let layout = layout(sim)?;
    let world = WorldFile::load(&layout, &sim.level)?;
    if !Settlements::from_capitals(&world.capitals).contains(outpost) { return fail("Colonie inconnue dans ce niveau."); }
    drop(world);
    let bundle = ContentBundle::load(&layout)?;
    let trading = TradingCatalog::from_tables(&bundle.tables);
    let catalog = ItemCatalog::from_tables(&bundle.tables,&bundle.text);
    let items: HashMap<_,_> = catalog.items().iter().map(|item|(item.id.to_ascii_lowercase(),item)).collect();
    // Match the native sim's default item score and fixed perks, including gem metadata.
    let kits = nw_content::starter::StarterKits::from_tables(&bundle.tables);
    let perk_table = nw_content::perks::PerkTable::from_tables(&bundle.tables);
    let mut orders = HashMap::new();
    for rule in &cfg.rules {
        let key = rule.item_id.to_ascii_lowercase();
        let item = trading.by_id(&rule.item_id).ok_or_else(|| format!("Item absent/non négociable: {}",rule.item_id))?;
        let info = items.get(&key).ok_or("Item absent du catalogue")?;
        if !eligible_item(item,info) {
            return fail(format!("Item non éligible: {} (catégorie={}, famille={}, tier={}).",
                rule.item_id,item.category,item.family,item.tier));
        }
        let limit = item_limit(info);
        if rule.sell_target>limit || rule.buy_target>limit { return fail(format!("{}: maximum {} unités par ordre.",rule.item_id,limit)); }
        let kit = kits.item(&item.item_id).ok_or("Item sans définition native")?;
        let gems = kit.perk_ids.iter().filter(|perk|perk_table.perk(perk).is_some_and(|p|p.perk_type=="Gem")).count();
        let perks = kit.perk_ids.iter().map(|perk|lowercase_crc32(perk)).collect();
        orders.insert(key,item.order_item(kit.gear_score,perks,u32::try_from(gems)?,SavedItemRolls::default()));
    }
    Ok((outpost, orders))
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
    // The pinned offline merchant has its own cap; player limits remain unchanged.
    let max_open = cfg.max_open_orders;
    let rate = sim.trading_post.tax_at(outpost);
    let (issued,funded) = budget(db,id).await?;
    let budget_left = u64::try_from((cfg.daily_buy_cents-funded).max(0))?;
    let (purchase_plan, buy_left) = purchases(db,cfg,id,rate,budget_left).await?;
    let plan = propose(db,cfg,id,max_open,issued,i64::try_from(buy_left)?).await?;
    let mut orders = Vec::new();
    let now = now_ms()?;
    for p in &plan {
        let kind = if p.side == "sell" {OrderKind::Sell} else {OrderKind::Buy};
        let total = p.price_cents * u64::from(p.quantity);
        if sim.trading_post.posting_fee(kind,cfg.duration_days,total) != Some(0) {
            return fail("Les frais de publication non nuls ne sont pas pris en charge.");
        }
        let mut item = catalog.get(&p.item_id.to_ascii_lowercase()).ok_or("Item absent")?.clone();
        if p.side == "buy" { item.gear_score=0; item.perks.clear(); item.gem_perk_count=0; }
        orders.push(NewOrder { id:Uuid::new_v4(), kind, creator:id, outpost,
            item,
            price:p.price_cents, quantity:p.quantity, tax_rate:sim.trading_post.tax_at(outpost),
            created_ms:now, expires_ms:now+DAY*u64::from(cfg.duration_days), posting_fee:0,
            max_open:u32::try_from(max_open)? });
    }
    let preview = json!({"mode":"simulation","publication_enabled":cfg.allow_virtual_issuance,
        "outpost":outpost.to_string(),"duration_days":cfg.duration_days,"merchant_id":id,
        "tax_rate":rate.to_string(),"proposals":plan,"purchases":purchase_plan,
        "daily_buy_used_cents":funded,"daily_buy_budget_cents":cfg.daily_buy_cents,
        "daily_sell_used_units":issued});
    if !apply { return Ok(preview); }
    if let Some(expected) = expected && expected != &preview {
        return fail("Le marché ou sa configuration a changé depuis la simulation. Relancer Plan avant de publier.");
    }
    merchant(db,cfg).await?;
    let mut purchased = Vec::new();
    let mut skipped = Vec::new();
    for p in &purchase_plan {
        match nw_db::complete_order(db,p.order_id,id,p.quantity,rate,Uuid::new_v4(),(&SavedItemRolls::default(),None),now_ms()?).await {
            Ok(Ok(_)) => purchased.push(p.order_id),
            Ok(Err(refusal)) => skipped.push(json!({"order_id":p.order_id,"refusal":format!("{refusal:?}")})),
            Err(err) => return fail(format!("Purchase failed after {} purchase(s): {err}; refresh status.",purchased.len())),
        }
    }
    let mut published = Vec::new();
    for order in orders {
        match nw_db::post_order(db,&order,None).await {
            Ok(Ok(saved)) => { published.push(saved.id.to_string()); }
            Ok(Err(refusal)) => return fail(format!("Ordre refusé après {} publication(s): {refusal:?}; relancer status.",published.len())),
            Err(err) => return fail(format!("Erreur après {} publication(s): {err}; relancer status.",published.len())),
        }
    }
    Ok(json!({"mode":"applied","published":published,"proposals":plan,"purchased":purchased,"skipped":skipped,"purchases":purchase_plan}))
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
    #[test] fn affordability_includes_tax_and_allows_expensive_items() {
        assert_eq!(affordable_units(100_000,10,0.05,210_000),2);
        assert_eq!(affordable_units(100_000,10,0.05,104_999),0);
        assert_eq!(affordable_units(10,100,0.05,105),10);
        assert_eq!(affordable_units(u64::MAX,100,0.05,10),0);
    }
    #[test] fn legacy_configuration_does_not_enable_auto_trade() {
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("auto_buy_player_offers");
        object.remove("buyer_seller_id");
        object.remove("automatic_cycle");
        let cfg: Settings = serde_json::from_value(value).unwrap();
        assert!(!cfg.auto_buy_player_offers && !cfg.automatic_cycle && cfg.buyer_seller_id.is_none());
    }
    #[test] fn signed_wire_id() { assert_eq!(site_id("-1").unwrap(),u64::MAX); }
}
