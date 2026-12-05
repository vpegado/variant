-- Retention, daily rollups and sampling for user journeys (issue #9, phase 3).

-- Raw sessions and events are deleted this many days after they started,
-- once their day has been rolled up.
ALTER TABLE services ADD COLUMN journey_retention_days INTEGER NOT NULL DEFAULT 30;
-- Share of sessions recorded (0 < rate <= 1), decided from the session key.
ALTER TABLE services ADD COLUMN journey_sample_rate REAL NOT NULL DEFAULT 1.0;

DROP TRIGGER services_journey_settings;
CREATE TRIGGER services_journey_settings
AFTER UPDATE OF journey_min_group, journey_utm_extended, journey_retention_days, journey_sample_rate ON services
BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = NEW.id;
END;

-- What the overview shows, per day of session start, so trends outlive the
-- raw data. Counts are exact; the minimum group size applies when read.
--   metric   name          detail   sessions  events
--   sessions ''            ''       started
--   landing  route         ''       sessions that landed there
--   exit     route         ''       sessions whose last page it was
--   outcome  outcome name  status   sessions  events
--   code     outcome name  code     sessions  events
CREATE TABLE journey_daily (
    service_id INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    day        INTEGER NOT NULL, -- days since 1970-01-01 (UTC)
    metric     TEXT    NOT NULL,
    name       TEXT    NOT NULL,
    detail     TEXT    NOT NULL,
    sessions   INTEGER NOT NULL,
    events     INTEGER NOT NULL,
    PRIMARY KEY (service_id, day, metric, name, detail)
) WITHOUT ROWID;

-- Days whose rollup is written (a day with no sessions is rolled up too).
CREATE TABLE journey_rolled_days (
    service_id INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    day        INTEGER NOT NULL,
    rolled_at  INTEGER NOT NULL,
    PRIMARY KEY (service_id, day)
) WITHOUT ROWID;
