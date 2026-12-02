-- Dashboard users and sessions ------------------------------------------------

CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    email         TEXT    NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT    NOT NULL,
    created_at    INTEGER NOT NULL
);

CREATE TABLE sessions (
    token_hash TEXT    PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL
);

-- Organization > team > service --------------------------------------------------

CREATE TABLE organizations (
    id         INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL,
    slug       TEXT    NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);

CREATE TABLE teams (
    id              INTEGER PRIMARY KEY,
    organization_id INTEGER NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    name            TEXT    NOT NULL,
    slug            TEXT    NOT NULL,
    created_at      INTEGER NOT NULL,
    UNIQUE (organization_id, slug)
);

CREATE TABLE services (
    id          INTEGER PRIMARY KEY,
    team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    slug        TEXT    NOT NULL,
    description TEXT    NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    UNIQUE (team_id, slug)
);

-- Keys apps use to call the resolve/events API. Only a hash is stored.
CREATE TABLE api_keys (
    id           INTEGER PRIMARY KEY,
    service_id   INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    prefix       TEXT    NOT NULL,
    key_hash     TEXT    NOT NULL UNIQUE,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at   INTEGER
);

-- Context attributes a service sends when resolving (used for targeting).
CREATE TABLE context_params (
    id          INTEGER PRIMARY KEY,
    service_id  INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    key         TEXT    NOT NULL,
    kind        TEXT    NOT NULL CHECK (kind IN ('string', 'number', 'boolean')),
    description TEXT    NOT NULL DEFAULT '',
    UNIQUE (service_id, key)
);

-- Variation (experiment) > variants -------------------------------------------------

CREATE TABLE variations (
    id                INTEGER PRIMARY KEY,
    service_id        INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    key               TEXT    NOT NULL,
    name              TEXT    NOT NULL,
    description       TEXT    NOT NULL DEFAULT '',
    status            TEXT    NOT NULL DEFAULT 'draft'
                      CHECK (status IN ('draft', 'running', 'paused', 'completed')),
    traffic_percent   INTEGER NOT NULL DEFAULT 100 CHECK (traffic_percent BETWEEN 0 AND 100),
    -- JSON array of {attribute, op, value}; every condition must match.
    targeting         TEXT    NOT NULL DEFAULT '[]',
    -- Hash salt: bucketing is stable per (salt, unit id).
    salt              TEXT    NOT NULL,
    winner_variant_id INTEGER REFERENCES variants(id) ON DELETE SET NULL,
    created_at        INTEGER NOT NULL,
    started_at        INTEGER,
    ended_at          INTEGER,
    UNIQUE (service_id, key)
);

CREATE TABLE variants (
    id           INTEGER PRIMARY KEY,
    variation_id INTEGER NOT NULL REFERENCES variations(id) ON DELETE CASCADE,
    key          TEXT    NOT NULL,
    name         TEXT    NOT NULL,
    weight       INTEGER NOT NULL DEFAULT 1 CHECK (weight >= 0),
    is_control   INTEGER NOT NULL DEFAULT 0,
    -- Arbitrary JSON handed to the app together with the variant key.
    payload      TEXT    NOT NULL DEFAULT 'null',
    position     INTEGER NOT NULL DEFAULT 0,
    UNIQUE (variation_id, key)
);

-- Forced assignments, e.g. unitId = "qa-anna" always gets variant "b".
CREATE TABLE overrides (
    id           INTEGER PRIMARY KEY,
    variation_id INTEGER NOT NULL REFERENCES variations(id) ON DELETE CASCADE,
    attribute    TEXT    NOT NULL,
    value        TEXT    NOT NULL,
    variant_id   INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    UNIQUE (variation_id, attribute, value)
);

-- Sticky assignment of a unit to a variant.
CREATE TABLE assignments (
    variation_id INTEGER NOT NULL REFERENCES variations(id) ON DELETE CASCADE,
    unit_id      TEXT    NOT NULL,
    variant_id   INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    assigned_at  INTEGER NOT NULL,
    PRIMARY KEY (variation_id, unit_id)
);

CREATE INDEX assignments_unit ON assignments (unit_id);

-- Impressions and conversions.
CREATE TABLE events (
    id           INTEGER PRIMARY KEY,
    variation_id INTEGER NOT NULL REFERENCES variations(id) ON DELETE CASCADE,
    variant_id   INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    unit_id      TEXT    NOT NULL,
    kind         TEXT    NOT NULL CHECK (kind IN ('impression', 'conversion')),
    goal         TEXT,
    value        REAL,
    created_at   INTEGER NOT NULL
);

CREATE INDEX events_stats ON events (variation_id, kind, variant_id, goal);
CREATE INDEX events_time ON events (variation_id, created_at);
