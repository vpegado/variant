//! `variant-bench run`: everything in one command.
//!
//! For each dataset it generates the database once (reused afterwards),
//! copies it so the run's writes never pile up, starts a release server on a
//! free port, runs the load scenarios and stops the server. The results, with
//! the machine they ran on, go to `results/<label>-<time>.md` and `.json`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::json;

use crate::load::{self, Step};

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
    /// Seconds per step.
    #[arg(long, default_value_t = 10.0)]
    duration: f64,
    #[arg(long, value_delimiter = ',', default_value = "1,4,16,64")]
    concurrency: Vec<usize>,
    /// A quick pass to check everything works: 2 s steps at 1 and 8 clients.
    #[arg(long)]
    quick: bool,
    /// Generate the datasets again even if they exist.
    #[arg(long)]
    regenerate: bool,
}

/// A database to test against, and what to run on it.
struct Dataset {
    name: &'static str,
    variations: u32,
    events: &'static str,
    scenarios: &'static [&'static str],
}

/// The app API scenarios run on a service with 10 experiments; the mix also
/// with 2 and 50, since resolving all variations does more work per variation.
const DATASETS: [Dataset; 3] = [
    Dataset {
        name: "api-10",
        variations: 10,
        events: "100k",
        scenarios: &[
            "resolve-all-returning",
            "resolve-all-new",
            "resolve-one-returning",
            "resolve-one-new",
            "events-1",
            "events-50",
            "events-500",
            "mix",
        ],
    },
    Dataset {
        name: "api-2",
        variations: 2,
        events: "100k",
        scenarios: &["mix"],
    },
    Dataset {
        name: "api-50",
        variations: 50,
        events: "20k",
        scenarios: &["mix"],
    },
];

pub async fn run(mut a: Args) -> anyhow::Result<()> {
    if a.quick {
        a.duration = 2.0;
        a.concurrency = vec![1, 8];
    }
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
    let base = a.results.join(format!("{}-{stamp}", a.label));
    let mut all = Vec::new();
    for d in &DATASETS {
        let db = a.data.join(format!("{}.db", d.name));
        let manifest_path = a.data.join(format!("{}.db.manifest.json", d.name));
        if a.regenerate || !manifest_path.exists() {
            eprintln!(
                "Generating {} ({} experiments × {} events)…",
                d.name, d.variations, d.events
            );
            let status = Command::new(std::env::current_exe()?)
                .args(["generate", "--force", "--db"])
                .arg(&db)
                .args([
                    "--variations",
                    &d.variations.to_string(),
                    "--events",
                    d.events,
                ])
                .stdout(Stdio::null())
                .status()?;
            if !status.success() {
                bail!("generating {} failed", d.name);
            }
        }
        // Work on a copy, so every run starts from the same data.
        let copy = a.data.join(format!("run-{}.db", d.name));
        remove_db(&copy);
        std::fs::copy(&db, &copy).with_context(|| format!("copying {}", db.display()))?;
        let manifest = load::read_manifest(&manifest_path)?;

        let port = free_port()?;
        let url = format!("http://127.0.0.1:{port}");
        eprintln!("{}: server on {url}", d.name);
        let log = PathBuf::from(format!("{}-{}.server.log", base.display(), d.name));
        let server = Server::start(&a.server, &copy, port, &log)?;
        server.wait_ready(&url).await?;
        let scenarios = load::parse_scenarios(
            &d.scenarios
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        )?;
        let result =
            load::run_scenarios(&manifest, &url, &scenarios, &a.concurrency, a.duration, 1.0).await;
        drop(server);
        remove_db(&copy);
        for mut step in result? {
            step.scenario = format!("{} ({} exp.)", step.scenario, d.variations);
            all.push(step);
        }
    }

    let md = report(&a, &machine, &all);
    std::fs::write(base.with_extension("md"), &md)?;
    std::fs::write(
        base.with_extension("json"),
        serde_json::to_string_pretty(&json!({
            "label": a.label, "machine": machine,
            "settings": { "duration": a.duration, "concurrency": a.concurrency },
            "steps": all,
        }))? + "\n",
    )?;
    println!("{md}");
    eprintln!(
        "Done in {:.0} s. Results: {}.md and .json, server logs: *.server.log",
        started.elapsed().as_secs_f64(),
        base.display()
    );
    Ok(())
}

fn report(a: &Args, machine: &serde_json::Value, steps: &[Step]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Variant capacity: {}\n\n", a.label));
    out.push_str(&format!(
        "{}\n\n",
        machine["summary"].as_str().unwrap_or_default()
    ));
    out.push_str(&format!(
        "Server and load generator on the same machine, release build. {} s per step after 1 s warm-up; each client sends its next request when the previous one answers. Items/s counts resolves and recorded events.\n\n",
        a.duration
    ));
    out.push_str("| Scenario | Clients | Req/s | Items/s | p50 ms | p95 ms | p99 ms | Max ms | Errors |\n|---|--:|--:|--:|--:|--:|--:|--:|--:|\n");
    let mut i = 0;
    while i < steps.len() {
        let group: Vec<&Step> = steps[i..]
            .iter()
            .take_while(|s| s.scenario == steps[i].scenario)
            .collect();
        let best = group
            .iter()
            .map(|s| s.requests_per_second)
            .fold(0.0, f64::max);
        for s in &group {
            let peak = if s.requests_per_second == best && group.len() > 1 {
                " **peak**"
            } else {
                ""
            };
            out.push_str(&format!(
                "| {} | {} | {:.0}{peak} | {:.0} | {:.2} | {:.2} | {:.2} | {:.1} | {} |\n",
                s.scenario,
                s.concurrency,
                s.requests_per_second,
                s.items_per_second,
                s.p50_ms,
                s.p95_ms,
                s.p99_ms,
                s.max_ms,
                s.errors
            ));
        }
        i += group.len();
    }
    let errors: Vec<String> = steps
        .iter()
        .filter_map(|s| {
            s.first_error
                .as_ref()
                .map(|e| format!("- {} × {}: {e}", s.scenario, s.concurrency))
        })
        .collect();
    if !errors.is_empty() {
        out.push_str("\nFirst error per step:\n\n");
        out.push_str(&errors.join("\n"));
        out.push('\n');
    }
    out
}

/// What the numbers ran on.
pub(crate) fn machine() -> serde_json::Value {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let cpuinfo = read("/proc/cpuinfo");
    let cpu = cpuinfo
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_owned())
        .unwrap_or_else(|| "unknown CPU".into());
    let threads = std::thread::available_parallelism().map_or(0, |n| n.get());
    let mem_gb = read("/proc/meminfo")
        .lines()
        .find(|l| l.starts_with("MemTotal"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<f64>().ok())
        .map(|kb| kb / 1024.0 / 1024.0);
    let kernel = read("/proc/sys/kernel/osrelease").trim().to_owned();
    let rustc = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let summary = format!(
        "{cpu}, {threads} threads, {} RAM, {} {kernel}, {rustc}",
        mem_gb.map_or("? GB".into(), |g| format!("{g:.0} GB")),
        std::env::consts::OS,
    );
    json!({ "cpu": cpu, "threads": threads, "memoryGb": mem_gb, "os": std::env::consts::OS,
            "kernel": kernel, "rustc": rustc, "summary": summary })
}

pub(crate) fn free_port() -> anyhow::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub(crate) fn remove_db(db: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut p = db.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// A server process, stopped when dropped.
pub(crate) struct Server(Child);

impl Server {
    /// Its warnings and errors go to `log`, to explain failed requests.
    pub(crate) fn start(binary: &Path, db: &Path, port: u16, log: &Path) -> anyhow::Result<Self> {
        let db = std::fs::canonicalize(db)?;
        let log =
            std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
        let child = Command::new(binary)
            .env("VARIANT_DATABASE_URL", format!("sqlite://{}", db.display()))
            .env("VARIANT_BIND", format!("127.0.0.1:{port}"))
            .env("RUST_LOG", "warn")
            // Settings from the environment must not change what is measured.
            .env_remove("VARIANT_EDGE_SECRET")
            .env_remove("VARIANT_CF_ACCESS_TEAM")
            .env_remove("VARIANT_CF_ACCESS_AUD")
            // The log goes to stdout; panics to stderr.
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", binary.display()))?;
        Ok(Self(child))
    }

    pub(crate) async fn wait_ready(&self, url: &str) -> anyhow::Result<()> {
        let client = reqwest::Client::new();
        for _ in 0..100 {
            if client
                .get(format!("{url}/healthz"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("the server did not start on {url}")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
