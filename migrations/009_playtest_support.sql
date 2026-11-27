-- 009: Playtests and other temporary access.
--
-- CheckAppOwnership's `sitelicense` (PC café access). Ownership now counts
-- any active license, as Steam's docs recommend, except Family Sharing and
-- this. Playtest access is usually a non-permanent license, so the old
-- "permanent only" rule left playtesters without their role.
ALTER TABLE app_ownership_cache
    ADD COLUMN IF NOT EXISTS site_license BOOLEAN NOT NULL DEFAULT FALSE;

-- Conditioned games that Steam has listed in at least one member's library
-- (GetOwnedGames). A game a role link conditions on that is NOT here is
-- treated as hidden from libraries — playtests and other unreleased "Beta"
-- apps never appear there, whatever the options — and its playtime is read
-- from GetRecentlyPlayedGames instead, for members of the servers that use it.
-- A normal game shows up here as soon as any member who owns it is refreshed.
CREATE TABLE IF NOT EXISTS library_seen_apps (
    app_id   BIGINT PRIMARY KEY,
    seen_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- First boot only: seed with the conditioned games already in someone's
-- cached library, so existing roles don't start extra calls while the
-- worker re-learns them. Guarded on an empty table because later rows may
-- hold games merged from recently-played lists, which must not count as
-- seen in a library.
INSERT INTO library_seen_apps (app_id)
SELECT DISTINCT a.app_id
  FROM (SELECT (c ->> 'app_id')::bigint AS app_id
          FROM role_links, jsonb_array_elements(conditions) c
         WHERE c ->> 'field' IN ('ownsGame', 'gamePlaytime', 'recentPlaytime')
           AND c ->> 'app_id' ~ '^[0-9]{1,18}$') a
 WHERE NOT EXISTS (SELECT 1 FROM library_seen_apps)
   AND EXISTS (SELECT 1 FROM user_cache uc
                WHERE uc.owned_games @> jsonb_build_array(jsonb_build_object('appid', a.app_id)))
ON CONFLICT DO NOTHING;
