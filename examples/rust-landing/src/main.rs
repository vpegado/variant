//! Variant's marketing page, A/B testing itself.
//!
//! The hero (headline, subline, button label and accent color) comes from the
//! `landing-hero` variation through the Rust client; a signup is the
//! conversion. Run `cargo run --bin setup` once to create the experiment.
//!
//! It also records anonymous user journeys: the page view with the hero the
//! visitor saw, which code sample they open, and whether a signup succeeded.
//! Journeys are keyed by a per-visit session cookie, never the unit id.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use maud::{DOCTYPE, Markup, PreEscaped, html};
use serde::Deserialize;
use variant_client::{
    Assignment, Context, Conversion, Fallback, Journey, JourneyContext, JourneyOptions, NO_PROPS,
    OutcomeStatus, Reason, VariantClient, random_unit_id,
};

/// The same htmx build the Variant dashboard uses.
const HTMX_JS: &[u8] = include_bytes!("../../../server/assets/htmx-4.0.2.min.js");
const SITE_CSS: &str = include_str!("site.css");
const UNIT_COOKIE: &str = "variant_landing_uid";
/// Per visit (no Max-Age: gone when the browser closes), for journeys only.
const VISIT_COOKIE: &str = "variant_landing_visit";
pub const VARIATION: &str = "landing-hero";
const GOAL: &str = "signup";

/// The payload fields of `landing-hero` (see `src/bin/setup.rs`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hero {
    headline: String,
    sub: String,
    cta_label: String,
    accent: String,
}

/// The control: also what visitors see when Variant is unreachable.
fn control() -> Fallback<Hero> {
    Fallback::new(
        "control",
        Hero {
            headline: "Self-hosted A/B testing".into(),
            sub: "Run experiments on your own servers. One binary, one SQLite file, typed payloads and honest statistics.".into(),
            cta_label: "Get started".into(),
            accent: "#2563eb".into(),
        },
    )
}

#[derive(Clone)]
struct AppState {
    variant: VariantClient,
    dashboard_url: String,
}

fn main() {
    // Before the runtime starts any threads: setting variables is only safe then.
    load_dotenv();
    tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(serve());
}

async fn serve() {
    let url = std::env::var("VARIANT_URL").unwrap_or_else(|_| "http://localhost:8080".into());
    let key = std::env::var("VARIANT_API_KEY").unwrap_or_else(|_| {
        eprintln!("VARIANT_API_KEY is not set: run `cargo run --bin setup` first. Serving the control for now.");
        "vk_missing".into()
    });
    let variant = VariantClient::builder(&url, key)
        .timeout(Duration::from_millis(800))
        .build()
        .expect("valid Variant configuration");
    // The footer links here. Set it when VARIANT_URL is the edge rather than the server.
    let dashboard_url = std::env::var("DASHBOARD_URL").unwrap_or_else(|_| url.clone());
    let state = AppState {
        variant: variant.clone(),
        dashboard_url: dashboard_url.trim_end_matches('/').to_owned(),
    };

    let app = Router::new()
        .route("/", get(home))
        .route("/snippet", get(snippet))
        .route("/signup", post(signup))
        .route("/new-visitor", post(new_visitor))
        .route("/assets/htmx-4.0.2.min.js", get(htmx))
        .route("/assets/site.css", get(css))
        .with_state(state);

    let bind = std::env::var("LANDING_BIND").unwrap_or_else(|_| "0.0.0.0:3001".into());
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("bind");
    println!(
        "Variant landing page on http://{}",
        listener.local_addr().unwrap()
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("server");
    // Send any queued conversions before exiting.
    variant.close().await;
}

// ---------------------------------------------------------------------------
// Visitors

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, v)| *k == name && !v.is_empty())
        .map(|(_, v)| v.to_owned())
}

/// The visitor's unit id from the cookie, and whether it is new.
fn unit_id(headers: &HeaderMap) -> (String, bool) {
    match cookie(headers, UNIT_COOKIE) {
        Some(id) => (id, false),
        None => (random_unit_id(), true),
    }
}

/// This visit's journey: keyed by the visit cookie (sent to Variant only as
/// an HMAC), with context from the request. Returns the cookie to set when
/// the visit is new.
fn journey(s: &AppState, headers: &HeaderMap, uri: &axum::http::Uri) -> (Journey, Option<String>) {
    let (visit, new) = match cookie(headers, VISIT_COOKIE) {
        Some(v) => (v, false),
        None => (random_unit_id(), true),
    };
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let url = format!("http://{}{uri}", text(header::HOST).unwrap_or("localhost"));
    let journey = s.variant.journey(JourneyOptions {
        session_key: Some(visit.clone()),
        context: JourneyContext::from_request(
            Some(&url),
            text(header::REFERER),
            text(header::USER_AGENT),
            text(header::ACCEPT_LANGUAGE),
        ),
    });
    let set = new.then(|| format!("{VISIT_COOKIE}={visit}; Path=/; SameSite=Lax; HttpOnly"));
    (journey, set)
}

fn unit_cookie(id: &str) -> String {
    format!("{UNIT_COOKIE}={id}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly")
}

fn context(unit_id: &str, headers: &HeaderMap) -> Context {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let mobile = ["Mobi", "Android", "iPhone"].iter().any(|m| ua.contains(m));
    Context::new(unit_id).attr("device", if mobile { "mobile" } else { "desktop" })
}

// ---------------------------------------------------------------------------
// Handlers

/// Which language the "Three steps" code sample shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CodeLang {
    #[default]
    Rust,
    Ts,
}

impl CodeLang {
    fn as_str(self) -> &'static str {
        match self {
            CodeLang::Rust => "rust",
            CodeLang::Ts => "ts",
        }
    }
}

#[derive(Deserialize)]
struct CodeQuery {
    #[serde(default)]
    code: Option<CodeLang>,
}

/// Just the code sample, for the htmx tab switch.
async fn snippet(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(q): Query<CodeQuery>,
) -> Markup {
    let lang = q.code.unwrap_or_default();
    let (journey, _) = journey(&s, &headers, &uri);
    journey.interact("code_tab", [("lang", lang.as_str())]);
    code_tabs(lang)
}

async fn home(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(q): Query<CodeQuery>,
) -> Response {
    let (unit, is_new) = unit_id(&headers);
    let (journey, visit_cookie) = journey(&s, &headers, &uri);
    journey.navigate("/");
    let hero = s
        .variant
        .get_variant(VARIATION, &context(&unit, &headers), control())
        .await;
    journey.expose_assignment(VARIATION, &hero);
    let body = page(&hero, &unit, &s.dashboard_url, q.code.unwrap_or_default());
    let mut res = body.into_response();
    if is_new {
        res.headers_mut().append(
            header::SET_COOKIE,
            unit_cookie(&unit).parse().expect("cookie"),
        );
    }
    if let Some(c) = visit_cookie {
        res.headers_mut()
            .append(header::SET_COOKIE, c.parse().expect("cookie"));
    }
    res
}

#[derive(Deserialize)]
struct SignupForm {
    email: String,
}

async fn signup(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Form(form): Form<SignupForm>,
) -> Markup {
    let (journey, _) = journey(&s, &headers, &uri);
    let email = form.email.trim();
    if !(email.contains('@') && email.contains('.') && email.len() <= 254) {
        // A declared code, never the address or a message.
        journey.outcome(
            "signup",
            OutcomeStatus::Error,
            Some("invalid_email"),
            NO_PROPS,
        );
        return signup_form(Some("That doesn't look like an email address."), email);
    }
    journey.outcome("signup", OutcomeStatus::Success, None, NO_PROPS);
    let (unit, _) = unit_id(&headers);
    // The email itself is not stored: this is a demo. The conversion is.
    s.variant.track(Conversion::new(&unit, GOAL));
    s.variant.flush().await;
    html! {
        div.signup-done #signup-form role="status" {
            p.big { "You're on the list." }
            p { "That signup was just recorded as a conversion for the variant you saw. Open the dashboard to watch the result move." }
        }
    }
}

/// Become a brand-new visitor, to see bucketing in action.
async fn new_visitor() -> Response {
    let mut res = Redirect::to("/#experiment").into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        unit_cookie(&random_unit_id()).parse().expect("cookie"),
    );
    res
}

async fn htmx() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        HTMX_JS,
    )
        .into_response()
}

async fn css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        SITE_CSS,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Page

/// Only accept `#rrggbb` from the payload before it goes into a style attribute.
fn safe_color(c: &str) -> &str {
    let ok = c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    if ok { c } else { "#2563eb" }
}

fn reason_text(reason: Reason) -> &'static str {
    match reason {
        Reason::Bucketed => "you were just bucketed by a hash of your visitor id",
        Reason::Sticky => "you were bucketed on an earlier visit and stay in the same variant",
        Reason::Override => "an override forces this variant for you",
        Reason::NotRunning => "the experiment is not running yet, so everyone sees the control",
        Reason::Completed => "the experiment is over and its winner is shown to everyone",
        Reason::TargetingMismatch => {
            "you are outside the experiment's targeting, so you see the control"
        }
        Reason::TrafficExcluded => "you fell outside the share of traffic in the experiment",
        Reason::NoVariants => "the experiment has no variants",
        Reason::Error => "Variant could not be reached, so the page fell back to the control",
        Reason::Unknown => "of a reason this page does not know yet",
    }
}

fn page(hero: &Assignment<Hero>, unit: &str, dashboard_url: &str, code: CodeLang) -> Markup {
    let h = &hero.payload;
    let variant = hero.variant.as_deref().unwrap_or("control");
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "Variant · " (h.headline) }
                meta name="description" content=(h.sub);
                link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='7' fill='%232563eb'/%3E%3Cpath d='M8 1a7 7 0 0 1 0 14z' fill='%23fff'/%3E%3C/svg%3E";
                link rel="stylesheet" href="/assets/site.css";
                script src="/assets/htmx-4.0.2.min.js" {}
            }
            body style={ "--accent: " (safe_color(&h.accent)) } {
                header.nav {
                    div.wrap {
                        a.brand href="/" { span.logo aria-hidden="true" { "◐" } "Variant" }
                        nav {
                            a href="#features" { "Features" }
                            a href="#how" { "How it works" }
                            a href="#agents" { "Agents" }
                            a.button.small href="#signup" { (h.cta_label) }
                        }
                    }
                }
                main {
                    section.hero {
                        div.wrap {
                            div.hero-copy {
                                p.eyebrow { "Open source · self-hosted · Rust" }
                                h1 { (h.headline) }
                                p.lede { (h.sub) }
                                div.actions {
                                    a.button href="#signup" { (h.cta_label) }
                                    a.button.ghost href="#how" { "See how it works" }
                                }
                            }
                            (experiment_card(hero, variant, unit))
                        }
                    }

                    section #features {
                        div.wrap {
                            h2 { "Everything an experiment needs, nothing it doesn't" }
                            div.grid {
                                (feature("Typed payloads", "Each variant carries fields you define: strings, numbers, booleans, colors, JSON. Apps render from the payload, so a new variant needs no deploy."))
                                (feature("Sticky, deterministic bucketing", "Units are bucketed by a hash and stay in their variant, even when weights change. Targeting, traffic share and QA overrides are built in."))
                                (feature("Honest statistics", "Conversion rates, uplift and a two-proportion z-test per variant, with the sample size a difference still needs before you call it."))
                                (feature("Clients that never break a page", "The TypeScript and Rust clients fall back to your control when the service is slow, down, or a payload changed shape."))
                                (feature("Built for agents", "An MCP server and a REST management API let coding agents draft experiments, while launching stays a human decision."))
                                (feature("One binary, one file", "A Rust server with SQLite and a server-rendered dashboard. Back it up like any file. No cloud account, no per-event pricing."))
                            }
                        }
                    }

                    section.how #how {
                        div.wrap {
                            h2 { "Three steps" }
                            ol.steps {
                                li {
                                    h3 { "Define the variants" }
                                    p { "Create a variation in the dashboard, or let an agent do it: a control, a treatment, and the fields each one sets." }
                                }
                                li {
                                    h3 { "Render the payload" }
                                    p { "Ask for the variant with a fallback: in Rust, as this page does, or in TypeScript and React." }
                                }
                                li {
                                    h3 { "Track the goal" }
                                    p { "Report conversions. The dashboard shows which variant wins, and whether the win is real." }
                                }
                            }
                            (code_tabs(code))
                        }
                    }

                    section #agents {
                        div.wrap.split {
                            div {
                                h2 { "Your agent can run the experiment. You press Start." }
                                p { "Connect Claude Code (or any MCP client) with an access token. It reads your services, drafts a variation with a hypothesis and typed fields, generates the app's types, and reports results with a plain verdict. Starting an experiment needs a separate scope, so a person stays in charge of what real users see." }
                            }
                            pre.code { code { "claude mcp add --transport http variant \\\n  https://variant.example.com/mcp \\\n  --header \"Authorization: Bearer vpat_…\"" } }
                        }
                    }

                    section.signup #signup {
                        div.wrap {
                            h2 { "Get started" }
                            p { "Leave your email to hear about releases. Submitting counts as a conversion in this page's own experiment." }
                            (signup_form(None, ""))
                        }
                    }
                }
                footer {
                    div.wrap {
                        span { "◐ Variant" }
                        span.muted { "This page runs on Variant: " a href=(dashboard_url) { "open the dashboard" } "." }
                    }
                }
            }
        }
    }
}

fn experiment_card(hero: &Assignment<Hero>, variant: &str, unit: &str) -> Markup {
    let short: String = unit.chars().take(8).collect();
    html! {
        aside.experiment #experiment aria-label="This page is an experiment" {
            div.experiment-head {
                span.dot aria-hidden="true" {}
                strong { "This page is an A/B test" }
            }
            p {
                "You're seeing variant " code { (variant) } " of " code { (VARIATION) } ", because "
                (reason_text(hero.reason)) "."
            }
            p.muted.small {
                "Visitor " code { (short) "…" }
                @if hero.in_experiment { " · counted in the results" } @else { " · not counted" }
            }
            form method="post" action="/new-visitor" {
                button.link type="submit" { "Be someone else →" }
            }
        }
    }
}

fn feature(title: &str, text: &str) -> Markup {
    html! { div.feature { h3 { (title) } p { (text) } } }
}

fn signup_form(error: Option<&str>, value: &str) -> Markup {
    html! {
        form.signup-form #signup-form hx-post="/signup" hx-target="this" hx-swap="outerHTML" {
            label for="email" class="visually-hidden" { "Email" }
            input #email type="email" name="email" value=(value) placeholder="you@company.com" required autocomplete="email";
            button.button type="submit" { "Notify me" }
            @if let Some(e) = error { p.error role="alert" { (e) } }
        }
    }
}

/// The code sample with its language tabs. The tabs are links (they work
/// without JavaScript); htmx swaps just this block.
fn code_tabs(lang: CodeLang) -> Markup {
    let tab = |this: CodeLang, param: &str, label: &str| {
        let selected = this == lang;
        html! {
            a.tab role="tab" aria-selected=(selected) aria-controls="snippet-code"
                href={ "/?code=" (param) "#how" }
                hx-get={ "/snippet?code=" (param) } hx-target="#snippet" hx-swap="outerHTML" {
                (label)
            }
        }
    };
    html! {
        div.snippet #snippet {
            div.tabs role="tablist" aria-label="Language" {
                (tab(CodeLang::Rust, "rust", "Rust"))
                (tab(CodeLang::Ts, "ts", "TypeScript · React"))
            }
            pre.code #snippet-code role="tabpanel" {
                code { (PreEscaped(match lang { CodeLang::Rust => RUST_SNIPPET, CodeLang::Ts => TS_SNIPPET })) }
            }
        }
    }
}

/// The same integration with @variant/client in a React server component.
const TS_SNIPPET: &str = r#"<span class="k">export default async function</span> <span class="t">Hero</span>({ unitId }: { unitId: <span class="t">string</span> }) {
  <span class="k">const</span> hero = <span class="k">await</span> variant.<span class="f">getVariant</span>(<span class="s">"landing-hero"</span>, { unitId }, {
    fallback: { variant: <span class="s">"control"</span>, payload: controlHero },
  });
  <span class="k">return</span> &lt;<span class="t">h1</span>&gt;{hero.payload.headline}&lt;/<span class="t">h1</span>&gt;;
}

<span class="c">// later, when the visitor signs up</span>
variant.<span class="f">track</span>({ unitId, goal: <span class="s">"signup"</span> });"#;

/// The page's own integration, as shown in "How it works".
const RUST_SNIPPET: &str = r#"<span class="k">let</span> hero = variant
    .<span class="f">get_variant</span>(<span class="s">"landing-hero"</span>, &amp;ctx, Fallback::<span class="f">new</span>(<span class="s">"control"</span>, control_hero))
    .<span class="k">await</span>;
<span class="f">render</span>(&amp;hero.payload.headline);

<span class="c">// later, when the visitor signs up</span>
variant.<span class="f">track</span>(Conversion::<span class="f">new</span>(&amp;unit_id, <span class="s">"signup"</span>));"#;

/// Read `.env` (written by `setup`) without overriding the environment.
fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && std::env::var_os(k.trim()).is_none()
        {
            // SAFETY: called first thing in main, before any other thread exists.
            unsafe { std::env::set_var(k.trim(), v.trim().trim_matches('"')) };
        }
    }
}
