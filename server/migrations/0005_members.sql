-- Members and roles (issue #7).

-- Whoever runs the server: creates organizations, sees and manages all of them.
ALTER TABLE users ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0;

-- owner: everything, including members and deleting the organization.
-- admin: teams, services, API keys and members (except owners).
-- member: access decided per team.
CREATE TABLE organization_members (
    organization_id INTEGER NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    user_id         INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role            TEXT    NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_at      INTEGER NOT NULL,
    PRIMARY KEY (organization_id, user_id)
);
CREATE INDEX organization_members_user ON organization_members (user_id);

-- maintainer: services, parameters, API keys, launching experiments.
-- editor: draft variations. viewer: read only.
CREATE TABLE team_members (
    team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role       TEXT    NOT NULL CHECK (role IN ('maintainer', 'editor', 'viewer')),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (team_id, user_id)
);
CREATE INDEX team_members_user ON team_members (user_id);

-- An invitation for an email address. It is applied when someone with that
-- email signs in (password or Cloudflare Access), or when they open the link
-- and choose a password. Only a hash of the link's token is stored.
CREATE TABLE invites (
    id              INTEGER PRIMARY KEY,
    organization_id INTEGER NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    -- Set for a team invite; role is then a team role, otherwise an organization role.
    team_id         INTEGER REFERENCES teams(id) ON DELETE CASCADE,
    email           TEXT    NOT NULL COLLATE NOCASE,
    role            TEXT    NOT NULL,
    token_hash      TEXT    NOT NULL UNIQUE,
    created_by      INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at      INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    accepted_at     INTEGER,
    revoked_at      INTEGER
);
CREATE INDEX invites_email ON invites (email);

-- Membership changes are audited per organization.
ALTER TABLE audit_log ADD COLUMN organization_id INTEGER REFERENCES organizations(id) ON DELETE CASCADE;
CREATE INDEX audit_log_organization ON audit_log (organization_id, at);

-- Existing installations keep today's behaviour: every user owns every
-- organization, and the first user runs the server.
INSERT INTO organization_members (organization_id, user_id, role, created_at)
SELECT o.id, u.id, 'owner', CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM organizations o CROSS JOIN users u;
UPDATE users SET is_admin = 1 WHERE id = (SELECT MIN(id) FROM users);
