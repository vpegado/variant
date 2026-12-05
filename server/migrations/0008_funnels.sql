-- Funnels over user journeys, and per-service journey settings (issue #9, phase 2).

-- A funnel: ordered steps, each matching journey events by kind and name
-- (and optionally an outcome status and properties). Computed within sessions.
CREATE TABLE funnels (
    id          INTEGER PRIMARY KEY,
    service_id  INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    key         TEXT    NOT NULL,
    name        TEXT    NOT NULL,
    description TEXT    NOT NULL DEFAULT '',
    -- JSON array of {"kind", "name", "status"?, "props"?}.
    steps       TEXT    NOT NULL,
    -- 1: each step after the one before it; 0: in any order.
    ordered     INTEGER NOT NULL DEFAULT 1,
    -- Optional most time between two steps, in ms (ordered funnels).
    max_gap_ms  INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (service_id, key)
);

-- Journey settings per service.
-- Counts drawn from fewer sessions than this are hidden everywhere.
ALTER TABLE services ADD COLUMN journey_min_group INTEGER NOT NULL DEFAULT 10;
-- Keep utm_term and utm_content (off by default: they often carry search terms).
ALTER TABLE services ADD COLUMN journey_utm_extended INTEGER NOT NULL DEFAULT 0;

-- The API validates against cached settings: bump the configuration version.
CREATE TRIGGER services_journey_settings AFTER UPDATE OF journey_min_group, journey_utm_extended ON services BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = NEW.id;
END;

-- Context parameters marked safe for journeys are kept on sessions, for breakdowns.
ALTER TABLE context_params ADD COLUMN journeys INTEGER NOT NULL DEFAULT 0;

ALTER TABLE journey_sessions ADD COLUMN utm_term TEXT;
ALTER TABLE journey_sessions ADD COLUMN utm_content TEXT;
-- JSON object of the safe context attributes.
ALTER TABLE journey_sessions ADD COLUMN attributes TEXT;
