-- 010: Playtime read through a role link's publisher key.
--
-- Steamworks' partner GetSingleGamePlaytime answers for one app with the
-- app's own publisher key: lifetime and two-week minutes, for members whose
-- game details are private, for playtests (which no library lists) and for
-- members who haven't played lately. The refresh worker reads it for
-- members of servers whose role link has a key and a total / recent
-- playtime condition, on the key's own daily allowance.
--
-- Who can use it: only role links WITH the key (like app_ownership_cache).
-- A private member's hours stay here; they are not written into
-- user_cache.owned_games, so the public player list keeps showing them as
-- "Private". A public member's hours for a game libraries leave out
-- (playtests) also go into owned_games, as recently-played entries do.
CREATE TABLE IF NOT EXISTS app_playtime_cache (
    steam_id          TEXT NOT NULL,
    -- As the role link's condition spells it (same as app_ownership_cache).
    app_id            TEXT NOT NULL,
    playtime_forever  BIGINT NOT NULL DEFAULT 0,
    playtime_2weeks   BIGINT NOT NULL DEFAULT 0,
    last_played       TIMESTAMPTZ,
    fetched_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (steam_id, app_id)
);
