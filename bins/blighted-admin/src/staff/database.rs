// SPDX-License-Identifier: AGPL-3.0-or-later
//! Audited, head-admin-only database browser and single-row editor.

use axum::{Extension, Router, extract::{Path, State}, http::{StatusCode, header},
    response::{IntoResponse, Json, Response}, routing::{get, post}};
use nw_db::{AdminRank, AuditEntry, PgPool, database_admin as db};
use serde::Deserialize;
use serde_json::{Value, json};
use crate::{access::{AccessMode, session::Actor}, server::AppState};
use super::StaffStore;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/staff/database/{database}/tables", get(tables))
        .route("/api/staff/database/{database}/read", post(read))
        .route("/api/staff/database/{database}/update", post(update))
}

fn failure(status: StatusCode, message: impl Into<String>) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], message.into()).into_response()
}

fn reply(value: impl serde::Serialize) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

async fn pool<'a>(state: &'a AppState, actor: &Actor, database: &str) -> Result<(&'a PgPool, bool), Response> {
    if state.access.mode() != AccessMode::Server || actor.account.is_none() ||
        actor.rank < AdminRank::HeadAdmin {
        return Err(failure(StatusCode::FORBIDDEN, "Authenticated Head Admin required in server mode"));
    }
    let account = actor.account.ok_or_else(|| failure(StatusCode::FORBIDDEN, "Account required"))?;
    let store = state.access.store().ok_or_else(||
        failure(StatusCode::SERVICE_UNAVAILABLE, "Audit store is unavailable"))?;
    // A cached session rank alone is not enough for direct database access.
    match store.rank(account).await {
        Ok(Some(rank)) if rank >= AdminRank::HeadAdmin => {},
        Ok(_) => return Err(failure(StatusCode::FORBIDDEN, "Current Head Admin rank required")),
        Err(_) => return Err(failure(StatusCode::SERVICE_UNAVAILABLE, "Cannot verify current rank")),
    }
    let staff = state.staff.as_ref().ok_or_else(||
        failure(StatusCode::SERVICE_UNAVAILABLE, "Staff databases are not configured"))?;
    match &staff.store {
        StaffStore::Postgres { global, world } => match database {
            "global" => Ok((global, true)),
            "world" => Ok((world, false)),
            _ => Err(failure(StatusCode::NOT_FOUND, "Unknown database")),
        },
        #[cfg(test)]
        StaffStore::Memory(_) => Err(failure(StatusCode::SERVICE_UNAVAILABLE, "PostgreSQL required")),
    }
}

fn db_error(error: &db::Error) -> Response {
    match error {
        db::Error::Invalid(message) => failure(StatusCode::BAD_REQUEST, *message),
        db::Error::NotFound => failure(StatusCode::NOT_FOUND, "User table not found"),
        db::Error::Conflict => failure(StatusCode::CONFLICT, "Row changed or disappeared; refresh before retrying"),
        db::Error::Sql(error) => {
            // PostgreSQL diagnostics can include raw values and queries. Never disclose those.
            let code = error.as_database_error().and_then(|e| e.code())
                .map_or_else(|| "unavailable".to_owned(), |c| c.into_owned());
            tracing::warn!(sqlstate = %code, "database admin query failed");
            failure(StatusCode::UNPROCESSABLE_ENTITY, format!(
                "Database rejected the operation (SQLSTATE {code}); check types, constraints or retry later"))
        },
    }
}

fn valid_reason(reason: &str) -> bool {
    !reason.trim().is_empty() && reason.chars().count() <= 500
}

async fn audit(state: &AppState, actor: &Actor, command: &str, target: &str,
    detail: Value, result: &str) -> bool
{
    // Do not store field values or filters. Reasons should never contain secrets.
    tracing::info!(actor = %actor.username, command, target, %detail, result, "database admin audit");
    let Some(store) = state.access.store() else { return false; };
    let entry = AuditEntry {
        account: actor.account, rank: Some(actor.rank), command: command.to_owned(),
        target: target.to_owned(), detail, result: result.to_owned(),
    };
    if store.audit(&entry).await.is_err() {
        tracing::error!(command, target, result, "database admin audit could not be persisted");
        return false;
    }
    true
}

async fn tables(State(state): State<AppState>, Extension(actor): Extension<Actor>,
    Path(database): Path<String>) -> Response
{
    let (pool, global) = match pool(&state, &actor, &database).await { Ok(p) => p, Err(e) => return e };
    match db::tables(pool, global).await {
        Ok(tables) => reply(tables),
        Err(error) => db_error(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRequest {
    query: db::Read,
    #[serde(default)]
    reveal: bool,
    #[serde(default)]
    confirmed: bool,
    #[serde(default)]
    reason: String,
}

async fn read(State(state): State<AppState>, Extension(actor): Extension<Actor>,
    Path(database): Path<String>, Json(req): Json<ReadRequest>) -> Response
{
    let (pool, global) = match pool(&state, &actor, &database).await { Ok(p) => p, Err(e) => return e };
    if req.reveal && (!req.confirmed || !valid_reason(&req.reason)) {
        return failure(StatusCode::BAD_REQUEST, "Sensitive read requires confirmation and a reason (1–500 characters)");
    }
    if req.query.schema.len() > 256 || req.query.table.len() > 256 ||
        req.query.filter_column.as_ref().is_some_and(|c| c.len() > 256) ||
        req.query.locator.as_ref().is_some_and(|r| !r.valid()) {
        return failure(StatusCode::BAD_REQUEST, "Invalid table, filter column or row locator");
    }
    let target = format!("{database}.{}.{}", req.query.schema, req.query.table);
    let command = if req.reveal { "igw_db_reveal" } else { "igw_db_read" };
    let detail = json!({"offset": req.query.offset, "row": req.query.locator,
        "filter_column": req.query.filter_column, "reveal": req.reveal,
        "reason": if req.reveal { Some(&req.reason) } else { None }});
    if !audit(&state, &actor, command, &target, detail.clone(), "requested").await {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "Audit failed; no data was read");
    }
    match db::read(pool, global, &req.query, req.reveal).await {
        Ok(page) => {
            if !audit(&state, &actor, command, &target, detail, "done").await {
                return failure(StatusCode::SERVICE_UNAVAILABLE, "Audit failed; data was not disclosed");
            }
            reply(page)
        },
        Err(error) => {
            audit(&state, &actor, command, &target, detail, "failed").await;
            db_error(&error)
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    schema: String,
    table: String,
    locator: db::Locator,
    changes: Vec<db::Change>,
    confirmed: bool,
    #[serde(default)]
    sensitive_confirmed: bool,
    reason: String,
}

async fn update(State(state): State<AppState>, Extension(actor): Extension<Actor>,
    Path(database): Path<String>, Json(req): Json<UpdateRequest>) -> Response
{
    let (pool, global) = match pool(&state, &actor, &database).await { Ok(p) => p, Err(e) => return e };
    if !req.confirmed || !valid_reason(&req.reason) {
        return failure(StatusCode::BAD_REQUEST, "Confirmation and a reason (1–500 characters) required");
    }
    if req.schema.len() > 256 || req.table.len() > 256 || !req.locator.valid() ||
        req.changes.is_empty() || req.changes.len() > 100 ||
        req.changes.iter().any(|c| c.column.len() > 256 || c.value.as_ref().is_some_and(|v| v.len() > 262144)) {
        return failure(StatusCode::BAD_REQUEST, "Invalid row locator or changes");
    }
    let target = format!("{database}.{}.{}", req.schema, req.table);
    let detail = json!({"row": req.locator, "reason": req.reason,
        "columns": req.changes.iter().map(|c| &c.column).collect::<Vec<_>>(),
        "sensitive_confirmed": req.sensitive_confirmed});
    let command = "igw_db_update";
    if !audit(&state, &actor, command, &target, detail.clone(), "requested").await {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "Audit failed; no update was attempted");
    }
    let result = db::update(pool, global, &req.schema, &req.table, &req.locator, &req.changes,
        req.sensitive_confirmed).await;
    let persisted = audit(&state, &actor, command, &target, detail, match &result {
        Ok(()) => "done",
        Err(db::Error::Conflict) => "conflict",
        Err(_) => "failed",
    }).await;
    match result {
        Ok(()) => reply(json!({"updated": true, "audit_persisted": persisted})),
        Err(error) => db_error(&error),
    }
}
