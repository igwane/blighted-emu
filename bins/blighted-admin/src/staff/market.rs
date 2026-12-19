// SPDX-License-Identifier: AGPL-3.0-or-later
//! Privileged market management. The existing staff authentication, origin guard,
//! audited actions and world's actual database are used. No shell is invoked.

use std::path::Path;
use axum::{Extension, Router, extract::{State,Path as UrlPath}, http::{StatusCode, header},
    response::{IntoResponse, Json, Response}, routing::{get, post}};
use nw_db::{AdminRank, PgPool};
use nw_world::{capitals::capital_id, settlements::{is_settlement_slice, settlement_wire_id}};
use serde::Deserialize;
use serde_json::{Value, json};
use sim::{config::{SimConfig, load_sim_config}, igw_market::{self, Result, Settings}};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{access::session::Actor, server::AppState};
use super::StaffStore;

const MARKET_FILE: &str = "local-data/igw-market.json";
const SIM_FILE: &str = "config/sim.toml";
// Prevent concurrent edits/provisioning and previews while a web application is running.
// Database publication is additionally protected by the shared transaction lock.
static WEB_LOCK: Mutex<()> = Mutex::const_new(());

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/staff/market/config", get(config).post(save))
        .route("/api/staff/market/item-summary/{id}", get(item_summary))
        .route("/api/staff/market/provision", post(provision))
        .route("/api/staff/market/plan", post(plan))
        .route("/api/staff/market/apply", post(apply))
        .route("/api/staff/market/cancel", post(cancel))
}

struct Context<'a> {
    global: &'a PgPool,
    world: &'a PgPool,
    world_id: Uuid,
    sim: SimConfig,
}

fn context<'a>(state: &'a AppState, actor: &Actor) -> std::result::Result<Context<'a>, Response> {
    if actor.rank < AdminRank::HeadAdmin {
        return Err((StatusCode::FORBIDDEN, "Head admin rank required.").into_response());
    }
    let staff = state.staff.as_ref().ok_or_else(||
        (StatusCode::SERVICE_UNAVAILABLE, "Staff database not configured.").into_response())?;
    let (global, world) = match &staff.store {
        StaffStore::Postgres {global,world} => (global,world),
        #[cfg(test)]
        StaffStore::Memory(_) => return Err(StatusCode::SERVICE_UNAVAILABLE.into_response()),
    };
    let sim = load_sim_config(Path::new(SIM_FILE)).map_err(|error| {
        tracing::warn!(%error, "market sim config");
        (StatusCode::SERVICE_UNAVAILABLE, "Cannot load config/sim.toml.").into_response()
    })?;
    if sim.world_id != staff.world {
        return Err((StatusCode::CONFLICT, "The sim configuration does not identify this staff world.").into_response());
    }
    Ok(Context {global,world,world_id:staff.world,sim})
}

/// Read-only, exact global item aggregate; does not expose sellers or require a merchant.
async fn item_summary(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if actor.rank < AdminRank::GameMaster {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(staff) = state.staff.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let world = match &staff.store {
        StaffStore::Postgres { world, .. } => world,
        #[cfg(test)]
        StaffStore::Memory(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let layer = state.world.get();
    let Some(item) = layer.items().items().iter().find(|item| item.id.eq_ignore_ascii_case(&id)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match nw_db::market_item_summary(world, &item.id).await {
        Ok(value) => ([(header::CACHE_CONTROL,"no-store")],Json(value)).into_response(),
        Err(error) => {
            tracing::warn!(%error, "item market summary");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn response(result: Result<Value>) -> Response {
    match result {
        Ok(value) => ([(header::CACHE_CONTROL,"no-store")],Json(value)).into_response(),
        Err(error) => {
            tracing::warn!(%error,"market management");
            (StatusCode::BAD_REQUEST,error.to_string()).into_response()
        }
    }
}

fn settings() -> Result<Settings> { igw_market::load_or_default(Path::new(MARKET_FILE)) }

fn settlements(state: &AppState) -> Vec<Value> {
    let layer = state.world.get();
    let mut result = Vec::new();
    for capital in &layer.world().capitals {
        if !is_settlement_slice(&capital.slice_name) { continue; }
        let Some(id) = capital_id(&capital.id) else { continue; };
        let name = capital.slice_name.rsplit(['/', '\\']).next().unwrap_or(&capital.slice_name);
        let id = settlement_wire_id(id).to_string();
        if result.iter().any(|value: &Value| value["id"].as_str()==Some(id.as_str())) {continue;}
        let label = if name.to_ascii_lowercase().contains("windsward") {
            format!("Corinthe / Corinth (Windsward) — {}", name.replace('_'," "))
        } else { name.replace('_'," ") };
        result.push(json!({"id":id,"name":label,"x":capital.position[0],"y":capital.position[1]}));
    }
    result.sort_by(|a,b| a["name"].as_str().cmp(&b["name"].as_str()));
    result
}

async fn checked_merchant(ctx: &Context<'_>, cfg: &Settings) -> Result<Uuid> {
    let id = cfg.merchant_id.ok_or("Create or select the virtual merchant first.")?;
    if !nw_db::market_merchant_is_locked(ctx.global,ctx.world,id).await? {
        return Err("The merchant must be the locked, non-login IGWMarket service character.".into());
    }
    Ok(id)
}

async fn sqlx_players(db: &PgPool) -> Result<Value> {
    Ok(nw_db::market_player_choices(db).await?)
}

async fn configuration(state: &AppState, ctx: &Context<'_>) -> Result<Value> {
    let data = nw_db::market_admin_status(ctx.world).await?;
    let mut merchants = Vec::new();
    if let Some(rows) = data["merchants"].as_array() {
        for row in rows {
            if let Some(id) = row["id"].as_str()
                && let Ok(id) = Uuid::parse_str(id)
                && nw_db::market_merchant_is_locked(ctx.global,ctx.world,id).await? {
                merchants.push(json!({"id":id,"name":"IGWMarket"}));
            }
        }
    }
    let players: Value = sqlx_players(ctx.world).await?;
    let layer = state.world.get();
    Ok(json!({"settings":settings()?, "settlements":settlements(state),
        "merchants":merchants, "players":players, "durations":ctx.sim.trading_post.durations_days,
        "resources":layer.market_resources()}))
}

async fn config(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    response(configuration(&state,&ctx).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveRequest { settings: Settings, reason: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmRequest { confirm: bool, reason: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyRequest { confirm: bool, reason: String, expected: Value }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelRequest { confirm: bool, reason: String, id: Uuid }

fn reason_valid(reason: &str) -> bool {
    !reason.trim().is_empty() && reason.chars().count() <= 500
}

fn confirmed(confirm: bool, reason: &str) -> Result<()> {
    if !confirm || !reason_valid(reason) { return Err("Explicit confirmation and a reason are required.".into()); }
    Ok(())
}

async fn audited(state: &AppState, actor: &Actor, command: &str, detail: Value, result: Result<Value>) -> Response {
    let outcome = if result.is_ok() { "done" } else { "refused or failed; inspect market status before retrying" };
    state.access.record(actor,command,"IGWMarket",detail,outcome).await;
    response(result)
}

async fn save(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(req): Json<SaveRequest>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    if !reason_valid(&req.reason) {return response(Err("A reason is required.".into()));}
    let _guard = WEB_LOCK.lock().await;
    let result = async {
        let cfg = &req.settings;
        igw_market::validate(cfg)?;
        let layer = state.world.get();
        for rule in &cfg.rules {
            let info = layer.market_resources().iter().find(|resource|resource.id.eq_ignore_ascii_case(&rule.item_id))
                .ok_or_else(|| format!("Select an eligible item from the catalog: {}",rule.item_id))?;
            if rule.sell_target>igw_market::item_limit(info) || rule.buy_target>igw_market::item_limit(info) {
                return Err(format!("{}: maximum {} units per order.",rule.item_id,igw_market::item_limit(info)).into());
            }
        }
        if !ctx.sim.trading_post.allows(cfg.duration_days) {return Err("Order duration not allowed by the world.".into());}
        if let Some(id) = &cfg.outpost
            && !settlements(&state).iter().any(|site|site["id"].as_str()==Some(id.as_str())) {
            return Err("Select a settlement in this world.".into());
        }
        if cfg.merchant_id.is_some() {checked_merchant(&ctx,cfg).await?;}
        if let Some(seller) = cfg.buyer_seller_id && !nw_db::market_player_choices(ctx.world).await?.as_array().is_some_and(|players|players.iter().any(|p|p["id"].as_str()==Some(seller.to_string().as_str()))) {
            return Err("Select an existing player character.".into());
        }
        if cfg.allow_virtual_issuance && (cfg.merchant_id.is_none() || cfg.outpost.is_none()) {
            return Err("Select the locked merchant and a settlement before enabling publication.".into());
        }
        igw_market::save_settings(Path::new(MARKET_FILE),cfg)?;
        Ok(json!({"saved":true}))
    }.await;
    audited(&state,&actor,"market_config",json!({"reason":req.reason,"settings":req.settings}),result).await
}

async fn provision(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(req): Json<ConfirmRequest>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    if let Err(error)=confirmed(req.confirm,&req.reason) {return response(Err(error));}
    let _guard = WEB_LOCK.lock().await;
    let result = async {
        let mut cfg = settings()?;
        if cfg.merchant_id.is_some() { checked_merchant(&ctx,&cfg).await?; }
        let id = nw_db::provision_market_merchant(ctx.global,ctx.world,ctx.world_id).await?;
        cfg.merchant_id = Some(id);
        cfg.allow_virtual_issuance = false;  // the user must explicitly enable this separately
        cfg.automatic_cycle = false;
        igw_market::save_settings(Path::new(MARKET_FILE),&cfg)?;
        Ok(json!({"merchant_id":id,"publication_enabled":false}))
    }.await;
    audited(&state,&actor,"market_provision",json!({"reason":req.reason}),result).await
}

async fn plan(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    let _guard = WEB_LOCK.lock().await;
    response(async {
        let cfg = settings()?;
        checked_merchant(&ctx,&cfg).await?;
        igw_market::cycle(ctx.world,&ctx.sim,&cfg,false,None).await
    }.await)
}

async fn apply(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(req): Json<ApplyRequest>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    if let Err(error)=confirmed(req.confirm,&req.reason) {return response(Err(error));}
    if !req.expected.is_object() { return response(Err("Run a preview first.".into())); }
    let _guard = WEB_LOCK.lock().await;
    let result = async {
        let cfg = settings()?;
        checked_merchant(&ctx,&cfg).await?;
        igw_market::cycle(ctx.world,&ctx.sim,&cfg,true,Some(&req.expected)).await
    }.await;
    audited(&state,&actor,"market_apply",json!({"reason":req.reason,"expected":req.expected}),result).await
}

async fn cancel(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(req): Json<CancelRequest>) -> Response {
    let ctx = match context(&state,&actor) { Ok(ctx)=>ctx, Err(error)=>return error };
    if let Err(error)=confirmed(req.confirm,&req.reason) {return response(Err(error));}
    let _guard = WEB_LOCK.lock().await;
    let result = async {
        let cfg = settings()?;
        checked_merchant(&ctx,&cfg).await?;
        igw_market::cancel(ctx.world,&cfg,req.id).await
    }.await;
    audited(&state,&actor,"market_cancel",json!({"reason":req.reason,"order":req.id}),result).await
}

/// Runs the opt-in automatic market maintenance while the admin server is running.
/// It shares the web lock with configuration changes and the native database writer lock
/// with the CLI. Existing installations are disabled until explicitly enabled in Market.
pub(crate) async fn automatic_worker(state: AppState, mut closing: tokio::sync::watch::Receiver<bool>) {
    if state.staff.is_none() { return; }
    loop {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(300)) => {},
            _ = closing.changed() => { return; }
        }
        let _guard = WEB_LOCK.lock().await;
        let result: Result<()> = async {
            let cfg = settings()?;
            if !cfg.automatic_cycle || !cfg.allow_virtual_issuance { return Ok(()); }
            let staff = state.staff.as_ref().ok_or("Staff database not configured.")?;
            let (global,world) = match &staff.store {
                StaffStore::Postgres {global,world} => (global,world),
                #[cfg(test)]
                StaffStore::Memory(_) => return Ok(()),
            };
            let sim = load_sim_config(Path::new(SIM_FILE))?;
            if sim.world_id != staff.world { return Err("Market world mismatch.".into()); }
            let id = cfg.merchant_id.ok_or("Merchant not configured.")?;
            if !nw_db::market_merchant_is_locked(global,world,id).await? {
                return Err("Market merchant must remain locked.".into());
            }
            let result = igw_market::cycle(world,&sim,&cfg,true,None).await?;
            tracing::info!(%result, "automatic IGW market cycle");
            Ok(())
        }.await;
        if let Err(error) = result { tracing::warn!(%error,"automatic IGW market cycle failed"); }
    }
}
