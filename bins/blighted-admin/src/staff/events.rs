// SPDX-License-Identifier: AGPL-3.0-or-later
//! Audited, head-admin-only per-world live calendar management.

use std::path::Path;
use axum::{Extension, Router, extract::State, http::{StatusCode, header},
    response::{IntoResponse, Json, Response}, routing::get};
use nw_common::time::unix_ms;
use nw_content::{generated::ScheduleData, igw_events::{self, Settings}, schedules::{Schedules, Window}};
use nw_db::AdminRank;
use serde::Deserialize;
use serde_json::{Value, json};
use sim::{config::load_sim_config, gameplay::load_gameplay};
use tokio::sync::Mutex;
use uuid::Uuid;
use crate::{access::session::Actor, server::AppState};

static EDIT: Mutex<()> = Mutex::const_new(());

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/api/staff/events", get(view).post(save))
}

fn unavailable(error: impl std::fmt::Display) -> Response {
    tracing::warn!(%error, "IGW event settings");
    (StatusCode::SERVICE_UNAVAILABLE, "Cannot read or save event settings").into_response()
}

fn context(state: &AppState, actor: &Actor) -> Result<(Uuid, Schedules), Response> {
    if actor.rank < AdminRank::HeadAdmin {
        return Err((StatusCode::FORBIDDEN, "Head admin rank required").into_response());
    }
    let staff = state.staff.as_ref().ok_or_else(||
        (StatusCode::SERVICE_UNAVAILABLE, "Staff world is not configured").into_response())?;
    let config = load_sim_config(Path::new("config/sim.toml")).map_err(unavailable)?;
    if config.world_id != staff.world {
        return Err((StatusCode::CONFLICT, "Sim config and staff world do not match").into_response());
    }
    let gameplay = load_gameplay(&config.edge_config, staff.world).map_err(unavailable)?;
    // These are just the remote base windows, not any dates or constraints in game table rows.
    let base = Schedules::build(std::iter::empty::<&ScheduleData>(), &gameplay.schedule_overrides);
    Ok((staff.world, base))
}

fn window_json(window: Option<Window>) -> Value {
    match window {
        Some(window) => json!({"start_ms": window.start_ms, "end_ms": window.end_ms}),
        None => Value::Null,
    }
}

fn snapshot(world: Uuid, base: &Schedules) -> Response {
    let world_id = world.to_string();
    let settings = match igw_events::read(&world_id) {
        Ok(settings) => settings, Err(error) => return unavailable(error),
    };
    let statuses = match igw_events::statuses(&world_id) {
        Ok(statuses) => statuses, Err(error) => return unavailable(error),
    };
    let now = unix_ms();
    let events: Vec<_> = igw_events::EVENTS.iter().map(|id| {
        let base_window = base.window(id);
        let value = settings.get(id);
        let effective = match value {
            Some(value) => value.window(),
            None => base_window,
        };
        let open = match value {
            Some(value) => Some(value.active(now)),
            None => base_window.map(|window| window.holds(now)),
        };
        json!({"id": id, "override": value, "base": window_json(base_window),
            "effective": window_json(effective), "open": open})
    }).collect();
    ([(header::CACHE_CONTROL, "no-store")], Json(json!({
        "world_id": world, "settings": settings, "events": events,
        "components": statuses, "now_ms": now,
    }))).into_response()
}

async fn view(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let (world, base) = match context(&state, &actor) { Ok(value) => value, Err(error) => return error };
    snapshot(world, &base)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    settings: Settings,
    expected: Settings,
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
    let world_id = world.to_string();
    let before = match igw_events::read(&world_id) {
        Ok(settings) => settings, Err(error) => return unavailable(error),
    };
    if before != req.expected {
        return (StatusCode::CONFLICT, "Events changed since you opened the page; refresh and retry").into_response();
    }
    let write = igw_events::save(&world_id, &req.settings);
    state.access.record(&actor, "igw_events", &world_id,
        json!({"reason": req.reason, "before": before, "after": req.settings}),
        if write.is_ok() { "saved" } else { "failed" }).await;
    match write {
        Ok(()) => snapshot(world, &base),
        Err(error) => unavailable(error),
    }
}
