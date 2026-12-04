//! Fill a new database with traffic-shaped data.
//!
//! What it makes: organization `bench`, team `load`, `--services` services
//! (each with an API key and two context parameters), each with `--variations`
//! running experiments of `--variants` variants. Per experiment it writes
//! `--events` events: impressions from the experiment's exposed units (about
//! three per unit, each unit with a sticky assignment) and conversions
//! (goals `purchase` with a value, and `signup`), spread over `--days` days.
//! Treatments convert a little better than control, so results look real.
//!
//! The database is created with the server's own migrations, so it is
//! exactly what `variant serve` would make. Rows are bulk-inserted with the
//! event indexes dropped, which are rebuilt at the end.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use anyhow::{Context, bail};
use serde_json::json;
use sqlx::{AssertSqlSafe, SqliteConnection};
use variant_server::{db, engine::Status, web::auth::hash_password};

use crate::rng::Rng;

/// A count that accepts 10k, 1M, 50M or plain numbers.
#[derive(Debug, Clone, Copy)]
pub struct Count(pub u64);

impl FromStr for Count {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().replace('_', "");
        let (num, mult) = match s.chars().last() {
            Some('k' | 'K') => (&s[..s.len() - 1], 1_000.0),
            Some('m' | 'M') => (&s[..s.len() - 1], 1_000_000.0),
            Some('g' | 'G' | 'b' | 'B') => (&s[..s.len() - 1], 1_000_000_000.0),
            _ => (s.as_str(), 1.0),
        };
        let n: f64 = num
            .parse()
            .map_err(|_| format!("“{s}” is not a count like 10k, 1M or 2500"))?;
        if !n.is_finite() || n < 0.0 {
            return Err("counts are positive".into());
        }
        Ok(Count((n * mult).round() as u64))
    }
}

impl std::fmt::Display for Count {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&human(self.0))
    }
}

pub fn human(n: u64) -> String {
    match n {
        n if n >= 1_000_000 && n % 1_000_000 == 0 => format!("{}M", n / 1_000_000),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 && n % 1_000 == 0 => format!("{}k", n / 1_000),
        n => n.to_string(),
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    /// The database file to create, e.g. data/1m.db. Its manifest is written next to it.
    #[arg(long)]
    db: PathBuf,
    /// Replace the database if it exists.
    #[arg(long)]
    force: bool,
    #[arg(long, default_value_t = 1)]
    services: u32,
    /// Running experiments per service.
    #[arg(long, default_value_t = 10)]
    variations: u32,
    /// Variants per experiment, control included.
    #[arg(long, default_value_t = 3)]
    variants: u32,
    /// Events (impressions and conversions) per experiment: 10k, 1M, 50M…
    #[arg(long, default_value = "100k")]
    events: Count,
    /// Distinct units (visitors) per service. An experiment exposes up to this many.
    #[arg(long, default_value = "100k")]
    units: Count,
    /// Share of exposed units that convert.
    #[arg(long, default_value_t = 0.08)]
    conversion_rate: f64,
    /// Spread events over this many days, ending now.
    #[arg(long, default_value_t = 30)]
    days: i64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

/// Rows per INSERT statement and per transaction.
const ROWS_PER_INSERT: usize = 1_000;
const ROWS_PER_TX: u64 = 250_000;

pub async fn run(a: Args) -> anyhow::Result<()> {
    if a.variants < 2 {
        bail!("an experiment needs at least 2 variants");
    }
    if a.services == 0 || a.variations == 0 || a.units.0 == 0 {
        bail!("--services, --variations and --units must be at least 1");
    }
    if !(0.0..=1.0).contains(&a.conversion_rate) {
        bail!("--conversion-rate is a share between 0 and 1");
    }
    let manifest_path = manifest_path(&a.db);
    if a.db.exists() {
        if !a.force {
            bail!("{} exists; pass --force to replace it", a.db.display());
        }
        for p in [
            a.db.clone(),
            sidecar(&a.db, "-wal"),
            sidecar(&a.db, "-shm"),
            manifest_path.clone(),
        ] {
            let _ = std::fs::remove_file(p);
        }
    }
    if let Some(dir) = a.db.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }

    let started = Instant::now();
    let pool = db::connect(&format!("sqlite://{}", a.db.display()))
        .await
        .context("creating the database")?;
    let mut rng = Rng::new(a.seed);

    // -- The hierarchy and a dashboard user ---------------------------------
    let password = format!("bench-{}", rng.hex(16));
    db::upsert_user(&pool, "bench@example.com", &hash_password(&password)?).await?;
    let org = db::create_org(&pool, "Bench", "bench").await?;
    let team = db::create_team(&pool, org, "Load", "load").await?;
    let now = db::now_ms();
    let span = a.days.max(1) * 86_400_000;
    let mut plan = Vec::new();
    for s in 1..=a.services {
        let service = db::create_service(
            &pool,
            team,
            &format!("Service {s}"),
            &format!("svc-{s}"),
            "Generated by variant-bench",
        )
        .await?;
        let api_key = format!("vk_bench{s:03}{}", rng.hex(32));
        db::create_api_key(&pool, service, "bench", Some(&api_key)).await?;
        db::create_context_param(&pool, service, "country", "string", "").await?;
        db::create_context_param(&pool, service, "plan", "string", "").await?;
        let mut variations = Vec::new();
        for v in 1..=a.variations {
            let key = format!("exp-{v}");
            let id =
                db::create_variation(&pool, service, &key, &format!("Experiment {v}"), "").await?;
            for extra in 3..=a.variants {
                db::create_variant(
                    &pool,
                    id,
                    &format!("variant-{extra}"),
                    &format!("Variant {extra}"),
                    1,
                    "null",
                )
                .await?;
            }
            db::set_variation_status(&pool, id, Status::Running, None).await?;
            sqlx::query("UPDATE variations SET started_at = ?2, created_at = ?2 WHERE id = ?1")
                .bind(id)
                .bind(now - span)
                .execute(&pool)
                .await?;
            let variant_ids: Vec<i64> = db::list_variants(&pool, id)
                .await?
                .into_iter()
                .map(|x| x.id)
                .collect();
            variations.push((id, key, variant_ids));
        }
        plan.push((s, service, api_key, variations));
    }

    // -- Bulk data -------------------------------------------------------------
    let mut conn = pool.acquire().await?;
    let c: &mut SqliteConnection = &mut conn;
    for pragma in [
        "PRAGMA synchronous = OFF",
        "PRAGMA temp_store = MEMORY",
        "PRAGMA cache_size = -262144",
        "DROP INDEX events_stats",
        "DROP INDEX events_time",
        "DROP INDEX assignments_unit",
    ] {
        sqlx::query(pragma).execute(&mut *c).await?;
    }

    let total_variations = u64::from(a.services) * u64::from(a.variations);
    let total_events = a.events.0 * total_variations;
    eprintln!(
        "Generating {} services × {} experiments × {} events = {} events, up to {} units per service…",
        a.services,
        a.variations,
        a.events,
        human(total_events),
        a.units
    );
    let mut w = Writer::new(c, total_events);
    let mut manifest_services = Vec::new();
    let mut min_exposed = u64::MAX;
    for (s, service, api_key, variations) in &plan {
        let mut manifest_variations = Vec::new();
        for (variation, key, variant_ids) in variations {
            let shape = Shape::new(a.events.0, a.units.0, a.conversion_rate);
            min_exposed = min_exposed.min(shape.exposed);
            // Sticky assignment of each exposed unit.
            let variant_of: Vec<u8> = (0..shape.exposed)
                .map(|_| rng.below(variant_ids.len() as u64) as u8)
                .collect();
            for (u, &x) in variant_of.iter().enumerate() {
                let at = now - span + rng.below(span as u64) as i64;
                w.assignment(
                    *variation,
                    unit_id(*s, u as u64),
                    variant_ids[x as usize],
                    at,
                )
                .await?;
            }
            // Impressions: every exposed unit at least once, the rest at random.
            for i in 0..shape.impressions {
                let u = if i < shape.exposed {
                    i
                } else {
                    rng.below(shape.exposed)
                };
                let at = now - span + rng.below(span as u64) as i64;
                w.event(Event {
                    variation: *variation,
                    variant: variant_ids[variant_of[u as usize] as usize],
                    unit: unit_id(*s, u),
                    conversion: None,
                    at,
                })
                .await?;
            }
            // Conversions: treatment k converts (1 + 0.05·k) times as often as control.
            let best = 1.0 + 0.05 * (variant_ids.len() - 1) as f64;
            let mut made = 0;
            while made < shape.conversions {
                let u = rng.below(shape.exposed);
                let x = variant_of[u as usize];
                if !rng.chance((1.0 + 0.05 * f64::from(x)) / best) {
                    continue;
                }
                let conversion = if rng.chance(0.7) {
                    ("purchase", Some((50 + rng.below(1950)) as f64))
                } else {
                    ("signup", None)
                };
                let at = now - span + rng.below(span as u64) as i64;
                w.event(Event {
                    variation: *variation,
                    variant: variant_ids[x as usize],
                    unit: unit_id(*s, u),
                    conversion: Some(conversion),
                    at,
                })
                .await?;
                made += 1;
            }
            manifest_variations.push(json!({
                "id": variation, "key": key, "events": a.events.0,
                "impressions": shape.impressions, "conversions": shape.conversions,
                "exposedUnits": shape.exposed,
            }));
        }
        manifest_services.push(json!({
            "id": service,
            "path": format!("bench/load/svc-{s}"),
            "apiKey": api_key,
            "unitPrefix": format!("u{s}-"),
            "variations": manifest_variations,
        }));
    }
    w.finish().await?;
    let (events, assignments) = (w.events, w.assignments);
    drop(w);

    eprintln!("Rebuilding indexes…");
    let index_started = Instant::now();
    for sql in [
        "CREATE INDEX events_stats ON events (variation_id, kind, variant_id, goal)",
        "CREATE INDEX events_time ON events (variation_id, created_at)",
        "CREATE INDEX assignments_unit ON assignments (unit_id)",
        "PRAGMA wal_checkpoint(TRUNCATE)",
    ] {
        sqlx::query(sql).execute(&mut *conn).await?;
    }
    let index_secs = index_started.elapsed().as_secs_f64();
    drop(conn);
    pool.close().await;

    let bytes = file_size(&a.db) + file_size(&sidecar(&a.db, "-wal"));
    let secs = started.elapsed().as_secs_f64();
    let db_path = std::fs::canonicalize(&a.db)?;
    let manifest = json!({
        "database": db_path,
        "databaseUrl": format!("sqlite://{}", db_path.display()),
        "seed": a.seed,
        "generatedAt": now,
        "settings": {
            "services": a.services, "variationsPerService": a.variations,
            "variantsPerVariation": a.variants, "eventsPerVariation": a.events.0,
            "unitsPerService": a.units.0, "conversionRate": a.conversion_rate, "days": a.days,
        },
        "totals": {
            "events": events, "assignments": assignments, "bytes": bytes,
            "bytesPerMillionEvents": (bytes as f64 / (events.max(1) as f64 / 1e6)).round(),
            "seconds": (secs * 10.0).round() / 10.0,
        },
        "dashboard": { "email": "bench@example.com", "password": password },
        // Units u{service}-0 … u{service}-{n-1} are in every experiment of their
        // service: use them as returning units. Higher numbers are new units.
        "returningUnitsPerService": min_exposed,
        "services": manifest_services,
    });
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;

    println!(
        "{}: {} events and {} assignments in {:.1} s (indexes {:.1} s), {} on disk ({:.0} MB per million events)",
        a.db.display(),
        human(events),
        human(assignments),
        secs,
        index_secs,
        megabytes(bytes),
        bytes as f64 / 1e6 / (events.max(1) as f64 / 1e6),
    );
    println!("Manifest: {}", manifest_path.display());
    Ok(())
}

/// How one experiment's events split up.
struct Shape {
    exposed: u64,
    impressions: u64,
    conversions: u64,
}

impl Shape {
    fn new(events: u64, units: u64, conversion_rate: f64) -> Self {
        // About three impressions per exposed unit, limited by the units available.
        let exposed = (events / 3).clamp(1, units);
        let conversions =
            ((exposed as f64 * conversion_rate * 1.25).round() as u64).min(events / 2);
        Self {
            exposed,
            impressions: events.saturating_sub(conversions).max(exposed.min(events)),
            conversions,
        }
    }
}

fn unit_id(service: u32, n: u64) -> String {
    format!("u{service}-{n}")
}

struct Event {
    variation: i64,
    variant: i64,
    unit: String,
    /// (goal, value) for a conversion; None for an impression.
    conversion: Option<(&'static str, Option<f64>)>,
    at: i64,
}

/// Batches rows into multi-row INSERTs inside large transactions.
struct Writer<'c> {
    conn: &'c mut SqliteConnection,
    events_buf: Vec<Event>,
    assign_buf: Vec<(i64, String, i64, i64)>,
    in_tx: u64,
    events: u64,
    assignments: u64,
    total: u64,
    started: Instant,
    last_report: Instant,
}

impl<'c> Writer<'c> {
    fn new(conn: &'c mut SqliteConnection, total: u64) -> Self {
        Self {
            conn,
            events_buf: Vec::with_capacity(ROWS_PER_INSERT),
            assign_buf: Vec::with_capacity(ROWS_PER_INSERT),
            in_tx: 0,
            events: 0,
            assignments: 0,
            total,
            started: Instant::now(),
            last_report: Instant::now(),
        }
    }

    async fn event(&mut self, e: Event) -> anyhow::Result<()> {
        self.events_buf.push(e);
        if self.events_buf.len() == ROWS_PER_INSERT {
            self.flush_events().await?;
        }
        Ok(())
    }

    async fn assignment(
        &mut self,
        variation: i64,
        unit: String,
        variant: i64,
        at: i64,
    ) -> anyhow::Result<()> {
        self.assign_buf.push((variation, unit, variant, at));
        if self.assign_buf.len() == ROWS_PER_INSERT {
            self.flush_assignments().await?;
        }
        Ok(())
    }

    async fn begin_if_needed(&mut self) -> anyhow::Result<()> {
        if self.in_tx == 0 {
            sqlx::query("BEGIN").execute(&mut *self.conn).await?;
        }
        Ok(())
    }

    async fn rows_written(&mut self, n: u64) -> anyhow::Result<()> {
        self.in_tx += n;
        if self.in_tx >= ROWS_PER_TX {
            sqlx::query("COMMIT").execute(&mut *self.conn).await?;
            self.in_tx = 0;
        }
        if self.last_report.elapsed().as_secs() >= 5 {
            self.last_report = Instant::now();
            let rate = self.events as f64 / self.started.elapsed().as_secs_f64();
            eprintln!(
                "  {} / {} events ({:.0}%), {:.0}k events/s",
                human(self.events),
                human(self.total),
                100.0 * self.events as f64 / self.total.max(1) as f64,
                rate / 1e3
            );
        }
        Ok(())
    }

    async fn flush_events(&mut self) -> anyhow::Result<()> {
        if self.events_buf.is_empty() {
            return Ok(());
        }
        self.begin_if_needed().await?;
        let sql = format!(
            "INSERT INTO events (variation_id, variant_id, unit_id, kind, goal, value, created_at) VALUES {}",
            vec!["(?,?,?,?,?,?,?)"; self.events_buf.len()].join(",")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for e in &self.events_buf {
            let (kind, goal, value) = match e.conversion {
                Some((goal, value)) => ("conversion", Some(goal), value),
                None => ("impression", None, None),
            };
            q = q
                .bind(e.variation)
                .bind(e.variant)
                .bind(e.unit.as_str())
                .bind(kind)
                .bind(goal)
                .bind(value)
                .bind(e.at);
        }
        q.execute(&mut *self.conn).await?;
        let n = self.events_buf.len() as u64;
        self.events += n;
        self.events_buf.clear();
        self.rows_written(n).await
    }

    async fn flush_assignments(&mut self) -> anyhow::Result<()> {
        if self.assign_buf.is_empty() {
            return Ok(());
        }
        self.begin_if_needed().await?;
        let sql = format!(
            "INSERT INTO assignments (variation_id, unit_id, variant_id, assigned_at) VALUES {}",
            vec!["(?,?,?,?)"; self.assign_buf.len()].join(",")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for (variation, unit, variant, at) in &self.assign_buf {
            q = q
                .bind(*variation)
                .bind(unit.as_str())
                .bind(*variant)
                .bind(*at);
        }
        q.execute(&mut *self.conn).await?;
        let n = self.assign_buf.len() as u64;
        self.assignments += n;
        self.assign_buf.clear();
        self.rows_written(n).await
    }

    async fn finish(&mut self) -> anyhow::Result<()> {
        self.flush_assignments().await?;
        self.flush_events().await?;
        if self.in_tx > 0 {
            sqlx::query("COMMIT").execute(&mut *self.conn).await?;
            self.in_tx = 0;
        }
        Ok(())
    }
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn manifest_path(db: &Path) -> PathBuf {
    sidecar(db, ".manifest.json")
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn megabytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts() {
        assert_eq!("10k".parse::<Count>().unwrap().0, 10_000);
        assert_eq!("1M".parse::<Count>().unwrap().0, 1_000_000);
        assert_eq!("2.5m".parse::<Count>().unwrap().0, 2_500_000);
        assert_eq!("1_000".parse::<Count>().unwrap().0, 1_000);
        assert!("lots".parse::<Count>().is_err());
        assert_eq!(human(50_000_000), "50M");
        assert_eq!(human(1_500_000), "1.5M");
    }

    #[test]
    fn shapes_add_up() {
        let s = Shape::new(1_000_000, 100_000, 0.08);
        assert_eq!(s.exposed, 100_000);
        assert_eq!(s.conversions, 10_000);
        assert_eq!(s.impressions + s.conversions, 1_000_000);
        // Few events: every event is an impression of its own unit, at most.
        let s = Shape::new(10, 100_000, 0.08);
        assert_eq!(s.exposed, 3);
        assert!(s.impressions >= s.exposed);
    }
}
