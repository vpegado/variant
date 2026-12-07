//! Variant's marketing page, A/B testing itself.
//!
//! The hero (headline, subline, button label and accent color) comes from the
//! `landing-hero` variation through the Rust client; a signup is the
//! conversion. Run `cargo run --bin setup` once to create the experiment.
//!
//! Besides the home page, it has a product tour (`/features/…`) and the
//! manuals of the client libraries (`/docs/…`). Every page carries the
//! visitor's variant of the hero's accent and button label.
//!
//! It also records anonymous user journeys: every page view with the hero the
//! visitor saw, which code sample they open, and whether a signup succeeded.
//! Journeys are keyed by a per-visit session cookie, never the unit id.

mod docs;
mod features;
mod highlight;
mod layout;
mod routes;

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use layout::{Article, Chrome, Nav};
use maud::{Markup, PreEscaped, html};
use routes::{DOCS_INDEX, FEATURES, FEATURES_INDEX, MANUALS, Page};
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
        .route("/features", get(content))
        .route("/features/{*page}", get(content))
        .route("/docs", get(content))
        .route("/docs/{*page}", get(content))
        .route("/snippet", get(snippet))
        .route("/signup", post(signup))
        .route("/new-visitor", post(new_visitor))
        .route("/assets/htmx-4.0.2.min.js", get(htmx))
        .route("/assets/site.css", get(css))
        .fallback(not_found)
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

/// What every page needs: the visitor, their hero variant, and the cookies
/// to set when they are new.
struct Visit {
    unit: String,
    hero: Assignment<Hero>,
    cookies: Vec<String>,
}

impl Visit {
    /// Identify the visitor, record the page view on their journey, and
    /// resolve the hero (every page uses its accent and button label).
    async fn start(s: &AppState, headers: &HeaderMap, uri: &axum::http::Uri, route: &str) -> Self {
        let (unit, is_new) = unit_id(headers);
        let (journey, visit_cookie) = journey(s, headers, uri);
        journey.navigate(route);
        let hero = s
            .variant
            .get_variant(VARIATION, &context(&unit, headers), control())
            .await;
        journey.expose_assignment(VARIATION, &hero);
        let cookies = is_new
            .then(|| unit_cookie(&unit))
            .into_iter()
            .chain(visit_cookie)
            .collect();
        Visit {
            unit,
            hero,
            cookies,
        }
    }

    fn chrome<'a>(&'a self, s: &'a AppState) -> Chrome<'a> {
        Chrome {
            accent: &self.hero.payload.accent,
            cta_label: &self.hero.payload.cta_label,
            dashboard_url: &s.dashboard_url,
        }
    }

    fn respond(self, body: Markup) -> Response {
        let mut res = body.into_response();
        for c in self.cookies {
            res.headers_mut()
                .append(header::SET_COOKIE, c.parse().expect("cookie"));
        }
        res
    }
}

async fn home(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(q): Query<CodeQuery>,
) -> Response {
    let visit = Visit::start(&s, &headers, &uri, "/").await;
    let body = page(&visit, &s, q.code.unwrap_or_default());
    visit.respond(body)
}

/// The product tour and the manuals: every page under /features and /docs.
async fn content(State(s): State<AppState>, headers: HeaderMap, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let path = if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    };
    let Some(page) = content_page(path) else {
        return not_found(State(s), headers, uri).await;
    };
    let visit = Visit::start(&s, &headers, &uri, page.path).await;
    let chrome = visit.chrome(&s);
    let body = match page.path {
        "/features" => features_index(&chrome),
        "/docs" => docs_index(&chrome),
        p if p.starts_with("/features/") => {
            let (lede, sections) = features::content(p).expect("every feature has content");
            let i = FEATURES.iter().position(|f| f.path == p).expect("listed");
            layout::shell(
                &chrome,
                page.title,
                page.summary,
                Nav::Features,
                html! {
                    (layout::article(Article {
                        page,
                        crumbs: &[("/", "Home"), ("/features", "Features")],
                        sidebar: layout::features_sidebar(p),
                        lede,
                        sections,
                        prev: i.checked_sub(1).map(|i| &FEATURES[i]),
                        next: FEATURES.get(i + 1),
                    }))
                    (layout::signup_band(signup_form(None, "")))
                },
            )
        }
        p => {
            let (lede, sections) = docs::content(p).expect("every manual page has content");
            let all: Vec<&Page> = routes::manual_pages().collect();
            let i = all.iter().position(|d| d.path == p).expect("listed");
            let manual = MANUALS
                .iter()
                .find(|m| m.pages.iter().any(|d| d.path == p))
                .expect("listed");
            let crumbs = [
                ("/", "Home"),
                ("/docs", "Docs"),
                (manual.pages[0].path, manual.title),
            ];
            layout::shell(
                &chrome,
                &format!("{} · {}", page.title, manual.title),
                page.summary,
                Nav::Docs,
                html! {
                    (layout::article(Article {
                        page,
                        crumbs: &crumbs,
                        sidebar: layout::docs_sidebar(p),
                        lede,
                        sections,
                        prev: i.checked_sub(1).map(|i| all[i]),
                        next: all.get(i + 1).copied(),
                    }))
                },
            )
        }
    };
    visit.respond(body)
}

/// The page at a path under /features or /docs.
fn content_page(path: &str) -> Option<&'static Page> {
    [&FEATURES_INDEX, &DOCS_INDEX]
        .into_iter()
        .chain(FEATURES)
        .chain(routes::manual_pages())
        .find(|p| p.path == path)
}

fn features_index(chrome: &Chrome) -> Markup {
    let lede = html! {
        p { "Variant decides which variant each visitor sees, counts what they do, and tells you when a difference is real. These pages go through it one part at a time." }
    };
    let sections = vec![
        layout::section("tour", "The tour", layout::cards(FEATURES)),
        layout::section(
            "flow",
            "How the parts fit",
            html! {
                ol {
                    li { "You or an agent " a href="/features/experiments" { "define a variation" } " with typed fields, as a draft." }
                    li { "A maintainer starts it. Apps " a href="/features/bucketing" { "resolve" } " variants and render the payload." }
                    li { "Apps report conversions, and " a href="/features/journeys" { "journeys" } " for the steps in between." }
                    li { "The dashboard shows " a href="/features/statistics" { "whether the win is real" } ", and you complete the experiment with a winner." }
                }
                p { "All of it runs on " a href="/features/self-hosting" { "your own server" } ", optionally with the app-facing part " a href="/features/edge" { "at the edge" } "." }
            },
        ),
    ];
    layout::shell(
        chrome,
        "Features",
        FEATURES_INDEX.summary,
        Nav::Features,
        html! {
            (layout::article(Article {
                page: &FEATURES_INDEX,
                crumbs: &[("/", "Home")],
                sidebar: layout::features_sidebar("/features"),
                lede,
                sections,
                prev: None,
                next: FEATURES.first(),
            }))
            (layout::signup_band(signup_form(None, "")))
        },
    )
}

fn docs_index(chrome: &Chrome) -> Markup {
    let lede = html! {
        p { "Technical manuals for Variant's client libraries. Both resolve variants with a fallback, decode typed payloads, batch events and record journeys; pick the one for your stack." }
    };
    let manuals: Vec<Page> = MANUALS
        .iter()
        .map(|m| Page {
            path: m.pages[0].path,
            title: m.title,
            summary: m.pages[0].summary,
        })
        .collect();
    let sections = vec![
        layout::section("manuals", "Manuals", layout::cards(&manuals)),
        layout::section(
            "compare",
            "Which client?",
            html! {
                table {
                    thead { tr { th {} th { "Rust" } th { "TypeScript" } } }
                    tbody {
                        tr { td { "Package" } td { code { "variant-client" } } td { code { "@vpegado/variant-client" } } }
                        tr { td { "Runs on" } td { "Tokio, with reqwest and rustls" } td { "Node.js 20+, edge runtimes, browsers" } }
                        tr { td { "Typed payloads" } td { "Your serde structs" } td { "Generated by " code { "variant-types" } } }
                        tr { td { "Payload changed shape" } td { "Fails to decode: fallback" } td { "Fails the schema check: fallback" } }
                        tr { td { "Journeys" } td { "Per request, with a session key" } td { "Per page in browsers, per request on servers" } }
                        tr { td { "Default timeout" } td { "1.5 s" } td { "1.5 s" } }
                    }
                }
            },
        ),
        layout::section(
            "before",
            "Before you start",
            html! {
                ol {
                    li { "Run a Variant server (" a href="/features/self-hosting" { "self-hosting" } ") and create a service in the dashboard." }
                    li { "Create an API key for the app on the service's page." }
                    li { "Create a variation with the fields your app will render." }
                }
                p { "Or let an agent do the setup: see " a href="/features/agents" { "agents and MCP" } "." }
            },
        ),
        layout::section("concepts", "Concepts", docs::concepts()),
    ];
    layout::shell(
        chrome,
        "Documentation",
        DOCS_INDEX.summary,
        Nav::Docs,
        html! {
            (layout::article(Article {
                page: &DOCS_INDEX,
                crumbs: &[("/", "Home")],
                sidebar: layout::docs_sidebar("/docs"),
                lede,
                sections,
                prev: None,
                next: routes::manual_pages().next(),
            }))
        },
    )
}

async fn not_found(
    State(s): State<AppState>,
    headers: HeaderMap,
    _uri: axum::http::Uri,
) -> Response {
    // Not a page of the site, so not part of a journey: only the hero's look.
    let (unit, _) = unit_id(&headers);
    let hero = s
        .variant
        .get_variant_deferred(VARIATION, &context(&unit, &headers), control())
        .await;
    let chrome = Chrome {
        accent: &hero.payload.accent,
        cta_label: &hero.payload.cta_label,
        dashboard_url: &s.dashboard_url,
    };
    let body = layout::shell(
        &chrome,
        "Not found",
        "This page does not exist.",
        Nav::Home,
        html! {
            section.notfound {
                div.wrap {
                    h1 { "This page does not exist" }
                    p.muted { "It may have moved. These might help:" }
                    div.actions {
                        a.button href="/" { "Home" }
                        a.button.ghost href="/features" { "Features" }
                        a.button.ghost href="/docs" { "Documentation" }
                    }
                }
            }
        },
    );
    (axum::http::StatusCode::NOT_FOUND, body).into_response()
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
    // Someone else is also a new visit: a new journey session.
    res.headers_mut().append(
        header::SET_COOKIE,
        format!("{VISIT_COOKIE}=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly")
            .parse()
            .expect("cookie"),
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

fn page(visit: &Visit, s: &AppState, code: CodeLang) -> Markup {
    let hero = &visit.hero;
    let h = &hero.payload;
    let variant = hero.variant.as_deref().unwrap_or("control");
    layout::shell(
        &visit.chrome(s),
        &h.headline,
        &h.sub,
        Nav::Home,
        html! {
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
                    (experiment_card(hero, variant, &visit.unit))
                }
            }

            section #features {
                div.wrap {
                    h2 { "Everything an experiment needs, nothing it doesn't" }
                    p.section-lede { "Each part has its own page in the " a href="/features" { "product tour" } "." }
                    (layout::cards(FEATURES))
                }
            }

            section.how #how {
                div.wrap {
                    h2 { "Three steps" }
                    ol.steps {
                        li {
                            h3 { "Define the variants" }
                            p { "Create a variation in the dashboard, or let an agent do it: a control, a treatment, and the " a href="/features/experiments" { "fields each one sets" } "." }
                        }
                        li {
                            h3 { "Render the payload" }
                            p { "Ask for the variant with a fallback: in " a href="/docs/rust" { "Rust" } ", as this page does, or in " a href="/docs/typescript" { "TypeScript and React" } "." }
                        }
                        li {
                            h3 { "Track the goal" }
                            p { "Report conversions. The dashboard shows which variant wins, and " a href="/features/statistics" { "whether the win is real" } "." }
                        }
                    }
                    (code_tabs(code))
                }
            }

            section #docs {
                div.wrap {
                    h2 { "Read the manual" }
                    p.section-lede { "Step-by-step guides and a full API reference for both client libraries." }
                    div.grid.two {
                        @for m in MANUALS.iter().take(2) {
                            div.feature.manual {
                                h3 { a href=(m.pages[0].path) { (m.title) } }
                                ul {
                                    @for p in m.pages {
                                        li { a href=(p.path) { (p.title) } span.muted { " · " (p.summary) } }
                                    }
                                }
                            }
                        }
                    }
                    p.small.muted { "Using another language? The clients speak a small " a href="/docs/http" { "HTTP API" } "." }
                }
            }

            section #agents {
                div.wrap.split {
                    div {
                        h2 { "Your agent can run the experiment. You press Start." }
                        p { "Connect Claude Code (or any MCP client) with an access token. It reads your services, drafts a variation with a hypothesis and typed fields, generates the app's types, and reports results with a plain verdict. Starting an experiment needs a separate scope, so a person stays in charge of what real users see." }
                        p { a href="/features/agents" { "How agents work with Variant →" } }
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
        },
    )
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

/// The same integration with @vpegado/variant-client in a React server component.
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
