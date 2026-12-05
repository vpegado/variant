//! `variant-bench dashboard`: the dashboard as data grows (issue #8, part 2).
//!
//! For each size it generates a service with one experiment of that many
//! events (about three impressions per unit, as in the API datasets), starts
//! a release server on a copy and signs in as the manifest's dashboard user.
//! Then it measures:
//!
//! - the variation page and its 10-second refresh (`/stats`), also with a goal
//!   chosen, a few times each;
//! - resolve and event latency, first with the dashboard idle and then while a
//!   viewer refreshes the results every 10 s (back to back when a refresh takes
//!   longer), as an open variation page does;
//! - the database's size per million events and per million assignments,
//!   tables and indexes, from SQLite's `dbstat`.
//!
//! Results go to `results/<label>-dashboard-<time>.md` and `.json`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};

use crate::generate::{Count, human};
use crate::load::{self, Step};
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
    /// Events per variation, one dataset each.
    #[arg(long, value_delimiter = ',', default_value = "10k,1M,10M,50M")]
    sizes: Vec<Count>,
    /// Timed requests per page.
    #[arg(long, default_value_t = 3)]
    runs: usize,
    /// Seconds per resolve or events step, with the dashboard idle and refreshing.
    #[arg(long, default_value_t = 20.0)]
    duration: f64,
    /// Clients sending resolves or events meanwhile.
    #[arg(long, default_value_t = 4)]
    clients: usize,
    /// Generate the datasets again even if they exist.
    #[arg(long)]
    regenerate: bool,
}

/// How often an open variation page refreshes its results.
const REFRESH_EVERY: Duration = Duration::from_secs(10);
/// The app API load next to the dashboard: reads (with impressions written in
/// the background), and writes that wait for their commit.
const LOAD: [&str; 2] = ["resolve-all-returning", "events-1"];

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
    let base = a.results.join(format!("{}-dashboard-{stamp}", a.label));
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

/// Everything measured on one dataset.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SizeResult {
    events_per_variation: u64,
    events: u64,
    assignments: u64,
    database_bytes: u64,
    /// Bytes per table or index, from `dbstat`.
    objects: Vec<(String, u64)>,
    page_ms: Vec<f64>,
    refresh_ms: Vec<f64>,
    refresh_goal_ms: Vec<f64>,
    load: Vec<LoadResult>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LoadResult {
    idle: Step,
    refreshing: Step,
    /// How long each refresh took while the load ran.
    refreshes_ms: Vec<f64>,
}

async fn measure_size(a: &Args, size: Count, base: &Path) -> anyhow::Result<SizeResult> {
    let name = format!("dash-{}", human(size.0).to_lowercase());
    let db = a.data.join(format!("{name}.db"));
    let manifest_path = a.data.join(format!("{name}.db.manifest.json"));
    if a.regenerate || !manifest_path.exists() {
        eprintln!("Generating {name} (1 experiment × {size} events)…");
        // Units: as many as needed for about three impressions each.
        let status = Command::new(std::env::current_exe()?)
            .args(["generate", "--force", "--db"])
            .arg(&db)
            .args(["--variations", "1", "--events"])
            .arg(size.0.to_string())
            .args(["--units"])
            .arg(size.0.max(1).to_string())
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            bail!("generating {name} failed");
        }
    }
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?,
    )?;
    let totals = &manifest["totals"];
    let objects = object_sizes(&db).await?;
    let database_bytes = std::fs::metadata(&db)?.len();

    // Work on a copy, so every run starts from the same data.
    let copy = a.data.join(format!("run-{name}.db"));
    remove_db(&copy);
    eprintln!("{name}: copying…");
    std::fs::copy(&db, &copy).with_context(|| format!("copying {}", db.display()))?;
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}");
    let log = PathBuf::from(format!("{}-{name}.server.log", base.display()));
    let server = Server::start(&a.server, &copy, port, &log)?;
    server.wait_ready(&url).await?;
    let result = measure_server(a, &manifest, &url).await;
    drop(server);
    remove_db(&copy);
    let (page_ms, refresh_ms, refresh_goal_ms, load) = result?;
    Ok(SizeResult {
        events_per_variation: size.0,
        events: totals["events"].as_u64().unwrap_or_default(),
        assignments: totals["assignments"].as_u64().unwrap_or_default(),
        database_bytes,
        objects,
        page_ms,
        refresh_ms,
        refresh_goal_ms,
        load,
    })
}

type Measured = (Vec<f64>, Vec<f64>, Vec<f64>, Vec<LoadResult>);

async fn measure_server(a: &Args, manifest: &Value, url: &str) -> anyhow::Result<Measured> {
    let dash = Dashboard::sign_in(url, manifest).await?;
    let id = manifest["services"][0]["variations"][0]["id"]
        .as_i64()
        .context("the manifest has no variation")?;
    let page = format!("/dash/variations/{id}");
    let refresh = format!("/dash/variations/{id}/stats");
    let refresh_goal = format!("/dash/variations/{id}/stats?goal=purchase");
    let mut timed = Vec::new();
    for path in [&page, &refresh, &refresh_goal] {
        eprintln!("  GET {path} × {}…", a.runs);
        let mut ms = Vec::new();
        for _ in 0..a.runs {
            ms.push(dash.get(path).await?);
        }
        timed.push(ms);
    }

    let load_manifest: load::Manifest = serde_json::from_value(manifest.clone())?;
    let mut loads = Vec::new();
    for name in LOAD {
        let scenarios = load::parse_scenarios(&[name.to_owned()])?;
        eprintln!("  {name} × {}, dashboard idle…", a.clients);
        let mut idle = load::run_scenarios(
            &load_manifest,
            url,
            &scenarios,
            &[a.clients],
            a.duration,
            1.0,
        )
        .await?;
        eprintln!("  {name} × {}, dashboard refreshing…", a.clients);
        let stop = Arc::new(AtomicBool::new(false));
        let viewer = tokio::spawn(view(dash.clone(), refresh.clone(), stop.clone()));
        let refreshing = load::run_scenarios(
            &load_manifest,
            url,
            &scenarios,
            &[a.clients],
            a.duration,
            1.0,
        )
        .await;
        stop.store(true, Ordering::Relaxed);
        // Let the last refresh finish, so it doesn't run into the next step.
        let refreshes_ms = viewer.await??;
        loads.push(LoadResult {
            idle: idle.remove(0),
            refreshing: refreshing?.remove(0),
            refreshes_ms,
        });
    }
    let refresh_goal_ms = timed.pop().unwrap_or_default();
    let refresh_ms = timed.pop().unwrap_or_default();
    let page_ms = timed.pop().unwrap_or_default();
    Ok((page_ms, refresh_ms, refresh_goal_ms, loads))
}

/// An open variation page: refresh every [`REFRESH_EVERY`], or right away
/// when the last refresh took longer, until told to stop.
async fn view(dash: Dashboard, path: String, stop: Arc<AtomicBool>) -> anyhow::Result<Vec<f64>> {
    let mut times = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let next = Instant::now() + REFRESH_EVERY;
        times.push(dash.get(&path).await?);
        while Instant::now() < next && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(times)
}

/// A signed-in dashboard session.
#[derive(Clone)]
pub(crate) struct Dashboard {
    client: reqwest::Client,
    base: String,
    cookie: String,
}

impl Dashboard {
    pub(crate) async fn sign_in(base: &str, manifest: &Value) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(1800))
            .build()?;
        let email = manifest["dashboard"]["email"].as_str().unwrap_or_default();
        let password = manifest["dashboard"]["password"]
            .as_str()
            .unwrap_or_default();
        let res = client
            .post(format!("{base}/dash/login"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!(
                "email={}&password={}",
                form_encode(email),
                form_encode(password)
            ))
            .send()
            .await?;
        let cookie = res
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|v| v.split(';').next())
            .map(str::to_owned)
            .next();
        match cookie {
            Some(cookie) if res.status().is_redirection() => Ok(Self {
                client,
                base: base.to_owned(),
                cookie,
            }),
            _ => bail!("signing in to the dashboard failed: {}", res.status()),
        }
    }

    /// GET a dashboard path; how long until the whole response arrived, in ms.
    pub(crate) async fn get(&self, path: &str) -> anyhow::Result<f64> {
        let t = Instant::now();
        let res = self
            .client
            .get(format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
            .send()
            .await?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!(
                "GET {path}: {status}: {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        Ok(t.elapsed().as_secs_f64() * 1000.0)
    }
}

fn form_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Bytes per table and index, largest first.
pub(crate) async fn object_sizes(db: &Path) -> anyhow::Result<Vec<(String, u64)>> {
    let mut conn = SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .connect()
        .await?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY SUM(pgsize) DESC",
    )
    .fetch_all(&mut conn)
    .await
    .context("reading table sizes from dbstat")?;
    conn.close().await?;
    Ok(rows.into_iter().map(|(n, b)| (n, b as u64)).collect())
}

fn report(a: &Args, machine: &Value, sizes: &[SizeResult]) -> String {
    let mut out = format!("# Variant dashboard as data grows: {}\n\n", a.label);
    out.push_str(&format!(
        "{}\n\nOne service with one running experiment of 3 variants; about three impressions per exposed unit and 8% of units converting, over 30 days. Release server on a copy of the database. Page times are the whole response, {} runs each: median (slowest).\n\n",
        machine["summary"].as_str().unwrap_or_default(),
        a.runs
    ));
    out.push_str("## Page and refresh time\n\n");
    out.push_str("| Events | Assignments | Database | Variation page | Refresh | Refresh, one goal |\n|--:|--:|--:|--:|--:|--:|\n");
    for s in sizes {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            human(s.events),
            human(s.assignments),
            megabytes(s.database_bytes),
            timing(&s.page_ms),
            timing(&s.refresh_ms),
            timing(&s.refresh_goal_ms),
        ));
    }
    out.push_str(&format!(
        "\n## App API next to the dashboard\n\n{} clients, {} s per step; the same step with the dashboard idle, then while it refreshes every {} s (back to back when a refresh takes longer).\n\n",
        a.clients,
        a.duration,
        REFRESH_EVERY.as_secs()
    ));
    out.push_str("| Events | Scenario | Req/s idle → refreshing | p50 ms | p99 ms | Max ms | Errors | Refreshes meanwhile |\n|--:|---|--:|--:|--:|--:|--:|---|\n");
    for s in sizes {
        for l in &s.load {
            out.push_str(&format!(
                "| {} | {} | {:.0} → {:.0} | {:.2} → {:.2} | {:.1} → {:.1} | {:.0} → {:.0} | {} → {} | {} |\n",
                human(s.events),
                l.idle.scenario,
                l.idle.requests_per_second,
                l.refreshing.requests_per_second,
                l.idle.p50_ms,
                l.refreshing.p50_ms,
                l.idle.p99_ms,
                l.refreshing.p99_ms,
                l.idle.max_ms,
                l.refreshing.max_ms,
                l.idle.errors,
                l.refreshing.errors,
                refreshes(&l.refreshes_ms),
            ));
        }
    }
    out.push_str("\n## Size\n\nBytes per million rows, from SQLite's `dbstat`, tables with their indexes.\n\n");
    out.push_str("| Events | Database | Events table + indexes per M events | Assignments + indexes per M assignments |\n|--:|--:|--:|--:|\n");
    for s in sizes {
        let sum = |names: &[&str]| -> u64 {
            s.objects
                .iter()
                .filter(|(n, _)| {
                    names
                        .iter()
                        .any(|x| n == x || n.starts_with(&format!("sqlite_autoindex_{x}")))
                })
                .map(|(_, b)| *b)
                .sum()
        };
        let per_m = |bytes: u64, rows: u64| {
            if rows == 0 {
                "–".to_owned()
            } else {
                format!("{:.0} MB", bytes as f64 / 1e6 / (rows as f64 / 1e6))
            }
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            human(s.events),
            megabytes(s.database_bytes),
            per_m(sum(&["events", "events_stats", "events_time"]), s.events),
            per_m(sum(&["assignments", "assignments_unit"]), s.assignments),
        ));
    }
    out
}

pub(crate) fn timing(ms: &[f64]) -> String {
    if ms.is_empty() {
        return "–".into();
    }
    let mut v = ms.to_vec();
    v.sort_by(f64::total_cmp);
    format!(
        "{} ({})",
        duration(v[v.len() / 2]),
        duration(v[v.len() - 1])
    )
}

fn refreshes(ms: &[f64]) -> String {
    if ms.is_empty() {
        return "none".into();
    }
    let total: f64 = ms.iter().sum();
    format!("{}, {} in all", ms.len(), duration(total))
}

pub(crate) fn duration(ms: f64) -> String {
    if ms >= 10_000.0 {
        format!("{:.0} s", ms / 1000.0)
    } else if ms >= 1000.0 {
        format!("{:.1} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{ms:.1} ms")
    }
}

pub(crate) fn megabytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}
