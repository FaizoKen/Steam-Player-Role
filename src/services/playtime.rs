//! Playtime leaderboards and playtime events for the player list.
//!
//! Every number here comes from the playtime the refresh worker already
//! stores in `user_cache.owned_games` (minutes, from GetOwnedGames). Nothing
//! in this module calls Steam: a leaderboard view, a CSV export, starting or
//! ending an event all cost SQL only.
//!
//! **Which games.** A server can rank the games its own role links condition
//! on with library data (owns the game, total playtime, recent playtime).
//! Those conditions are what make the refresh worker fetch libraries at all,
//! so the data is guaranteed to be there; and members only ever see hours
//! for games their server chose, never their whole library.
//!
//! **Events.** Steam reports lifetime playtime only, so an event records each
//! participant's lifetime minutes once (the baseline) and ranks
//! "latest reading - baseline". Members present at the start are baselined
//! from their latest reading; anyone who links Steam, joins the server or
//! makes their library public later is baselined from their first reading
//! taken after the start (pulled forward once by [`enroll_late_members`]), so
//! hours played before the event never count. Ending an event freezes every
//! participant's latest reading.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::error::AppError;
use crate::models::condition::{Condition, ConditionField};
use crate::services::auth_gateway;
use crate::AppState;

/// Longest an event may run. An event without an end date stops on its own
/// after this long, so a forgotten one can't keep its participants on the
/// base refresh cadence forever.
pub const MAX_EVENT_DAYS: i64 = 90;

/// Events kept per server. Starting one drops the oldest ended events past
/// this count.
pub const KEEP_EVENTS: i64 = 20;

/// Shortest planned event, so a mistyped end time doesn't end it at once.
const MIN_EVENT_MINUTES: i64 = 10;

// ── Which games a server can rank ──────────────────────────────────────────

/// App ids the given conditions read library data for, in first-seen order,
/// without duplicates. Achievement conditions are left out: they don't make
/// the refresh worker fetch libraries, so their playtime may not be stored.
pub fn library_app_ids(conditions: &[Condition]) -> Vec<i64> {
    let mut out = Vec::new();
    for c in conditions {
        let reads_library = matches!(
            c.field,
            ConditionField::OwnsGame
                | ConditionField::GamePlaytime
                | ConditionField::RecentPlaytime
        );
        if !reads_library {
            continue;
        }
        let Some(id) = c.app_id.as_deref().and_then(parse_app_id) else {
            continue;
        };
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// A Steam App ID, from the text a role link stores (positive integer).
pub fn parse_app_id(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().filter(|id| *id > 0)
}

/// The games this server's role links rank, in role-link order.
pub async fn guild_app_ids(pool: &PgPool, guild_id: &str) -> Result<Vec<i64>, AppError> {
    let rows: Vec<sqlx::types::Json<Vec<Condition>>> =
        sqlx::query_scalar("SELECT conditions FROM role_links WHERE guild_id = $1 ORDER BY id")
            .bind(guild_id)
            .fetch_all(pool)
            .await?;
    let all: Vec<Condition> = rows.into_iter().flat_map(|r| r.0).collect();
    Ok(library_app_ids(&all))
}

/// Display names for `app_ids`, read from any of the given members'
/// libraries (GetOwnedGames returns names). A game none of them owns has no
/// name here; callers fall back to an event's stored name, then the id.
/// Entries without a name (built from a publisher key's playtime answer) are
/// skipped, so one nameless entry can't hide the name another member has.
pub const GAME_NAMES_SQL: &str = r#"
SELECT a.app_id,
       (SELECT jsonb_path_query_first(uc.owned_games, '$[*] ? (@.appid == $a).name',
                                      jsonb_build_object('a', a.app_id)) #>> '{}'
          FROM linked_accounts la
          JOIN user_cache uc ON uc.steam_id = la.steam_id
         WHERE la.discord_id = ANY($2)
           AND jsonb_path_exists(uc.owned_games, '$[*] ? (@.appid == $a && @.name.type() == "string")',
                                 jsonb_build_object('a', a.app_id))
         LIMIT 1) AS name
  FROM unnest($1::bigint[]) AS a(app_id)
"#;

pub async fn game_names(
    pool: &PgPool,
    app_ids: &[i64],
    member_ids: &[String],
) -> Result<HashMap<i64, String>, AppError> {
    if app_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(GAME_NAMES_SQL)
        .bind(app_ids)
        .bind(member_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, name)| name.filter(|n| !n.trim().is_empty()).map(|n| (id, n)))
        .collect())
}

// ── Events ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct EventInfo {
    pub id: i64,
    pub app_id: i64,
    pub app_name: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ends_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub running: bool,
}

type EventTuple = (
    i64,
    i64,
    Option<String>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

fn event_from(t: EventTuple) -> EventInfo {
    let (id, app_id, app_name, started_at, ends_at, ended_at) = t;
    EventInfo {
        id,
        app_id,
        app_name,
        started_at,
        ends_at,
        ended_at,
        running: ended_at.is_none(),
    }
}

/// This server's events, newest first.
pub async fn list_events(pool: &PgPool, guild_id: &str) -> Result<Vec<EventInfo>, AppError> {
    let rows: Vec<EventTuple> = sqlx::query_as(
        "SELECT id, app_id, app_name, started_at, ends_at, ended_at \
         FROM playtime_events WHERE guild_id = $1 \
         ORDER BY started_at DESC, id DESC LIMIT $2",
    )
    .bind(guild_id)
    .bind(KEEP_EVENTS)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(event_from).collect())
}

pub async fn get_event(
    pool: &PgPool,
    guild_id: &str,
    event_id: i64,
) -> Result<Option<EventInfo>, AppError> {
    let row: Option<EventTuple> = sqlx::query_as(
        "SELECT id, app_id, app_name, started_at, ends_at, ended_at \
         FROM playtime_events WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_id)
    .bind(event_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(event_from))
}

/// Check a planned end time: in the future (by at least
/// [`MIN_EVENT_MINUTES`]) and within [`MAX_EVENT_DAYS`] of `now`.
pub fn validate_ends_at(
    ends_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, AppError> {
    let Some(t) = ends_at else { return Ok(None) };
    if t < now + Duration::minutes(MIN_EVENT_MINUTES) {
        return Err(AppError::BadRequest(format!(
            "The end time must be at least {MIN_EVENT_MINUTES} minutes from now."
        )));
    }
    if t > now + Duration::days(MAX_EVENT_DAYS) {
        return Err(AppError::BadRequest(format!(
            "An event can run for at most {MAX_EVENT_DAYS} days."
        )));
    }
    Ok(Some(t))
}

/// Baselines for an event's participants: each member's lifetime minutes on
/// the event's game at their latest reading. Only members whose library is
/// visible and has been read at least once (`data_hash <> ''`; a fresh link's
/// placeholder row reads as an empty library and would count a whole
/// lifetime as event hours). With `$3 = false` (late enrolment) the reading
/// must also be from after the start, so hours played before it never count.
///
/// A game hidden from libraries (a playtest: not in `library_seen_apps`) is
/// only known from recently-played lists, so a member without an entry for it
/// hasn't been seen playing yet — that is not zero hours, and baselining them
/// at 0 would count their whole lifetime once they show up. They wait for a
/// first entry instead.
///
/// Binds: `$1` event id, `$2` member Discord ids, `$3` at start.
pub const ENROL_SQL: &str = r#"
INSERT INTO playtime_event_entries (event_id, steam_id, start_minutes, start_at)
SELECT e.id, la.steam_id,
       COALESCE((jsonb_path_query_first(uc.owned_games, '$[*] ? (@.appid == $a).playtime_forever',
                                        jsonb_build_object('a', e.app_id)) #>> '{}')::bigint, 0),
       uc.fetched_at
  FROM playtime_events e
  JOIN linked_accounts la ON la.discord_id = ANY($2)
  JOIN user_cache uc ON uc.steam_id = la.steam_id
 WHERE e.id = $1 AND e.ended_at IS NULL
   AND uc.data_hash <> '' AND uc.library_visible
   AND ($3 OR uc.fetched_at >= e.started_at)
   AND (EXISTS (SELECT 1 FROM library_seen_apps s WHERE s.app_id = e.app_id)
        OR jsonb_path_exists(uc.owned_games, '$[*] ? (@.appid == $a)',
                             jsonb_build_object('a', e.app_id)))
ON CONFLICT DO NOTHING
"#;

/// Members of a running event who have no baseline because their latest
/// reading predates the start (library hidden then, or not in the server
/// yet): re-check them now instead of at their stretched cadence. Each is
/// pulled at most once per event — after the re-check their reading is from
/// after the start — and never while their refreshes are backing off.
///
/// Binds: `$1` event id, `$2` member Discord ids.
pub const PULL_FORWARD_SQL: &str = r#"
UPDATE user_cache uc SET next_fetch_at = now()
  FROM playtime_events e, linked_accounts la
 WHERE e.id = $1 AND e.ended_at IS NULL
   AND la.discord_id = ANY($2) AND uc.steam_id = la.steam_id
   AND uc.fetched_at < e.started_at
   AND uc.next_fetch_at > now()
   AND uc.fetch_failures = 0
   AND NOT EXISTS (SELECT 1 FROM playtime_event_entries pe
                    WHERE pe.event_id = e.id AND pe.steam_id = uc.steam_id)
"#;

/// Freeze every participant's latest reading. A library hidden at the end
/// leaves `end_minutes` NULL: there is no reading to count.
///
/// Binds: `$1` event id.
pub const FREEZE_SQL: &str = r#"
UPDATE playtime_event_entries pe SET
       end_minutes = CASE WHEN uc.library_visible THEN
           COALESCE((jsonb_path_query_first(uc.owned_games, '$[*] ? (@.appid == $a).playtime_forever',
                                            jsonb_build_object('a', e.app_id)) #>> '{}')::bigint, 0)
       END,
       end_at = uc.fetched_at
  FROM playtime_events e, user_cache uc
 WHERE pe.event_id = $1 AND e.id = pe.event_id AND uc.steam_id = pe.steam_id
"#;

/// Start an event on `app_id` and baseline the given members. Fails with a
/// conflict when the server already has a running event.
pub async fn start_event(
    pool: &PgPool,
    guild_id: &str,
    app_id: i64,
    app_name: Option<&str>,
    ends_at: Option<DateTime<Utc>>,
    started_by: &str,
    member_ids: &[String],
) -> Result<i64, AppError> {
    let mut tx = pool.begin().await?;

    let id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO playtime_events (guild_id, app_id, app_name, started_by, ends_at) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (guild_id) WHERE ended_at IS NULL DO NOTHING \
         RETURNING id",
    )
    .bind(guild_id)
    .bind(app_id)
    .bind(app_name)
    .bind(started_by)
    .bind(ends_at)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = id else {
        return Err(AppError::Conflict(
            "An event is already running in this server. End it before starting another.".into(),
        ));
    };

    sqlx::query(ENROL_SQL)
        .bind(id)
        .bind(member_ids)
        .bind(true)
        .execute(&mut *tx)
        .await?;

    // Keep the newest KEEP_EVENTS; only ended events are ever dropped.
    sqlx::query(
        "DELETE FROM playtime_events WHERE guild_id = $1 AND ended_at IS NOT NULL \
         AND id NOT IN (SELECT id FROM playtime_events WHERE guild_id = $1 \
                        ORDER BY started_at DESC, id DESC LIMIT $2)",
    )
    .bind(guild_id)
    .bind(KEEP_EVENTS)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // Members without a baseline yet (hidden library, never read) are
    // re-checked once now rather than at their own cadence.
    sqlx::query(PULL_FORWARD_SQL)
        .bind(id)
        .bind(member_ids)
        .execute(pool)
        .await?;

    Ok(id)
}

/// End a running event and freeze its standings. `guild_id` scopes a
/// manager's request; the scheduler passes `None`. Returns false when the
/// event was not running (already ended, or not this server's).
pub async fn end_event(
    pool: &PgPool,
    event_id: i64,
    guild_id: Option<&str>,
    ended_by: Option<&str>,
) -> Result<bool, AppError> {
    let mut tx = pool.begin().await?;
    let ended: Option<i64> = sqlx::query_scalar(
        "UPDATE playtime_events SET ended_at = now(), ended_by = $3 \
         WHERE id = $1 AND ended_at IS NULL AND ($2::text IS NULL OR guild_id = $2) \
         RETURNING id",
    )
    .bind(event_id)
    .bind(guild_id)
    .bind(ended_by)
    .fetch_optional(&mut *tx)
    .await?;
    if ended.is_none() {
        return Ok(false);
    }
    sqlx::query(FREEZE_SQL)
        .bind(event_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Delete an event and its standings. Returns false when it isn't this
/// server's.
pub async fn delete_event(pool: &PgPool, guild_id: &str, event_id: i64) -> Result<bool, AppError> {
    let res = sqlx::query("DELETE FROM playtime_events WHERE guild_id = $1 AND id = $2")
        .bind(guild_id)
        .bind(event_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

// ── Scheduler ──────────────────────────────────────────────────────────────

/// How often the scheduler checks for events due to end.
const TICK_SECS: u64 = 60;
/// Late enrolment runs every this many ticks (one gateway call per running
/// event each time).
const ENROL_EVERY_TICKS: u64 = 5;

/// Ends events on schedule and enrols late members. Costs one indexed query a
/// minute, plus one gateway call and two statements per *running* event every
/// five minutes — nothing at all while no event runs.
pub async fn run(state: std::sync::Arc<AppState>) {
    let mut tick: u64 = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;
        if let Err(e) = end_due_events(&state.pool).await {
            tracing::error!("Playtime events: ending due events failed: {e}");
        }
        if tick % ENROL_EVERY_TICKS == 0 {
            if let Err(e) = enroll_late_members(&state).await {
                tracing::error!("Playtime events: late enrolment failed: {e}");
            }
        }
        tick = tick.wrapping_add(1);
    }
}

async fn end_due_events(pool: &PgPool) -> Result<(), AppError> {
    let due: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM playtime_events WHERE ended_at IS NULL \
         AND (ends_at <= now() OR (ends_at IS NULL AND started_at <= now() - make_interval(days => $1)))",
    )
    .bind(MAX_EVENT_DAYS as i32)
    .fetch_all(pool)
    .await?;
    for id in due {
        if end_event(pool, id, None, None).await? {
            tracing::info!(event_id = id, "Playtime event ended on schedule");
        }
    }
    Ok(())
}

/// Baseline members who had no usable reading when their event started.
pub async fn enroll_late_members(state: &AppState) -> Result<(), AppError> {
    let running: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, guild_id FROM playtime_events WHERE ended_at IS NULL")
            .fetch_all(&state.pool)
            .await?;
    for (event_id, guild_id) in running {
        let members = match auth_gateway::fetch_guild_member_ids(
            &state.http,
            &state.config.auth_gateway_url,
            &state.config.internal_api_key,
            &guild_id,
        )
        .await
        {
            Ok(m) => m,
            Err(e) => {
                // Next sweep tries again; nobody's baseline is lost meanwhile,
                // late members just start counting a few minutes later.
                tracing::warn!(
                    event_id,
                    guild_id,
                    "Playtime events: member list unavailable: {e}"
                );
                continue;
            }
        };
        if members.is_empty() {
            continue;
        }
        let enrolled = sqlx::query(ENROL_SQL)
            .bind(event_id)
            .bind(&members)
            .bind(false)
            .execute(&state.pool)
            .await?
            .rows_affected();
        let pulled = sqlx::query(PULL_FORWARD_SQL)
            .bind(event_id)
            .bind(&members)
            .execute(&state.pool)
            .await?
            .rows_affected();
        if enrolled > 0 || pulled > 0 {
            tracing::info!(event_id, enrolled, pulled, "Playtime event: late members");
        }
    }
    Ok(())
}

// ── Leaderboards ───────────────────────────────────────────────────────────

/// What a leaderboard ranks.
pub enum Board {
    /// Every linked member who owns the game (or whose library is hidden),
    /// ranked by lifetime hours.
    Game { app_id: i64 },
    /// Hours since the event's start; frozen once it has ended.
    Event { event_id: i64, guild_id: String },
}

/// Sort keys a leaderboard accepts, mapped to columns of the `ranked` CTE.
fn board_sort_column(board: &Board, key: &str) -> Option<&'static str> {
    match (board, key) {
        (_, "total") => Some("total_min"),
        (Board::Game { .. }, "recent") => Some("recent_min"),
        (Board::Event { .. }, "event") => Some("event_min"),
        (_, "steam_name") => Some("steam_name"),
        (_, "fetched_at") => Some("fetched_at"),
        _ => None,
    }
}

fn board_default_sort(board: &Board) -> &'static str {
    match board {
        Board::Game { .. } => "total_min",
        Board::Event { .. } => "event_min",
    }
}

/// Lifetime / last-two-weeks hours for one game. Binds: `$1` member ids,
/// `$2` app id. Rows: owners of the game plus members whose library is
/// hidden (listed so organisers can see who can't be counted).
///
/// `base` is MATERIALIZED in both boards on purpose: inlined, Postgres pushes
/// the "owns this game" JSON filter down into its scan of `user_cache`, which
/// reads every user's library in the plugin instead of only this server's
/// members.
pub const GAME_BOARD_CTE: &str = r#"
WITH base AS MATERIALIZED (
    SELECT la.steam_id, la.steam_name, la.discord_id, uc.fetched_at, uc.library_visible,
           jsonb_path_query_first(uc.owned_games, '$[*] ? (@.appid == $a)',
                                  jsonb_build_object('a', $2::bigint)) AS g
      FROM linked_accounts la
      JOIN user_cache uc ON uc.steam_id = la.steam_id
     WHERE la.discord_id = ANY($1) AND uc.data_hash <> ''
),
scored AS (
    SELECT steam_id, steam_name, discord_id, fetched_at,
           CASE WHEN library_visible THEN COALESCE((g ->> 'playtime_forever')::bigint, 0) END AS total_min,
           CASE WHEN library_visible THEN COALESCE((g ->> 'playtime_2weeks')::bigint, 0) END AS recent_min,
           NULL::bigint AS event_min,
           CASE WHEN library_visible THEN 'counting' ELSE 'private' END AS status,
           NULL::timestamptz AS start_at,
           NULL::timestamptz AS end_at
      FROM base
     WHERE g IS NOT NULL OR NOT library_visible
)"#;

/// Hours since an event's start. Binds: `$1` member ids, `$2` event id,
/// `$7` guild id. A running event lists every linked member (those without a
/// baseline yet as `waiting` or `private`); an ended one lists its
/// participants with their frozen hours.
///
/// Status: `counting` (running, has baseline), `final` (ended, has both
/// readings), `waiting` (no baseline yet: counts from their next Steam
/// check), `private` (library hidden, so hours can't be read).
pub const EVENT_BOARD_CTE: &str = r#"
WITH ev AS (
    SELECT id, app_id, (ended_at IS NOT NULL) AS ended
      FROM playtime_events WHERE id = $2 AND guild_id = $7
),
base AS MATERIALIZED (
    SELECT la.steam_id, la.steam_name, la.discord_id, uc.fetched_at, uc.library_visible,
           (uc.data_hash <> '') AS fetched, ev.ended,
           jsonb_path_query_first(uc.owned_games, '$[*] ? (@.appid == $a)',
                                  jsonb_build_object('a', ev.app_id)) AS g,
           pe.start_minutes, pe.start_at, pe.end_minutes, pe.end_at
      FROM ev
      JOIN linked_accounts la ON la.discord_id = ANY($1)
      JOIN user_cache uc ON uc.steam_id = la.steam_id
      LEFT JOIN playtime_event_entries pe ON pe.event_id = ev.id AND pe.steam_id = la.steam_id
     WHERE NOT ev.ended OR pe.steam_id IS NOT NULL
),
scored AS (
    SELECT steam_id, steam_name, discord_id, fetched_at,
           CASE WHEN library_visible AND fetched THEN COALESCE((g ->> 'playtime_forever')::bigint, 0) END AS total_min,
           CASE WHEN library_visible AND fetched THEN COALESCE((g ->> 'playtime_2weeks')::bigint, 0) END AS recent_min,
           CASE
               WHEN start_minutes IS NULL THEN NULL
               WHEN ended THEN
                   CASE WHEN end_minutes IS NULL THEN NULL
                        ELSE GREATEST(end_minutes - start_minutes, 0) END
               WHEN NOT library_visible THEN NULL
               ELSE GREATEST(COALESCE((g ->> 'playtime_forever')::bigint, 0) - start_minutes, 0)
           END AS event_min,
           CASE
               WHEN start_minutes IS NULL THEN
                   CASE WHEN fetched AND NOT library_visible THEN 'private' ELSE 'waiting' END
               WHEN ended THEN CASE WHEN end_minutes IS NULL THEN 'private' ELSE 'final' END
               WHEN NOT library_visible THEN 'private'
               ELSE 'counting'
           END AS status,
           start_at,
           CASE WHEN ended THEN end_at ELSE fetched_at END AS end_at
      FROM base
)"#;

/// Ranking, search and paging shared by both boards. `{metric}` is the
/// ranked column, `{order}` the chosen sort. Binds: `$3` search text
/// (already LIKE-escaped; '' = all), `$4` Discord ids whose username matched
/// the search, `$5` limit (NULL = all), `$6` offset.
///
/// Rank is computed before the search filter, so a searched row keeps its
/// real place. Only positive hours get a rank.
pub const BOARD_TAIL: &str = r#",
ranked AS (
    SELECT s.*,
           CASE WHEN s.{metric} > 0 THEN RANK() OVER (ORDER BY s.{metric} DESC NULLS LAST) END AS rank
      FROM scored s
)
SELECT steam_id, steam_name, discord_id, fetched_at, total_min, recent_min, event_min,
       status, start_at, end_at, rank, COUNT(*) OVER () AS total_count
  FROM ranked
 WHERE $3 = ''
    OR steam_name ILIKE '%' || $3 || '%'
    OR steam_id ILIKE '%' || $3 || '%'
    OR discord_id ILIKE '%' || $3 || '%'
    OR discord_id = ANY($4)
 ORDER BY {order}, steam_name ASC NULLS LAST, steam_id ASC
 LIMIT $5 OFFSET $6"#;

/// Full SQL for a board with the given sort.
pub fn board_sql(board: &Board, sort: Option<&str>, desc: bool) -> String {
    let (cte, metric) = match board {
        Board::Game { .. } => (GAME_BOARD_CTE, "total_min"),
        Board::Event { .. } => (EVENT_BOARD_CTE, "event_min"),
    };
    let col = sort
        .and_then(|k| board_sort_column(board, k))
        .unwrap_or_else(|| board_default_sort(board));
    let dir = if desc { "DESC" } else { "ASC" };
    let order = format!("{col} {dir} NULLS LAST");
    format!(
        "{cte}{}",
        BOARD_TAIL
            .replace("{metric}", metric)
            .replace("{order}", &order)
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct BoardRow {
    pub rank: Option<i64>,
    pub steam_id: String,
    pub steam_name: Option<String>,
    pub discord_id: String,
    pub discord_name: Option<String>,
    pub total_minutes: Option<i64>,
    pub recent_minutes: Option<i64>,
    pub event_minutes: Option<i64>,
    pub status: String,
    pub fetched_at: DateTime<Utc>,
    /// Event boards: when the baseline reading was taken.
    pub start_at: Option<DateTime<Utc>>,
    /// Event boards: the reading the hours run to (frozen once ended).
    pub end_at: Option<DateTime<Utc>>,
}

pub struct BoardQuery<'a> {
    pub board: &'a Board,
    pub member_ids: &'a [String],
    pub usernames: &'a HashMap<String, String>,
    pub search: &'a str,
    pub sort: Option<&'a str>,
    pub desc: bool,
    /// None = every row (CSV export).
    pub limit: Option<i64>,
    pub offset: i64,
}

/// LIKE-escape a search term (backslash is Postgres' default LIKE escape).
pub fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Run a board query. Returns the page of rows and the total row count.
pub async fn board_rows(
    pool: &PgPool,
    q: &BoardQuery<'_>,
) -> Result<(Vec<BoardRow>, i64), AppError> {
    let sql = board_sql(q.board, q.sort, q.desc);
    let search = q.search.trim();
    let needle = search.to_lowercase();
    let name_ids: Vec<String> = if needle.is_empty() {
        Vec::new()
    } else {
        q.usernames
            .iter()
            .filter(|(_, n)| n.to_lowercase().contains(&needle))
            .map(|(id, _)| id.clone())
            .collect()
    };
    let escaped = like_escape(search);

    type Row = (
        String,
        Option<String>,
        String,
        DateTime<Utc>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        String,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<i64>,
        i64,
    );
    let mut query = sqlx::query_as::<_, Row>(&sql).bind(q.member_ids);
    query = match q.board {
        Board::Game { app_id } => query.bind(*app_id),
        Board::Event { event_id, .. } => query.bind(*event_id),
    };
    query = query
        .bind(&escaped)
        .bind(&name_ids)
        .bind(q.limit)
        .bind(q.offset);
    if let Board::Event { guild_id, .. } = q.board {
        query = query.bind(guild_id);
    }
    let rows = query.fetch_all(pool).await?;

    let total = rows.first().map(|r| r.11).unwrap_or(0);
    let out = rows
        .into_iter()
        .map(|r| BoardRow {
            discord_name: q.usernames.get(&r.2).cloned(),
            steam_id: r.0,
            steam_name: r.1,
            discord_id: r.2,
            fetched_at: r.3,
            total_minutes: r.4,
            recent_minutes: r.5,
            event_minutes: r.6,
            status: r.7,
            start_at: r.8,
            end_at: r.9,
            rank: r.10,
        })
        .collect();
    Ok((out, total))
}

// ── CSV ────────────────────────────────────────────────────────────────────

/// Minutes as hours with one decimal ("12.5"); empty for no value.
pub fn hours(minutes: Option<i64>) -> String {
    match minutes {
        Some(m) => format!("{:.1}", m as f64 / 60.0),
        None => String::new(),
    }
}

/// One CSV field. Quoted when it holds a separator, quote or line break.
/// Text a spreadsheet would run as a formula (Steam and Discord names are
/// user-chosen) is prefixed with an apostrophe.
pub fn csv_field(raw: &str) -> String {
    let guarded = if raw.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// The board as CSV (with a BOM so spreadsheet apps read names as UTF-8).
pub fn board_csv(board: &Board, rows: &[BoardRow]) -> String {
    let is_event = matches!(board, Board::Event { .. });
    let mut out = String::from("\u{feff}");
    out.push_str(if is_event {
        "rank,steam_name,steam_id,discord_name,discord_id,event_hours,status,counted_from,counted_to\r\n"
    } else {
        "rank,steam_name,steam_id,discord_name,discord_id,total_hours,last_2_weeks_hours,status,last_updated\r\n"
    });
    for r in rows {
        let rank = r.rank.map(|v| v.to_string()).unwrap_or_default();
        let name = csv_field(r.steam_name.as_deref().unwrap_or(""));
        let dname = csv_field(r.discord_name.as_deref().unwrap_or(""));
        let fields: Vec<String> = if is_event {
            vec![
                rank,
                name,
                r.steam_id.clone(),
                dname,
                r.discord_id.clone(),
                hours(r.event_minutes),
                r.status.clone(),
                r.start_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
                r.end_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
            ]
        } else {
            vec![
                rank,
                name,
                r.steam_id.clone(),
                dname,
                r.discord_id.clone(),
                hours(r.total_minutes),
                hours(r.recent_minutes),
                r.status.clone(),
                r.fetched_at.to_rfc3339(),
            ]
        };
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::condition::ConditionOperator;
    use chrono::TimeZone;
    use serde_json::json;

    fn cond(field: ConditionField, app: Option<&str>) -> Condition {
        Condition {
            field,
            operator: ConditionOperator::Gte,
            value: json!(1),
            value_end: None,
            app_id: app.map(String::from),
        }
    }

    #[test]
    fn library_games_come_from_library_conditions_only() {
        let conds = vec![
            cond(ConditionField::GamePlaytime, Some("730")),
            cond(ConditionField::AchievementCount, Some("440")),
            cond(ConditionField::OwnsGame, Some(" 570 ")),
            cond(ConditionField::RecentPlaytime, Some("730")),
            cond(ConditionField::SteamLevel, None),
            cond(ConditionField::OwnsGame, Some("not-a-number")),
            cond(ConditionField::OwnsGame, Some("0")),
        ];
        assert_eq!(library_app_ids(&conds), vec![730, 570]);
    }

    #[test]
    fn end_time_must_be_ahead_and_bounded() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
        assert!(validate_ends_at(None, now).unwrap().is_none());
        assert!(validate_ends_at(Some(now + Duration::minutes(5)), now).is_err());
        assert!(validate_ends_at(Some(now - Duration::days(1)), now).is_err());
        assert!(validate_ends_at(Some(now + Duration::days(MAX_EVENT_DAYS + 1)), now).is_err());
        let ok = now + Duration::days(14);
        assert_eq!(validate_ends_at(Some(ok), now).unwrap(), Some(ok));
    }

    #[test]
    fn csv_fields_are_quoted_and_formula_safe() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_field("-1"), "'-1");
        assert_eq!(csv_field("@me"), "'@me");
        assert_eq!(csv_field("line\nbreak"), "\"line\nbreak\"");
    }

    #[test]
    fn hours_have_one_decimal() {
        assert_eq!(hours(Some(0)), "0.0");
        assert_eq!(hours(Some(90)), "1.5");
        assert_eq!(hours(Some(12_340)), "205.7");
        assert_eq!(hours(None), "");
    }

    #[test]
    fn like_escape_neutralises_wildcards() {
        assert_eq!(like_escape("50%_off\\"), "50\\%\\_off\\\\");
        assert_eq!(like_escape("Alex"), "Alex");
    }

    #[test]
    fn board_sort_is_whitelisted() {
        let game = Board::Game { app_id: 730 };
        let event = Board::Event {
            event_id: 1,
            guild_id: "g".into(),
        };
        let sql = board_sql(&game, Some("recent"), true);
        assert!(sql.contains("ORDER BY recent_min DESC NULLS LAST"));
        assert!(sql.contains("RANK() OVER (ORDER BY s.total_min DESC NULLS LAST)"));
        // Unknown and other-board keys fall back to the board's own metric.
        let sql = board_sql(&game, Some("event"), false);
        assert!(sql.contains("ORDER BY total_min ASC NULLS LAST"));
        let sql = board_sql(&event, Some("recent; DROP TABLE x"), true);
        assert!(sql.contains("ORDER BY event_min DESC NULLS LAST"));
        assert!(sql.contains("RANK() OVER (ORDER BY s.event_min DESC NULLS LAST)"));
        assert!(!sql.contains("{metric}") && !sql.contains("{order}"));
    }

    #[test]
    fn csv_has_one_line_per_row_plus_header() {
        let row = BoardRow {
            rank: Some(1),
            steam_id: "7656".into(),
            steam_name: Some("=cmd".into()),
            discord_id: "42".into(),
            discord_name: Some("alex".into()),
            total_minutes: Some(600),
            recent_minutes: Some(60),
            event_minutes: None,
            status: "counting".into(),
            fetched_at: Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap(),
            start_at: None,
            end_at: None,
        };
        let csv = board_csv(&Board::Game { app_id: 730 }, &[row]);
        let lines: Vec<&str> = csv.trim_end().split("\r\n").collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[1],
            "1,'=cmd,7656,alex,42,10.0,1.0,counting,2026-12-01T12:00:00+00:00"
        );
    }
}
