//! The per-server player list: verified Steam players, playtime rankings for
//! the server's games, and playtime events.
//!
//! Who may see it: members of the server (or only managers, per the
//! server's `view_permission`), checked through the Auth Gateway on every
//! request. Starting, ending and deleting events and the CSV export need
//! Manage Server. Nothing here calls Steam: every number is read from the
//! cache the refresh worker keeps (see `services::playtime`).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::AppError;
use crate::services::csrf;
use crate::services::playtime::{self, Board, BoardQuery};
use crate::services::session::verify_session;
use crate::AppState;

const PLAYERS_TEMPLATE: &str = include_str!("../../templates/players.html");

#[derive(Deserialize)]
pub struct PlayersQuery {
    page: Option<i64>,
    per_page: Option<i64>,
    sort: Option<String>,
    order: Option<String>,
    search: Option<String>,
    /// Rank this game's playtime (must be one of the server's games).
    app_id: Option<i64>,
    /// Show this event's standings.
    event_id: Option<i64>,
    /// `1` adds the server's games, events and the viewer's role.
    meta: Option<u8>,
}

fn sort_column(key: &str) -> Option<&'static str> {
    match key {
        "steam_level" => Some("uc.steam_level"),
        "total_games_owned" => Some("uc.total_games_owned"),
        "country_code" => Some("uc.country_code"),
        "fetched_at" => Some("uc.fetched_at"),
        "steam_id" => Some("la.steam_id"),
        "steam_name" => Some("la.steam_name"),
        "linked_at" => Some("la.linked_at"),
        _ => None,
    }
}

pub fn render_players_page(base_url: &str) -> String {
    PLAYERS_TEMPLATE.replace("__BASE_URL__", base_url)
}

pub async fn players_page(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        state.players_html.clone(),
    )
}

async fn auth_gateway_get(
    state: &Arc<AppState>,
    path_and_query: &str,
    session_cookie_value: &str,
) -> Result<Value, AppError> {
    let url = format!("{}{path_and_query}", state.config.auth_gateway_url);

    let outgoing = axum_extra::extract::cookie::Cookie::build((
        "rl_session",
        session_cookie_value.to_string(),
    ))
    .build();
    let cookie_header = outgoing.encoded().to_string();

    let resp = state
        .http
        .get(&url)
        .header(header::COOKIE, cookie_header)
        .send()
        .await
        .map_err(|e| {
            tracing::error!(error = %e, url = %url, "Auth Gateway request failed");
            AppError::Internal(format!("Auth Gateway unreachable: {e}"))
        })?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(AppError::UnauthorizedWith(
            "Session rejected by Auth Gateway. Please re-login.".into(),
        ));
    }
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!(
            "Auth Gateway returned {status}: {body_text}"
        )));
    }

    resp.json::<Value>()
        .await
        .map_err(|e| AppError::Internal(format!("Auth Gateway parse error: {e}")))
}

async fn fetch_guild_permission(
    state: &Arc<AppState>,
    guild_id: &str,
    session_cookie_value: &str,
) -> Result<(bool, bool), AppError> {
    let path = format!(
        "/auth/guild_permission?guild_id={}",
        urlencoding::encode(guild_id)
    );
    let body = auth_gateway_get(state, &path, session_cookie_value).await?;

    let is_member = body
        .get("is_member")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let is_manager = body
        .get("is_manager")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Ok((is_member, is_manager))
}

struct GuildMembers {
    ids: Vec<String>,
    /// Discord usernames the gateway knows, by Discord id.
    usernames: HashMap<String, String>,
    guild_name: Option<String>,
}

async fn fetch_guild_members(
    state: &Arc<AppState>,
    guild_id: &str,
    session_cookie_value: &str,
) -> Result<GuildMembers, AppError> {
    let path = format!(
        "/auth/guild_members?guild_id={}&plugin=steam-player-role",
        urlencoding::encode(guild_id)
    );
    let body = auth_gateway_get(state, &path, session_cookie_value).await?;

    let ids: Vec<String> = body
        .get("discord_ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let usernames: HashMap<String, String> = body
        .get("usernames")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    let guild_name = body
        .get("guild_name")
        .and_then(|v| v.as_str())
        .map(String::from);

    Ok(GuildMembers {
        ids,
        usernames,
        guild_name,
    })
}

/// Who is looking at a server's player list, after every access check.
struct Viewer {
    discord_id: String,
    is_manager: bool,
    members: GuildMembers,
}

/// Session → the server has a player list → the caller is a member (and a
/// manager, when the list is managers-only). Every player-list route starts
/// here, so the reads and the manager actions share one set of checks.
async fn load_viewer(
    state: &Arc<AppState>,
    jar: &CookieJar,
    guild_id: &str,
) -> Result<Viewer, AppError> {
    let session_cookie = jar.get("rl_session").ok_or_else(|| {
        AppError::UnauthorizedWith("No session cookie found. Please log in.".into())
    })?;
    let cookie_value = session_cookie.value();

    let (discord_id, _) =
        verify_session(cookie_value, &state.config.session_secret).ok_or_else(|| {
            AppError::UnauthorizedWith("Session verification failed. Please re-login.".into())
        })?;

    let guild_row: Option<(bool, String)> = sqlx::query_as(
        "SELECT \
           EXISTS(SELECT 1 FROM role_links WHERE guild_id = $1) AS has_link, \
           COALESCE( \
             (SELECT view_permission FROM guild_settings WHERE guild_id = $1), \
             'members' \
           ) AS view_permission",
    )
    .bind(guild_id)
    .fetch_optional(&state.pool)
    .await?;

    let (has_link, view_permission) = guild_row.unwrap_or((false, "members".to_string()));
    if !has_link {
        return Err(AppError::NotFound(
            "No player list is configured for this server.".into(),
        ));
    }
    let members_allowed = view_permission == "members";

    let (_, is_manager) = fetch_guild_permission(state, guild_id, cookie_value).await?;
    let members = fetch_guild_members(state, guild_id, cookie_value).await?;

    if members.ids.is_empty() {
        return Err(AppError::Forbidden(
            "You must be a member of this server to view its player list.".into(),
        ));
    }

    if !members_allowed && !is_manager {
        return Err(AppError::Forbidden(
            "Only server managers can view this player list.".into(),
        ));
    }

    Ok(Viewer {
        discord_id,
        is_manager,
        members,
    })
}

fn require_manager_viewer(viewer: &Viewer) -> Result<(), AppError> {
    if viewer.is_manager {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "You need Manage Server to do this.".into(),
        ))
    }
}

/// The board a request asks for, checked against this server: an event must
/// be one of its events, a game one of the games its role links use.
async fn resolve_board(
    state: &Arc<AppState>,
    guild_id: &str,
    app_id: Option<i64>,
    event_id: Option<i64>,
) -> Result<Option<(Board, Option<playtime::EventInfo>)>, AppError> {
    if let Some(event_id) = event_id {
        let event = playtime::get_event(&state.pool, guild_id, event_id)
            .await?
            .ok_or_else(|| AppError::NotFound("That event doesn't exist in this server.".into()))?;
        return Ok(Some((
            Board::Event {
                event_id,
                guild_id: guild_id.to_string(),
            },
            Some(event),
        )));
    }
    if let Some(app_id) = app_id {
        let games = playtime::guild_app_ids(&state.pool, guild_id).await?;
        if !games.contains(&app_id) {
            return Err(AppError::NotFound(
                "This server's roles don't use that game, so it has no playtime ranking.".into(),
            ));
        }
        return Ok(Some((Board::Game { app_id }, None)));
    }
    Ok(None)
}

/// The server's games (with names) and events, for the page's tabs.
async fn page_meta(
    state: &Arc<AppState>,
    guild_id: &str,
    viewer: &Viewer,
) -> Result<Value, AppError> {
    let app_ids = playtime::guild_app_ids(&state.pool, guild_id).await?;
    let events = playtime::list_events(&state.pool, guild_id).await?;
    let mut names = playtime::game_names(&state.pool, &app_ids, &viewer.members.ids).await?;
    for e in &events {
        if let Some(n) = &e.app_name {
            names.entry(e.app_id).or_insert_with(|| n.clone());
        }
    }
    let games: Vec<Value> = app_ids
        .iter()
        .map(|id| json!({ "app_id": id, "name": names.get(id) }))
        .collect();
    Ok(json!({
        "games": games,
        "events": events,
        "is_manager": viewer.is_manager,
        "max_event_days": playtime::MAX_EVENT_DAYS,
    }))
}

pub async fn players_data(
    State(state): State<Arc<AppState>>,
    Path(guild_id): Path<String>,
    jar: CookieJar,
    Query(query): Query<PlayersQuery>,
) -> Result<Json<Value>, AppError> {
    let viewer = load_viewer(&state, &jar, &guild_id).await?;

    let page = query.page.unwrap_or(1).max(1);
    let per_page = query.per_page.unwrap_or(20).clamp(1, 100);
    let offset = (page - 1) * per_page;
    let desc = !matches!(query.order.as_deref(), Some("asc"));
    let search = query.search.as_deref().unwrap_or("").trim().to_string();

    let meta = if query.meta == Some(1) {
        Some(page_meta(&state, &guild_id, &viewer).await?)
    } else {
        None
    };

    if let Some((board, event)) =
        resolve_board(&state, &guild_id, query.app_id, query.event_id).await?
    {
        let (rows, total) = playtime::board_rows(
            &state.pool,
            &BoardQuery {
                board: &board,
                member_ids: &viewer.members.ids,
                usernames: &viewer.members.usernames,
                search: &search,
                sort: query.sort.as_deref(),
                desc,
                limit: Some(per_page),
                offset,
            },
        )
        .await?;
        let (view, app_id) = match (&board, &event) {
            (Board::Event { .. }, Some(e)) => ("event", e.app_id),
            (Board::Game { app_id }, _) => ("game", *app_id),
            (Board::Event { .. }, None) => ("event", 0),
        };
        return Ok(Json(json!({
            "view": view,
            "app_id": app_id,
            "event": event,
            "rows": rows,
            "total": total,
            "page": page,
            "per_page": per_page,
            "guild_name": viewer.members.guild_name,
            "meta": meta,
        })));
    }

    let order_col = query
        .sort
        .as_deref()
        .and_then(sort_column)
        .unwrap_or("uc.steam_level");
    let order_dir = if desc { "DESC" } else { "ASC" };

    let has_search = !search.is_empty();
    let search_pattern = format!("%{search}%");

    let sql = format!(
        "SELECT la.steam_id, \
                la.steam_name, \
                la.discord_id, \
                uc.steam_level, \
                uc.total_games_owned, \
                uc.country_code, \
                uc.fetched_at, \
                COUNT(*) OVER() AS total_count \
         FROM linked_accounts la \
         JOIN user_cache uc ON uc.steam_id = la.steam_id \
         WHERE la.discord_id = ANY($1) {search_clause} \
         ORDER BY {order_col} {order_dir} NULLS LAST \
         LIMIT $2 OFFSET $3",
        search_clause = if has_search {
            "AND (la.steam_name ILIKE $4 \
             OR la.steam_id ILIKE $4 \
             OR la.discord_id ILIKE $4)"
        } else {
            ""
        },
        order_col = order_col,
        order_dir = order_dir,
    );

    use sqlx::Row;
    let rows = if has_search {
        sqlx::query(&sql)
            .bind(&viewer.members.ids)
            .bind(per_page)
            .bind(offset)
            .bind(&search_pattern)
            .fetch_all(&state.pool)
            .await?
    } else {
        sqlx::query(&sql)
            .bind(&viewer.members.ids)
            .bind(per_page)
            .bind(offset)
            .fetch_all(&state.pool)
            .await?
    };

    let total: i64 = rows.first().map(|r| r.get("total_count")).unwrap_or(0);

    let players: Vec<Value> = rows
        .iter()
        .map(|r| {
            let fetched_at: DateTime<Utc> = r.get("fetched_at");
            json!({
                "steam_id": r.get::<String, _>("steam_id"),
                "steam_name": r.get::<Option<String>, _>("steam_name"),
                "discord_id": r.get::<String, _>("discord_id"),
                "steam_level": r.get::<i32, _>("steam_level"),
                "total_games_owned": r.get::<i32, _>("total_games_owned"),
                "country_code": r.get::<String, _>("country_code"),
                "fetched_at": fetched_at,
            })
        })
        .collect();

    Ok(Json(json!({
        "view": "players",
        "players": players,
        "total": total,
        "page": page,
        "per_page": per_page,
        "guild_name": viewer.members.guild_name,
        "meta": meta,
    })))
}

// ── Manager actions ────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct StartEventBody {
    pub app_id: i64,
    /// Planned end (RFC 3339). Absent or null: until a manager ends it.
    #[serde(default)]
    pub ends_at: Option<DateTime<Utc>>,
}

/// `POST /players/{guild_id}/events` — start an event on one of the
/// server's games. Baselines every linked member from the cache.
pub async fn start_event(
    State(state): State<Arc<AppState>>,
    Path(guild_id): Path<String>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<StartEventBody>,
) -> Result<Json<Value>, AppError> {
    csrf::verify_origin(&headers, &state.allowed_origins)?;
    let viewer = load_viewer(&state, &jar, &guild_id).await?;
    require_manager_viewer(&viewer)?;

    let games = playtime::guild_app_ids(&state.pool, &guild_id).await?;
    if !games.contains(&body.app_id) {
        return Err(AppError::BadRequest(
            "Pick one of the games this server's roles use.".into(),
        ));
    }
    let ends_at = playtime::validate_ends_at(body.ends_at, Utc::now())?;
    let names = playtime::game_names(&state.pool, &[body.app_id], &viewer.members.ids).await?;

    let event_id = playtime::start_event(
        &state.pool,
        &guild_id,
        body.app_id,
        names.get(&body.app_id).map(String::as_str),
        ends_at,
        &viewer.discord_id,
        &viewer.members.ids,
    )
    .await?;

    tracing::info!(
        guild_id,
        event_id,
        app_id = body.app_id,
        "Playtime event started"
    );
    Ok(Json(json!({ "success": true, "event_id": event_id })))
}

/// `POST /players/{guild_id}/events/{event_id}/end` — end now and freeze the
/// standings.
pub async fn end_event(
    State(state): State<Arc<AppState>>,
    Path((guild_id, event_id)): Path<(String, i64)>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    csrf::verify_origin(&headers, &state.allowed_origins)?;
    let viewer = load_viewer(&state, &jar, &guild_id).await?;
    require_manager_viewer(&viewer)?;

    if !playtime::end_event(
        &state.pool,
        event_id,
        Some(guild_id.as_str()),
        Some(viewer.discord_id.as_str()),
    )
    .await?
    {
        return Err(AppError::Conflict(
            "That event isn't running any more. Reload to see its results.".into(),
        ));
    }
    tracing::info!(guild_id, event_id, "Playtime event ended by a manager");
    Ok(Json(json!({ "success": true })))
}

/// `DELETE /players/{guild_id}/events/{event_id}` — remove an event and its
/// standings (running or ended).
pub async fn delete_event(
    State(state): State<Arc<AppState>>,
    Path((guild_id, event_id)): Path<(String, i64)>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    csrf::verify_origin(&headers, &state.allowed_origins)?;
    let viewer = load_viewer(&state, &jar, &guild_id).await?;
    require_manager_viewer(&viewer)?;

    if !playtime::delete_event(&state.pool, &guild_id, event_id).await? {
        return Err(AppError::NotFound(
            "That event doesn't exist in this server.".into(),
        ));
    }
    tracing::info!(guild_id, event_id, "Playtime event deleted");
    Ok(Json(json!({ "success": true })))
}

#[derive(Deserialize)]
pub struct ExportQuery {
    app_id: Option<i64>,
    event_id: Option<i64>,
}

/// `GET /players/{guild_id}/export.csv?app_id=…|event_id=…` — the whole
/// board as CSV, for managers.
pub async fn export_csv(
    State(state): State<Arc<AppState>>,
    Path(guild_id): Path<String>,
    jar: CookieJar,
    Query(query): Query<ExportQuery>,
) -> Result<Response, AppError> {
    let viewer = load_viewer(&state, &jar, &guild_id).await?;
    require_manager_viewer(&viewer)?;

    let Some((board, _)) = resolve_board(&state, &guild_id, query.app_id, query.event_id).await?
    else {
        return Err(AppError::BadRequest(
            "Choose a game or an event to export.".into(),
        ));
    };

    let (rows, _) = playtime::board_rows(
        &state.pool,
        &BoardQuery {
            board: &board,
            member_ids: &viewer.members.ids,
            usernames: &viewer.members.usernames,
            search: "",
            sort: None,
            desc: true,
            limit: None,
            offset: 0,
        },
    )
    .await?;

    let today = Utc::now().format("%Y-%m-%d");
    let filename = match &board {
        Board::Event { event_id, .. } => format!("playtime-event-{event_id}-{today}.csv"),
        Board::Game { app_id } => format!("playtime-{app_id}-{today}.csv"),
    };

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        playtime::board_csv(&board, &rows),
    )
        .into_response())
}
