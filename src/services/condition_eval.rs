use std::collections::HashMap;

use crate::models::condition::{group_account_id, Condition, ConditionField, ConditionOperator};

/// Row from user_cache table
pub struct UserCacheRow {
    pub steam_id: String,
    pub owned_games: serde_json::Value,
    pub groups: serde_json::Value,
    pub steam_level: i32,
    pub account_created: Option<chrono::DateTime<chrono::Utc>>,
    pub total_games_owned: i32,
    pub is_vac_banned: bool,
    pub is_game_banned: bool,
    pub country_code: String,
}

/// Row from game_achievement_cache table
pub struct GameAchievementRow {
    pub total_count: i32,
    pub unlocked_count: i32,
    pub achievements: serde_json::Value,
}

/// Row from app_ownership_cache table (partner-API CheckAppOwnership)
pub struct AppOwnershipRow {
    pub owns_app: bool,
    /// Not used for the decision (see [`owns_via_publisher`]); kept so the
    /// row says what Steam answered.
    #[allow(dead_code)]
    pub permanent: bool,
    pub owner_steam_id: String,
    pub site_license: bool,
}

/// Whether a partner-API answer means the member owns the app: an active
/// license (`ownsapp`, which Steam's docs say is all a license check needs),
/// held by the member themself (not Family Sharing) and not PC café access.
/// Temporary licenses count — playtest access is one, and requiring a
/// permanent license left playtesters without their role. Free-weekend
/// players count while their access lasts.
pub fn owns_via_publisher(o: &AppOwnershipRow, steam_id: &str) -> bool {
    o.owns_app && o.owner_steam_id == steam_id && !o.site_license
}

/// Row from app_playtime_cache (partner-API GetSingleGamePlaytime), minutes.
pub struct AppPlaytimeRow {
    pub forever: i64,
    pub two_weeks: i64,
}

/// What a role link's publisher key has told us about one member, keyed by
/// the app id as the link's condition spells it.
#[derive(Default)]
pub struct PublisherData {
    pub ownership: HashMap<String, AppOwnershipRow>,
    pub playtime: HashMap<String, AppPlaytimeRow>,
}

/// Evaluate all conditions against cached data. All must pass (AND logic).
/// An empty condition list is treated as "unconfigured" and grants no role.
///
/// `publisher` must only be `Some` for role links that have a publisher
/// key configured. "Owns the game" then prefers the partner-API ownership
/// answer, and total / recent playtime prefer the partner-API playtime
/// (which covers private libraries and playtests); each falls back to the
/// library for apps the key hasn't answered for yet. A link without a key
/// never sees another link's key data.
pub fn evaluate_conditions(
    conditions: &[Condition],
    user_cache: &UserCacheRow,
    game_achievements: &HashMap<String, GameAchievementRow>,
    publisher: Option<&PublisherData>,
) -> bool {
    if conditions.is_empty() {
        return false;
    }
    conditions
        .iter()
        .all(|c| evaluate_single(c, user_cache, game_achievements, publisher))
}

/// Minutes from the library entry for an app (`field` is playtime_forever or
/// playtime_2weeks); 0 when the library doesn't list it.
fn library_minutes(uc: &UserCacheRow, app_id: &str, field: &str) -> i64 {
    let app_id_num: i64 = app_id.trim().parse().unwrap_or(0);
    uc.owned_games
        .as_array()
        .and_then(|games| {
            games
                .iter()
                .find(|g| g["appid"].as_i64() == Some(app_id_num))
                .and_then(|g| g[field].as_i64())
        })
        .unwrap_or(0)
}

fn evaluate_single(
    condition: &Condition,
    uc: &UserCacheRow,
    achievements: &HashMap<String, GameAchievementRow>,
    publisher: Option<&PublisherData>,
) -> bool {
    match &condition.field {
        ConditionField::OwnsGame => {
            let app_id = match &condition.app_id {
                Some(id) => id,
                None => return false,
            };
            let expected = condition.value.as_bool().unwrap_or(true);
            let owns = match publisher.and_then(|p| p.ownership.get(app_id.as_str())) {
                // Partner-API result: works with private libraries.
                Some(o) => owns_via_publisher(o, &uc.steam_id),
                None => {
                    let app_id_num: i64 = app_id.parse().unwrap_or(0);
                    uc.owned_games.as_array().is_some_and(|games| {
                        games
                            .iter()
                            .any(|g| g["appid"].as_i64() == Some(app_id_num))
                    })
                }
            };
            owns == expected
        }
        ConditionField::GamePlaytime => {
            let app_id = match &condition.app_id {
                Some(id) => id,
                None => return false,
            };
            let playtime_minutes = match publisher.and_then(|p| p.playtime.get(app_id.as_str())) {
                Some(p) => p.forever,
                None => library_minutes(uc, app_id, "playtime_forever"),
            };
            let playtime_hours = playtime_minutes / 60;
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(
                playtime_hours,
                expected,
                &condition.operator,
                &condition.value_end,
            )
        }
        ConditionField::RecentPlaytime => {
            let app_id = match &condition.app_id {
                Some(id) => id,
                None => return false,
            };
            let playtime_minutes = match publisher.and_then(|p| p.playtime.get(app_id.as_str())) {
                Some(p) => p.two_weeks,
                None => library_minutes(uc, app_id, "playtime_2weeks"),
            };
            let playtime_hours = playtime_minutes / 60;
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(
                playtime_hours,
                expected,
                &condition.operator,
                &condition.value_end,
            )
        }
        ConditionField::AchievementCount => {
            let app_id = match &condition.app_id {
                Some(id) => id.as_str(),
                None => return false,
            };
            let unlocked = achievements
                .get(app_id)
                .map(|a| a.unlocked_count as i64)
                .unwrap_or(0);
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(
                unlocked,
                expected,
                &condition.operator,
                &condition.value_end,
            )
        }
        ConditionField::AchievementPercent => {
            let app_id = match &condition.app_id {
                Some(id) => id.as_str(),
                None => return false,
            };
            let pct = achievements
                .get(app_id)
                .map(|a| {
                    if a.total_count == 0 {
                        0
                    } else {
                        (a.unlocked_count as i64 * 100) / a.total_count as i64
                    }
                })
                .unwrap_or(0);
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(pct, expected, &condition.operator, &condition.value_end)
        }
        ConditionField::HasAchievement => {
            let app_id = match &condition.app_id {
                Some(id) => id.as_str(),
                None => return false,
            };
            let target_name = condition.value.as_str().unwrap_or("");
            achievements.get(app_id).is_some_and(|a| {
                a.achievements.as_array().is_some_and(|list| {
                    list.iter().any(|ach| {
                        ach["apiname"].as_str() == Some(target_name)
                            && ach["achieved"].as_i64() == Some(1)
                    })
                })
            })
        }
        ConditionField::SteamLevel => {
            let actual = uc.steam_level as i64;
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(actual, expected, &condition.operator, &condition.value_end)
        }
        ConditionField::AccountAgeDays => {
            // Steam only reports `timecreated` for a public profile. Unknown
            // matches nothing — as the SQL path's NULL comparison does — so a
            // private profile can't pass "less than 30 days" here and fail it
            // on the next config sync.
            let Some(created) = uc.account_created else {
                return false;
            };
            // Whole days, floored: the SQL path uses FLOOR too.
            let actual = (chrono::Utc::now() - created).num_days();
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(actual, expected, &condition.operator, &condition.value_end)
        }
        ConditionField::TotalGamesOwned => {
            let actual = uc.total_games_owned as i64;
            let expected = condition.value.as_i64().unwrap_or(0);
            compare(actual, expected, &condition.operator, &condition.value_end)
        }
        ConditionField::IsVACBanned => {
            let expected = condition.value.as_bool().unwrap_or(true);
            uc.is_vac_banned == expected
        }
        ConditionField::IsGameBanned => {
            let expected = condition.value.as_bool().unwrap_or(true);
            uc.is_game_banned == expected
        }
        ConditionField::InGroup => {
            // Admins paste the long 64-bit group ID; GetUserGroupList stores
            // the short one. Compare both sides in the short form.
            let target = group_account_id(condition.value.as_str().unwrap_or(""));
            !target.is_empty()
                && uc.groups.as_array().is_some_and(|groups| {
                    groups.iter().any(|g| {
                        g["gid"]
                            .as_str()
                            .is_some_and(|gid| group_account_id(gid) == target)
                    })
                })
        }
        ConditionField::CountryCode => {
            let expected = condition.value.as_str().unwrap_or("");
            uc.country_code.eq_ignore_ascii_case(expected)
        }
    }
}

fn compare(
    actual: i64,
    expected: i64,
    operator: &ConditionOperator,
    value_end: &Option<serde_json::Value>,
) -> bool {
    match operator {
        ConditionOperator::Eq => actual == expected,
        ConditionOperator::Gt => actual > expected,
        ConditionOperator::Gte => actual >= expected,
        ConditionOperator::Lt => actual < expected,
        ConditionOperator::Lte => actual <= expected,
        ConditionOperator::Between => {
            let end = value_end
                .as_ref()
                .and_then(|v| v.as_i64())
                .unwrap_or(expected);
            actual >= expected && actual <= end
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_user_cache() -> UserCacheRow {
        UserCacheRow {
            steam_id: "76561198012345678".to_string(),
            owned_games: json!([
                {"appid": 730, "name": "Counter-Strike 2", "playtime_forever": 12000, "playtime_2weeks": 120},
                {"appid": 570, "name": "Dota 2", "playtime_forever": 600}
            ]),
            // GetUserGroupList's own shape: short (32-bit) group IDs.
            groups: json!([{"gid": "1523005"}, {"gid": "25622692"}]),
            steam_level: 25,
            account_created: Some(chrono::Utc::now() - chrono::Duration::days(3650)),
            total_games_owned: 150,
            is_vac_banned: false,
            is_game_banned: false,
            country_code: "US".to_string(),
        }
    }

    fn sample_achievements() -> HashMap<String, GameAchievementRow> {
        let mut map = HashMap::new();
        map.insert(
            "730".to_string(),
            GameAchievementRow {
                total_count: 67,
                unlocked_count: 35,
                achievements: json!([
                    {"apiname": "WIN_BOMB_DEFUSE", "achieved": 1, "unlocktime": 1600000000},
                    {"apiname": "KILL_ENEMY_RELOADING", "achieved": 1, "unlocktime": 1600000001},
                    {"apiname": "UNSTOPPABLE_FORCE", "achieved": 0}
                ]),
            },
        );
        map
    }

    #[test]
    fn test_owns_game_true() {
        let conditions = vec![Condition {
            field: ConditionField::OwnsGame,
            operator: ConditionOperator::Eq,
            value: json!(true),
            value_end: None,
            app_id: Some("730".to_string()),
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_owns_game_false() {
        let conditions = vec![Condition {
            field: ConditionField::OwnsGame,
            operator: ConditionOperator::Eq,
            value: json!(true),
            value_end: None,
            app_id: Some("999999".to_string()),
        }];
        assert!(!evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_game_playtime() {
        // 12000 minutes = 200 hours
        let conditions = vec![Condition {
            field: ConditionField::GamePlaytime,
            operator: ConditionOperator::Gte,
            value: json!(100),
            value_end: None,
            app_id: Some("730".to_string()),
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_steam_level() {
        let conditions = vec![Condition {
            field: ConditionField::SteamLevel,
            operator: ConditionOperator::Gte,
            value: json!(10),
            value_end: None,
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_is_vac_banned_false() {
        let conditions = vec![Condition {
            field: ConditionField::IsVACBanned,
            operator: ConditionOperator::Eq,
            value: json!(false),
            value_end: None,
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    fn in_group(gid: &str) -> Vec<Condition> {
        vec![Condition {
            field: ConditionField::InGroup,
            operator: ConditionOperator::Eq,
            value: json!(gid),
            value_end: None,
            app_id: None,
        }]
    }

    #[test]
    fn test_in_group_by_64_bit_id() {
        // What admins copy from <groupID64>: 103582791429521408 + 1523005.
        assert!(evaluate_conditions(
            &in_group("103582791431044413"),
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_in_group_by_short_id() {
        assert!(evaluate_conditions(
            &in_group(" 1523005 "),
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_in_group_other_group() {
        assert!(!evaluate_conditions(
            &in_group("103582791429521412"),
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
        assert!(!evaluate_conditions(
            &in_group("not-a-group"),
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_account_age_unknown_matches_nothing() {
        // A private profile: Steam withholds timecreated.
        let uc = UserCacheRow {
            account_created: None,
            ..sample_user_cache()
        };
        for op in [
            ConditionOperator::Lt,
            ConditionOperator::Gte,
            ConditionOperator::Eq,
        ] {
            let conditions = vec![Condition {
                field: ConditionField::AccountAgeDays,
                operator: op,
                value: json!(30),
                value_end: None,
                app_id: None,
            }];
            assert!(!evaluate_conditions(
                &conditions,
                &uc,
                &sample_achievements(),
                None
            ));
        }
    }

    #[test]
    fn test_country_code() {
        let conditions = vec![Condition {
            field: ConditionField::CountryCode,
            operator: ConditionOperator::Eq,
            value: json!("US"),
            value_end: None,
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_has_achievement() {
        let conditions = vec![Condition {
            field: ConditionField::HasAchievement,
            operator: ConditionOperator::Eq,
            value: json!("WIN_BOMB_DEFUSE"),
            value_end: None,
            app_id: Some("730".to_string()),
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_has_achievement_not_unlocked() {
        let conditions = vec![Condition {
            field: ConditionField::HasAchievement,
            operator: ConditionOperator::Eq,
            value: json!("UNSTOPPABLE_FORCE"),
            value_end: None,
            app_id: Some("730".to_string()),
        }];
        assert!(!evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_achievement_percent() {
        // 35/67 ≈ 52%
        let conditions = vec![Condition {
            field: ConditionField::AchievementPercent,
            operator: ConditionOperator::Gte,
            value: json!(50),
            value_end: None,
            app_id: Some("730".to_string()),
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_between() {
        let conditions = vec![Condition {
            field: ConditionField::SteamLevel,
            operator: ConditionOperator::Between,
            value: json!(20),
            value_end: Some(json!(30)),
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_account_age_days() {
        // ~3650 days old
        let conditions = vec![Condition {
            field: ConditionField::AccountAgeDays,
            operator: ConditionOperator::Gte,
            value: json!(365),
            value_end: None,
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_total_games_owned() {
        let conditions = vec![Condition {
            field: ConditionField::TotalGamesOwned,
            operator: ConditionOperator::Gte,
            value: json!(100),
            value_end: None,
            app_id: None,
        }];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    /// Cache row as it looks for a user whose game details are private:
    /// GetOwnedGames returned no games key, so the library is empty.
    fn private_library_user_cache() -> UserCacheRow {
        UserCacheRow {
            owned_games: json!([]),
            total_games_owned: 0,
            ..sample_user_cache()
        }
    }

    fn owns_game_condition(expected: bool) -> Vec<Condition> {
        vec![Condition {
            field: ConditionField::OwnsGame,
            operator: ConditionOperator::Eq,
            value: json!(expected),
            value_end: None,
            app_id: Some("730".to_string()),
        }]
    }

    fn publisher_ownership(owns_app: bool, permanent: bool, owner_steam_id: &str) -> PublisherData {
        publisher_ownership_full(owns_app, permanent, owner_steam_id, false)
    }

    fn publisher_ownership_full(
        owns_app: bool,
        permanent: bool,
        owner_steam_id: &str,
        site_license: bool,
    ) -> PublisherData {
        let mut map = HashMap::new();
        map.insert(
            "730".to_string(),
            AppOwnershipRow {
                owns_app,
                permanent,
                owner_steam_id: owner_steam_id.to_string(),
                site_license,
            },
        );
        PublisherData {
            ownership: map,
            playtime: HashMap::new(),
        }
    }

    #[test]
    fn test_publisher_ownership_grants_despite_private_library() {
        let ownership = publisher_ownership(true, true, "76561198012345678");
        assert!(evaluate_conditions(
            &owns_game_condition(true),
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_publisher_ownership_overrides_stale_library() {
        // Library still lists the game (stale cache) but the publisher
        // check says the license is gone (refund/revocation).
        let ownership = publisher_ownership(false, true, "76561198012345678");
        assert!(!evaluate_conditions(
            &owns_game_condition(true),
            &sample_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_publisher_ownership_excludes_family_sharing() {
        // Owned, but the license belongs to another account.
        let ownership = publisher_ownership(true, true, "76561198099999999");
        assert!(!evaluate_conditions(
            &owns_game_condition(true),
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
        // The inverted condition ("does NOT own") therefore matches.
        assert!(evaluate_conditions(
            &owns_game_condition(false),
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_publisher_ownership_counts_temporary_license() {
        // Playtest access (seen live: ownsapp=true, permanent=false on the
        // member's own license) owns the app, as do free weekends while
        // they last. Steam: checking ownsapp is all a license check needs.
        let ownership = publisher_ownership(true, false, "76561198012345678");
        assert!(evaluate_conditions(
            &owns_game_condition(true),
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_publisher_ownership_excludes_pc_cafe() {
        // A café's site license is not the member's own copy.
        let ownership = publisher_ownership_full(true, false, "76561198012345678", true);
        assert!(!evaluate_conditions(
            &owns_game_condition(true),
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_publisher_ownership_missing_app_falls_back_to_library() {
        // Publisher key configured but no cached result for this app yet —
        // fall back to the public library, which has the game.
        let ownership = PublisherData::default();
        assert!(evaluate_conditions(
            &owns_game_condition(true),
            &sample_user_cache(),
            &sample_achievements(),
            Some(&ownership)
        ));
    }

    #[test]
    fn test_no_publisher_key_ignores_ownership_data() {
        // Without a publisher key the caller passes None; a private
        // library means the game can't be seen, so no role.
        assert!(!evaluate_conditions(
            &owns_game_condition(true),
            &private_library_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    fn playtime_condition(field: ConditionField, hours: i64) -> Vec<Condition> {
        vec![Condition {
            field,
            operator: ConditionOperator::Gte,
            value: json!(hours),
            value_end: None,
            app_id: Some("730".to_string()),
        }]
    }

    fn key_playtime(forever: i64, two_weeks: i64) -> PublisherData {
        let mut playtime = HashMap::new();
        playtime.insert("730".to_string(), AppPlaytimeRow { forever, two_weeks });
        PublisherData {
            ownership: HashMap::new(),
            playtime,
        }
    }

    #[test]
    fn test_key_playtime_reads_private_libraries() {
        // Game details private: the library says nothing, the key says 150 h.
        let key = key_playtime(9_000, 300);
        let total = playtime_condition(ConditionField::GamePlaytime, 100);
        let recent = playtime_condition(ConditionField::RecentPlaytime, 4);
        assert!(evaluate_conditions(
            &total,
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&key)
        ));
        assert!(evaluate_conditions(
            &recent,
            &private_library_user_cache(),
            &sample_achievements(),
            Some(&key)
        ));
        // A link without the key can't use it.
        assert!(!evaluate_conditions(
            &total,
            &private_library_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_key_playtime_is_preferred_over_the_library() {
        // The library says 200 h; the key's answer (1 h) decides.
        let key = key_playtime(60, 0);
        let total = playtime_condition(ConditionField::GamePlaytime, 100);
        assert!(!evaluate_conditions(
            &total,
            &sample_user_cache(),
            &sample_achievements(),
            Some(&key)
        ));
    }

    #[test]
    fn test_key_without_playtime_answer_falls_back_to_library() {
        // Key configured, no answer cached yet: the library's 200 h count.
        let key = PublisherData::default();
        let total = playtime_condition(ConditionField::GamePlaytime, 100);
        assert!(evaluate_conditions(
            &total,
            &sample_user_cache(),
            &sample_achievements(),
            Some(&key)
        ));
    }

    #[test]
    fn test_empty_conditions() {
        let conditions: Vec<Condition> = vec![];
        assert!(!evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }

    #[test]
    fn test_multiple_conditions_and() {
        let conditions = vec![
            Condition {
                field: ConditionField::OwnsGame,
                operator: ConditionOperator::Eq,
                value: json!(true),
                value_end: None,
                app_id: Some("730".to_string()),
            },
            Condition {
                field: ConditionField::SteamLevel,
                operator: ConditionOperator::Gte,
                value: json!(10),
                value_end: None,
                app_id: None,
            },
        ];
        assert!(evaluate_conditions(
            &conditions,
            &sample_user_cache(),
            &sample_achievements(),
            None
        ));
    }
}
