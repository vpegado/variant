//! Daily journey rollups, the overview built from them, and retention.
//!
//! The overview is a sum of per-day aggregates: for days already rolled up it
//! reads `journey_daily`, for the rest it computes the same rows from raw
//! sessions and events. So its numbers are the same before and after the raw
//! data of a day is deleted.
//!
//! A background task rolls up each day once no session that started on it
//! can still change, then deletes raw sessions (with their pages, events and
//! exposures) older than the service's retention, in small batches through
//! the writer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::db::{self, Db, Write};
use crate::funnels::{DAY_MS, Window, shown};
use crate::journeys::JourneySettings;
use crate::writer::DbWriter;

/// One aggregate of one day (see migration 0009).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DailyRow {
    pub day: i64,
    pub metric: String,
    pub name: String,
    pub detail: String,
    pub sessions: i64,
    pub events: i64,
}

const UNNAMED: &str = "(unnamed)";

/// The aggregates of the days in `[from_day, to_day)`, from raw data.
async fn raw_rows(
    db: &Db,
    service_id: i64,
    from_day: i64,
    to_day: i64,
) -> db::Result<Vec<DailyRow>> {
    let q = |sql: &'static str| {
        sqlx::query_as::<_, DailyRow>(sql)
            .bind(service_id)
            .bind(from_day * DAY_MS)
            .bind(to_day * DAY_MS)
            .bind(UNNAMED)
    };
    let mut rows = Vec::new();
    rows.extend(
        q(
            "SELECT started_at / 86400000 AS day, 'sessions' AS metric, '' AS name, '' AS detail,
                  COUNT(*) AS sessions, 0 AS events
             FROM journey_sessions
            WHERE service_id = ?1 AND started_at >= ?2 AND started_at < ?3 AND ?4 IS NOT NULL
            GROUP BY 1",
        )
        .fetch_all(db)
        .await?,
    );
    rows.extend(
        q("SELECT s.started_at / 86400000 AS day, 'landing' AS metric, COALESCE(c.name, ?4) AS name,
                  '' AS detail, COUNT(*) AS sessions, 0 AS events
             FROM journey_sessions s LEFT JOIN journey_catalog c ON c.id = s.landing_route_id
            WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
              AND s.landing_route_id IS NOT NULL
            GROUP BY 1, 3")
        .fetch_all(db)
        .await?,
    );
    rows.extend(
        q(
            "SELECT day, 'exit' AS metric, COALESCE(c.name, ?4) AS name, '' AS detail,
                  COUNT(*) AS sessions, 0 AS events
             FROM (SELECT s.started_at / 86400000 AS day, e.name_id,
                          ROW_NUMBER() OVER (PARTITION BY e.session_id
                                             ORDER BY e.at DESC, e.page_id DESC, e.seq DESC) AS rn
                     FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
                    WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
                      AND e.kind = 'navigation') x
             LEFT JOIN journey_catalog c ON c.id = x.name_id
            WHERE rn = 1
            GROUP BY 1, 3",
        )
        .fetch_all(db)
        .await?,
    );
    rows.extend(
        q("SELECT s.started_at / 86400000 AS day, 'outcome' AS metric, COALESCE(c.name, ?4) AS name,
                  e.status AS detail, COUNT(DISTINCT e.session_id) AS sessions, COUNT(*) AS events
             FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
             LEFT JOIN journey_catalog c ON c.id = e.name_id
            WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3 AND e.kind = 'outcome'
            GROUP BY 1, 3, 4")
        .fetch_all(db)
        .await?,
    );
    rows.extend(
        q(
            "SELECT s.started_at / 86400000 AS day, 'code' AS metric, COALESCE(c.name, ?4) AS name,
                  e.code AS detail, COUNT(DISTINCT e.session_id) AS sessions, COUNT(*) AS events
             FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
             LEFT JOIN journey_catalog c ON c.id = e.name_id
            WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
              AND e.kind = 'outcome' AND e.code IS NOT NULL
            GROUP BY 1, 3, 4",
        )
        .fetch_all(db)
        .await?,
    );
    Ok(rows)
}

/// Days in `[from_day, to_day)` that are rolled up.
async fn rolled_days(
    db: &Db,
    service_id: i64,
    from_day: i64,
    to_day: i64,
) -> db::Result<HashSet<i64>> {
    let days: Vec<i64> = sqlx::query_scalar(
        "SELECT day FROM journey_rolled_days WHERE service_id = ?1 AND day >= ?2 AND day < ?3",
    )
    .bind(service_id)
    .bind(from_day)
    .bind(to_day)
    .fetch_all(db)
    .await?;
    Ok(days.into_iter().collect())
}

/// Every aggregate of the window: rolled-up days from rollups, others raw.
pub async fn daily_rows(db: &Db, service_id: i64, window: Window) -> db::Result<Vec<DailyRow>> {
    let (from, to) = (window.from.div_euclid(DAY_MS), window.to.div_euclid(DAY_MS));
    let rolled = rolled_days(db, service_id, from, to).await?;
    let mut rows: Vec<DailyRow> = sqlx::query_as(
        "SELECT day, metric, name, detail, sessions, events FROM journey_daily
          WHERE service_id = ?1 AND day >= ?2 AND day < ?3",
    )
    .bind(service_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?;
    // Raw data for the days not rolled up, in runs of consecutive days.
    let mut day = from;
    while day < to {
        if rolled.contains(&day) {
            day += 1;
            continue;
        }
        let start = day;
        while day < to && !rolled.contains(&day) {
            day += 1;
        }
        rows.extend(raw_rows(db, service_id, start, day).await?);
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// The overview

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ranked {
    pub name: String,
    pub sessions: i64,
}

/// Events per status of one outcome; each shown when drawn from at least *k* sessions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeRow {
    pub name: String,
    pub success: Option<i64>,
    pub error: Option<i64>,
    pub abandoned: Option<i64>,
    pub success_rate: Option<f64>,
    /// Success rate per day; null on days with fewer than *k* sessions with the outcome.
    pub daily_success_rate: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorCode {
    pub outcome: String,
    pub code: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub days: i64,
    pub min_group: i64,
    /// Raw sessions are kept this many days; older days come from rollups.
    pub retention_days: i64,
    pub sample_rate: f64,
    pub day_labels: Vec<String>,
    /// Sessions started per day; null when fewer than *k*.
    pub sessions_per_day: Vec<Option<i64>>,
    pub sessions: Option<i64>,
    pub landing_routes: Vec<Ranked>,
    pub exit_routes: Vec<Ranked>,
    pub outcomes: Vec<OutcomeRow>,
    pub error_codes: Vec<ErrorCode>,
}

const TOP: usize = 10;

pub async fn overview(
    db: &Db,
    service_id: i64,
    settings: JourneySettings,
    window: Window,
) -> db::Result<Overview> {
    let rows = daily_rows(db, service_id, window).await?;
    Ok(build_overview(&rows, settings, window))
}

fn build_overview(rows: &[DailyRow], settings: JourneySettings, window: Window) -> Overview {
    let k = settings.min_group;
    let first_day = window.from.div_euclid(DAY_MS);
    let days = window.days as usize;
    let slot = |day: i64| usize::try_from(day - first_day).ok().filter(|i| *i < days);

    let mut per_day = vec![0i64; days];
    // (metric, name) → sessions
    let mut ranked: HashMap<(&str, &str), i64> = HashMap::new();
    // outcome → status → (sessions, events)
    let mut outcomes: BTreeMap<&str, HashMap<&str, (i64, i64)>> = BTreeMap::new();
    // outcome → per day (sessions with any status, sessions with success, events, success events)
    let mut outcome_days: HashMap<&str, Vec<(i64, i64, i64)>> = HashMap::new();
    let mut codes: HashMap<(&str, &str), (i64, i64)> = HashMap::new();
    for r in rows {
        let Some(i) = slot(r.day) else { continue };
        match r.metric.as_str() {
            "sessions" => per_day[i] += r.sessions,
            "landing" | "exit" => {
                *ranked
                    .entry((r.metric.as_str(), r.name.as_str()))
                    .or_default() += r.sessions;
            }
            "outcome" => {
                let e = outcomes
                    .entry(r.name.as_str())
                    .or_default()
                    .entry(r.detail.as_str())
                    .or_default();
                e.0 += r.sessions;
                e.1 += r.events;
                let d = &mut outcome_days
                    .entry(r.name.as_str())
                    .or_insert_with(|| vec![(0, 0, 0); days])[i];
                // Sessions per status can overlap; the larger is a fair floor for k.
                d.0 = d.0.max(r.sessions);
                d.1 += r.events;
                if r.detail == "success" {
                    d.2 += r.events;
                }
            }
            "code" => {
                let e = codes
                    .entry((r.name.as_str(), r.detail.as_str()))
                    .or_default();
                e.0 += r.sessions;
                e.1 += r.events;
            }
            _ => {}
        }
    }
    let total: i64 = per_day.iter().sum();
    let top = |metric: &str| {
        let mut out: Vec<Ranked> = ranked
            .iter()
            .filter(|((m, _), n)| *m == metric && **n >= k)
            .map(|((_, name), n)| Ranked {
                name: (*name).to_owned(),
                sessions: *n,
            })
            .collect();
        out.sort_by(|a, b| b.sessions.cmp(&a.sessions).then(a.name.cmp(&b.name)));
        out.truncate(TOP);
        out
    };
    let outcome_rows = outcomes
        .iter()
        .filter_map(|(name, by_status)| {
            let get = |s: &str| by_status.get(s).copied().unwrap_or((0, 0));
            let (success, error, abandoned) = (get("success"), get("error"), get("abandoned"));
            let sessions = success.0.max(error.0).max(abandoned.0);
            let events = success.1 + error.1 + abandoned.1;
            let count = |(s, e): (i64, i64)| (s >= k).then_some(e);
            (sessions >= k).then(|| OutcomeRow {
                name: (*name).to_owned(),
                success: count(success),
                error: count(error),
                abandoned: count(abandoned),
                success_rate: (success.0 >= k && events > 0)
                    .then(|| success.1 as f64 / events as f64),
                daily_success_rate: outcome_days
                    .get(name)
                    .map(|d| {
                        d.iter()
                            .map(|(s, all, ok)| {
                                (*s >= k && *all > 0).then(|| *ok as f64 / *all as f64)
                            })
                            .collect()
                    })
                    .unwrap_or_else(|| vec![None; days]),
            })
        })
        .collect();
    let mut error_codes: Vec<ErrorCode> = codes
        .iter()
        .filter(|(_, (sessions, _))| *sessions >= k)
        .map(|((outcome, code), (_, events))| ErrorCode {
            outcome: (*outcome).to_owned(),
            code: (*code).to_owned(),
            count: *events,
        })
        .collect();
    error_codes.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(a.outcome.cmp(&b.outcome))
            .then(a.code.cmp(&b.code))
    });
    error_codes.truncate(TOP);
    Overview {
        days: window.days,
        min_group: k,
        retention_days: settings.retention_days,
        sample_rate: settings.sample_rate,
        day_labels: window.day_labels(),
        sessions_per_day: per_day.iter().map(|n| shown(*n, k)).collect(),
        sessions: shown(total, k),
        landing_routes: top("landing"),
        exit_routes: top("exit"),
        outcomes: outcome_rows,
        error_codes,
    }
}

// ---------------------------------------------------------------------------
// Rolling up and retention

/// Sessions last at most 4 hours and their last batch can arrive a little
/// later: a day is final this long after it ends.
const SETTLE_MS: i64 = 5 * 3600 * 1000;
/// Sessions deleted per write.
const PURGE_BATCH: i64 = 500;

/// What [`DbWriter`] runs for maintenance, inside its transaction.
#[derive(Debug, Clone)]
pub enum Maintenance {
    /// Replace a day's rollup and mark it rolled up.
    Rollup {
        service_id: i64,
        day: i64,
        rows: Vec<DailyRow>,
        at: i64,
    },
    /// Delete these sessions (pages, events and exposures go with them).
    Purge { ids: Vec<i64> },
}

pub async fn apply(conn: &mut sqlx::SqliteConnection, m: &Maintenance) -> sqlx::Result<()> {
    match m {
        Maintenance::Rollup {
            service_id,
            day,
            rows,
            at,
        } => {
            sqlx::query("DELETE FROM journey_daily WHERE service_id = ?1 AND day = ?2")
                .bind(service_id)
                .bind(day)
                .execute(&mut *conn)
                .await?;
            for r in rows {
                sqlx::query(
                    "INSERT INTO journey_daily (service_id, day, metric, name, detail, sessions, events)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .bind(service_id)
                .bind(day)
                .bind(&r.metric)
                .bind(&r.name)
                .bind(&r.detail)
                .bind(r.sessions)
                .bind(r.events)
                .execute(&mut *conn)
                .await?;
            }
            sqlx::query(
                "INSERT INTO journey_rolled_days (service_id, day, rolled_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (service_id, day) DO UPDATE SET rolled_at = excluded.rolled_at",
            )
            .bind(service_id)
            .bind(day)
            .bind(at)
            .execute(&mut *conn)
            .await?;
        }
        Maintenance::Purge { ids } => {
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!("DELETE FROM journey_sessions WHERE id IN ({placeholders})");
                let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
                for id in chunk {
                    q = q.bind(id);
                }
                q.execute(&mut *conn).await?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MaintenanceReport {
    pub days_rolled_up: usize,
    pub sessions_deleted: usize,
}

/// Roll up every final day that isn't yet, then delete raw sessions past
/// each service's retention whose day is rolled up. `now` is a parameter
/// so tests can move time.
pub async fn maintain(db: &Db, writer: &DbWriter, now: i64) -> db::Result<MaintenanceReport> {
    let mut report = MaintenanceReport::default();
    // Days that ended at least SETTLE_MS ago.
    let final_before = (now - SETTLE_MS).div_euclid(DAY_MS);
    let pending: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT DISTINCT s.service_id, s.started_at / 86400000 AS day FROM journey_sessions s
          WHERE s.started_at < ?1
            AND NOT EXISTS (SELECT 1 FROM journey_rolled_days r
                             WHERE r.service_id = s.service_id AND r.day = s.started_at / 86400000)
          ORDER BY 1, 2",
    )
    .bind(final_before * DAY_MS)
    .fetch_all(db)
    .await?;
    for (service_id, day) in pending {
        let rows = raw_rows(db, service_id, day, day + 1).await?;
        writer
            .write(
                db,
                vec![Write::JourneyMaintenance(Box::new(Maintenance::Rollup {
                    service_id,
                    day,
                    rows,
                    at: now,
                }))],
            )
            .await?;
        report.days_rolled_up += 1;
    }

    let services: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, journey_retention_days FROM services")
            .fetch_all(db)
            .await?;
    let today = now.div_euclid(DAY_MS);
    for (service_id, retention_days) in services {
        // Keep `retention_days` days, today included.
        let keep_from = (today - retention_days + 1) * DAY_MS;
        loop {
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT s.id FROM journey_sessions s
                  WHERE s.service_id = ?1 AND s.started_at < ?2
                    AND EXISTS (SELECT 1 FROM journey_rolled_days r
                                 WHERE r.service_id = s.service_id AND r.day = s.started_at / 86400000)
                  LIMIT ?3",
            )
            .bind(service_id)
            .bind(keep_from)
            .bind(PURGE_BATCH)
            .fetch_all(db)
            .await?;
            if ids.is_empty() {
                break;
            }
            let n = ids.len();
            writer
                .write(
                    db,
                    vec![Write::JourneyMaintenance(Box::new(Maintenance::Purge {
                        ids,
                    }))],
                )
                .await?;
            report.sessions_deleted += n;
            if (n as i64) < PURGE_BATCH {
                break;
            }
            // Let ingest in between batches.
            tokio::task::yield_now().await;
        }
    }
    Ok(report)
}

/// Run [`maintain`] a minute after start, then every hour.
pub fn spawn(db: Db, writer: Arc<DbWriter>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            match maintain(&db, &writer, db::now_ms()).await {
                Ok(r) if r != MaintenanceReport::default() => tracing::info!(
                    days_rolled_up = r.days_rolled_up,
                    sessions_deleted = r.sessions_deleted,
                    "journey maintenance"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "journey maintenance failed"),
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}
