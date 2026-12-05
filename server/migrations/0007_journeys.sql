-- User journeys (issue #9): navigation, interactions, outcomes and exposures,
-- grouped into sessions. Nothing here identifies a person: no unit id, IP,
-- user agent or cookie is stored, and session keys are hashes (see
-- server/src/journeys.rs).

-- The event catalog: what a service's apps may send. Declared entries are
-- maintained by people; undeclared ones are added by the API the first time an
-- unknown name arrives, so they can be reviewed and declared.
CREATE TABLE journey_catalog (
    id          INTEGER PRIMARY KEY,
    service_id  INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    kind        TEXT    NOT NULL CHECK (kind IN ('route', 'interaction', 'outcome')),
    -- A route template (/products/:id), or an interaction or outcome name.
    name        TEXT    NOT NULL,
    declared    INTEGER NOT NULL DEFAULT 1,
    description TEXT    NOT NULL DEFAULT '',
    -- JSON object: property name -> {"type": "enum", "values": […]}
    -- | {"type": "boolean"} | {"type": "number", "buckets": […]}.
    properties  TEXT    NOT NULL DEFAULT '{}',
    -- JSON array of the error codes an outcome may carry.
    codes       TEXT    NOT NULL DEFAULT '[]',
    created_at  INTEGER NOT NULL,
    UNIQUE (service_id, kind, name)
);

-- The API validates against a cached copy of the declared catalog; bump the
-- service's configuration version when it changes (see migration 0006).
-- Undeclared entries, added by the API itself, don't invalidate the cache.
CREATE TRIGGER journey_catalog_config_insert AFTER INSERT ON journey_catalog
WHEN NEW.declared = 1 BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = NEW.service_id;
END;
CREATE TRIGGER journey_catalog_config_update AFTER UPDATE ON journey_catalog BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id IN (OLD.service_id, NEW.service_id);
END;
CREATE TRIGGER journey_catalog_config_delete AFTER DELETE ON journey_catalog
WHEN OLD.declared = 1 BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = OLD.service_id;
END;

-- One random salt per UTC day for server-derived session keys. Yesterday's is
-- deleted as soon as today's exists, so a key can't be recomputed or linked
-- across days.
CREATE TABLE journey_salts (
    day  INTEGER PRIMARY KEY,
    salt TEXT    NOT NULL
);

CREATE TABLE journey_sessions (
    id               INTEGER PRIMARY KEY,
    service_id       INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    -- SHA-256 of the session key; NULL once the session has ended, so it can
    -- no longer be matched.
    key_hash         TEXT,
    key_kind         TEXT    NOT NULL CHECK (key_kind IN ('derived', 'app', 'page')),
    started_at       INTEGER NOT NULL,
    last_seen_at     INTEGER NOT NULL,
    events           INTEGER NOT NULL DEFAULT 0,
    device           TEXT,
    os               TEXT,
    browser          TEXT,
    viewport         TEXT,
    language         TEXT,
    country          TEXT,
    utm_source       TEXT,
    utm_medium       TEXT,
    utm_campaign     TEXT,
    referrer         TEXT,
    landing_route_id INTEGER REFERENCES journey_catalog(id) ON DELETE SET NULL,
    app_version      TEXT
);

CREATE INDEX journey_sessions_key ON journey_sessions (service_id, key_hash) WHERE key_hash IS NOT NULL;
CREATE INDEX journey_sessions_time ON journey_sessions (service_id, started_at);

-- A page load (or one Journey object on a server), by the SHA-256 of the
-- random id the client made for it. Batches of the same page always join the
-- same session, and retries are recognised by (page, seq).
CREATE TABLE journey_pages (
    id         INTEGER PRIMARY KEY,
    service_id INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    page_key   TEXT    NOT NULL,
    session_id INTEGER NOT NULL REFERENCES journey_sessions(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    UNIQUE (service_id, page_key)
);

CREATE TABLE journey_events (
    id           INTEGER PRIMARY KEY,
    session_id   INTEGER NOT NULL REFERENCES journey_sessions(id) ON DELETE CASCADE,
    page_id      INTEGER NOT NULL REFERENCES journey_pages(id) ON DELETE CASCADE,
    seq          INTEGER NOT NULL,
    at           INTEGER NOT NULL,
    kind         TEXT    NOT NULL CHECK (kind IN ('navigation', 'interaction', 'outcome', 'exposure')),
    -- The route, interaction or outcome; NULL for exposures, and for names
    -- past the service's limit of undeclared names.
    name_id      INTEGER REFERENCES journey_catalog(id) ON DELETE SET NULL,
    status       TEXT    CHECK (status IN ('success', 'error', 'abandoned')),
    code         TEXT,
    -- JSON object of declared properties only, numbers stored as their bucket.
    props        TEXT,
    variation_id INTEGER REFERENCES variations(id) ON DELETE SET NULL,
    variant_id   INTEGER REFERENCES variants(id) ON DELETE SET NULL,
    UNIQUE (page_id, seq)
);

CREATE INDEX journey_events_session ON journey_events (session_id, at);

-- The variants a session was exposed to, for splitting funnels by variant.
CREATE TABLE journey_exposures (
    session_id   INTEGER NOT NULL REFERENCES journey_sessions(id) ON DELETE CASCADE,
    variation_id INTEGER NOT NULL REFERENCES variations(id) ON DELETE CASCADE,
    variant_id   INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    PRIMARY KEY (session_id, variation_id)
);

-- What the API refused or dropped, per day and reason (e.g. a value that
-- looked like an email address), so a leaking integration shows up.
CREATE TABLE journey_rejections (
    service_id INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    day        INTEGER NOT NULL,
    reason     TEXT    NOT NULL,
    count      INTEGER NOT NULL,
    PRIMARY KEY (service_id, day, reason)
);
