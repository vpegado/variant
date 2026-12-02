-- Shared payload shape for all variants of a variation (JSON array of fields).
-- '[]' means free-form payloads, as before.
ALTER TABLE variations ADD COLUMN payload_schema TEXT NOT NULL DEFAULT '[]';
