-- 008: Playtime events.
--
-- A manager starts an event on one game; the player list then ranks members
-- by hours played since the start. Steam only reports lifetime playtime, so
-- each participant's lifetime minutes are recorded once (the baseline) and
-- the event's hours are "latest reading - baseline". Ending the event
-- freezes every participant's latest reading, so the standings stop moving.
--
-- No Steam calls are made for any of this: every number comes from the
-- user_cache rows the refresh worker already keeps.

CREATE TABLE IF NOT EXISTS playtime_events (
    id          BIGSERIAL PRIMARY KEY,
    guild_id    TEXT NOT NULL,
    app_id      BIGINT NOT NULL,
    app_name    TEXT,
    started_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_by  TEXT NOT NULL,
    -- Planned end; NULL runs until a manager ends it.
    ends_at     TIMESTAMPTZ,
    -- Set when the event finished, by a manager or on schedule.
    ended_at    TIMESTAMPTZ,
    -- Discord id of the manager who ended it; NULL when it ended on schedule.
    ended_by    TEXT
);

-- One running event per server.
CREATE UNIQUE INDEX IF NOT EXISTS uq_playtime_events_running
    ON playtime_events (guild_id) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_playtime_events_guild
    ON playtime_events (guild_id, started_at DESC);

-- One row per participant. Keyed by steam_id: the playtime belongs to the
-- Steam account, and linked_accounts maps it to exactly one Discord user.
CREATE TABLE IF NOT EXISTS playtime_event_entries (
    event_id       BIGINT NOT NULL REFERENCES playtime_events (id) ON DELETE CASCADE,
    steam_id       TEXT NOT NULL,
    -- Lifetime minutes on the event's game at the baseline reading, and
    -- when Steam was read for it (user_cache.fetched_at).
    start_minutes  BIGINT NOT NULL,
    start_at       TIMESTAMPTZ NOT NULL,
    -- Frozen when the event ends. NULL end_minutes on an ended event means
    -- the library was hidden at the end, so there is no reading to count.
    end_minutes    BIGINT,
    end_at         TIMESTAMPTZ,
    PRIMARY KEY (event_id, steam_id)
);

-- The refresh worker asks "is this user in a running event?" for every
-- claimed row, and unlink deletes by steam_id.
CREATE INDEX IF NOT EXISTS idx_playtime_event_entries_steam
    ON playtime_event_entries (steam_id);
