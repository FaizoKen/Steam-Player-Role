//! Steam Web API client.
//!
//! Every request passes through the [`QuotaGovernor`](crate::services::quota)
//! *inside* this client — call sites can't bypass the daily budget. Callers
//! tag each call with a [`Class`]: `Interactive` for something a user is
//! actively waiting on (link-time lookups, a fresh link's first refresh),
//! `Background` for routine re-checks, which are paced smoothly across the
//! quota-day. On budget exhaustion or a Steam 429 the client returns
//! [`AppError::QuotaExhausted`] so workers can requeue rows instead of
//! erroring them into failure backoff.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::services::quota::{Class, Outcome, QuotaGovernor, DEFAULT_THROTTLE_SECS};

/// Max Steam IDs per GetPlayerSummaries / GetPlayerBans request.
pub const SUMMARY_BATCH_MAX: usize = 100;

pub struct SteamApiClient {
    http: reqwest::Client,
    api_key: String,
    /// Budget for the plugin's own Web API key. Publisher-key calls use the
    /// per-key governor passed to [`Self::check_app_ownership`] instead.
    quota: Arc<QuotaGovernor>,
}

// ── Response types ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Serialize)]
pub struct PlayerSummary {
    pub steamid: String,
    pub personaname: Option<String>,
    pub profileurl: Option<String>,
    pub avatar: Option<String>,
    pub avatarmedium: Option<String>,
    pub timecreated: Option<i64>,
    pub lastlogoff: Option<i64>,
    pub communityvisibilitystate: Option<i32>,
    pub personastate: Option<i32>,
    pub loccountrycode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlayerSummariesResponse {
    response: PlayerSummariesInner,
}
#[derive(Debug, Deserialize)]
struct PlayerSummariesInner {
    players: Vec<PlayerSummary>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PlayerBan {
    #[serde(rename = "SteamId")]
    pub steam_id: String,
    #[serde(rename = "VACBanned")]
    pub vac_banned: bool,
    #[serde(rename = "NumberOfVACBans")]
    pub number_of_vac_bans: i32,
    #[serde(rename = "DaysSinceLastBan")]
    pub days_since_last_ban: i32,
    #[serde(rename = "NumberOfGameBans")]
    pub number_of_game_bans: i32,
    #[serde(rename = "CommunityBanned")]
    pub community_banned: bool,
    #[serde(rename = "EconomyBan")]
    pub economy_ban: String,
}

#[derive(Debug, Deserialize)]
struct PlayerBansResponse {
    players: Vec<PlayerBan>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OwnedGame {
    pub appid: i64,
    pub name: Option<String>,
    pub playtime_forever: Option<i64>,
    pub playtime_2weeks: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct OwnedGamesResponse {
    response: OwnedGamesInner,
}
#[derive(Debug, Deserialize)]
struct OwnedGamesInner {
    game_count: Option<i64>,
    games: Option<Vec<OwnedGame>>,
}

pub struct OwnedGamesResult {
    pub games: Vec<OwnedGame>,
    pub game_count: i64,
    /// False when Steam omitted the `games` key entirely — the user's
    /// "game details" privacy setting is hidden. A public-but-empty
    /// library still returns `games: []`.
    pub library_visible: bool,
}

#[derive(Debug, Deserialize)]
struct AppOwnershipResponse {
    appownership: AppOwnershipInner,
}
#[derive(Debug, Deserialize)]
struct AppOwnershipInner {
    ownsapp: bool,
    permanent: bool,
    ownersteamid: String,
    /// In the response since v2; absent means no.
    #[serde(default)]
    sitelicense: bool,
}

pub struct AppOwnership {
    /// An active license for the app. Steam's docs: checking this alone is
    /// enough to know the user may play.
    pub owns_app: bool,
    /// False for temporary access: playtests, free weekends, timed trials.
    /// Stored for diagnosis; ownership no longer requires it.
    pub permanent: bool,
    /// The account that holds the license — differs from the checked
    /// steam_id when the game is borrowed via Family Sharing.
    pub owner_steam_id: String,
    /// Access through a PC café, not the member's own license.
    pub site_license: bool,
}

#[derive(Debug, Deserialize)]
struct SingleGamePlaytimeResponse {
    #[serde(default)]
    response: SingleGamePlaytimeInner,
}
/// Every field is absent for an account that has never played the app
/// (seen live: `{"response":{}}` for a non-owner).
#[derive(Debug, Default, Deserialize)]
struct SingleGamePlaytimeInner {
    playtime_forever: Option<i64>,
    playtime_2weeks: Option<i64>,
    last_playtime: Option<i64>,
}

/// One member's playtime on one app, from the partner API. Minutes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SingleGamePlaytime {
    pub forever: i64,
    pub two_weeks: i64,
    /// Unix time of the last session, when Steam gives one.
    pub last_played: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RecentlyPlayedResponse {
    response: RecentlyPlayedInner,
}
#[derive(Debug, Deserialize)]
struct RecentlyPlayedInner {
    games: Option<Vec<OwnedGame>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Achievement {
    pub apiname: String,
    pub achieved: i32,
    pub unlocktime: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AchievementsResponse {
    playerstats: AchievementsInner,
}
#[derive(Debug, Deserialize)]
struct AchievementsInner {
    #[allow(dead_code)]
    #[serde(rename = "gameName")]
    game_name: Option<String>,
    achievements: Option<Vec<Achievement>>,
    success: bool,
}

#[derive(Debug, Deserialize)]
struct SteamLevelResponse {
    response: SteamLevelInner,
}
#[derive(Debug, Deserialize)]
struct SteamLevelInner {
    player_level: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SteamGroup {
    pub gid: String,
}

#[derive(Debug, Deserialize)]
struct GroupListResponse {
    response: GroupListInner,
}
#[derive(Debug, Deserialize)]
struct GroupListInner {
    success: bool,
    groups: Option<Vec<SteamGroup>>,
}

// ── Client ──────────────────────────────────────────────────────────────

/// How long one Steam call may take, body included, unless it says otherwise.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// GetOwnedGames with app info is the one big answer Steam gives: a large
/// library runs to hundreds of kilobytes, and Steam often streams it slowly. Under the
/// default 10 s, the same few players failed every refresh (each try took
/// ~11 s, the timeout plus a second), so their owned-games and playtime
/// conditions stopped updating.
const OWNED_GAMES_TIMEOUT: Duration = Duration::from_secs(30);

/// Why reading a Steam answer failed, worded so a timeout reads as one.
/// reqwest reports a timeout that fires while the body is still arriving as
/// "error decoding response body", the same words as malformed JSON, which
/// hid that these failures were timeouts.
fn read_failed(what: &str, e: &reqwest::Error) -> AppError {
    if e.is_timeout() {
        AppError::SteamApi(format!("Timed out reading {what} from Steam"))
    } else {
        AppError::SteamApi(format!("Failed to parse {what}: {e}"))
    }
}

/// Seconds from a 429's Retry-After header, if parseable.
fn retry_after_secs(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

impl SteamApiClient {
    pub fn new(api_key: &str, quota: Arc<QuotaGovernor>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(DEFAULT_TIMEOUT)
                .build()
                .expect("Failed to build HTTP client"),
            api_key: api_key.to_string(),
            quota,
        }
    }

    /// Acquire budget, perform the GET, and normalize throttling. URLs carry
    /// API keys, so errors never include them.
    async fn checked_get(
        &self,
        quota: &QuotaGovernor,
        class: Class,
        url: &str,
    ) -> Result<reqwest::Response, AppError> {
        self.checked_get_within(quota, class, url, DEFAULT_TIMEOUT)
            .await
    }

    /// [`Self::checked_get`] with its own time limit, body included.
    async fn checked_get_within(
        &self,
        quota: &QuotaGovernor,
        class: Class,
        url: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, AppError> {
        if let Outcome::Exhausted { retry_after } = quota.acquire(class).await {
            return Err(AppError::QuotaExhausted {
                retry_after_secs: retry_after.as_secs().max(1),
            });
        }

        let resp = self
            .http
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| AppError::SteamApi(e.without_url().to_string()))?;

        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let secs = retry_after_secs(&resp).unwrap_or(DEFAULT_THROTTLE_SECS);
            quota.mark_throttled(secs).await;
            return Err(AppError::QuotaExhausted {
                retry_after_secs: secs,
            });
        }
        Ok(resp)
    }

    /// Batch up to [`SUMMARY_BATCH_MAX`] steam IDs — one quota unit per call.
    pub async fn get_player_summaries(
        &self,
        steam_ids: &[&str],
        class: Class,
    ) -> Result<Vec<PlayerSummary>, AppError> {
        if steam_ids.is_empty() {
            return Ok(vec![]);
        }
        let ids = steam_ids.join(",");
        let url = format!(
            "https://api.steampowered.com/ISteamUser/GetPlayerSummaries/v2/?key={}&steamids={}",
            self.api_key, ids
        );
        let resp: PlayerSummariesResponse = self
            .checked_get(&self.quota, class, &url)
            .await?
            .json()
            .await
            .map_err(|e| read_failed("player summaries", &e))?;
        Ok(resp.response.players)
    }

    /// Batch up to [`SUMMARY_BATCH_MAX`] steam IDs — one quota unit per call.
    pub async fn get_player_bans(
        &self,
        steam_ids: &[&str],
        class: Class,
    ) -> Result<Vec<PlayerBan>, AppError> {
        if steam_ids.is_empty() {
            return Ok(vec![]);
        }
        let ids = steam_ids.join(",");
        let url = format!(
            "https://api.steampowered.com/ISteamUser/GetPlayerBans/v1/?key={}&steamids={}",
            self.api_key, ids
        );
        let resp: PlayerBansResponse = self
            .checked_get(&self.quota, class, &url)
            .await?
            .json()
            .await
            .map_err(|e| AppError::SteamApi(format!("Failed to parse player bans: {e}")))?;
        Ok(resp.players)
    }

    pub async fn get_steam_level(&self, steam_id: &str, class: Class) -> Result<i32, AppError> {
        let url = format!(
            "https://api.steampowered.com/IPlayerService/GetSteamLevel/v1/?key={}&steamid={}",
            self.api_key, steam_id
        );
        let resp: SteamLevelResponse = self
            .checked_get(&self.quota, class, &url)
            .await?
            .json()
            .await
            .map_err(|e| AppError::SteamApi(format!("Failed to parse steam level: {e}")))?;
        Ok(resp.response.player_level.unwrap_or(0))
    }

    pub async fn get_owned_games(
        &self,
        steam_id: &str,
        class: Class,
    ) -> Result<OwnedGamesResult, AppError> {
        let url = format!(
            "https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/?key={}&steamid={}&include_appinfo=1&include_played_free_games=1",
            self.api_key, steam_id
        );
        let resp: OwnedGamesResponse = self
            .checked_get_within(&self.quota, class, &url, OWNED_GAMES_TIMEOUT)
            .await?
            .json()
            .await
            .map_err(|e| read_failed("owned games", &e))?;
        let library_visible = resp.response.games.is_some();
        Ok(OwnedGamesResult {
            games: resp.response.games.unwrap_or_default(),
            game_count: resp.response.game_count.unwrap_or(0),
            library_visible,
        })
    }

    pub async fn get_player_achievements(
        &self,
        steam_id: &str,
        app_id: &str,
        class: Class,
    ) -> Result<Vec<Achievement>, AppError> {
        let url = format!(
            "https://api.steampowered.com/ISteamUserStats/GetPlayerAchievements/v1/?key={}&steamid={}&appid={}",
            self.api_key, steam_id, app_id
        );
        let resp = self.checked_get(&self.quota, class, &url).await?;

        // 400 means game has no achievements or is invalid
        if resp.status() == reqwest::StatusCode::BAD_REQUEST {
            return Ok(vec![]);
        }

        let parsed: AchievementsResponse = resp
            .json()
            .await
            .map_err(|e| AppError::SteamApi(format!("Failed to parse achievements: {e}")))?;

        if !parsed.playerstats.success {
            return Ok(vec![]);
        }
        Ok(parsed.playerstats.achievements.unwrap_or_default())
    }

    pub async fn get_user_group_list(
        &self,
        steam_id: &str,
        class: Class,
    ) -> Result<Vec<SteamGroup>, AppError> {
        let url = format!(
            "https://api.steampowered.com/ISteamUser/GetUserGroupList/v1/?key={}&steamid={}",
            self.api_key, steam_id
        );
        let resp: GroupListResponse = self
            .checked_get(&self.quota, class, &url)
            .await?
            .json()
            .await
            .map_err(|e| AppError::SteamApi(format!("Failed to parse group list: {e}")))?;

        if !resp.response.success {
            return Ok(vec![]);
        }
        Ok(resp.response.groups.unwrap_or_default())
    }

    /// Steamworks partner-API ownership check. Requires a publisher key
    /// issued for the app; authoritative even when the user's library is
    /// private. Draws from `quota` — the per-publisher-key governor, since
    /// each publisher key has its own daily allowance independent of ours.
    pub async fn check_app_ownership(
        &self,
        steam_id: &str,
        app_id: &str,
        publisher_key: &str,
        quota: &QuotaGovernor,
    ) -> Result<AppOwnership, AppError> {
        let url = format!(
            "https://partner.steam-api.com/ISteamUser/CheckAppOwnership/v2/?key={}&steamid={}&appid={}",
            publisher_key, steam_id, app_id
        );
        let resp = self.checked_get(quota, Class::Background, &url).await?;

        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(AppError::SteamApi(
                "CheckAppOwnership rejected the publisher key (403) — the key must be a Steamworks publisher key with access to this app".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(AppError::SteamApi(format!(
                "CheckAppOwnership returned HTTP {}",
                resp.status()
            )));
        }

        let parsed: AppOwnershipResponse = resp
            .json()
            .await
            .map_err(|e| AppError::SteamApi(format!("Failed to parse app ownership: {e}")))?;

        Ok(AppOwnership {
            owns_app: parsed.appownership.ownsapp,
            permanent: parsed.appownership.permanent,
            owner_steam_id: parsed.appownership.ownersteamid,
            site_license: parsed.appownership.sitelicense,
        })
    }

    /// Steamworks partner-API playtime for one app. Requires a publisher key
    /// for that app (another app's key gets 403). Unlike the public library
    /// it answers for private game details and for playtests, and gives
    /// lifetime minutes even for members who haven't played lately (all
    /// checked live). Draws from the publisher key's own governor.
    pub async fn get_single_game_playtime(
        &self,
        steam_id: &str,
        app_id: &str,
        publisher_key: &str,
        quota: &QuotaGovernor,
    ) -> Result<SingleGamePlaytime, AppError> {
        let url = format!(
            "https://partner.steam-api.com/IPlayerService/GetSingleGamePlaytime/v1/?key={}&steamid={}&appid={}",
            publisher_key,
            steam_id,
            app_id.trim()
        );
        let resp = self.checked_get(quota, Class::Background, &url).await?;

        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(AppError::SteamApi(
                "GetSingleGamePlaytime rejected the publisher key (403) — the key must be a Steamworks publisher key for this app".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(AppError::SteamApi(format!(
                "GetSingleGamePlaytime returned HTTP {}",
                resp.status()
            )));
        }

        let parsed: SingleGamePlaytimeResponse = resp.json().await.map_err(|e| {
            AppError::SteamApi(format!("Failed to parse single game playtime: {e}"))
        })?;
        Ok(single_game_playtime(parsed.response))
    }

    /// Games played in the last two weeks, with lifetime and two-week
    /// minutes. Unlike GetOwnedGames this lists playtests and other apps
    /// Steam keeps out of libraries (checked against a live playtest), so it
    /// is how their playtime is read. Same visibility rules as the library:
    /// an empty answer can also mean the member's game details are private.
    pub async fn get_recently_played_games(
        &self,
        steam_id: &str,
        class: Class,
    ) -> Result<Vec<OwnedGame>, AppError> {
        let url = format!(
            "https://api.steampowered.com/IPlayerService/GetRecentlyPlayedGames/v1/?key={}&steamid={}&count=0",
            self.api_key, steam_id
        );
        let resp: RecentlyPlayedResponse = self
            .checked_get(&self.quota, class, &url)
            .await?
            .json()
            .await
            .map_err(|e| {
                AppError::SteamApi(format!("Failed to parse recently played games: {e}"))
            })?;
        Ok(resp.response.games.unwrap_or_default())
    }
}

/// Absent fields (an account that never played) read as zero.
fn single_game_playtime(r: SingleGamePlaytimeInner) -> SingleGamePlaytime {
    SingleGamePlaytime {
        forever: r.playtime_forever.unwrap_or(0).max(0),
        two_weeks: r.playtime_2weeks.unwrap_or(0).max(0),
        last_played: r.last_playtime.filter(|t| *t > 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> SingleGamePlaytime {
        let r: SingleGamePlaytimeResponse = serde_json::from_str(body).unwrap();
        single_game_playtime(r.response)
    }

    #[test]
    fn single_game_playtime_reads_the_live_shapes() {
        // A playtester (live answer, extra fields ignored).
        let p = parse(
            r#"{"response":{"playtime_2weeks":170,"playtime_forever":175,"last_playtime":1795721888,"first_playtime":1787767474,"playtime_windows_forever":175}}"#,
        );
        assert_eq!(
            p,
            SingleGamePlaytime {
                forever: 175,
                two_weeks: 170,
                last_played: Some(1795721888)
            }
        );
        // A non-owner (live answer): no playtime at all.
        let p = parse(r#"{"response":{}}"#);
        assert_eq!((p.forever, p.two_weeks, p.last_played), (0, 0, None));
        // No response object at all reads the same.
        assert_eq!(parse("{}").forever, 0);
    }
}
