//! `variant-bench journeys`: user journeys as they grow (issue #9).
//!
//! For each size it generates a service with one running experiment (as
//! `generate` does, with little experiment data), then fills that many
//! journey sessions over the last 28 days. Sessions are shaped like a shop:
//! home, products, buy clicks, the cart, purchases and some errors. The daily
//! rollups are made as the server's hourly job makes them, and the time this
//! takes is measured. Then it starts a release server on a copy and measures:
//!
//! - the dashboard's journeys overview, a 3-step funnel (also split by
//!   variant) and the paths 3 steps on from the home page, over 30 days, a few
//!   times each;
//! - `POST /api/v1/journeys` at each concurrency: one batch per new visit,
//!   with 5 events;
//! - the size of the journey tables, per million events.
//!
//! Results go to `results/<label>-journeys-<time>.md` and `.json`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use variant_server::{db, rollups, writer::DbWriter};

use crate::dashboard::{Dashboard, duration, megabytes, object_sizes, timing};
use crate::generate::{Count, human};
use crate::load::{self, Scenario, Step};
use crate::rng::Rng;
use crate::run::{Server, free_port, machine, remove_db};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Names this machine in the results, e.g. laptop or vm-2vcpu.
    #[arg(long, default_value = "local")]
    label: String,
    /// The server binary (build it with `cargo build --release` in server/).
    #[arg(long, default_value = "../server/target/release/variant")]
    server: PathBuf,
    /// Where datasets are generated and kept.
    #[arg(long, default_value = "data")]
    data: PathBuf,
    /// Where results are written.
    #[arg(long, default_value = "results")]
    results: PathBuf,
    /// Journey sessions, one dataset each.
    #[arg(long, value_delimiter = ',', default_value = "10k,100k,1M")]
    sizes: Vec<Count>,
    /// Timed requests per page.
    #[arg(long, default_value_t = 3)]
    runs: usize,
    /// Seconds per ingest step.
    #[arg(long, default_value_t = 10.0)]
    duration: f64,
    /// Concurrent clients sending journeys, one step each.
    #[arg(long, value_delimiter = ',', default_value = "1,8,32")]
    clients: Vec<usize>,
    /// Generate the datasets again even if they exist.
    #[arg(long)]
    regenerate: bool,
}

/// Days the sessions span, ending yesterday: within the default retention,
/// so nothing is purged and every day is rolled up.
const DAYS: i64 = 28;
const DAY_MS: i64 = 86_400_000;
const PRODUCTS: [&str; 6] = ["ember", "ash", "flint", "slate", "moss", "tide"];
/// Rows per multi-row INSERT, and sessions per transaction.
const CHUNK: usize = 100;
const SESSIONS_PER_TX: usize = 5_000;

pub async fn run(a: Args) -> anyhow::Result<()> {
    if !a.server.exists() {
        bail!(
            "no server binary at {}; build it with `cargo build --release` in server/",
            a.server.display()
        );
    }
    std::fs::create_dir_all(&a.data)?;
    std::fs::create_dir_all(&a.results)?;
    let machine = machine();
    eprintln!(
        "Machine: {}",
        machine["summary"].as_str().unwrap_or_default()
    );
    let started = Instant::now();
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M").to_string();
    let base = a.results.join(format!("{}-journeys-{stamp}", a.label));
    let mut sizes = Vec::new();
    for size in &a.sizes {
        sizes.push(measure_size(&a, *size, &base).await?);
    }
    let md = report(&a, &machine, &sizes);
    std::fs::write(base.with_extension("md"), &md)?;
    std::fs::write(
        base.with_extension("json"),
        serde_json::to_string_pretty(&json!({
            "label": a.label, "machine": machine,
            "settings": { "runs": a.runs, "duration": a.duration, "clients": a.clients },
            "sizes": sizes,
        }))? + "\n",
    )?;
    println!("{md}");
    eprintln!(
        "Done in {:.0} s. Results: {}.md and .json",
        started.elapsed().as_secs_f64(),
        base.display()
    );
    Ok(())
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Generated {
    sessions: u64,
    events: u64,
    service_id: i64,
    funnel_id: i64,
    generate_seconds: f64,
    rollup_seconds: f64,
    days_rolled_up: u64,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SizeResult {
    #[serde(flatten)]
    generated: Generated,
    database_bytes: u64,
    /// Bytes of the journey tables and their indexes.
    journey_bytes: u64,
    objects: Vec<(String, u64)>,
    overview_ms: Vec<f64>,
    funnel_ms: Vec<f64>,
    funnel_by_variant_ms: Vec<f64>,
    paths_ms: Vec<f64>,
    ingest: Vec<Step>,
}

async fn measure_size(a: &Args, size: Count, base: &Path) -> anyhow::Result<SizeResult> {
    let name = format!("journeys-{}", human(size.0).to_lowercase());
    let db_path = a.data.join(format!("{name}.db"));
    let manifest_path = a.data.join(format!("{name}.db.manifest.json"));
    let generated_path = a.data.join(format!("{name}.db.journeys.json"));
    if a.regenerate || !generated_path.exists() {
        eprintln!("Generating {name} ({size} sessions)…");
        let status = Command::new(std::env::current_exe()?)
            .args(["generate", "--force", "--db"])
            .arg(&db_path)
            .args(["--variations", "1", "--events", "10k", "--units", "10k"])
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            bail!("generating {name} failed");
        }
        let generated = generate(&db_path, size.0).await?;
        std::fs::write(&generated_path, serde_json::to_string_pretty(&generated)?)?;
    }
    let generated: Generated = serde_json::from_str(&std::fs::read_to_string(&generated_path)?)?;
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?,
    )?;
    let objects = object_sizes(&db_path).await?;
    let journey_bytes = objects
        .iter()
        .filter(|(n, _)| n.contains("journey"))
        .map(|(_, b)| *b)
        .sum();
    let database_bytes = std::fs::metadata(&db_path)?.len();

    let copy = a.data.join(format!("run-{name}.db"));
    remove_db(&copy);
    std::fs::copy(&db_path, &copy).with_context(|| format!("copying {}", db_path.display()))?;
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}");
    let log = PathBuf::from(format!("{}-{name}.server.log", base.display()));
    let server = Server::start(&a.server, &copy, port, &log)?;
    server.wait_ready(&url).await?;
    let result = measure_server(a, &manifest, &generated, &url).await;
    drop(server);
    remove_db(&copy);
    let (mut timed, ingest) = result?;
    let paths_ms = timed.pop().unwrap_or_default();
    let funnel_by_variant_ms = timed.pop().unwrap_or_default();
    let funnel_ms = timed.pop().unwrap_or_default();
    let overview_ms = timed.pop().unwrap_or_default();
    Ok(SizeResult {
        generated,
        database_bytes,
        journey_bytes,
        objects,
        overview_ms,
        funnel_ms,
        funnel_by_variant_ms,
        paths_ms,
        ingest,
    })
}

async fn measure_server(
    a: &Args,
    manifest: &Value,
    generated: &Generated,
    url: &str,
) -> anyhow::Result<(Vec<Vec<f64>>, Vec<Step>)> {
    let dash = Dashboard::sign_in(url, manifest).await?;
    let (sid, fid) = (generated.service_id, generated.funnel_id);
    let variation = manifest["services"][0]["variations"][0]["key"]
        .as_str()
        .context("the manifest has no variation")?;
    let pages = [
        format!("/dash/services/{sid}/journeys?days=30"),
        format!("/dash/services/{sid}/funnels/{fid}?days=30"),
        format!("/dash/services/{sid}/funnels/{fid}?days=30&by=variation:{variation}"),
        format!("/dash/services/{sid}/journeys/paths?from=%2F&direction=next&depth=3&days=30"),
    ];
    let mut timed = Vec::new();
    for path in &pages {
        eprintln!("  GET {path} × {}…", a.runs);
        let mut ms = Vec::new();
        for _ in 0..a.runs {
            ms.push(dash.get(path).await?);
        }
        timed.push(ms);
    }
    let load_manifest: load::Manifest = serde_json::from_value(manifest.clone())?;
    let ingest = load::run_scenarios(
        &load_manifest,
        url,
        &[("journeys-5", Scenario::Journeys)],
        &a.clients,
        a.duration,
        1.0,
    )
    .await?;
    Ok((timed, ingest))
}

// ---------------------------------------------------------------------------
// Generating journeys

/// One session's events: (kind, catalog name, status, code, props).
type Ev = (
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
    Option<String>,
);

/// A visit to a shop: home, then maybe products, a buy click, the cart and a purchase.
fn visit(rng: &mut Rng) -> Vec<Ev> {
    let mut e: Vec<Ev> = vec![("navigation", Some("/"), None, None, None)];
    e.push(("exposure", None, None, None, None));
    if rng.chance(0.2) {
        e.push(("navigation", Some("/about"), None, None, None));
        if rng.chance(0.5) {
            return e;
        }
    }
    if !rng.chance(0.7) {
        return e;
    }
    for _ in 0..1 + rng.below(3) {
        e.push(("navigation", Some("/products/:id"), None, None, None));
    }
    if !rng.chance(0.5) {
        return e;
    }
    let product = PRODUCTS[rng.below(PRODUCTS.len() as u64) as usize];
    e.push((
        "interaction",
        Some("buy_click"),
        None,
        None,
        Some(json!({ "product": product }).to_string()),
    ));
    e.push(("navigation", Some("/cart"), None, None, None));
    if rng.chance(0.6) {
        e.push(("navigation", Some("/checkout"), None, None, None));
        if rng.chance(0.8) {
            e.push(("outcome", Some("purchase"), Some("success"), None, None));
        } else {
            e.push((
                "outcome",
                Some("purchase"),
                Some("error"),
                Some("payment_declined"),
                None,
            ));
        }
    }
    e
}

async fn generate(path: &Path, sessions: u64) -> anyhow::Result<Generated> {
    let started = Instant::now();
    let pool = db::connect(&format!("sqlite://{}", path.display())).await?;
    let service_id: i64 = sqlx::query_scalar("SELECT id FROM services ORDER BY id LIMIT 1")
        .fetch_one(&pool)
        .await?;
    let (variation_id,): (i64,) =
        sqlx::query_as("SELECT id FROM variations WHERE service_id = ?1 ORDER BY id LIMIT 1")
            .bind(service_id)
            .fetch_one(&pool)
            .await?;
    let variants: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM variants WHERE variation_id = ?1 ORDER BY id")
            .bind(variation_id)
            .fetch_all(&pool)
            .await?;
    let now = db::now_ms();

    // The catalog and a funnel.
    let products = json!({ "product": { "type": "enum", "values": PRODUCTS } }).to_string();
    let mut catalog = std::collections::HashMap::new();
    for (kind, name, props, codes) in [
        ("route", "/", "{}", "[]"),
        ("route", "/about", "{}", "[]"),
        ("route", "/products/:id", "{}", "[]"),
        ("route", "/cart", "{}", "[]"),
        ("route", "/checkout", "{}", "[]"),
        ("interaction", "buy_click", products.as_str(), "[]"),
        ("outcome", "purchase", "{}", r#"["payment_declined"]"#),
    ] {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO journey_catalog (service_id, kind, name, properties, codes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(service_id)
        .bind(kind)
        .bind(name)
        .bind(props)
        .bind(codes)
        .bind(now)
        .fetch_one(&pool)
        .await?;
        catalog.insert(name, id);
    }
    let steps = json!([
        { "kind": "navigation", "name": "/" },
        { "kind": "interaction", "name": "buy_click" },
        { "kind": "outcome", "name": "purchase", "status": "success" },
    ]);
    let funnel_id: i64 = sqlx::query_scalar(
        "INSERT INTO funnels (service_id, key, name, steps, created_at, updated_at)
         VALUES (?1, 'checkout', 'Checkout', ?2, ?3, ?3) RETURNING id",
    )
    .bind(service_id)
    .bind(steps.to_string())
    .bind(now)
    .fetch_one(&pool)
    .await?;

    // Sessions, pages, events and exposures, with ids given here.
    let mut rng = Rng::new(9);
    let today = now.div_euclid(DAY_MS);
    let devices = ["desktop", "desktop", "mobile", "mobile", "mobile", "tablet"];
    let countries = ["SE", "NO", "DK", "FI", "DE", "US"];
    let mut conn = pool.acquire().await?;
    let mut events_total = 0u64;
    let mut last_report = Instant::now();
    let mut s = 0u64;
    while s < sessions {
        sqlx::query("BEGIN").execute(&mut *conn).await?;
        let end = (s + SESSIONS_PER_TX as u64).min(sessions);
        let (mut sess, mut pages, mut evs, mut exps) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for id in s + 1..=end {
            let id = id as i64;
            let day = today - 1 - rng.below(DAYS as u64) as i64;
            let start = day * DAY_MS + rng.below(DAY_MS as u64 - 3_600_000) as i64;
            let variant = variants[rng.below(variants.len() as u64) as usize];
            let events = visit(&mut rng);
            let mut at = start;
            for (seq, (kind, name, status, code, props)) in events.iter().enumerate() {
                let (vn, vt) = if *kind == "exposure" {
                    (Some(variation_id), Some(variant))
                } else {
                    (None, None)
                };
                evs.push((
                    id,
                    seq as i64,
                    at,
                    *kind,
                    name.map(|n| catalog[n]),
                    *status,
                    *code,
                    props.clone(),
                    vn,
                    vt,
                ));
                at += 2_000 + rng.below(60_000) as i64;
            }
            sess.push((
                id,
                start,
                at,
                events.len() as i64,
                devices[rng.below(devices.len() as u64) as usize],
                countries[rng.below(countries.len() as u64) as usize],
            ));
            pages.push((id, format!("{:064x}", id), start));
            exps.push((id, variant));
        }
        for chunk in sess.chunks(CHUNK) {
            let sql = format!(
                "INSERT INTO journey_sessions (id, service_id, key_hash, key_kind, started_at, last_seen_at, events, device, country, landing_route_id) VALUES {}",
                vec!["(?, ?, NULL, 'derived', ?, ?, ?, ?, ?, ?)"; chunk.len()].join(",")
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for r in chunk {
                q = q
                    .bind(r.0)
                    .bind(service_id)
                    .bind(r.1)
                    .bind(r.2)
                    .bind(r.3)
                    .bind(r.4)
                    .bind(r.5)
                    .bind(catalog["/"]);
            }
            q.execute(&mut *conn).await?;
        }
        for chunk in pages.chunks(CHUNK) {
            let sql = format!(
                "INSERT INTO journey_pages (id, service_id, page_key, session_id, created_at) VALUES {}",
                vec!["(?, ?, ?, ?, ?)"; chunk.len()].join(",")
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for r in chunk {
                q = q.bind(r.0).bind(service_id).bind(&r.1).bind(r.0).bind(r.2);
            }
            q.execute(&mut *conn).await?;
        }
        for chunk in evs.chunks(CHUNK) {
            let sql = format!(
                "INSERT INTO journey_events (session_id, page_id, seq, at, kind, name_id, status, code, props, variation_id, variant_id) VALUES {}",
                vec!["(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(",")
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for r in chunk {
                q = q
                    .bind(r.0)
                    .bind(r.0)
                    .bind(r.1)
                    .bind(r.2)
                    .bind(r.3)
                    .bind(r.4)
                    .bind(r.5)
                    .bind(r.6)
                    .bind(r.7.as_deref())
                    .bind(r.8)
                    .bind(r.9);
            }
            q.execute(&mut *conn).await?;
        }
        for chunk in exps.chunks(CHUNK) {
            let sql = format!(
                "INSERT INTO journey_exposures (session_id, variation_id, variant_id) VALUES {}",
                vec!["(?, ?, ?)"; chunk.len()].join(",")
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for r in chunk {
                q = q.bind(r.0).bind(variation_id).bind(r.1);
            }
            q.execute(&mut *conn).await?;
        }
        sqlx::query("COMMIT").execute(&mut *conn).await?;
        events_total += evs.len() as u64;
        s = end;
        if last_report.elapsed().as_secs() >= 5 {
            eprintln!("  {} of {} sessions…", human(s), human(sessions));
            last_report = Instant::now();
        }
    }
    drop(conn);
    let generate_seconds = started.elapsed().as_secs_f64();

    eprintln!("  rolling up {DAYS} days…");
    let t = Instant::now();
    let writer = DbWriter::default();
    let report = rollups::maintain(&pool, &writer, now).await?;
    let rollup_seconds = t.elapsed().as_secs_f64();
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await?;
    sqlx::query("ANALYZE").execute(&pool).await?;
    pool.close().await;
    Ok(Generated {
        sessions,
        events: events_total,
        service_id,
        funnel_id,
        generate_seconds,
        rollup_seconds,
        days_rolled_up: report.days_rolled_up as u64,
    })
}

// ---------------------------------------------------------------------------
// Report

fn report(a: &Args, machine: &Value, sizes: &[SizeResult]) -> String {
    let mut out = format!("# Variant user journeys as data grows: {}\n\n", a.label);
    out.push_str(&format!(
        "{}\n\nOne service; sessions over {DAYS} days, shaped like a shop (home, products, buy clicks, cart, purchases, some errors), about {:.1} events each. Release server on a copy of the database. Page times are the whole response over 30 days, {} runs each: median (slowest).\n\n",
        machine["summary"].as_str().unwrap_or_default(),
        sizes.first().map_or(0.0, |s| s.generated.events as f64 / s.generated.sessions.max(1) as f64),
        a.runs
    ));
    out.push_str("## Dashboard\n\n");
    out.push_str("| Sessions | Events | Overview | Funnel (3 steps) | Funnel by variant | Paths (3 deep) | Daily rollup of all days |\n|--:|--:|--:|--:|--:|--:|--:|\n");
    for s in sizes {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            human(s.generated.sessions),
            human(s.generated.events),
            timing(&s.overview_ms),
            timing(&s.funnel_ms),
            timing(&s.funnel_by_variant_ms),
            timing(&s.paths_ms),
            duration(s.generated.rollup_seconds * 1000.0),
        ));
    }
    out.push_str(&format!(
        "\n## Ingest\n\n`POST /api/v1/journeys`, {} s per step: each request is a new visit (a new page and session) with 5 events, so every request also creates a session.\n\n",
        a.duration
    ));
    out.push_str("| Sessions stored | Clients | Req/s | Events/s | p50 ms | p95 ms | p99 ms | Errors |\n|--:|--:|--:|--:|--:|--:|--:|--:|\n");
    for s in sizes {
        for st in &s.ingest {
            out.push_str(&format!(
                "| {} | {} | {:.0} | {:.0} | {:.2} | {:.2} | {:.1} | {} |\n",
                human(s.generated.sessions),
                st.concurrency,
                st.requests_per_second,
                st.items_per_second,
                st.p50_ms,
                st.p95_ms,
                st.p99_ms,
                st.errors,
            ));
        }
    }
    out.push_str("\n## Size\n\nJourney tables with their indexes, from SQLite's `dbstat`.\n\n");
    out.push_str("| Sessions | Database | Journey tables | Per M events |\n|--:|--:|--:|--:|\n");
    for s in sizes {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            human(s.generated.sessions),
            megabytes(s.database_bytes),
            megabytes(s.journey_bytes),
            if s.generated.events == 0 {
                "–".to_owned()
            } else {
                format!(
                    "{:.0} MB",
                    s.journey_bytes as f64 / s.generated.events as f64
                )
            },
        ));
    }
    out
}
