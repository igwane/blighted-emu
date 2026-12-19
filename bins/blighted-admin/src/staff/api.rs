// SPDX-License-Identifier: AGPL-3.0-or-later
//! The staff routes: the reports queue, the world audit log, the economy rows of a character,
//! and the staff actions. Each action checks the actor's role on the server ([`ActionRole`]),
//! needs a reason, acts on the character's account, and writes an admin audit row with who,
//! the target and the reason ([`crate::access::Access::record`]).
//!
//! A change of a player in the game goes through the sim that has it: a warning, the holds
//! ([`AdminAction::SetHolds`]), a kick ([`AdminAction::KickAccount`]) and the take of a
//! rollback ([`AdminAction::TakeGoods`]). A rollback of an offline character takes from its
//! saved coins and bag ([`nw_db::take_saved_goods`]); what a rollback gives back is owed as a
//! delivery, which the character's sim gives it ([`nw_db::owe_deliveries`]).
//!
//! A login ban refuses an address, an email or a Discord user at every login path of
//! `edge-http`. Staff type the value or take it from a character's account; the audit row
//! never holds the plain value, only its kind and keyed hash. A read of an account's opened
//! email and address is audited.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use nw_bus::{AdminAction, StaffHolds};
use nw_common::time::unix_ms;
use nw_db::{
    AccountContact, AccountHold, AccountHolds, BanKey, BanKind, SavedTake, WorldAuditKind,
    WorldAuditQuery,
};
use nw_login::contact_keys::{ContactField, ContactKeyError, ContactKeys};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::access::session::Actor;
use crate::gm::api::{Gm, gm, kick_account, send_to_every_sim};
use crate::live::lock;
use crate::server::AppState;
use crate::staff::{
    ACTION_ROLES, ActionRole, CLEAR_TOTP, CONTACT, JAIL, KICK, LOGIN_BANS, MOVE_OFFLINE, MUTE,
    PERM_BAN, REPORTS, ROLLBACK, ReportFilter, ReportStateFilter, Staff, TEMP_BAN, WARN,
    MARKET_READ, WORLD_AUDIT, role_name, rollback_change,
};

/// `GET`: the reports queue.
pub const REPORTS_ROUTE: &str = "/api/staff/reports";
/// `GET`: one report with its proof.
pub const REPORT_ROUTE: &str = "/api/staff/reports/{id}";
/// `POST`: closes one report.
pub const CLOSE_REPORT_ROUTE: &str = "/api/staff/reports/{id}/close";
/// `GET`: the world audit log.
pub const WORLD_AUDIT_ROUTE: &str = "/api/staff/world-audit";
/// `GET`: one world audit row.
pub const WORLD_AUDIT_ROW_ROUTE: &str = "/api/staff/world-audit/{id}";
/// `GET`: the economy rows of a character.
pub const ECONOMY_ROUTE: &str = "/api/staff/economy";
/// `GET`: the world-wide trading post overview.
pub const MARKET_ROUTE: &str = "/api/staff/market";
/// `GET`: every staff action with its lowest role.
pub const ROLES_ROUTE: &str = "/api/staff/roles";
/// `POST`: sends a warning to a player.
pub const WARN_ROUTE: &str = "/api/staff/warn";
/// `POST`: mutes an account's chat, or lifts the mute.
pub const MUTE_ROUTE: &str = "/api/staff/mute";
/// `POST`: kicks an account's players.
pub const KICK_ROUTE: &str = "/api/staff/kick";
/// `POST`: jails an account's players, or releases them.
pub const JAIL_ROUTE: &str = "/api/staff/jail";
/// `POST`: bans an account for some hours or for good.
pub const BAN_ROUTE: &str = "/api/staff/ban";
/// `POST`: rolls back economy rows of a character.
pub const ROLLBACK_ROUTE: &str = "/api/staff/rollback";
/// `GET`: the world's characters, in the game or not, by a part of their name.
pub const CHARACTERS_ROUTE: &str = "/api/staff/characters";
/// `POST`: moves a character that is not in the game to another place.
pub const MOVE_OFFLINE_ROUTE: &str = "/api/staff/move-offline";
/// `GET`: every login ban with its opened value.
pub const LOGIN_BANS_ROUTE: &str = "/api/staff/login-bans";
/// `POST`: adds a login ban.
pub const ADD_LOGIN_BAN_ROUTE: &str = "/api/staff/login-bans/add";
/// `POST`: removes a login ban.
pub const REMOVE_LOGIN_BAN_ROUTE: &str = "/api/staff/login-bans/remove";
/// `GET`: the opened email and last address of a character's account (audited).
pub const CONTACT_ROUTE: &str = "/api/staff/contact";
/// `POST`: clears the authenticator of a character's account.
pub const CLEAR_TOTP_ROUTE: &str = "/api/staff/clear-totp";

/// Rows a list gives by default, and at most.
const DEFAULT_ROWS: i64 = 100;
const MAX_ROWS: i64 = 500;
/// Longest reason, report outcome and warning, in characters.
pub const MAX_TEXT_CHARS: usize = 500;
/// Longest chat mute and jail: 30 days.
pub const MAX_HOLD_MINUTES: u32 = 30 * 24 * 60;
/// Longest temporary ban: 365 days.
pub const MAX_BAN_HOURS: u32 = 365 * 24;
/// Most economy rows one rollback takes back.
pub const MAX_ROLLBACK_ROWS: usize = 100;
const MS_PER_MINUTE: u64 = 60_000;
const MS_PER_HOUR: u64 = 3_600_000;
/// The answer of every staff route on a site without `[staff]`.
const NO_STAFF: &str = "the staff pages need [staff] in the configuration";

/// The staff routes.
pub fn staff_routes() -> Router<AppState> {
    Router::new()
        .route(REPORTS_ROUTE, get(reports))
        .route(REPORT_ROUTE, get(report))
        .route(CLOSE_REPORT_ROUTE, post(close_report))
        .route(WORLD_AUDIT_ROUTE, get(world_audit))
        .route(WORLD_AUDIT_ROW_ROUTE, get(world_audit_row))
        .route(ECONOMY_ROUTE, get(economy))
        .route(MARKET_ROUTE, get(market))
        .route(ROLES_ROUTE, get(roles))
        .route(WARN_ROUTE, post(warn))
        .route(MUTE_ROUTE, post(mute))
        .route(KICK_ROUTE, post(kick))
        .route(JAIL_ROUTE, post(jail))
        .route(BAN_ROUTE, post(ban))
        .route(ROLLBACK_ROUTE, post(rollback))
        .route(CHARACTERS_ROUTE, get(characters))
        .route(MOVE_OFFLINE_ROUTE, post(move_offline))
        .route(LOGIN_BANS_ROUTE, get(login_bans))
        .route(ADD_LOGIN_BAN_ROUTE, post(add_login_ban))
        .route(REMOVE_LOGIN_BAN_ROUTE, post(remove_login_ban))
        .route(CONTACT_ROUTE, get(contact))
        .route(CLEAR_TOTP_ROUTE, post(clear_totp))
        .merge(crate::staff::market::routes())
        .merge(crate::staff::live_settings::routes())
        .merge(crate::staff::events::routes())
        .merge(crate::staff::database::routes())
}

/// The query of the reports queue.
#[derive(Debug, Deserialize)]
struct ReportsParams {
    #[serde(default)]
    state: ReportStateFilter,
    reason: Option<u32>,
    reported: Option<Uuid>,
    before: Option<i64>,
    limit: Option<i64>,
}

/// The kind of world audit rows a list holds.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KindParam {
    GmCommand,
    Suspect,
    Economy,
}

impl KindParam {
    const fn kind(self) -> WorldAuditKind {
        match self {
            Self::GmCommand => WorldAuditKind::GmCommand,
            Self::Suspect => WorldAuditKind::Suspect,
            Self::Economy => WorldAuditKind::Economy,
        }
    }
}

/// The query of the world audit log.
#[derive(Debug, Deserialize)]
struct WorldAuditParams {
    kind: Option<KindParam>,
    character: Option<Uuid>,
    account: Option<Uuid>,
    before: Option<i64>,
    limit: Option<i64>,
}

/// The query of the economy rows of a character.
#[derive(Debug, Deserialize)]
struct EconomyParams {
    character: Uuid,
    before: Option<i64>,
    limit: Option<i64>,
}

/// The query of the character list.
#[derive(Debug, Deserialize)]
struct CharactersParams {
    /// A part of the name, in any letter case; every character without one.
    #[serde(default)]
    search: String,
    limit: Option<i64>,
}

/// A character of the world as the character list shows it.
#[derive(Debug, Serialize)]
struct CharacterView {
    character: Uuid,
    name: String,
    /// It is in the game now (a sim's newest snapshot holds a player of its name); `None`
    /// without a live link to the sims.
    online: Option<bool>,
    /// Its saved place; `None` for a character that was never in the world.
    place: Option<PlaceView>,
}

/// A saved place.
#[derive(Debug, Serialize)]
struct PlaceView {
    level: String,
    x: f64,
    y: f64,
    z: f64,
    saved_at_ms: u64,
}

/// A move of a character that is not in the game.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveOfflineRequest {
    /// The character.
    pub character: Uuid,
    /// East, metres.
    pub x: f64,
    /// North, metres.
    pub y: f64,
    /// Up, metres.
    pub z: f64,
    /// Why, for the audit log.
    pub reason: String,
}

/// A report's close.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseRequest {
    /// What staff did about it.
    pub outcome: String,
}

/// A warning for the player of a character.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarnRequest {
    /// The character.
    pub character: Uuid,
    /// What the player reads.
    pub text: String,
    /// Why, for the audit log.
    pub reason: String,
}

/// A kick of the account of a character.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KickRequest {
    /// The character.
    pub character: Uuid,
    /// Why, for the audit log.
    pub reason: String,
}

/// A chat mute or a jail of the account of a character.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldRequest {
    /// The character.
    pub character: Uuid,
    /// How long, in minutes; 0 lifts it.
    pub minutes: u32,
    /// Why, for the audit log.
    pub reason: String,
}

/// A ban of the account of a character.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaffBanRequest {
    /// The character.
    pub character: Uuid,
    /// How long, in hours; `None` is for good.
    #[serde(default)]
    pub hours: Option<u32>,
    /// Why, for the audit log.
    pub reason: String,
}

/// A new login ban: the typed `value`, or the value of the account of `character` (its last
/// address, its Discord email or its Discord user).
#[derive(Debug, Clone, Deserialize)]
pub struct LoginBanRequest {
    /// What the ban refuses.
    pub kind: BanKind,
    /// An address, an email or a Discord user id.
    #[serde(default)]
    pub value: Option<String>,
    /// A character whose account gives the value.
    #[serde(default)]
    pub character: Option<Uuid>,
    /// Why, for the audit log.
    pub reason: String,
}

/// The audit detail of a new login ban: never the plain value.
#[derive(Debug, Serialize)]
struct LoginBanAudit {
    kind: BanKind,
    typed: bool,
    character: Option<Uuid>,
    reason: String,
}

/// The removal of a login ban, named by its kind and keyed hash (hex) from the list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveLoginBanRequest {
    /// What the ban refuses.
    pub kind: BanKind,
    /// The keyed hash of the value, hex.
    pub key: String,
    /// Why, for the audit log.
    pub reason: String,
}

/// An action on the account of a character with a reason (the authenticator clear).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountActionRequest {
    /// The character.
    pub character: Uuid,
    /// Why, for the audit log.
    pub reason: String,
}

/// The query of the contact read.
#[derive(Debug, Serialize, Deserialize)]
struct ContactParams {
    character: Uuid,
}

/// A login ban as the page shows it.
#[derive(Debug, Serialize)]
struct LoginBanView {
    kind: BanKind,
    /// The keyed hash, hex: the name of the ban for its removal.
    key: String,
    /// The opened value; `None` when it does not open with this machine's contact key.
    value: Option<String>,
    reason: String,
    banned_by: Option<Uuid>,
    banned_at_unix_ms: i64,
}

/// The opened contact data of an account.
#[derive(Debug, Serialize)]
struct ContactView {
    account: Uuid,
    discord_user_id: Option<String>,
    discord_username: Option<String>,
    email: Option<String>,
    email_verified: bool,
    last_address: Option<String>,
    last_address_at_unix_ms: Option<i64>,
}

/// A rollback of economy rows of a character.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackRequest {
    /// The character.
    pub character: Uuid,
    /// The economy audit rows to take back.
    pub rows: Vec<i64>,
    /// Why, for the audit log.
    pub reason: String,
}

/// A staff action with its lowest role name, for the page.
#[derive(Debug, Serialize)]
struct RoleView {
    action: &'static str,
    rank: nw_db::AdminRank,
    role: &'static str,
}

/// The 404 of a site without the staff pages.
fn no_staff() -> Response {
    (StatusCode::NOT_FOUND, NO_STAFF).into_response()
}

/// 403 when `actor` is below the role of `role` (a read is not audited).
fn read_refused(actor: &Actor, role: ActionRole) -> Option<Response> {
    (actor.rank < role.rank).then(|| {
        (
            StatusCode::FORBIDDEN,
            format!("this needs the {} role", role_name(role.rank)),
        )
            .into_response()
    })
}

/// The rows a list asks for, from 1 to [`MAX_ROWS`].
fn rows(limit: Option<i64>) -> i64 {
    limit.unwrap_or(DEFAULT_ROWS).clamp(1, MAX_ROWS)
}

/// The answer of a database failure.
fn failed(error: &nw_db::DbError) -> Response {
    tracing::warn!(%error, "staff rows");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("failed: {error}"),
    )
        .into_response()
}

/// Why `text` is no good as a reason, an outcome or a warning.
fn text_problem(what: &str, text: &str) -> Option<String> {
    if text.trim().is_empty() {
        Some(format!("{what} is empty"))
    } else if text.chars().count() > MAX_TEXT_CHARS {
        Some(format!("{what} is longer than {MAX_TEXT_CHARS} characters"))
    } else {
        None
    }
}

async fn reports(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(params): Query<ReportsParams>,
) -> Response {
    if let Some(refused) = read_refused(&actor, REPORTS) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    let filter = ReportFilter {
        state: params.state,
        reason: params.reason,
        reported: params.reported,
        before_id: params.before,
        limit: rows(params.limit),
    };
    match staff.reports(&filter).await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => failed(&error),
    }
}

async fn report(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = read_refused(&actor, REPORTS) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff.report(id).await {
        Ok(Some(view)) => Json(view).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such report").into_response(),
        Err(error) => failed(&error),
    }
}

async fn close_report(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<i64>,
    Json(request): Json<CloseRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        "staff_close_report",
        format!("report {id}"),
        &request,
    );
    if let Some(refused) = gm.refused(REPORTS.rank).await {
        return refused;
    }
    if let Some(problem) = text_problem("the outcome", &request.outcome) {
        return bad_request(&gm, problem).await;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    let (status, result) = match staff.report(id).await {
        Ok(None) => (StatusCode::NOT_FOUND, "no such report".to_owned()),
        Ok(Some(_)) => match staff
            .close_report(id, actor.account, request.outcome.trim())
            .await
        {
            Ok(true) => (StatusCode::OK, "done".to_owned()),
            Ok(false) => (StatusCode::CONFLICT, "closed before".to_owned()),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed: {error}"),
            ),
        },
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

async fn world_audit(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(params): Query<WorldAuditParams>,
) -> Response {
    if let Some(refused) = read_refused(&actor, WORLD_AUDIT) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    let query = WorldAuditQuery {
        kind: params.kind.map(KindParam::kind),
        character: params.character,
        account: params.account,
        before_id: params.before,
        limit: rows(params.limit),
    };
    match staff.world_audit(&query).await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => failed(&error),
    }
}

async fn world_audit_row(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = read_refused(&actor, WORLD_AUDIT) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff.world_audit_row(id).await {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such row").into_response(),
        Err(error) => failed(&error),
    }
}

async fn economy(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(params): Query<EconomyParams>,
) -> Response {
    if let Some(refused) = read_refused(&actor, WORLD_AUDIT) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff
        .economy(params.character, params.before, rows(params.limit))
        .await
    {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => failed(&error),
    }
}

async fn market(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if let Some(refused) = read_refused(&actor, MARKET_READ) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff.market_status().await {
        Ok(snapshot) => ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response(),
        Err(error) => {
            tracing::warn!(%error, "market snapshot");
            (StatusCode::INTERNAL_SERVER_ERROR, "the market could not be read").into_response()
        }
    }
}

/// Whether a player named `name` is in the game; `None` without a live link to the sims.
fn in_game(state: &AppState, name: &str) -> Option<bool> {
    state
        .live
        .as_ref()
        .map(|live| lock(live.state()).has_player_named(name))
}

async fn characters(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(params): Query<CharactersParams>,
) -> Response {
    if let Some(refused) = read_refused(&actor, MOVE_OFFLINE) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff
        .characters(params.search.trim(), rows(params.limit))
        .await
    {
        Ok(found) => Json(
            found
                .into_iter()
                .map(|saved| CharacterView {
                    character: saved.character_id,
                    online: in_game(&state, &saved.name),
                    name: saved.name,
                    place: saved.position.map(|position| PlaceView {
                        level: position.level,
                        x: position.x,
                        y: position.y,
                        z: position.z,
                        saved_at_ms: position.saved_at_ms,
                    }),
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(error) => failed(&error),
    }
}

/// Moves the saved place of a character that is not in the game: a player locked out by its
/// place (a client fault at one spot) comes back somewhere else. A character in the game is
/// refused (its sim saves its place again: the GM teleport moves it), and so is one without a
/// live link to the sims (whether it is in the game is not known) and one that was never in the
/// world (it has no level to stand in).
async fn move_offline(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<MoveOfflineRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        MOVE_OFFLINE.action,
        character_target(request.character),
        &request,
    );
    let staff = match target(
        &gm,
        &state,
        MOVE_OFFLINE,
        request.character,
        &request.reason,
    )
    .await
    {
        Ok((staff, _)) => staff,
        Err(response) => return response,
    };
    if ![request.x, request.y, request.z]
        .iter()
        .all(|axis| axis.is_finite())
    {
        return bad_request(&gm, "the place is not three numbers".to_owned()).await;
    }
    let (status, result) = move_saved(&state, staff, &request).await;
    gm.audit(&result).await;
    (status, result).into_response()
}

/// The move of `request` and its answer.
async fn move_saved(
    state: &AppState,
    staff: &Staff,
    request: &MoveOfflineRequest,
) -> (StatusCode, String) {
    let saved = match staff.saved_character(request.character).await {
        Ok(Some(saved)) => saved,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                "the world has no such character".to_owned(),
            );
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed: {error}"),
            );
        }
    };
    match in_game(state, &saved.name) {
        Some(false) => {}
        Some(true) => {
            return (
                StatusCode::CONFLICT,
                "the character is in the game: move it with the GM teleport".to_owned(),
            );
        }
        None => {
            return (
                StatusCode::BAD_GATEWAY,
                "no live link to the sims: whether the character is in the game is not known"
                    .to_owned(),
            );
        }
    }
    let Some(stored) = saved.position else {
        return (
            StatusCode::CONFLICT,
            "the character was never in the world: it has no place to move".to_owned(),
        );
    };
    let moved = nw_db::SavedPosition {
        x: request.x,
        y: request.y,
        z: request.z,
        saved_at_ms: unix_ms(),
        ..stored
    };
    match staff.move_saved(request.character, &moved).await {
        Ok(nw_db::SaveOutcome::Saved) => (
            StatusCode::OK,
            format!(
                "done; moved to {:.1}, {:.1}, {:.1}",
                moved.x, moved.y, moved.z
            ),
        ),
        Ok(nw_db::SaveOutcome::Older) => (
            StatusCode::CONFLICT,
            "a newer place is stored: the character joined the game".to_owned(),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    }
}

async fn roles() -> Response {
    Json(
        ACTION_ROLES
            .iter()
            .map(|role| RoleView {
                action: role.action,
                rank: role.rank,
                role: role_name(role.rank),
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// 400 with `problem`, and its audit row.
async fn bad_request(gm: &Gm<'_>, problem: String) -> Response {
    gm.audit(&format!("refused: {problem}")).await;
    (StatusCode::BAD_REQUEST, problem).into_response()
}

/// The checks every action on a character makes: the role, the reason, the staff pages and
/// the character's account. The staff pages and the account, or the answer (with its audit
/// row).
async fn target<'a>(
    gm: &Gm<'_>,
    state: &'a AppState,
    role: ActionRole,
    character: Uuid,
    reason: &str,
) -> Result<(&'a Staff, Uuid), Response> {
    if let Some(refused) = gm.refused(role.rank).await {
        return Err(refused);
    }
    if let Some(problem) = text_problem("the reason", reason) {
        return Err(bad_request(gm, problem).await);
    }
    let Some(staff) = &state.staff else {
        return Err(no_staff());
    };
    match staff.account_of(character).await {
        Ok(Some(account)) => Ok((staff, account)),
        Ok(None) => {
            let result = "the world has no such character".to_owned();
            gm.audit(&result).await;
            Err((StatusCode::NOT_FOUND, result).into_response())
        }
        Err(error) => {
            let result = format!("failed: {error}");
            gm.audit(&result).await;
            Err((StatusCode::INTERNAL_SERVER_ERROR, result).into_response())
        }
    }
}

/// The audit target of a character.
fn character_target(character: Uuid) -> String {
    format!("character {character}")
}

async fn warn(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<WarnRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        WARN.action,
        character_target(request.character),
        &request,
    );
    if let Err(response) = target(&gm, &state, WARN, request.character, &request.reason).await {
        return response;
    }
    if let Some(problem) = text_problem("the warning", &request.text) {
        return bad_request(&gm, problem).await;
    }
    let action = AdminAction::WarnCharacter {
        character: request.character,
        text: request.text.trim().to_owned(),
    };
    let (status, result) = match send_to_every_sim(&state, &gm, &action).await {
        None => (
            StatusCode::BAD_GATEWAY,
            "no live link to the sims".to_owned(),
        ),
        Some(spread) if !spread.done.is_empty() => (
            StatusCode::OK,
            format!("done on {}", spread.done.join(", ")),
        ),
        Some(spread) if !spread.failed.is_empty() => (
            StatusCode::BAD_GATEWAY,
            format!("not confirmed on {}", spread.failed.join(", ")),
        ),
        Some(_) => (
            StatusCode::NOT_FOUND,
            "the player is not in the game".to_owned(),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

async fn kick(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<KickRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        KICK.action,
        character_target(request.character),
        &request,
    );
    let account = match target(&gm, &state, KICK, request.character, &request.reason).await {
        Ok((_, account)) => account,
        Err(response) => return response,
    };
    let (status, result) = kick_account(&state, &gm, account).await;
    gm.audit(&result).await;
    (status, result).into_response()
}

/// The end of a hold or a ban of `amount` units of `unit_ms` from now; `None` for 0.
fn end_after(amount: u32, unit_ms: u64) -> Option<u64> {
    (amount > 0).then(|| unix_ms().saturating_add(u64::from(amount).saturating_mul(unit_ms)))
}

/// Sets `hold` on the account of the request for its minutes (0 lifts it) and gives the
/// account's players in the game their new holds.
async fn hold(state: AppState, actor: Actor, request: HoldRequest, role: ActionRole) -> Response {
    let gm = gm(
        &state,
        &actor,
        role.action,
        character_target(request.character),
        &request,
    );
    let (staff, account) = match target(&gm, &state, role, request.character, &request.reason).await
    {
        Ok(found) => found,
        Err(response) => return response,
    };
    if request.minutes > MAX_HOLD_MINUTES {
        return bad_request(
            &gm,
            format!("minutes must be 0 (lift) to {MAX_HOLD_MINUTES}"),
        )
        .await;
    }
    let kind = if role == MUTE {
        AccountHold::ChatMute
    } else {
        AccountHold::Jail
    };
    let holds = match staff
        .set_hold(account, kind, end_after(request.minutes, MS_PER_MINUTE))
        .await
    {
        Ok(Some(holds)) => holds,
        Ok(None) => {
            let result = "the global database has no such account".to_owned();
            gm.audit(&result).await;
            return (StatusCode::NOT_FOUND, result).into_response();
        }
        Err(error) => {
            let result = format!("failed: {error}");
            gm.audit(&result).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, result).into_response();
        }
    };
    let action = AdminAction::SetHolds {
        account,
        holds: staff_holds(holds),
    };
    let (status, result) = match send_to_every_sim(&state, &gm, &action).await {
        None => (
            StatusCode::BAD_GATEWAY,
            "stored; no live link to the sims: it holds from the next join".to_owned(),
        ),
        Some(spread) if !spread.failed.is_empty() => (
            StatusCode::BAD_GATEWAY,
            format!("stored; not confirmed on {}", spread.failed.join(", ")),
        ),
        Some(spread) if spread.done.is_empty() => (
            StatusCode::OK,
            "done; not in the game: it holds from the next join".to_owned(),
        ),
        Some(spread) => (
            StatusCode::OK,
            format!("done on {}", spread.done.join(", ")),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

/// The holds of the global database as the sims take them.
fn staff_holds(holds: AccountHolds) -> StaffHolds {
    StaffHolds {
        chat_muted_until_ms: holds.chat_muted_until_unix_ms,
        jailed_until_ms: holds.jailed_until_unix_ms,
    }
}

async fn mute(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<HoldRequest>,
) -> Response {
    hold(state, actor, request, MUTE).await
}

async fn jail(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<HoldRequest>,
) -> Response {
    hold(state, actor, request, JAIL).await
}

async fn ban(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<StaffBanRequest>,
) -> Response {
    let role = if request.hours.is_some() {
        TEMP_BAN
    } else {
        PERM_BAN
    };
    let gm = gm(
        &state,
        &actor,
        role.action,
        character_target(request.character),
        &request,
    );
    let (staff, account) = match target(&gm, &state, role, request.character, &request.reason).await
    {
        Ok(found) => found,
        Err(response) => return response,
    };
    let until = match request.hours {
        Some(hours) if (1..=MAX_BAN_HOURS).contains(&hours) => end_after(hours, MS_PER_HOUR),
        Some(_) => {
            return bad_request(&gm, format!("hours must be 1 to {MAX_BAN_HOURS}")).await;
        }
        None => None,
    };
    let (status, result) = match staff.ban(account, until).await {
        Ok(true) => kick_account(&state, &gm, account).await,
        Ok(false) => (
            StatusCode::NOT_FOUND,
            "the global database has no such account".to_owned(),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

async fn login_bans(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    if let Some(refused) = read_refused(&actor, LOGIN_BANS) {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    match staff.login_bans().await {
        Ok(rows) => {
            let keys = staff.contact_keys();
            let views: Vec<LoginBanView> = rows
                .into_iter()
                .map(|row| LoginBanView {
                    kind: row.kind,
                    key: hex::encode(&row.value_key),
                    value: keys
                        .open(ContactField::of_ban(row.kind), &row.value_sealed)
                        .ok(),
                    reason: row.reason,
                    banned_by: row.banned_by,
                    banned_at_unix_ms: row.banned_at_unix_ms,
                })
                .collect();
            Json(views).into_response()
        }
        Err(error) => failed(&error),
    }
}

/// The opened value of `kind` of `contact`, or `None` when the account has none.
fn contact_value(
    keys: &ContactKeys,
    contact: &AccountContact,
    kind: BanKind,
) -> Result<Option<String>, ContactKeyError> {
    let open = |field, sealed: &Option<Vec<u8>>| {
        sealed
            .as_deref()
            .map(|sealed| keys.open(field, sealed))
            .transpose()
    };
    match kind {
        BanKind::Address => open(ContactField::Address, &contact.last_address_sealed),
        BanKind::Email => open(ContactField::Email, &contact.email_sealed),
        BanKind::Discord => Ok(contact.discord_user_id.clone()),
    }
}

/// The audit target of a login ban of `kind`.
fn login_ban_target(kind: BanKind) -> String {
    format!("login ban {}", kind.as_str())
}

/// The value of a new login ban: the typed one, or the one of the character's account.
async fn login_ban_value(
    gm: &Gm<'_>,
    staff: &Staff,
    request: &LoginBanRequest,
) -> Result<String, Response> {
    let character = match (&request.value, request.character) {
        (Some(value), None) => return Ok(value.clone()),
        (None, Some(character)) => character,
        _ => {
            return Err(bad_request(gm, "give a value or a character, not both".to_owned()).await);
        }
    };
    let not_found = async |result: String| {
        gm.audit(&result).await;
        (StatusCode::NOT_FOUND, result).into_response()
    };
    let contact = match staff.account_of(character).await {
        Ok(Some(account)) => staff.account_contact(account).await,
        Ok(None) => return Err(not_found("the world has no such character".to_owned()).await),
        Err(error) => Err(error),
    };
    let contact = match contact {
        Ok(Some(contact)) => contact,
        Ok(None) => {
            return Err(not_found("the global database has no such account".to_owned()).await);
        }
        Err(error) => return Err(server_failed(gm, &error.to_string()).await),
    };
    match contact_value(staff.contact_keys(), &contact, request.kind) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(not_found(format!(
            "the account has no stored {}",
            request.kind.as_str()
        ))
        .await),
        Err(error) => Err(server_failed(gm, &error.to_string()).await),
    }
}

/// 500 with `problem`, and its audit row.
async fn server_failed(gm: &Gm<'_>, problem: &str) -> Response {
    let result = format!("failed: {problem}");
    gm.audit(&result).await;
    (StatusCode::INTERNAL_SERVER_ERROR, result).into_response()
}

async fn add_login_ban(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<LoginBanRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        LOGIN_BANS.action,
        login_ban_target(request.kind),
        LoginBanAudit {
            kind: request.kind,
            typed: request.value.is_some(),
            character: request.character,
            reason: request.reason.clone(),
        },
    );
    let staff = match checked_staff(&gm, &state, LOGIN_BANS, &request.reason).await {
        Ok(staff) => staff,
        Err(response) => return response,
    };
    let value = match login_ban_value(&gm, staff, &request).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (key, sealed) = match staff.contact_keys().login_ban(request.kind, &value) {
        Ok(ban) => ban,
        Err(error @ ContactKeyError::BanValue(_)) => {
            return bad_request(&gm, error.to_string()).await;
        }
        Err(error) => return server_failed(&gm, &error.to_string()).await,
    };
    let key_text = hex::encode(&key.key);
    let (status, result) = match staff
        .add_login_ban(&key, &sealed, request.reason.trim(), actor.account)
        .await
    {
        Ok(true) => (StatusCode::OK, format!("banned {key_text}")),
        Ok(false) => (StatusCode::CONFLICT, format!("banned before {key_text}")),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

async fn remove_login_ban(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<RemoveLoginBanRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        LOGIN_BANS.action,
        login_ban_target(request.kind),
        &request,
    );
    let staff = match checked_staff(&gm, &state, LOGIN_BANS, &request.reason).await {
        Ok(staff) => staff,
        Err(response) => return response,
    };
    let Ok(key) = hex::decode(request.key.trim()) else {
        return bad_request(&gm, "the key is not hex".to_owned()).await;
    };
    let ban = BanKey {
        kind: request.kind,
        key,
    };
    let (status, result) = match staff.remove_login_ban(&ban).await {
        Ok(true) => (StatusCode::OK, "removed".to_owned()),
        Ok(false) => (StatusCode::NOT_FOUND, "no such login ban".to_owned()),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

/// The checks of an action that names no character: the role, the reason and the staff
/// pages. The staff pages, or the answer (with its audit row).
async fn checked_staff<'a>(
    gm: &Gm<'_>,
    state: &'a AppState,
    role: ActionRole,
    reason: &str,
) -> Result<&'a Staff, Response> {
    if let Some(refused) = gm.refused(role.rank).await {
        return Err(refused);
    }
    if let Some(problem) = text_problem("the reason", reason) {
        return Err(bad_request(gm, problem).await);
    }
    state.staff.as_ref().ok_or_else(no_staff)
}

async fn contact(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(params): Query<ContactParams>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        CONTACT.action,
        character_target(params.character),
        &params,
    );
    if let Some(refused) = gm.refused(CONTACT.rank).await {
        return refused;
    }
    let Some(staff) = &state.staff else {
        return no_staff();
    };
    let account = match staff.account_of(params.character).await {
        Ok(Some(account)) => account,
        Ok(None) => {
            let result = "the world has no such character".to_owned();
            gm.audit(&result).await;
            return (StatusCode::NOT_FOUND, result).into_response();
        }
        Err(error) => return server_failed(&gm, &error.to_string()).await,
    };
    let contact = match staff.account_contact(account).await {
        Ok(contact) => contact.unwrap_or_default(),
        Err(error) => return server_failed(&gm, &error.to_string()).await,
    };
    let keys = staff.contact_keys();
    let opened = contact_value(keys, &contact, BanKind::Email).and_then(|email| {
        contact_value(keys, &contact, BanKind::Address).map(|address| (email, address))
    });
    let (email, last_address) = match opened {
        Ok(opened) => opened,
        Err(error) => return server_failed(&gm, &error.to_string()).await,
    };
    gm.audit("shown").await;
    Json(ContactView {
        account,
        discord_user_id: contact.discord_user_id,
        discord_username: contact.discord_username,
        email,
        email_verified: contact.email_verified,
        last_address,
        last_address_at_unix_ms: contact.last_address_at_unix_ms,
    })
    .into_response()
}

async fn clear_totp(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<AccountActionRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        CLEAR_TOTP.action,
        character_target(request.character),
        &request,
    );
    let (staff, account) =
        match target(&gm, &state, CLEAR_TOTP, request.character, &request.reason).await {
            Ok(found) => found,
            Err(response) => return response,
        };
    let (status, result) = match staff.clear_totp(account).await {
        Ok(true) => (StatusCode::OK, "authenticator cleared".to_owned()),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            "the account has no authenticator".to_owned(),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        ),
    };
    gm.audit(&result).await;
    (status, result).into_response()
}

async fn rollback(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(request): Json<RollbackRequest>,
) -> Response {
    let gm = gm(
        &state,
        &actor,
        ROLLBACK.action,
        character_target(request.character),
        &request,
    );
    let (staff, _) = match target(&gm, &state, ROLLBACK, request.character, &request.reason).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut ids = request.rows.clone();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || ids.len() > MAX_ROLLBACK_ROWS {
        return bad_request(&gm, format!("pick 1 to {MAX_ROLLBACK_ROWS} rows")).await;
    }
    let (status, result) =
        roll_back(&state, &gm, staff, request.character, &ids, actor.account).await;
    gm.audit(&result).await;
    (status, result).into_response()
}

/// Rolls back the economy rows `ids` of `character` for `by`: marks them, takes what the
/// character got (through its sim when it is in the game, from its saved goods when not), then
/// owes it what it lost. A failed take unmarks the rows.
async fn roll_back(
    state: &AppState,
    gm: &Gm<'_>,
    staff: &Staff,
    character: Uuid,
    ids: &[i64],
    by: Option<Uuid>,
) -> (StatusCode, String) {
    let rows = match staff.economy_by_id(ids).await {
        Ok(rows) => rows,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed: {error}"),
            );
        }
    };
    if rows.len() != ids.len() {
        return (
            StatusCode::NOT_FOUND,
            "a row is not in the economy audit".to_owned(),
        );
    }
    let change = match rollback_change(&rows, character) {
        Ok(change) if change.is_empty() => {
            return (
                StatusCode::BAD_REQUEST,
                "the rows change nothing".to_owned(),
            );
        }
        Ok(change) => change,
        Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()),
    };
    match staff.claim_rollback(character, ids, by).await {
        Ok(Ok(())) => {}
        Ok(Err(before)) => {
            return (
                StatusCode::CONFLICT,
                format!("rolled back before: rows {before:?}"),
            );
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed: {error}"),
            );
        }
    }
    let taken = take(state, gm, staff, character, &change).await;
    let (status, mut result) = match taken {
        Ok(taken) => (StatusCode::OK, taken),
        Err((status, refusal)) => {
            let released = staff.release_rollback(ids).await;
            let note = released.err().map_or_else(String::new, |error| {
                format!("; the rows stay marked: {error}")
            });
            return (status, format!("{refusal}{note}"));
        }
    };
    if let Err(error) = staff.give_back(character, &change).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{result}; the give-back failed: {error}"),
        );
    }
    if change.give_coins > 0 || !change.give_items.is_empty() {
        result
            .push_str("; the give-back is owed: the sim gives it while the player is in the game");
    }
    (status, result)
}

/// Takes the take part of `change` from `character`: through its sim when it is in the game,
/// from its saved goods when no sim has it. The text of what happened, or the answer of a
/// refusal.
async fn take(
    state: &AppState,
    gm: &Gm<'_>,
    staff: &Staff,
    character: Uuid,
    change: &crate::staff::GoodsChange,
) -> Result<String, (StatusCode, String)> {
    if change.take_coins == 0 && change.take_items.is_empty() {
        return Ok("done; nothing to take".to_owned());
    }
    let action = AdminAction::TakeGoods {
        character,
        coins: change.take_coins,
        items: change.take_items.clone(),
    };
    let Some(spread) = send_to_every_sim(state, gm, &action).await else {
        return Err((
            StatusCode::BAD_GATEWAY,
            "no live link to the sims: whether the player is in the game is not known".to_owned(),
        ));
    };
    // One sim at most has the character: its answer counts over the silence of another.
    if !spread.done.is_empty() {
        return Ok(format!("done; taken on {}", spread.done.join(", ")));
    }
    if !spread.failed.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            format!("not taken: {}", spread.failed.join(", ")),
        ));
    }
    match staff
        .take_saved(character, change.take_coins, &change.take_items)
        .await
    {
        Ok(SavedTake::Taken) => Ok("done; taken from the saved character".to_owned()),
        Ok(SavedTake::NoSuchCharacter) => Err((
            StatusCode::NOT_FOUND,
            "the world has no such character".to_owned(),
        )),
        Ok(SavedTake::TooFewCoins { held }) => Err((
            StatusCode::CONFLICT,
            format!("not taken: the character holds {held} coin hundredths"),
        )),
        Ok(SavedTake::TooFewItems { item, held }) => Err((
            StatusCode::CONFLICT,
            format!("not taken: the bag holds {held} of {item}"),
        )),
        Err(error) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed: {error}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use http_body_util::BodyExt;
    use nw_bus::AdminReply;
    use nw_db::{EconomyRow, PlayerReportRow, WorldAuditRow};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::access::store::memory::lock as lock_store;
    use crate::gm::api::tests::{Fixture, LISTEN, answer_next, fixture, post, results, sent};
    use crate::guard::{ADMIN_HEADER, ADMIN_HEADER_VALUE};
    use crate::server::router;
    use crate::staff::memory::{AccountState, MemoryStaff, SavedGoods, lock};
    use crate::staff::{ADMIN, GAME_MASTER, MODERATOR, StaffStore};
    use nw_login::test_support::test_contact_keys;

    const CHARACTER: Uuid = Uuid::from_u128(0x100);
    const ACCOUNT: Uuid = Uuid::from_u128(0x200);
    const OTHER: Uuid = Uuid::from_u128(0x101);
    const REASON: &str = "spam in global chat";
    const ORE: &str = "OreT1";
    /// Coins of the offline character, hundredths.
    const SAVED_COINS: u64 = 5_000;
    /// The economy rows of the tests: a delivery of the character (300 coins and 5 ore got),
    /// and a trade where the other character gave it 2 ore.
    const DELIVERY_ROW: i64 = 1;
    const TRADE_ROW: i64 = 2;
    const OTHERS_ROW: i64 = 3;

    struct Staffed {
        fixture: Fixture,
        staff: Arc<Mutex<MemoryStaff>>,
    }

    fn report(id: i64, reason: i64) -> PlayerReportRow {
        PlayerReportRow {
            id,
            at_unix_ms: 0,
            reporter: OTHER,
            reported: CHARACTER,
            reported_name: "Quickfoot".to_owned(),
            reason,
            category: 0,
            comment: "too fast".to_owned(),
            detail: String::new(),
            locale: "en-us".to_owned(),
            proof: json!({ "moves": [[1.0, 2.0]] }),
        }
    }

    fn economy_row(
        id: i64,
        character: Uuid,
        other: Option<Uuid>,
        coins: i64,
        quantity: i32,
    ) -> EconomyRow {
        EconomyRow {
            id,
            at_unix_ms: 0,
            kind: if other.is_some() {
                nw_db::ECONOMY_KIND_PLAYER_TRADE.to_owned()
            } else {
                "trading_post_delivered".to_owned()
            },
            character,
            other,
            contract: None,
            coins,
            item: Some(ORE.to_owned()),
            quantity,
            rolls: nw_db::SavedItemRolls::default(),
        }
    }

    fn staffed() -> Staffed {
        let mut memory = MemoryStaff {
            reports: vec![report(1, 1), report(2, 2), report(3, 2)],
            world_audit: vec![WorldAuditRow {
                id: 1,
                at_unix_ms: 0,
                kind: WorldAuditKind::Suspect.name().to_owned(),
                sim: "sim-a".to_owned(),
                account: Some(ACCOUNT),
                character: Some(CHARACTER),
                command: "move".to_owned(),
                target: "too_fast".to_owned(),
                detail: json!({ "score": 30 }),
                result: "flagged".to_owned(),
            }],
            economy: vec![
                economy_row(DELIVERY_ROW, CHARACTER, None, 300, 5),
                economy_row(TRADE_ROW, OTHER, Some(CHARACTER), 0, -2),
                economy_row(OTHERS_ROW, OTHER, None, -50, 0),
            ],
            ..MemoryStaff::default()
        };
        memory.characters.insert(CHARACTER, ACCOUNT);
        memory.accounts.insert(ACCOUNT, AccountState::default());
        memory.saved.insert(
            CHARACTER,
            SavedGoods {
                coins: SAVED_COINS,
                items: [(ORE.to_owned(), 7)].into(),
            },
        );
        let staff = Arc::new(Mutex::new(memory));
        let mut fixture = fixture();
        fixture.state = fixture.state.clone().with_staff(Staff::new(
            Uuid::nil(),
            StaffStore::Memory(staff.clone()),
            test_contact_keys(),
        ));
        Staffed { fixture, staff }
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::HOST, LISTEN)
            .header(ADMIN_HEADER, ADMIN_HEADER_VALUE)
            .body(Body::empty())
            .expect("request")
    }

    /// The answer of the whole site (local mode: an admin) to `request`.
    async fn send(staffed: &Staffed, request: Request<Body>) -> (StatusCode, String) {
        let response = router(staffed.fixture.state.clone())
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8(body.to_vec()).expect("text"))
    }

    /// The answer of the staff routes to `request` of an actor of `rank`.
    async fn send_as(
        staffed: &Staffed,
        rank: nw_db::AdminRank,
        request: Request<Body>,
    ) -> StatusCode {
        let actor = Actor {
            account: Some(Uuid::from_u128(0x900)),
            username: "staffer".to_owned(),
            rank,
        };
        staff_routes()
            .layer(Extension(actor))
            .with_state(staffed.fixture.state.clone())
            .oneshot(request)
            .await
            .expect("response")
            .status()
    }

    fn json_of(text: &str) -> Value {
        serde_json::from_str(text).expect("json")
    }

    #[tokio::test]
    async fn the_queue_lists_filters_shows_proof_and_closes_a_report_once() {
        let staffed = staffed();
        let (status, open) = send(&staffed, get(REPORTS_ROUTE)).await;
        assert_eq!(status, StatusCode::OK);
        let ids: Vec<i64> = json_of(&open)
            .as_array()
            .expect("rows")
            .iter()
            .map(|view| view["report"]["id"].as_i64().expect("id"))
            .collect();
        assert_eq!(ids, [3, 2, 1], "newest first");
        let (_, by_reason) =
            send(&staffed, get(&format!("{REPORTS_ROUTE}?reason=2&before=3"))).await;
        assert_eq!(json_of(&by_reason).as_array().expect("rows").len(), 1);
        let (status, one) = send(&staffed, get("/api/staff/reports/1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&one)["report"]["proof"]["moves"][0][1], 2.0);
        let close = json!({ "outcome": "warned" });
        let (status, _) = send(&staffed, post("/api/staff/reports/1/close", &close)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(&staffed, post("/api/staff/reports/1/close", &close)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, open) = send(&staffed, get(REPORTS_ROUTE)).await;
        assert_eq!(
            json_of(&open).as_array().expect("rows").len(),
            2,
            "a closed report leaves the queue"
        );
        let (_, closed) = send(&staffed, get(&format!("{REPORTS_ROUTE}?state=closed"))).await;
        assert_eq!(json_of(&closed)[0]["review"]["outcome"], "warned");
        assert_eq!(results(&staffed.fixture), ["done", "closed before"]);
        let (status, _) = send(&staffed, get("/api/staff/reports/99")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_moderator_reads_reports_but_not_the_world_audit_or_the_economy() {
        let staffed = staffed();
        assert_eq!(
            send_as(&staffed, MODERATOR, get(REPORTS_ROUTE)).await,
            StatusCode::OK
        );
        for uri in [
            WORLD_AUDIT_ROUTE.to_owned(),
            format!("{ECONOMY_ROUTE}?character={CHARACTER}"),
        ] {
            assert_eq!(
                send_as(&staffed, MODERATOR, get(&uri)).await,
                StatusCode::FORBIDDEN,
                "{uri}"
            );
            assert_eq!(
                send_as(&staffed, GAME_MASTER, get(&uri)).await,
                StatusCode::OK,
                "{uri}"
            );
        }
        let (_, rows) = send(
            &staffed,
            get(&format!(
                "{WORLD_AUDIT_ROUTE}?kind=suspect&character={CHARACTER}"
            )),
        )
        .await;
        assert_eq!(json_of(&rows)[0]["detail"]["score"], 30);
        let (_, none) = send(
            &staffed,
            get(&format!("{WORLD_AUDIT_ROUTE}?kind=gm_command")),
        )
        .await;
        assert!(json_of(&none).as_array().expect("rows").is_empty());
        let (status, _) = send(&staffed, get("/api/staff/world-audit/1")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn market_snapshot_is_read_only_and_requires_game_master_rank() {
        let staffed = staffed();
        assert_eq!(
            send_as(&staffed, MODERATOR, get(MARKET_ROUTE)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send_as(&staffed, GAME_MASTER, get(MARKET_ROUTE)).await,
            StatusCode::OK
        );
        let (status, body) = send(&staffed, get(MARKET_ROUTE)).await;
        assert_eq!(status, StatusCode::OK);
        let snapshot = json_of(&body);
        assert_eq!(snapshot["totals"]["open_orders"], 0);
        assert_eq!(snapshot["orders"], json!([]));
        assert_eq!(
            send_as(&staffed, ADMIN, post(MARKET_ROUTE, &json!({}))).await,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test]
    async fn market_management_requires_head_admin() {
        let staffed = staffed();
        for path in ["/api/staff/market/config", "/api/staff/market/plan"] {
            let request = if path.ends_with("plan") { post(path, &json!({})) } else { get(path) };
            assert_eq!(send_as(&staffed, GAME_MASTER, request).await, StatusCode::FORBIDDEN);
        }
        // In the memory fixture there is no actual world/global database to manage.
        assert_eq!(
            send_as(&staffed, ADMIN, get("/api/staff/market/config")).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn the_roles_list_names_every_action_with_its_role() {
        let staffed = staffed();
        let (_, roles) = send(&staffed, get(ROLES_ROUTE)).await;
        let roles = json_of(&roles);
        assert_eq!(roles.as_array().expect("rows").len(), ACTION_ROLES.len());
        let rollback = roles
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["action"] == "staff_rollback")
            .expect("rollback");
        assert_eq!(
            (rollback["rank"].clone(), rollback["role"].clone()),
            (json!("head_admin"), json!("admin"))
        );
    }

    #[tokio::test]
    async fn a_warning_needs_a_reason_and_reaches_the_sims_with_an_audit_row() {
        let staffed = staffed();
        let no_reason = json!({ "character": CHARACTER, "text": "stop", "reason": " " });
        let (status, _) = send(&staffed, post(WARN_ROUTE, &no_reason)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            sent(&staffed.fixture).is_empty(),
            "nothing sent without a reason"
        );
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let warn = json!({ "character": CHARACTER, "text": "stop", "reason": REASON });
        let (status, _) = send(&staffed, post(WARN_ROUTE, &warn)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            sent(&staffed.fixture),
            [AdminAction::WarnCharacter {
                character: CHARACTER,
                text: "stop".to_owned()
            }]
        );
        answer_next(&staffed.fixture, Some(AdminReply::NotMine));
        let (status, _) = send(&staffed, post(WARN_ROUTE, &warn)).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the player is not in the game"
        );
        let unknown = json!({ "character": OTHER, "text": "stop", "reason": REASON });
        let (status, _) = send(&staffed, post(WARN_ROUTE, &unknown)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let audit = lock_store(&staffed.fixture.store).audit.clone();
        assert_eq!(audit.len(), 4, "every try has its row");
        assert_eq!(audit[1].command, WARN.action);
        assert_eq!(audit[1].target, format!("character {CHARACTER}"));
        assert_eq!(audit[1].detail["reason"], REASON, "the row keeps why");
        assert!(audit[0].result.starts_with("refused: the reason"));
    }

    #[tokio::test]
    async fn a_mute_is_stored_sent_to_the_sims_and_0_minutes_lifts_it() {
        let staffed = staffed();
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let before = unix_ms();
        let mute = json!({ "character": CHARACTER, "minutes": 10, "reason": REASON });
        let (status, _) = send(&staffed, post(MUTE_ROUTE, &mute)).await;
        assert_eq!(status, StatusCode::OK);
        let until = lock(&staffed.staff).accounts[&ACCOUNT]
            .holds
            .chat_muted_until_unix_ms
            .expect("muted");
        assert!(until >= before + 10 * MS_PER_MINUTE);
        assert_eq!(
            sent(&staffed.fixture),
            [AdminAction::SetHolds {
                account: ACCOUNT,
                holds: StaffHolds {
                    chat_muted_until_ms: Some(until),
                    jailed_until_ms: None
                }
            }]
        );
        answer_next(&staffed.fixture, Some(AdminReply::NotMine));
        let lift = json!({ "character": CHARACTER, "minutes": 0, "reason": REASON });
        let (status, body) = send(&staffed, post(MUTE_ROUTE, &lift)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("next join"), "{body}");
        assert_eq!(
            lock(&staffed.staff).accounts[&ACCOUNT].holds,
            AccountHolds::default()
        );
        let too_long =
            json!({ "character": CHARACTER, "minutes": MAX_HOLD_MINUTES + 1, "reason": REASON });
        let (status, _) = send(&staffed, post(MUTE_ROUTE, &too_long)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_jail_needs_a_game_master_and_keeps_the_mute() {
        let staffed = staffed();
        let jail = json!({ "character": CHARACTER, "minutes": 30, "reason": REASON });
        assert_eq!(
            send_as(&staffed, MODERATOR, post(JAIL_ROUTE, &jail)).await,
            StatusCode::FORBIDDEN
        );
        lock(&staffed.staff)
            .accounts
            .get_mut(&ACCOUNT)
            .expect("account")
            .holds
            .chat_muted_until_unix_ms = Some(u64::MAX);
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        assert_eq!(
            send_as(&staffed, GAME_MASTER, post(JAIL_ROUTE, &jail)).await,
            StatusCode::OK
        );
        assert!(matches!(
            &sent(&staffed.fixture)[..],
            [AdminAction::SetHolds {
                holds: StaffHolds {
                    chat_muted_until_ms: Some(u64::MAX),
                    jailed_until_ms: Some(_)
                },
                ..
            }]
        ));
        assert_eq!(
            results(&staffed.fixture),
            ["refused: rank", "done on sim-a"]
        );
    }

    #[tokio::test]
    async fn a_temporary_and_a_permanent_ban_are_stored_and_kick_the_account() {
        let staffed = staffed();
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let temporary = json!({ "character": CHARACTER, "hours": 24, "reason": REASON });
        let (status, _) = send(&staffed, post(BAN_ROUTE, &temporary)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            lock(&staffed.staff).accounts[&ACCOUNT]
                .banned_until
                .is_some()
        );
        assert!(!lock(&staffed.staff).accounts[&ACCOUNT].banned);
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let permanent = json!({ "character": CHARACTER, "reason": REASON });
        let (status, _) = send(&staffed, post(BAN_ROUTE, &permanent)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(lock(&staffed.staff).accounts[&ACCOUNT].banned);
        assert_eq!(
            sent(&staffed.fixture),
            vec![AdminAction::KickAccount { account: ACCOUNT }; 2]
        );
        let commands: Vec<String> = lock_store(&staffed.fixture.store)
            .audit
            .iter()
            .map(|entry| entry.command.clone())
            .collect();
        assert_eq!(commands, [TEMP_BAN.action, PERM_BAN.action]);
        let zero = json!({ "character": CHARACTER, "hours": 0, "reason": REASON });
        let (status, _) = send(&staffed, post(BAN_ROUTE, &zero)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_kick_reaches_every_sim_for_the_account() {
        let staffed = staffed();
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let kick = json!({ "character": CHARACTER, "reason": REASON });
        assert_eq!(
            send_as(&staffed, MODERATOR, post(KICK_ROUTE, &kick)).await,
            StatusCode::OK
        );
        assert_eq!(
            sent(&staffed.fixture),
            [AdminAction::KickAccount { account: ACCOUNT }]
        );
    }

    #[tokio::test]
    async fn a_rollback_of_an_online_character_goes_through_its_sim_once() {
        let staffed = staffed();
        let rollback =
            json!({ "character": CHARACTER, "rows": [DELIVERY_ROW, TRADE_ROW], "reason": "dupe" });
        assert_eq!(
            send_as(&staffed, GAME_MASTER, post(ROLLBACK_ROUTE, &rollback)).await,
            StatusCode::FORBIDDEN
        );
        answer_next(&staffed.fixture, Some(AdminReply::Done));
        let (status, body) = send(&staffed, post(ROLLBACK_ROUTE, &rollback)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            sent(&staffed.fixture),
            [AdminAction::TakeGoods {
                character: CHARACTER,
                coins: 300,
                items: vec![(ORE.to_owned(), 7)],
            }],
            "the delivery's 300 coins and 5 ore, and the 2 ore of the trade"
        );
        assert_eq!(
            lock(&staffed.staff).saved[&CHARACTER].coins,
            SAVED_COINS,
            "the sim took it"
        );
        let (status, _) = send(&staffed, post(ROLLBACK_ROUTE, &rollback)).await;
        assert_eq!(status, StatusCode::CONFLICT, "a row is rolled back once");
        let (_, rows) = send(
            &staffed,
            get(&format!("{ECONOMY_ROUTE}?character={CHARACTER}")),
        )
        .await;
        let rolled: Vec<bool> = json_of(&rows)
            .as_array()
            .expect("rows")
            .iter()
            .map(|view| view["rolled_back"].as_bool().expect("flag"))
            .collect();
        assert_eq!(rolled, [true, true]);
    }

    #[tokio::test]
    async fn a_rollback_of_an_offline_character_takes_from_its_saved_goods_or_nothing() {
        let staffed = staffed();
        lock(&staffed.staff)
            .saved
            .get_mut(&CHARACTER)
            .expect("saved")
            .coins = 100;
        answer_next(&staffed.fixture, Some(AdminReply::NotMine));
        let rollback = json!({ "character": CHARACTER, "rows": [DELIVERY_ROW], "reason": "dupe" });
        let (status, body) = send(&staffed, post(ROLLBACK_ROUTE, &rollback)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            lock(&staffed.staff).rolled_back.is_empty(),
            "a refused take marks no row"
        );
        lock(&staffed.staff)
            .saved
            .get_mut(&CHARACTER)
            .expect("saved")
            .coins = SAVED_COINS;
        answer_next(&staffed.fixture, Some(AdminReply::NotMine));
        let (status, body) = send(&staffed, post(ROLLBACK_ROUTE, &rollback)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let memory = lock(&staffed.staff);
        assert_eq!(memory.saved[&CHARACTER].coins, SAVED_COINS - 300);
        assert_eq!(memory.saved[&CHARACTER].items[ORE], 2);
        assert!(memory.rolled_back.contains(&DELIVERY_ROW));
    }

    #[tokio::test]
    async fn a_rollback_gives_back_what_the_character_lost_and_refuses_rows_of_others() {
        let staffed = staffed();
        lock(&staffed.staff)
            .economy
            .push(economy_row(4, CHARACTER, Some(OTHER), -700, -1));
        let give_back = json!({ "character": CHARACTER, "rows": [4], "reason": "scammed" });
        let (status, body) = send(&staffed, post(ROLLBACK_ROUTE, &give_back)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(sent(&staffed.fixture).is_empty(), "nothing to take");
        let owed: Vec<(u64, Option<(String, u32)>)> = lock(&staffed.staff)
            .owed
            .iter()
            .map(|delivery| (delivery.coins, delivery.item.clone()))
            .collect();
        assert_eq!(owed, [(700, None), (0, Some((ORE.to_owned(), 1)))]);
        let others = json!({ "character": CHARACTER, "rows": [OTHERS_ROW], "reason": "dupe" });
        let (status, _) = send(&staffed, post(ROLLBACK_ROUTE, &others)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let missing = json!({ "character": CHARACTER, "rows": [99], "reason": "dupe" });
        let (status, _) = send(&staffed, post(ROLLBACK_ROUTE, &missing)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The character list shows who is in the game (a sim shows a player of the name), and a
    /// game master moves one that is not: its saved place changes, its level and facing stay.
    #[tokio::test]
    async fn the_character_list_shows_who_is_in_the_game_and_an_offline_one_moves() {
        const ONLINE: Uuid = Uuid::from_u128(0x300);
        const OFFLINE: Uuid = Uuid::from_u128(0x301);
        const NEVER_PLACED: Uuid = Uuid::from_u128(0x302);
        /// The first live player of the fixture.
        const ONLINE_NAME: &str = "Bot41";
        const OFFLINE_NAME: &str = "Mara";
        const NEW_NAME: &str = "Nell";
        const LEVEL: &str = "newworld_vitaeeterna";
        const YAW: f32 = 0.5;
        const TO: [f64; 3] = [7131.725, 2392.5615, 80.686615];
        let staffed = staffed();
        let stored = nw_db::SavedPosition {
            level: LEVEL.to_owned(),
            x: 6856.9,
            y: 2217.6,
            z: 41.7,
            yaw: YAW,
            saved_at_ms: 1,
        };
        {
            let mut memory = lock(&staffed.staff);
            for (character, name, position) in [
                (ONLINE, ONLINE_NAME, Some(stored.clone())),
                (OFFLINE, OFFLINE_NAME, Some(stored.clone())),
                (NEVER_PLACED, NEW_NAME, None),
            ] {
                memory.characters.insert(character, ACCOUNT);
                memory.places.push(nw_db::SavedCharacter {
                    character_id: character,
                    account_id: ACCOUNT,
                    name: name.to_owned(),
                    position,
                });
            }
        }
        let (status, all) = send(&staffed, get(CHARACTERS_ROUTE)).await;
        assert_eq!(status, StatusCode::OK);
        let all = json_of(&all);
        let online_of = |name: &str| {
            all.as_array()
                .expect("rows")
                .iter()
                .find(|row| row["name"] == name)
                .map(|row| row["online"].clone())
        };
        assert_eq!(online_of(ONLINE_NAME), Some(json!(true)));
        assert_eq!(online_of(OFFLINE_NAME), Some(json!(false)));
        let (_, found) = send(&staffed, get(&format!("{CHARACTERS_ROUTE}?search=mA"))).await;
        let found = json_of(&found);
        assert_eq!(found.as_array().expect("rows").len(), 1, "a part of a name");
        assert_eq!(found[0]["character"], json!(OFFLINE));
        assert_eq!(found[0]["place"]["x"], json!(stored.x));
        let to = |character: Uuid| {
            let [x, y, z] = TO;
            json!({ "character": character, "x": x, "y": y, "z": z, "reason": REASON })
        };
        for (rank, character, wanted) in [
            (MODERATOR, OFFLINE, StatusCode::FORBIDDEN),
            (GAME_MASTER, ONLINE, StatusCode::CONFLICT),
            (GAME_MASTER, NEVER_PLACED, StatusCode::CONFLICT),
            (GAME_MASTER, OFFLINE, StatusCode::OK),
        ] {
            assert_eq!(
                send_as(&staffed, rank, post(MOVE_OFFLINE_ROUTE, &to(character))).await,
                wanted
            );
        }
        let moved = lock(&staffed.staff)
            .places
            .iter()
            .find(|saved| saved.character_id == OFFLINE)
            .and_then(|saved| saved.position.clone())
            .expect("a place");
        assert_eq!([moved.x, moved.y, moved.z], TO);
        assert_eq!((moved.level.as_str(), moved.yaw), (LEVEL, YAW));
        assert_eq!(
            results(&staffed.fixture),
            [
                "refused: rank",
                "the character is in the game: move it with the GM teleport",
                "the character was never in the world: it has no place to move",
                "done; moved to 7131.7, 2392.6, 80.7",
            ]
        );
    }

    #[tokio::test]
    async fn a_site_without_staff_pages_answers_404() {
        let plain = fixture();
        let response = router(plain.state.clone())
            .oneshot(get(REPORTS_ROUTE))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    const ADDRESS: &str = "203.0.113.9";
    const EMAIL: &str = "Nelly@Example.org";
    const DISCORD_USER: &str = "123456789012345678";

    /// Gives the account of [`CHARACTER`] a sealed email, address and Discord user, and an
    /// authenticator.
    fn with_contact(staffed: &Staffed) {
        let keys = test_contact_keys();
        let mut memory = lock(&staffed.staff);
        memory.contacts.insert(
            ACCOUNT,
            AccountContact {
                discord_user_id: Some(DISCORD_USER.to_owned()),
                discord_username: Some("nelly".to_owned()),
                email_sealed: Some(keys.email(EMAIL).expect("email").sealed),
                email_verified: true,
                last_address_sealed: Some(
                    keys.address(ADDRESS.parse().expect("ip"))
                        .expect("address")
                        .sealed,
                ),
                last_address_at_unix_ms: Some(1),
            },
        );
        memory.totp.insert(ACCOUNT);
    }

    /// Every audit detail and result, as one text.
    fn audit_text(staffed: &Staffed) -> String {
        lock_store(&staffed.fixture.store)
            .audit
            .iter()
            .map(|entry| format!("{} {} {}", entry.target, entry.detail, entry.result))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn login_bans_are_added_from_a_value_or_a_character_listed_and_removed() {
        let staffed = staffed();
        with_contact(&staffed);
        let typed = json!({ "kind": "address", "value": ADDRESS, "reason": REASON });
        let (status, _) = send(&staffed, post(ADD_LOGIN_BAN_ROUTE, &typed)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(&staffed, post(ADD_LOGIN_BAN_ROUTE, &typed)).await;
        assert_eq!(status, StatusCode::CONFLICT, "one ban per value");
        for kind in ["email", "discord"] {
            let from_character = json!({ "kind": kind, "character": CHARACTER, "reason": REASON });
            let (status, _) = send(&staffed, post(ADD_LOGIN_BAN_ROUTE, &from_character)).await;
            assert_eq!(status, StatusCode::OK, "{kind}");
        }
        let (status, list) = send(&staffed, get(LOGIN_BANS_ROUTE)).await;
        assert_eq!(status, StatusCode::OK);
        let list = json_of(&list);
        let values: Vec<(&str, &str)> = list
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| {
                (
                    row["kind"].as_str().expect("kind"),
                    row["value"].as_str().expect("value"),
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("discord", DISCORD_USER),
                ("email", "nelly@example.org"),
                ("address", ADDRESS)
            ],
            "newest first, opened for staff"
        );
        let keys = test_contact_keys();
        assert_eq!(
            list[2]["key"],
            hex::encode(keys.address_ban_key(ADDRESS.parse().expect("ip")).key)
        );
        let audit = audit_text(&staffed);
        for plain in [ADDRESS, "nelly@example.org", EMAIL, DISCORD_USER] {
            assert!(!audit.contains(plain), "the audit log never holds {plain}");
        }
        let remove = json!({ "kind": "address", "key": list[2]["key"], "reason": REASON });
        let (status, _) = send(&staffed, post(REMOVE_LOGIN_BAN_ROUTE, &remove)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(&staffed, post(REMOVE_LOGIN_BAN_ROUTE, &remove)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(lock(&staffed.staff).login_bans.len(), 2);
        let commands: Vec<String> = lock_store(&staffed.fixture.store)
            .audit
            .iter()
            .map(|entry| entry.command.clone())
            .collect();
        assert!(commands.iter().all(|command| command == LOGIN_BANS.action));
        assert_eq!(commands.len(), 6, "every add and remove is audited");
    }

    #[tokio::test]
    async fn a_bad_login_ban_is_refused() {
        let staffed = staffed();
        for body in [
            json!({ "kind": "address", "value": "not an address", "reason": REASON }),
            json!({ "kind": "discord", "value": "nelly", "reason": REASON }),
            json!({ "kind": "email", "reason": REASON }),
            json!({ "kind": "email", "value": EMAIL, "character": CHARACTER, "reason": REASON }),
            json!({ "kind": "email", "value": EMAIL, "reason": " " }),
        ] {
            let (status, _) = send(&staffed, post(ADD_LOGIN_BAN_ROUTE, &body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        let no_email = json!({ "kind": "email", "character": CHARACTER, "reason": REASON });
        let (status, text) = send(&staffed, post(ADD_LOGIN_BAN_ROUTE, &no_email)).await;
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::NOT_FOUND, "the account has no stored email")
        );
        let bad_key = json!({ "kind": "email", "key": "zz", "reason": REASON });
        let (status, _) = send(&staffed, post(REMOVE_LOGIN_BAN_ROUTE, &bad_key)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(lock(&staffed.staff).login_bans.is_empty());
    }

    #[tokio::test]
    async fn an_admin_reads_the_opened_contact_and_each_read_is_audited() {
        let staffed = staffed();
        with_contact(&staffed);
        let uri = format!("{CONTACT_ROUTE}?character={CHARACTER}");
        let (status, body) = send(&staffed, get(&uri)).await;
        assert_eq!(status, StatusCode::OK);
        let contact = json_of(&body);
        assert_eq!(
            (
                contact["email"].as_str(),
                contact["last_address"].as_str(),
                contact["discord_user_id"].as_str()
            ),
            (Some(EMAIL), Some(ADDRESS), Some(DISCORD_USER))
        );
        let audit = lock_store(&staffed.fixture.store).audit.clone();
        assert_eq!(
            audit
                .iter()
                .map(|entry| (entry.command.as_str(), entry.result.as_str()))
                .collect::<Vec<_>>(),
            [(CONTACT.action, "shown")]
        );
        assert!(!audit_text(&staffed).contains(ADDRESS));
        assert_eq!(
            send_as(&staffed, GAME_MASTER, get(&uri)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(send_as(&staffed, ADMIN, get(&uri)).await, StatusCode::OK);
        assert_eq!(
            send_as(&staffed, MODERATOR, get(LOGIN_BANS_ROUTE)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send_as(&staffed, GAME_MASTER, get(LOGIN_BANS_ROUTE)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn an_admin_clears_an_authenticator_once() {
        let staffed = staffed();
        with_contact(&staffed);
        let clear = json!({ "character": CHARACTER, "reason": REASON });
        assert_eq!(
            send_as(&staffed, GAME_MASTER, post(CLEAR_TOTP_ROUTE, &clear)).await,
            StatusCode::FORBIDDEN
        );
        assert!(lock(&staffed.staff).totp.contains(&ACCOUNT));
        let (status, _) = send(&staffed, post(CLEAR_TOTP_ROUTE, &clear)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(lock(&staffed.staff).totp.is_empty());
        let (status, _) = send(&staffed, post(CLEAR_TOTP_ROUTE, &clear)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            results(&staffed.fixture),
            [
                "refused: rank",
                "authenticator cleared",
                "the account has no authenticator"
            ]
        );
    }
}
