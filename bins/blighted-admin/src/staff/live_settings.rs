// SPDX-License-Identifier: AGPL-3.0-or-later
//! Head-admin-only, allowlisted live settings for the configured staff world.

use std::path::Path;
use axum::{Extension, Router, extract::State, http::{StatusCode, header},
    response::{IntoResponse, Json, Response}, routing::get};
use nw_common::time::unix_ms;
use nw_db::AdminRank;
use serde::Deserialize;
use serde_json::json;
use sim::{config::load_sim_config, igw_live_settings::{self, LiveSettings}};
use tokio::sync::Mutex;
use uuid::Uuid;
use crate::{access::session::Actor, server::AppState};

static EDIT: Mutex<()> = Mutex::const_new(());

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/api/staff/live-settings", get(view).post(save))
}

fn context(state: &AppState, actor: &Actor) -> Result<(Uuid, u32), Response> {
    if actor.rank < AdminRank::HeadAdmin {
        return Err((StatusCode::FORBIDDEN, "Head admin rank required").into_response());
    }
    let staff = state.staff.as_ref().ok_or_else(||
        (StatusCode::SERVICE_UNAVAILABLE, "Staff world is not configured").into_response())?;
    let config = load_sim_config(Path::new("config/sim.toml")).map_err(|error| {
        tracing::warn!(%error, "IGW live settings: cannot load sim config");
        (StatusCode::SERVICE_UNAVAILABLE, "Cannot load config/sim.toml").into_response()
    })?;
    if config.world_id != staff.world {
        return Err((StatusCode::CONFLICT, "Sim config and staff world do not match").into_response());
    }
    Ok((staff.world, config.logging_mining_duration_percent))
}

fn unavailable(error: impl std::fmt::Display) -> Response {
    tracing::warn!(%error, "IGW live settings");
    (StatusCode::SERVICE_UNAVAILABLE, "Cannot read or save live settings").into_response()
}

fn snapshot(world: Uuid, base: u32) -> Response {
    let settings = match igw_live_settings::read(world) {
        Ok(settings) => settings, Err(error) => return unavailable(error),
    };
    let sims = match igw_live_settings::statuses(world) {
        Ok(sims) => sims, Err(error) => return unavailable(error),
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(json!({
        "world_id": world, "settings": settings, "toml_default": base,
        "desired": settings.effective(base), "sims": sims, "now_ms": unix_ms()
    }))).into_response()
}

async fn view(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let (world, base) = match context(&state, &actor) { Ok(value) => value, Err(error) => return error };
    snapshot(world, base)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    settings: LiveSettings,
    expected: LiveSettings,
    reason: String,
}

async fn save(State(state): State<AppState>, Extension(actor): Extension<Actor>,
    Json(req): Json<Save>) -> Response
{
    let (world, base) = match context(&state, &actor) { Ok(value) => value, Err(error) => return error };
    if req.reason.trim().is_empty() || req.reason.chars().count() > 500 {
        return (StatusCode::BAD_REQUEST, "A reason (1–500 characters) is required").into_response();
    }
    if let Err(error) = req.settings.validate() {
        return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
    }
    let _guard = EDIT.lock().await;
    let before = match igw_live_settings::read(world) {
        Ok(settings) => settings, Err(error) => return unavailable(error),
    };
    if before != req.expected {
        return (StatusCode::CONFLICT, "Settings changed since you opened the page; refresh and retry").into_response();
    }
    let write = igw_live_settings::save(world, req.settings);
    state.access.record(&actor, "igw_live_settings", &world.to_string(),
        json!({"reason": req.reason, "before": before, "after": req.settings}),
        if write.is_ok() { "saved" } else { "failed" }).await;
    match write {
        Ok(()) => snapshot(world, base),
        Err(error) => unavailable(error),
    }
}
