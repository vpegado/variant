//! Load scenarios against a running server.
//!
//! Each step runs `concurrency` clients for `--duration`; every client sends
//! its next request as soon as the previous one answers (a closed loop).
//! Concurrency goes up step by step: throughput grows until the server
//! saturates, after which only latency grows. Reports requests per second and
//! latency percentiles per step, and marks the step with the most throughput.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rng::Rng;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// The manifest `generate` wrote (`<db>.manifest.json`).
    #[arg(long)]
    pub manifest: std::path::PathBuf,
    /// The server, already running on the manifest's database.
    #[arg(long, default_value = "http://127.0.0.1:8181")]
    pub url: String,
    /// Scenarios to run (default: all). See `--list`.
    #[arg(long, value_delimiter = ',')]
    pub scenario: Vec<String>,
    /// Concurrency steps.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16,64")]
    pub concurrency: Vec<usize>,
    /// Seconds per step.
    #[arg(long, default_value_t = 10.0)]
    pub duration: f64,
    /// Seconds of unmeasured traffic before each step.
    #[arg(long, default_value_t = 1.0)]
    pub warmup: f64,
    /// Also write the results as JSON here.
    #[arg(long)]
    pub out: Option<std::path::PathBuf>,
    /// List the scenarios and exit.
    #[arg(long)]
    pub list: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// Resolve every variation of the service.
    ResolveAll { returning: bool },
    /// Resolve one variation.
    ResolveOne { returning: bool },
    /// Event batches of this size (conversions and impressions of returning units).
    Events { batch: usize },
    /// The realistic mix: per resolve, 0.3 event batches of 5.
    Mix,
    /// A journey batch of 5 events from a new visit (`variant-bench journeys`).
    Journeys,
}

pub const SCENARIOS: [(&str, Scenario, &str); 8] = [
    (
        "resolve-all-returning",
        Scenario::ResolveAll { returning: true },
        "resolve every variation for a returning unit (sticky assignments)",
    ),
    (
        "resolve-all-new",
        Scenario::ResolveAll { returning: false },
        "resolve every variation for a new unit (writes assignments)",
    ),
    (
        "resolve-one-returning",
        Scenario::ResolveOne { returning: true },
        "resolve one variation for a returning unit",
    ),
    (
        "resolve-one-new",
        Scenario::ResolveOne { returning: false },
        "resolve one variation for a new unit",
    ),
    (
        "events-1",
        Scenario::Events { batch: 1 },
        "POST /events with 1 event",
    ),
    (
        "events-50",
        Scenario::Events { batch: 50 },
        "POST /events with 50 events",
    ),
    (
        "events-500",
        Scenario::Events { batch: 500 },
        "POST /events with 500 events",
    ),
    (
        "mix",
        Scenario::Mix,
        "1 resolve (all variations, 80% returning units) to 0.3 event batches of 5",
    ),
];

/// What the load needs from the manifest.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub returning_units_per_service: u64,
    pub services: Vec<ManifestService>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestService {
    pub api_key: String,
    pub unit_prefix: String,
    pub variations: Vec<ManifestVariation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestVariation {
    pub key: String,
}

/// One step's measurements.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub scenario: String,
    pub concurrency: usize,
    pub seconds: f64,
    pub requests: u64,
    pub errors: u64,
    pub requests_per_second: f64,
    /// Events recorded per second (event scenarios), or resolves (resolve scenarios).
    pub items_per_second: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    /// The first error, if any, to see what went wrong.
    pub first_error: Option<String>,
}

pub fn parse_scenarios(names: &[String]) -> anyhow::Result<Vec<(&'static str, Scenario)>> {
    if names.is_empty() {
        return Ok(SCENARIOS.iter().map(|(n, s, _)| (*n, *s)).collect());
    }
    names
        .iter()
        .map(|name| {
            SCENARIOS
                .iter()
                .find(|(n, _, _)| n == name)
                .map(|(n, s, _)| (*n, *s))
                .ok_or_else(|| anyhow::anyhow!("no scenario “{name}”; --list shows them"))
        })
        .collect()
}

pub fn read_manifest(path: &std::path::Path) -> anyhow::Result<Manifest> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

pub async fn run(a: Args) -> anyhow::Result<()> {
    if a.list {
        for (name, _, about) in SCENARIOS {
            println!("{name:24} {about}");
        }
        return Ok(());
    }
    let manifest = read_manifest(&a.manifest)?;
    let scenarios = parse_scenarios(&a.scenario)?;
    let steps = run_scenarios(
        &manifest,
        &a.url,
        &scenarios,
        &a.concurrency,
        a.duration,
        a.warmup,
    )
    .await?;
    print_table(&steps);
    if let Some(out) = &a.out {
        std::fs::write(out, serde_json::to_string_pretty(&steps)? + "\n")?;
        eprintln!("Results: {}", out.display());
    }
    Ok(())
}

pub async fn run_scenarios(
    manifest: &Manifest,
    url: &str,
    scenarios: &[(&'static str, Scenario)],
    concurrency: &[usize],
    duration: f64,
    warmup: f64,
) -> anyhow::Result<Vec<Step>> {
    if manifest.services.is_empty() || manifest.returning_units_per_service == 0 {
        bail!("the manifest has no services or units");
    }
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(1024)
        .timeout(Duration::from_secs(30))
        .build()?;
    let base = url.trim_end_matches('/').to_owned();
    let health = client.get(format!("{base}/healthz")).send().await;
    if !health.as_ref().is_ok_and(|r| r.status().is_success()) {
        bail!("no Variant server answers at {base}/healthz; start one on the manifest's database");
    }
    let target = Arc::new(Target {
        client,
        base,
        manifest: manifest.clone(),
    });
    let mut steps = Vec::new();
    for (name, scenario) in scenarios {
        for &c in concurrency {
            eprintln!("  {name} × {c}…");
            if warmup > 0.0 {
                measure(&target, *scenario, c, warmup).await;
            }
            let mut step = measure(&target, *scenario, c, duration).await;
            step.scenario = (*name).to_owned();
            steps.push(step);
        }
    }
    Ok(steps)
}

struct Target {
    client: reqwest::Client,
    base: String,
    manifest: Manifest,
}

/// Unique ids for new units across all clients and steps.
static NEW_UNITS: AtomicU64 = AtomicU64::new(0);

async fn measure(
    target: &Arc<Target>,
    scenario: Scenario,
    concurrency: usize,
    seconds: f64,
) -> Step {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    let started = Instant::now();
    let mut clients = Vec::new();
    for i in 0..concurrency {
        let target = target.clone();
        clients.push(tokio::spawn(async move {
            let mut rng =
                Rng::new(0x5eed ^ (i as u64) << 20 ^ NEW_UNITS.fetch_add(1, Ordering::Relaxed));
            let mut lat = Vec::with_capacity(4096);
            let (mut errors, mut items, mut first_error) = (0u64, 0u64, None);
            while Instant::now() < deadline {
                let calls = target.requests(scenario, &mut rng);
                for (path, key, body, count) in calls {
                    let t = Instant::now();
                    let res = target
                        .client
                        .post(format!("{}{path}", target.base))
                        .bearer_auth(key)
                        .header("content-type", "application/json")
                        .body(body)
                        .send()
                        .await;
                    let ok = match res {
                        Ok(r) if r.status().is_success() => {
                            let _ = r.bytes().await;
                            true
                        }
                        Ok(r) => {
                            let status = r.status();
                            let text = r.text().await.unwrap_or_default();
                            first_error.get_or_insert_with(|| {
                                format!("{status}: {}", text.chars().take(200).collect::<String>())
                            });
                            false
                        }
                        Err(e) => {
                            first_error.get_or_insert_with(|| e.to_string());
                            false
                        }
                    };
                    lat.push(t.elapsed().as_micros() as u32);
                    if ok {
                        items += count;
                    } else {
                        errors += 1;
                    }
                }
            }
            (lat, errors, items, first_error)
        }));
    }
    let mut lat = Vec::new();
    let (mut errors, mut items, mut first_error) = (0, 0, None);
    for c in clients {
        if let Ok((l, e, n, f)) = c.await {
            lat.extend(l);
            errors += e;
            items += n;
            if first_error.is_none() {
                first_error = f;
            }
        }
    }
    let secs = started.elapsed().as_secs_f64();
    lat.sort_unstable();
    let pct = |p: f64| -> f64 {
        if lat.is_empty() {
            return 0.0;
        }
        let i = ((p * lat.len() as f64).ceil() as usize).clamp(1, lat.len()) - 1;
        lat[i] as f64 / 1000.0
    };
    Step {
        scenario: String::new(),
        concurrency,
        seconds: secs,
        requests: lat.len() as u64,
        errors,
        requests_per_second: lat.len() as f64 / secs,
        items_per_second: items as f64 / secs,
        p50_ms: pct(0.50),
        p95_ms: pct(0.95),
        p99_ms: pct(0.99),
        max_ms: lat.last().map_or(0.0, |&m| m as f64 / 1000.0),
        first_error,
    }
}

impl Target {
    /// The request(s) one iteration of a scenario sends: (path, API key, body, items).
    fn requests(
        &self,
        scenario: Scenario,
        rng: &mut Rng,
    ) -> Vec<(&'static str, &str, String, u64)> {
        let services = &self.manifest.services;
        let service = &services[rng.below(services.len() as u64) as usize];
        let key = service.api_key.as_str();
        match scenario {
            Scenario::ResolveAll { returning } => {
                vec![(
                    "/api/v1/resolve",
                    key,
                    self.resolve_body(service, None, returning, rng),
                    1,
                )]
            }
            Scenario::ResolveOne { returning } => {
                let v = &service.variations[rng.below(service.variations.len() as u64) as usize];
                vec![(
                    "/api/v1/resolve",
                    key,
                    self.resolve_body(service, Some(&v.key), returning, rng),
                    1,
                )]
            }
            Scenario::Events { batch } => {
                vec![(
                    "/api/v1/events",
                    key,
                    self.events_body(service, batch, rng),
                    batch as u64,
                )]
            }
            Scenario::Mix => {
                let returning = rng.chance(0.8);
                let mut calls = vec![(
                    "/api/v1/resolve",
                    key,
                    self.resolve_body(service, None, returning, rng),
                    1,
                )];
                if rng.chance(0.3) {
                    calls.push(("/api/v1/events", key, self.events_body(service, 5, rng), 5));
                }
                calls
            }
            Scenario::Journeys => vec![("/api/v1/journeys", key, journey_body(rng), 5)],
        }
    }

    fn returning_unit(&self, service: &ManifestService, rng: &mut Rng) -> String {
        format!(
            "{}{}",
            service.unit_prefix,
            rng.below(self.manifest.returning_units_per_service)
        )
    }

    fn resolve_body(
        &self,
        service: &ManifestService,
        variation: Option<&str>,
        returning: bool,
        rng: &mut Rng,
    ) -> String {
        let unit = if returning {
            self.returning_unit(service, rng)
        } else {
            format!(
                "new-{}-{}",
                std::process::id(),
                NEW_UNITS.fetch_add(1, Ordering::Relaxed)
            )
        };
        let countries = ["SE", "NO", "DK", "FI", "DE", "US"];
        let mut body = json!({
            "unitId": unit,
            "attributes": {
                "country": countries[rng.below(countries.len() as u64) as usize],
                "plan": if rng.chance(0.2) { "pro" } else { "free" },
            },
        });
        if let Some(v) = variation {
            body["variations"] = json!([v]);
        }
        body.to_string()
    }

    /// Conversions and impressions of returning units, which have assignments.
    fn events_body(&self, service: &ManifestService, batch: usize, rng: &mut Rng) -> String {
        let events: Vec<Value> = (0..batch)
            .map(|_| {
                let unit = self.returning_unit(service, rng);
                if rng.chance(0.5) {
                    let v = &service.variations[rng.below(service.variations.len() as u64) as usize];
                    json!({ "type": "impression", "unitId": unit, "variation": v.key })
                } else if rng.chance(0.7) {
                    json!({ "type": "conversion", "unitId": unit, "goal": "purchase", "value": 50 + rng.below(1950) })
                } else {
                    json!({ "type": "conversion", "unitId": unit, "goal": "signup" })
                }
            })
            .collect();
        json!({ "events": events }).to_string()
    }
}

pub fn print_table(steps: &[Step]) {
    println!(
        "| Scenario | Clients | Req/s | Items/s | p50 ms | p95 ms | p99 ms | Max ms | Errors |"
    );
    println!("|---|--:|--:|--:|--:|--:|--:|--:|--:|");
    let mut i = 0;
    while i < steps.len() {
        let name = &steps[i].scenario;
        let group: Vec<&Step> = steps[i..]
            .iter()
            .take_while(|s| &s.scenario == name)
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
            println!(
                "| {} | {} | {:.0}{peak} | {:.0} | {:.2} | {:.2} | {:.2} | {:.1} | {} |",
                s.scenario,
                s.concurrency,
                s.requests_per_second,
                s.items_per_second,
                s.p50_ms,
                s.p95_ms,
                s.p99_ms,
                s.max_ms,
                s.errors
            );
        }
        for s in &group {
            if let Some(e) = &s.first_error {
                eprintln!("  {} × {}: first error: {e}", s.scenario, s.concurrency);
            }
        }
        i += group.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenario_names() {
        assert_eq!(parse_scenarios(&[]).unwrap().len(), SCENARIOS.len());
        let picked = parse_scenarios(&["mix".into(), "events-50".into()]).unwrap();
        assert_eq!(picked[1].1, Scenario::Events { batch: 50 });
        assert!(parse_scenarios(&["nope".into()]).is_err());
    }
}

/// One page load of a new visit, with the catalog `variant-bench journeys` declares.
fn journey_body(rng: &mut Rng) -> String {
    let products = ["ember", "ash", "flint", "slate", "moss", "tide"];
    let product = products[rng.below(products.len() as u64) as usize];
    json!({
        "page": format!("p_{}", rng.hex(20)),
        "session": { "id": format!("s_{}", rng.hex(20)) },
        "context": { "device": if rng.chance(0.6) { "mobile" } else { "desktop" } },
        "events": [
            { "type": "navigation", "seq": 0, "route": "/" },
            { "type": "navigation", "seq": 1, "route": "/products/:id" },
            { "type": "interaction", "seq": 2, "name": "buy_click", "props": { "product": product } },
            { "type": "navigation", "seq": 3, "route": "/cart" },
            { "type": "outcome", "seq": 4, "name": "purchase", "status": "success" },
        ],
    })
    .to_string()
}
