//! Create the landing page's service and experiment through Variant's
//! management API, and write the app's API key to `.env`.
//!
//! ```sh
//! export VARIANT_ACCESS_TOKEN=vpat_…   # Access tokens in the dashboard (scope: write)
//! cargo run --bin setup               # creates acme/web/landing and the landing-hero draft
//! cargo run --bin setup -- --start    # also starts it (the token needs the launch scope)
//! ```
//!
//! Safe to run again: the variation is brought to the state below, and an
//! existing key in `.env` is kept.

use reqwest::{Client, Method, StatusCode};

/// The site's pages, shared with the app: each is declared as a route.
#[path = "../routes.rs"]
#[allow(dead_code)]
mod routes;
use serde_json::{Value, json};

const SERVICE_SLUG: &str = "landing";
const VARIATION: &str = "landing-hero";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("setup: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let url = env_or_dotenv("VARIANT_URL").unwrap_or_else(|| "http://localhost:8080".into());
    let url = url.trim_end_matches('/').to_owned();
    let token = std::env::var("VARIANT_ACCESS_TOKEN").map_err(|_| {
        "set VARIANT_ACCESS_TOKEN to a personal access token (create one under Access tokens in the dashboard, with the write scope)".to_owned()
    })?;
    let team = std::env::var("VARIANT_TEAM").unwrap_or_else(|_| "acme/web".into());
    let start = std::env::args().any(|a| a == "--start");
    let api = Api {
        http: Client::new(),
        base: format!("{url}/api/v1/manage"),
        token,
    };

    // 1. The service, and an API key for this app.
    let service_path = format!("{team}/{SERVICE_SLUG}");
    let service_ref = service_path.replace('/', "%2F");
    let mut api_key = env_or_dotenv("VARIANT_API_KEY").filter(|k| k.starts_with("vk_"));
    match api
        .call(Method::GET, &format!("/services/{service_ref}"), None)
        .await
    {
        Ok(_) => println!("Service {service_path} exists."),
        Err((StatusCode::NOT_FOUND, _)) => {
            let created = api
                .call(
                    Method::POST,
                    "/services",
                    Some(json!({
                        "team": team,
                        "name": "Landing page",
                        "slug": SERVICE_SLUG,
                        "description": "Variant's own marketing page (examples/rust-landing)",
                        "createApiKey": api_key.is_none(),
                    })),
                )
                .await
                .map_err(|(_, e)| format!("creating {service_path}: {e} (set VARIANT_TEAM to an existing team, e.g. acme/web after `variant seed-demo`)"))?;
            println!("Created service {service_path}.");
            if let Some(k) = created["apiKey"].as_str() {
                api_key = Some(k.to_owned());
            }
        }
        Err((_, e)) => return Err(e),
    }
    if api_key.is_none() {
        let created = api
            .call(
                Method::POST,
                &format!("/services/{service_ref}/api-keys"),
                Some(json!({ "name": "rust-landing" })),
            )
            .await
            .map_err(|(_, e)| e)?;
        api_key = created["apiKey"].as_str().map(str::to_owned);
        println!("Created an API key for this app.");
    }
    let api_key = api_key.ok_or("the server returned no API key")?;
    api.call(
        Method::POST,
        &format!("/services/{service_ref}/context-parameters"),
        Some(json!({ "key": "device", "type": "string", "description": "desktop or mobile" })),
    )
    .await
    .or_else(|(status, e)| {
        if status == StatusCode::CONFLICT {
            Ok(Value::Null)
        } else {
            Err(e)
        }
    })?;

    // 2. The experiment, as a draft (or brought back to this definition).
    let variation = api
        .call(
            Method::PUT,
            &format!("/services/{service_ref}/variations/{VARIATION}"),
            Some(json!({
                "name": "Landing page hero",
                "description": "An outcome-led hero (what you learn) gets more signups than a feature-led one (what it is).",
                "primaryGoal": "signup",
                "fields": [
                    { "key": "headline", "type": "string", "required": true, "description": "Main heading" },
                    { "key": "sub", "type": "string", "required": true, "description": "Line under the heading" },
                    { "key": "ctaLabel", "type": "string", "required": true, "description": "Label of the main button" },
                    { "key": "accent", "type": "color", "default": "#2563eb", "description": "Accent color of the page" }
                ],
                "variants": [
                    {
                        "key": "control", "name": "Feature-led", "control": true,
                        "payload": {
                            "headline": "Self-hosted A/B testing",
                            "sub": "Run experiments on your own servers. One binary, one SQLite file, typed payloads and honest statistics.",
                            "ctaLabel": "Get started",
                            "accent": "#2563eb"
                        }
                    },
                    {
                        "key": "outcome", "name": "Outcome-led",
                        "payload": {
                            "headline": "Know which version wins",
                            "sub": "Variant splits your traffic, counts what people do, and tells you when a difference is real, on infrastructure you own.",
                            "ctaLabel": "Run your first test",
                            "accent": "#ea580c"
                        }
                    }
                ]
            })),
        )
        .await
        .map_err(|(_, e)| e)?;
    println!(
        "{}",
        variation["summary"].as_str().unwrap_or("Variation saved.")
    );
    for w in variation["warnings"].as_array().into_iter().flatten() {
        println!("  warning: {}", w.as_str().unwrap_or_default());
    }

    // 3. Start it only when asked to.
    let status = variation["status"].as_str().unwrap_or_default();
    if start && status != "running" {
        match api
            .call(
                Method::POST,
                &format!("/services/{service_ref}/variations/{VARIATION}/status"),
                Some(json!({ "status": "running" })),
            )
            .await
        {
            Ok(_) => println!("Started {VARIATION}."),
            Err((_, e)) => println!("Not started: {e}"),
        }
    } else if status != "running" {
        println!(
            "{VARIATION} is a {status}: start it in the dashboard, or run again with --start."
        );
    }
    println!(
        "Dashboard: {}",
        variation["dashboardUrl"].as_str().unwrap_or(&url)
    );

    // 4. What the page records as user journeys, and a funnel over it.
    let mut entries: Vec<Value> = routes::all()
        .map(|p| json!({ "kind": "route", "name": p.path, "description": p.title }))
        .collect();
    entries.extend([
        json!({ "kind": "interaction", "name": "code_tab", "description": "Opened a code sample",
                "properties": { "lang": { "type": "enum", "values": ["rust", "ts"] } } }),
        json!({ "kind": "outcome", "name": "signup", "description": "Joined the list", "codes": ["invalid_email"] }),
    ]);
    api.call(
        Method::POST,
        &format!("/services/{service_ref}/journeys/catalog"),
        Some(json!({ "entries": entries })),
    )
    .await
    .map_err(|(_, e)| format!("declaring the journey catalog: {e}"))?;
    api.call(
        Method::PUT,
        &format!("/services/{service_ref}/funnels/signup"),
        Some(json!({
            "name": "Signup",
            "description": "From the page to a successful signup",
            "steps": [
                { "kind": "navigation", "name": "/" },
                { "kind": "outcome", "name": "signup", "status": "success" }
            ]
        })),
    )
    .await
    .map_err(|(_, e)| format!("creating the signup funnel: {e}"))?;
    api.call(
        Method::PUT,
        &format!("/services/{service_ref}/funnels/docs-signup"),
        Some(json!({
            "name": "Docs to signup",
            "description": "Visitors who read the manual, then signed up",
            "steps": [
                { "kind": "navigation", "name": "/docs" },
                { "kind": "outcome", "name": "signup", "status": "success" }
            ]
        })),
    )
    .await
    .map_err(|(_, e)| format!("creating the docs funnel: {e}"))?;
    println!(
        "Declared the journey catalog ({} routes) and two funnels: Signup, Docs to signup.",
        routes::all().count()
    );

    // 5. The app's configuration.
    std::fs::write(
        ".env",
        format!("VARIANT_URL={url}\nVARIANT_API_KEY={api_key}\n"),
    )
    .map_err(|e| format!("writing .env: {e}"))?;
    println!("Wrote .env. Now: cargo run");
    Ok(())
}

struct Api {
    http: Client,
    base: String,
    token: String,
}

impl Api {
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, (StatusCode, String)> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("cannot reach Variant at {}: {e}", self.base),
            )
        })?;
        let status = res.status();
        let value: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(value)
        } else {
            Err((
                status,
                value["error"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("HTTP {status}")),
            ))
        }
    }
}

/// A variable from the environment, else from `.env`.
fn env_or_dotenv(key: &str) -> Option<String> {
    std::env::var(key).ok().or_else(|| {
        std::fs::read_to_string(".env").ok()?.lines().find_map(|l| {
            let (k, v) = l.trim().split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_owned())
        })
    })
}
