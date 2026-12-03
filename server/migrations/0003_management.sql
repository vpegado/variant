-- Personal access tokens for the management API and MCP server. Only a hash is stored.
CREATE TABLE access_tokens (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    prefix       TEXT    NOT NULL,
    token_hash   TEXT    NOT NULL UNIQUE,
    -- Comma-separated: read, write, launch.
    scopes       TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at   INTEGER
);

-- Changes made through the management API (and so by agents).
CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY,
    at           INTEGER NOT NULL,
    user_id      INTEGER REFERENCES users(id) ON DELETE SET NULL,
    token_name   TEXT    NOT NULL,
    action       TEXT    NOT NULL,
    summary      TEXT    NOT NULL,
    service_id   INTEGER REFERENCES services(id) ON DELETE CASCADE,
    variation_id INTEGER REFERENCES variations(id) ON DELETE CASCADE
);

CREATE INDEX audit_log_service ON audit_log (service_id, at);
CREATE INDEX audit_log_variation ON audit_log (variation_id, at);

-- The goal a variation is meant to move (results default to it), and which
-- access token created it, if any.
ALTER TABLE variations ADD COLUMN primary_goal TEXT NOT NULL DEFAULT '';
ALTER TABLE variations ADD COLUMN created_by TEXT;
