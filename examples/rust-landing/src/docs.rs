//! The technical manuals of the client libraries, and the HTTP API they use.

use maud::{Markup, html};

use crate::layout::{Section, code, note, section};

/// The lede and sections of a manual page, by path.
pub fn content(path: &str) -> Option<(Markup, Vec<Section>)> {
    Some(match path {
        "/docs/rust" => rust::start(),
        "/docs/rust/resolving" => rust::resolving(),
        "/docs/rust/events" => rust::events(),
        "/docs/rust/journeys" => rust::journeys(),
        "/docs/rust/configuration" => rust::configuration(),
        "/docs/rust/reference" => rust::reference(),
        "/docs/typescript" => ts::start(),
        "/docs/typescript/types" => ts::types(),
        "/docs/typescript/resolving" => ts::resolving(),
        "/docs/typescript/events" => ts::events(),
        "/docs/typescript/journeys" => ts::journeys(),
        "/docs/typescript/reference" => ts::reference(),
        "/docs/http" => http(),
        _ => return None,
    })
}

/// A table of names and what they are.
fn api_table(head: [&str; 2], rows: &[(&str, Markup)]) -> Markup {
    html! {
        table.api {
            thead { tr { th { (head[0]) } th { (head[1]) } } }
            tbody { @for (name, what) in rows { tr { td { code { (name) } } td { (what) } } } }
        }
    }
}

/// Concepts both clients share, linked from their pages.
pub fn concepts() -> Markup {
    html! {
        dl {
            dt { "Service and API key" }
            dd { "An app talks to one service with its API key (" code { "vk_…" } "). Keys can only resolve variants and send events, so they are safe in a browser." }
            dt { "Unit id" }
            dd { "Who is being randomized: a user id, or an anonymous id you keep in a cookie. The same id always gets the same variant." }
            dt { "Fallback" }
            dd { "What to render when Variant can't answer: normally your control. The clients never throw or return an error on the render path." }
            dt { "Impression" }
            dd { "That a unit in an experiment was shown its variant. Resolving records one, unless you defer it." }
            dt { "Conversion" }
            dd { "That a unit reached a goal, such as " code { "signup" } ". Queued and sent in batches." }
            dt { "Journey" }
            dd { "An anonymous record of one visit: routes, interactions, outcomes and exposures, keyed by a per-visit session, never a unit id." }
        }
    }
}

mod rust {
    use super::*;

    pub fn start() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { code { "variant-client" } " is the Rust client: async on Tokio, HTTP through reqwest with rustls. It resolves variants, decodes their payloads into your own types with serde, and sends events in the background. This site is built with it." }
        };
        let sections = vec![
            section(
                "install",
                "Install",
                html! {
                    (code("Cargo.toml", "[dependencies]\nvariant-client = \"0.1\"\nserde = { version = \"1\", features = [\"derive\"] }\ntokio = { version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }"))
                    p { "You need a Variant server (or the edge) and a service API key from the dashboard: " strong { "service → API keys" } "." }
                },
            ),
            section(
                "first",
                "Your first variant",
                html! {
                    p { "Describe the variation's payload fields as a struct, ask for a variant with a fallback, and render the payload:" }
                    (code("main.rs", r#"use serde::Deserialize;
use variant_client::{Context, Conversion, Fallback, VariantClient};

/// The payload fields of the variation, as defined in the dashboard.
#[derive(Deserialize)]
struct Hero {
    headline: String,
    sub: Option<String>,
}

let variant = VariantClient::new(
    std::env::var("VARIANT_URL")?,
    std::env::var("VARIANT_API_KEY")?,
)?;

let ctx = Context::new(&user.id).attr("country", "SE");
let hero = variant
    .get_variant(
        "hero-headline",
        &ctx,
        Fallback::new("control", Hero { headline: "Handmade ceramic mugs".into(), sub: None }),
    )
    .await;
render(&hero.payload.headline);

// later, when the user reaches the goal
variant.track(Conversion::new(&user.id, "purchase").value(49.0));"#))
                    p { "Resolving records the impression. " code { "track" } " queues the conversion; a background task sends it within a second." }
                },
            ),
            section("concepts", "Concepts", concepts()),
            section(
                "guarantees",
                "What the client guarantees",
                html! {
                    ul {
                        li { strong { "It never fails on the render path." } " When the server is slow or down, the variation is unknown, or the payload no longer fits your type, you get the fallback with " code { "Reason::Error" } ", and the problem goes to the error hook." }
                        li { strong { "It is cheap to clone." } " Keep one client per process and clone it into your handlers or state." }
                        li { strong { "It does not block." } " Events are queued and sent by a task on the current Tokio runtime." }
                    }
                    p { "Next: " a href="/docs/rust/resolving" { "resolving variants" } " in depth." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn resolving() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "How to ask for variants: the context you send, the fallback you give, and what comes back." }
        };
        let sections = vec![
            section(
                "context",
                "The context",
                html! {
                    p { code { "Context::new(unit_id)" } " names the unit; " code { ".attr(key, value)" } " adds the targeting attributes the service declares. Values are anything that converts into " code { "serde_json::Value" } "." }
                    (code("Rust", "let ctx = Context::new(&unit_id)\n    .attr(\"country\", \"SE\")\n    .attr(\"device\", \"mobile\")\n    .attr(\"returning\", true);"))
                    p { "An attribute the service hasn't declared, or one of the wrong type, comes back as a warning through the error hook." }
                },
            ),
            section(
                "typed",
                "Typed payloads",
                html! {
                    p { code { "get_variant::<P>" } " deserializes the payload into " code { "P" } " with serde. Fields that are required or have a default in the schema are always present; make the others " code { "Option<T>" } ". Use " code { "#[serde(rename_all = \"camelCase\")]" } " when the fields are camelCase, as this site's are:" }
                    (code("Rust", r##"#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hero {
    headline: String,
    sub: String,
    cta_label: String,
    accent: String, // a color field: "#rrggbb"
}"##))
                    p { "If you'd rather not have a type, use " code { "serde_json::Value" } "." }
                },
            ),
            section(
                "fallback",
                "Fallbacks",
                html! {
                    p { code { "Fallback::new(variant, payload)" } " is served when:" }
                    ul {
                        li { "the server can't be reached, or doesn't answer within the timeout (1.5 s by default);" }
                        li { "the variation is unknown to the service;" }
                        li { "the payload doesn't deserialize into your type, for example after a field was renamed." }
                    }
                    p { "The result then has " code { "reason: Reason::Error" } " and " code { "in_experiment: false" } ". Make the fallback your control, so an outage looks like the experiment was never there." }
                },
            ),
            section(
                "assignment",
                "The assignment",
                html! {
                    (api_table(["Field", "Meaning"], &[
                        ("variant: Option<String>", html! { "The variant key; " code { "None" } " only if the variation has no variants." }),
                        ("payload: P", html! { "The decoded payload, defaults filled in." }),
                        ("in_experiment: bool", html! { "Whether the unit is measured. Only then are impressions and conversions counted." }),
                        ("reason: Reason", html! { "Why: " code { "Bucketed" } ", " code { "Sticky" } ", " code { "Override" } ", " code { "NotRunning" } ", " code { "Completed" } ", " code { "TargetingMismatch" } ", " code { "TrafficExcluded" } ", " code { "NoVariants" } ", " code { "Error" } ", or " code { "Unknown" } " for a reason added to the server later." }),
                    ]))
                    p { code { "hero.is(\"outcome\")" } " is a shorthand for comparing the variant key." }
                },
            ),
            section(
                "several",
                "Several variations at once",
                html! {
                    p { "One request can resolve all of a service's variations, or a chosen few. Then decode each with its own type and fallback:" }
                    (code("Rust", r#"use variant_client::ResolveOptions;

let result = variant
    .resolve(&ctx, ResolveOptions::only(["hero-headline", "free-shipping"]))
    .await;
let hero = result.get("hero-headline", Fallback::new("control", default_hero));
let shipping = result.get("free-shipping", Fallback::new("control", default_shipping));"#))
                    p { code { "ResolveOptions::default()" } " resolves every variation. If the request failed, " code { "result.error" } " is set, " code { "assignments" } " is empty, and every " code { "get" } " returns its fallback." }
                },
            ),
            section(
                "deferred",
                "Resolving before rendering",
                html! {
                    p { "When you resolve ahead of time and the variant may not be shown (below the fold, in a tab), defer the impression, so units who never saw the variant aren't counted:" }
                    (code("Rust", "let offer = variant.get_variant_deferred(\"offer\", &ctx, fallback).await;\n// …later, when it is actually shown:\nvariant.track_impression(&unit_id, \"offer\");"))
                    p { "With " code { "resolve" } ", use " code { "ResolveOptions::default().without_impressions()" } "." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn events() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "Impressions and conversions are queued in memory and sent in batches by a background task, so tracking never slows a request down." }
        };
        let sections = vec![
            section(
                "conversions",
                "Conversions",
                html! {
                    (code("Rust", r#"use variant_client::Conversion;

variant.track(Conversion::new(&unit_id, "signup"));

variant.track(
    Conversion::new(&unit_id, "purchase")
        .value(49.0)                          // revenue, or any number to sum
        .variations(["free-shipping"])        // attribute to these only
        .at(order.created_at_ms),             // when it happened (up to 7 days back)
);"#))
                    p { "By default a conversion counts for every variation the unit is in. Use the same unit id you resolved with." }
                },
            ),
            section(
                "batching",
                "Batching and retries",
                html! {
                    ul {
                        li { "The queue is sent every second (" code { "flush_interval" } "), or at once when 50 events are waiting (" code { "max_batch_size" } ")." }
                        li { "A network error or 5xx response is retried once. Requests the server refuses as invalid are reported, not retried." }
                        li { "While the server is unreachable, at most 1,000 events are kept; the oldest are dropped first." }
                        li { "Each request carries at most 500 events." }
                    }
                    p { "The task runs on the Tokio runtime that is current when the first event is queued." }
                },
            ),
            section(
                "flush",
                "Flushing and shutdown",
                html! {
                    p { code { "flush().await" } " sends everything queued, journeys included, and returns once it is delivered or dropped after an error. Call it:" }
                    ul {
                        li { "before a short-lived process, CLI or serverless handler returns;" }
                        li { "when you need the event recorded before answering, as this site's signup handler does;" }
                        li { "on shutdown, with " code { "close().await" } ", after the server stops accepting requests." }
                    }
                    (code("Rust", "axum::serve(listener, app)\n    .with_graceful_shutdown(shutdown_signal())\n    .await?;\nvariant.close().await; // send what is still queued"))
                    (note(html! { "Events still queued when the last clone of the client is dropped are lost." }))
                    p { code { "pending_events()" } " tells you how many events are waiting." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn journeys() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "Record anonymous " a href="/features/journeys" { "user journeys" } " for funnels and paths: what a visit reached, did, and whether it succeeded. Make one " code { "Journey" } " per request." }
        };
        let sections = vec![
            section(
                "start",
                "Starting a journey",
                html! {
                    (code("Rust", r#"use variant_client::{JourneyContext, JourneyOptions};

let journey = variant.journey(JourneyOptions {
    // The app's own per-visit session id, never a user id.
    session_key: Some(visit_id),
    // Device class, OS and browser family, language, UTM tags and the
    // referring domain, read from the request.
    context: JourneyContext::from_request(
        Some(&full_url),
        referer_header,
        user_agent_header,
        accept_language_header,
    ),
});"#))
                    p { "The session key is sent only as an HMAC keyed with your API key, so Variant never sees it. Without one, the journey is a session of its own." }
                    (note(html! { "Never use a user or unit id as the session key: it would link visits. This site keeps a separate visit cookie with no expiry, which ends with the browser session." }))
                },
            ),
            section(
                "events",
                "Recording events",
                html! {
                    (code("Rust", r#"use variant_client::{OutcomeStatus, NO_PROPS};

journey.navigate("/docs/rust");                       // a declared route
journey.interact("code_tab", [("lang", "rust")]);     // declared properties
journey.outcome("signup", OutcomeStatus::Success, None, NO_PROPS);
journey.outcome("signup", OutcomeStatus::Error, Some("invalid_email"), NO_PROPS);"#))
                    ul {
                        li { code { "navigate" } " takes a route template such as " code { "/products/:id" } ". A concrete path is reduced first: the query string is dropped and id-like segments become " code { ":id" } " (" code { "normalize_route" } " shows what is sent)." }
                        li { code { "interact" } " and " code { "outcome" } " take any iterator of key and value pairs; " code { "NO_PROPS" } " is the empty one." }
                        li { "Outcome statuses are " code { "Success" } ", " code { "Error" } " (with a declared code, never a message) and " code { "Abandoned" } "." }
                    }
                    p { "Names, properties and codes must be in the service's catalog. What the server refuses goes to the error hook." }
                },
            ),
            section(
                "exposures",
                "Exposures",
                html! {
                    p { "To split funnels by variant, a journey records which variants the session saw:" }
                    (code("Rust", r#"// with resolve: exposures for every variation the unit is in
let result = variant
    .resolve(&ctx, ResolveOptions::default().with_journey(&journey))
    .await;

// with get_variant: add it yourself
let hero = variant.get_variant("landing-hero", &ctx, control()).await;
journey.expose_assignment("landing-hero", &hero);"#))
                    p { "Only assignments in the experiment become exposures. For deferred impressions, call " code { "journey.expose(variation, variant)" } " when the variant is shown." }
                },
            ),
            section(
                "delivery",
                "Delivery and sampling",
                html! {
                    ul {
                        li { "A journey's events are sent with the client's other events, and by " code { "flush()" } " on the client or the journey." }
                        li { "A journey dropped at the end of a handler is still sent." }
                        li { "If the service samples sessions and this one is outside the sample, the journey stops sending." }
                    }
                },
            ),
            section(
                "example",
                "This site's integration",
                html! {
                    p { "Every page handler of this site does the same thing:" }
                    (code("Rust", r#"let (journey, visit_cookie) = journey(&state, &headers, &uri);
journey.navigate(page.path);
let hero = state.variant.get_variant(VARIATION, &ctx, control()).await;
journey.expose_assignment(VARIATION, &hero);"#))
                    p { "Its catalog declares every page as a route, " code { "code_tab" } " with " code { "lang" } " in " code { "rust" } " or " code { "ts" } ", and the " code { "signup" } " outcome with the code " code { "invalid_email" } "." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn configuration() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { code { "VariantClient::new(url, key)" } " uses the defaults. " code { "VariantClient::builder" } " changes them." }
        };
        let sections = vec![
            section(
                "builder",
                "The builder",
                html! {
                    (code("Rust", r#"use std::time::Duration;

let variant = VariantClient::builder("https://variant.example.com", api_key)
    .timeout(Duration::from_millis(800))
    .flush_interval(Duration::from_secs(2))
    .max_batch_size(100)
    .on_error(|e| tracing::warn!("variant: {e}"))
    .build()?;"#))
                    (api_table(["Method", "Default"], &[
                        ("timeout(Duration)", html! { "1.5 s. How long a resolve may take before the fallback is served." }),
                        ("flush_interval(Duration)", html! { "1 s. How often queued events are sent; zero sends at once." }),
                        ("max_batch_size(usize)", html! { "50. Send as soon as this many events are queued." }),
                        ("on_error(Fn(&Error))", html! { "Prints to stderr. Receives network and API errors, warnings, and payloads that don't decode." }),
                        ("http_client(reqwest::Client)", html! { "A default client. Bring your own for proxies, TLS roots or a shared pool." }),
                        ("build()", html! { "Fails with " code { "Error::Config" } " if the URL isn't http(s) or the key is empty." }),
                    ]))
                },
            ),
            section(
                "timeouts",
                "Choosing a timeout",
                html! {
                    p { "The timeout is how long a page waits for Variant before rendering the fallback. Keep it below what you'd accept as extra latency: this site uses 800 ms. The edge answers from close to the visitor, so it allows a lower one." }
                },
            ),
            section(
                "errors",
                "Errors",
                html! {
                    p { "Nothing on the render path returns an error. Problems are reported to the hook as " code { "variant_client::Error" } ":" }
                    (api_table(["Variant", "When"], &[
                        ("Config", html! { "The builder was given an unusable configuration." }),
                        ("Network", html! { "The request failed before any response." }),
                        ("Timeout", html! { "No response within the timeout." }),
                        ("Api { status, message }", html! { "The server answered with an error status." }),
                        ("Decode", html! { "A response or payload could not be decoded." }),
                        ("Warning", html! { "The request worked, but something was off: an unknown variation, a mistyped attribute, a refused event." }),
                    ]))
                    p { "Send them to your logs or metrics. A burst of " code { "Decode" } " errors usually means a field changed in the dashboard and your struct didn't." }
                },
            ),
            section(
                "edge",
                "Using the edge",
                html! {
                    p { "Point the base URL at the " a href="/features/edge" { "Cloudflare Worker" } " instead of the server; nothing else changes. This site reads " code { "VARIANT_URL" } " from its environment, so it runs against either." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn reference() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "Every public item of " code { "variant_client" } ". Run " code { "cargo doc --open" } " for the rustdoc." }
        };
        let sections = vec![
            section(
                "client",
                "VariantClient",
                api_table(
                    ["Method", "Does"],
                    &[
                        (
                            "new(base_url, api_key) -> Result<Self, Error>",
                            html! { "A client with the default settings." },
                        ),
                        (
                            "builder(base_url, api_key) -> Builder",
                            html! { "A " a href="/docs/rust/configuration" { "builder" } " to change them." },
                        ),
                        (
                            "get_variant::<P>(variation, &Context, Fallback<P>) -> Assignment<P>",
                            html! { "Resolve one variation and record the impression." },
                        ),
                        (
                            "get_variant_deferred::<P>(…) -> Assignment<P>",
                            html! { "The same, without the impression." },
                        ),
                        (
                            "resolve(&Context, ResolveOptions) -> ResolveResult",
                            html! { "Resolve several variations in one request." },
                        ),
                        ("track(Conversion)", html! { "Queue a conversion." }),
                        (
                            "track_impression(unit_id, variation)",
                            html! { "Queue an impression for a deferred variant." },
                        ),
                        (
                            "journey(JourneyOptions) -> Journey",
                            html! { "Start a journey." },
                        ),
                        (
                            "list_variations() -> Result<Vec<VariationInfo>, Error>",
                            html! { "The service's variations with their schemas and variants." },
                        ),
                        ("flush().await", html! { "Send everything queued now." }),
                        ("close().await", html! { "Flush before shutting down." }),
                        (
                            "pending_events() -> usize",
                            html! { "Events waiting to be sent." },
                        ),
                    ],
                ),
            ),
            section(
                "types",
                "Requests and results",
                api_table(
                    ["Type", "Is"],
                    &[
                        (
                            "Context { unit_id, attributes }",
                            html! { code { "Context::new(id).attr(k, v)" } "." },
                        ),
                        (
                            "Fallback<P> { variant, payload }",
                            html! { code { "Fallback::new(variant, payload)" } "." },
                        ),
                        (
                            "Assignment<P> { variant, payload, in_experiment, reason }",
                            html! { "With " code { "is(variant)" } "." },
                        ),
                        (
                            "Reason",
                            html! { code { "Override" } ", " code { "NotRunning" } ", " code { "Completed" } ", " code { "TargetingMismatch" } ", " code { "TrafficExcluded" } ", " code { "Sticky" } ", " code { "Bucketed" } ", " code { "NoVariants" } ", " code { "Error" } ", " code { "Unknown" } "." },
                        ),
                        (
                            "ResolveOptions { variations, track_impressions, journey }",
                            html! { code { "only([…])" } ", " code { "without_impressions()" } ", " code { "with_journey(&j)" } "." },
                        ),
                        (
                            "ResolveResult { unit_id, assignments, warnings, error }",
                            html! { code { "get(variation, fallback)" } " decodes one assignment." },
                        ),
                        (
                            "Conversion",
                            html! { code { "new(unit_id, goal)" } ", " code { ".value(f64)" } ", " code { ".variations([…])" } ", " code { ".at(ms)" } "." },
                        ),
                        (
                            "VariationInfo { key, status, payload_schema, variants }",
                            html! { "From " code { "list_variations" } ", with " code { "PayloadField" } " and " code { "VariantInfo" } "." },
                        ),
                        (
                            "Error",
                            html! { a href="/docs/rust/configuration#errors" { "See errors" } "." },
                        ),
                    ],
                ),
            ),
            section(
                "journey",
                "Journeys",
                api_table(
                    ["Item", "Is"],
                    &[
                        (
                            "JourneyOptions { session_key, context }",
                            html! { "How a journey finds its session, and its context." },
                        ),
                        (
                            "JourneyContext",
                            html! { code { "from_request(url, referer, user_agent, accept_language)" } "; " code { "with_utm_term_and_content(…)" } " also reads those two tags. Fields: " code { "device" } ", " code { "os" } ", " code { "browser" } ", " code { "language" } ", " code { "utm" } ", " code { "referrer" } ", " code { "app_version" } ", " code { "attributes" } "." },
                        ),
                        (
                            "Journey::navigate(route)",
                            html! { "A screen was reached." },
                        ),
                        (
                            "Journey::interact(name, props)",
                            html! { "Something worth counting was done." },
                        ),
                        (
                            "Journey::outcome(name, status, code, props)",
                            html! { "A task ended." },
                        ),
                        (
                            "Journey::expose(variation, variant)",
                            html! { "The session saw a variant; also " code { "expose_assignment" } " and " code { "expose_result" } "." },
                        ),
                        (
                            "Journey::flush().await, pending_events()",
                            html! { "Send this journey's events now; count them." },
                        ),
                        (
                            "OutcomeStatus",
                            html! { code { "Success" } ", " code { "Error" } ", " code { "Abandoned" } "." },
                        ),
                        ("NO_PROPS", html! { "No properties." }),
                    ],
                ),
            ),
            section(
                "helpers",
                "Helpers",
                api_table(
                    ["Function", "Does"],
                    &[
                        (
                            "random_unit_id() -> String",
                            html! { "A random id, for a new anonymous visitor." },
                        ),
                        (
                            "normalize_route(path) -> String",
                            html! { "What " code { "navigate" } " sends for a path." },
                        ),
                        (
                            "from_user_agent(ua) -> (device, os, browser)",
                            html! { "The coarse families read from a User-Agent." },
                        ),
                    ],
                ),
            ),
        ];
        (lede, sections)
    }
}

mod ts {
    use super::*;

    pub fn start() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { code { "@vpegado/variant-client" } " is the TypeScript client. It has no runtime dependencies and needs only " code { "fetch" } ", so it runs in Node.js 20 and later, edge runtimes and browsers. With generated types, variation keys, variant keys and payload fields are checked by the compiler." }
        };
        let sections = vec![
            section(
                "install",
                "Install",
                html! {
                    (code("Shell", "npm install @vpegado/variant-client"))
                    p { "You need a Variant server (or the edge) and a service API key from the dashboard: " strong { "service → API keys" } "." }
                },
            ),
            section(
                "first",
                "Your first variant",
                html! {
                    (code("TypeScript", r#"import { VariantClient } from "@vpegado/variant-client";

const variant = new VariantClient({
  baseUrl: process.env.VARIANT_URL!,
  apiKey: process.env.VARIANT_API_KEY!,
});

const hero = await variant.getVariant(
  "hero-headline",
  { unitId: user.id, attributes: { country: "SE" } },
  { fallback: { variant: "control", payload: { headline: "Handmade ceramic mugs" } } },
);
render(hero.payload.headline);

// later, when the user reaches the goal
variant.track({ unitId: user.id, goal: "purchase", value: 49 });
await variant.flush(); // in serverless handlers, before returning"#))
                },
            ),
            section(
                "react",
                "In a React server component",
                html! {
                    (code("TSX", r#"export default async function Hero({ unitId }: { unitId: string }) {
  const hero = await variant.getVariant("landing-hero", { unitId }, {
    fallback: { variant: "control", payload: controlHero },
  });
  return <h1>{hero.payload.headline}</h1>;
}"#))
                    p { "The repository's Next.js shop (" code { "examples/nextjs-shop" } ") is a full server-rendered integration with types, conversions and journeys." }
                },
            ),
            section("concepts", "Concepts", concepts()),
            section(
                "guarantees",
                "What the client guarantees",
                html! {
                    ul {
                        li { strong { "It never throws on the render path." } " " code { "resolve" } " and " code { "getVariant" } " return your fallback with " code { "reason: \"error\"" } " on a timeout, a network or server error, an unknown variation, or a payload that no longer matches its schema." }
                        li { strong { "Problems are reported, not thrown," } " to " code { "onError" } ", which defaults to " code { "console.warn" } "." }
                        li { strong { "Events don't block." } " They are batched, and sent with " code { "sendBeacon" } " when a browser tab is hidden or closed." }
                    }
                    p { "Next: " a href="/docs/typescript/types" { "generate types" } " for your service." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn types() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "The package's " code { "variant-types" } " command reads your service's variations and journey catalog and writes a TypeScript file, so a renamed field or a typo in a variant key fails to compile instead of failing in production." }
        };
        let sections = vec![
            section(
                "generate",
                "Generating",
                html! {
                    (code("Shell", "npx variant-types --out src/variant-types.ts            # uses VARIANT_URL and VARIANT_API_KEY\nnpx variant-types --out src/variant-types.ts --url http://localhost:8080 --key vk_…\nnpx variant-types --out src/variant-types.ts --check    # in CI: fail when out of date"))
                    p { "Run it after changing fields, variants or the catalog. Agents can do it with the " code { "generate_types" } " MCP tool." }
                },
            ),
            section(
                "output",
                "What it writes",
                html! {
                    ul {
                        li { code { "Variations" } ": variation keys → their variant keys and payload type." }
                        li { code { "payloadSchemas" } ": the field lists, checked at runtime." }
                        li { code { "Journeys" } ": declared routes, interactions with their properties, and outcomes with their codes, when the service has a catalog." }
                    }
                    (code("src/variant-types.ts (shape)", r#"export interface Variations {
  "landing-hero": {
    variant: "control" | "outcome";
    payload: { headline: string; sub: string; ctaLabel: string; accent: string };
  };
}
export const payloadSchemas: PayloadSchemas<Variations> = { /* … */ };"#))
                },
            ),
            section(
                "use",
                "Using them",
                html! {
                    (code("TypeScript", r#"import { VariantClient } from "@vpegado/variant-client";
import { payloadSchemas, type Journeys, type Variations } from "./variant-types";

const variant = new VariantClient<Variations, Journeys>({
  baseUrl, apiKey, schemas: payloadSchemas,
});

const hero = await variant.getVariant("landing-hero", { unitId }, {
  fallback: { variant: "control", payload: controlHero },
});
hero.payload.ctaLabel; // string
hero.variant;          // "control" | "outcome""#))
                    p { "With a payload fallback, " code { "payload" } " is always present and typed. Without one, it is " code { "T | null" } "." }
                },
            ),
            section(
                "runtime",
                "The runtime check",
                html! {
                    p { "Types describe the schema when you generated them; the dashboard can change after that. With " code { "schemas" } " set, each resolved payload is checked against its schema. A payload that no longer matches is reported through " code { "onError" } " and treated as unresolved, so your fallback is served instead of a payload of the wrong shape." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn resolving() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "How to ask for variants: the context you send, the fallback you give, and what comes back." }
        };
        let sections = vec![
            section(
                "context",
                "The context",
                html! {
                    (code("TypeScript", "const ctx = {\n  unitId: user.id,\n  attributes: { country: \"SE\", device: \"mobile\", returning: true },\n};"))
                    p { "Attribute values are strings, numbers, booleans, null, or arrays of strings or numbers. Use the context parameters declared on the service; others come back as warnings." }
                    p { "In a browser without a signed-in user, " code { "browserUnitId()" } " returns a random id kept in " code { "localStorage" } "." }
                },
            ),
            section(
                "getvariant",
                "getVariant",
                html! {
                    p { "Resolves one variation. Its " code { "fallback" } " is a variant and payload, or just a variant key:" }
                    (code("TypeScript", r#"// payload fallback: payload is always typed
const hero = await variant.getVariant("landing-hero", ctx, {
  fallback: { variant: "control", payload: controlHero },
});

// key fallback: payload is null when nothing could be resolved
const flag = await variant.getVariant("new-checkout", ctx, { fallback: "control" });
if (flag.variant === "treatment") { /* … */ }"#))
                    p { "Options also take " code { "trackImpressions" } " and " code { "journey" } "." }
                },
            ),
            section(
                "assignment",
                "The assignment",
                html! {
                    (api_table(["Field", "Meaning"], &[
                        ("variant", html! { "The variant key, or " code { "null" } " without a fallback." }),
                        ("payload", html! { "The payload, defaults filled in." }),
                        ("inExperiment", html! { "Whether the unit is measured." }),
                        ("reason", html! { code { "\"bucketed\"" } ", " code { "\"sticky\"" } ", " code { "\"override\"" } ", " code { "\"not_running\"" } ", " code { "\"completed\"" } ", " code { "\"targeting_mismatch\"" } ", " code { "\"traffic_excluded\"" } ", " code { "\"no_variants\"" } " or " code { "\"error\"" } "." }),
                    ]))
                },
            ),
            section(
                "resolve",
                "Several variations at once",
                html! {
                    (code("TypeScript", r#"const result = await variant.resolve(ctx, { variations: ["hero-headline", "free-shipping"] });
const hero = result.assignments["hero-headline"]; // undefined: use your fallback
if (result.error) log(result.error);"#))
                    p { "Leave out " code { "variations" } " to resolve all of them. An entry is missing when the variation is unknown, the request failed, or its payload failed the schema check." }
                },
            ),
            section(
                "deferred",
                "Resolving before rendering",
                html! {
                    (code("TypeScript", "const offer = await variant.getVariant(\"offer\", ctx, { fallback, trackImpressions: false });\n// …when it is actually shown:\nvariant.trackImpression(ctx.unitId, \"offer\");"))
                    p { "Units that never saw the variant then aren't counted. In a browser, the page's journey gets the exposure at the same moment." }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn events() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "Impressions and conversions are queued and sent in batches." }
        };
        let sections = vec![
            section(
                "conversions",
                "Conversions",
                html! {
                    (code("TypeScript", r#"variant.track({ unitId, goal: "signup" });
variant.track({
  unitId,
  goal: "purchase",
  value: 49,                      // revenue, or any number to sum
  variations: ["free-shipping"],  // attribute to these only
  timestamp: order.createdAt,     // ms since epoch, up to 7 days back
});"#))
                    p { "A conversion without " code { "unitId" } " or " code { "goal" } " is reported to " code { "onError" } " and dropped." }
                },
            ),
            section(
                "batching",
                "Batching",
                html! {
                    ul {
                        li { "Sent every second (" code { "flushIntervalMs" } "), or when 50 events wait (" code { "maxBatchSize" } "). " code { "flushIntervalMs: 0" } " sends at once." }
                        li { "Retried once on network errors. At most 1,000 events are kept; the oldest go first." }
                        li { "In browsers, what is queued is sent with " code { "navigator.sendBeacon" } " when the tab is hidden or closed." }
                    }
                },
            ),
            section(
                "flush",
                "Serverless and shutdown",
                html! {
                    p { code { "await variant.flush()" } " sends events and journeys and resolves once they are delivered. In a serverless function, call it before returning; the runtime may freeze the process afterwards. " code { "await variant.close()" } " flushes and removes the client's page listeners, for scripts and graceful shutdown." }
                    (code("TypeScript", r#"export async function POST(req: Request) {
  const { unitId } = await readSession(req);
  variant.track({ unitId, goal: "signup" });
  await variant.flush();
  return Response.json({ ok: true });
}"#))
                },
            ),
        ];
        (lede, sections)
    }

    pub fn journeys() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "Record anonymous " a href="/features/journeys" { "user journeys" } ". In a browser, one journey per page load, with nothing stored. On a server, one per request, keyed by your per-visit session." }
        };
        let sections = vec![
            section(
                "browser",
                "In the browser",
                html! {
                    (code("TypeScript", r#"const journey = variant.journey();   // the page's journey; later calls return it
journey.navigate("/checkout");
journey.interact("add_to_cart", { position: "hero" });
journey.outcome("checkout", "error", { code: "card_declined" });"#))
                    p { "By default (" code { "session: \"visit\"" } ") the server joins a visit's page loads with a daily-salted hash of the request. " code { "session: \"page\"" } " keeps a random id in memory instead, so each page load is its own session. Variants this client resolves are added to the page's journey as exposures." }
                },
            ),
            section(
                "spa",
                "Single-page apps",
                html! {
                    (code("TypeScript", r#"const stop = journey.autoNavigate({
  routes: ["/", "/products/:id", "/checkout"],
});"#))
                    p { "Records the current route now and on every history change. Paths are matched against the templates (literal segments win over parameters); others are reduced to a template. Call the returned function to stop." }
                },
            ),
            section(
                "server",
                "On a server",
                html! {
                    (code("TypeScript", r#"import { journeyContext } from "@vpegado/variant-client";

const journey = variant.journey({
  sessionKey: session.visitId, // per visit, never a user id; sent only as an HMAC
  context: journeyContext({
    url: req.url,
    referrer: req.headers.get("referer"),
    userAgent: req.headers.get("user-agent"),
    acceptLanguage: req.headers.get("accept-language"),
  }),
});
journey.navigate("/checkout");
await variant.resolve(ctx, { journey }); // exposures
await variant.flush();"#))
                },
            ),
            section(
                "events",
                "Events and types",
                html! {
                    (api_table(["Method", "Records"], &[
                        ("navigate(route)", html! { "A route template; concrete paths are reduced (" code { "normalizeRoute" } ")." }),
                        ("interact(name, props?)", html! { "An interaction with declared properties." }),
                        ("outcome(name, status, { code?, props? })", html! { code { "\"success\"" } ", " code { "\"error\"" } " or " code { "\"abandoned\"" } ", with a declared code." }),
                        ("expose(variation, variant)", html! { "A variant shown; usually added for you." }),
                        ("flush()", html! { "This journey's events, now." }),
                    ]))
                    p { "With the generated " code { "Journeys" } " type passed to the client, undeclared routes, names, properties and codes fail to compile." }
                },
            ),
            section(
                "context",
                "Context and privacy",
                html! {
                    p { "Context (device, OS and browser family, viewport bucket, language, UTM tags, referring domain, app version) is read from the page or the request and sent with the first batch." }
                    ul {
                        li { code { "context: { attributes: { plan: \"pro\" } }" } " adds context attributes; the server keeps only those the service marks as kept." }
                        li { code { "utmTermAndContent: true" } " also reads " code { "utm_term" } " and " code { "utm_content" } ", kept only when the service allows it." }
                        li { "If the session is outside the service's sample, the journey stops sending." }
                    }
                },
            ),
        ];
        (lede, sections)
    }

    pub fn reference() -> (Markup, Vec<Section>) {
        let lede = html! {
            p { "The options, methods and types of " code { "@vpegado/variant-client" } "." }
        };
        let sections = vec![
            section(
                "options",
                "Client options",
                api_table(
                    ["Option", "Meaning"],
                    &[
                        ("baseUrl", html! { "The server or edge URL. Required." }),
                        ("apiKey", html! { "A service API key. Required." }),
                        ("timeoutMs", html! { "Resolve timeout; 1500 by default." }),
                        (
                            "flushIntervalMs",
                            html! { "How often events are sent; 1000 by default, 0 at once." },
                        ),
                        (
                            "maxBatchSize",
                            html! { "Send when this many are queued; 50 by default." },
                        ),
                        (
                            "onError",
                            html! { "Network and API errors and warnings; " code { "console.warn" } " by default." },
                        ),
                        (
                            "fetch",
                            html! { "A custom fetch, for tests or instrumentation." },
                        ),
                        (
                            "schemas",
                            html! { code { "payloadSchemas" } " from " code { "variant-types" } "." },
                        ),
                    ],
                ),
            ),
            section(
                "methods",
                "Methods",
                api_table(
                    ["Method", "Does"],
                    &[
                        (
                            "getVariant(variation, context, options?)",
                            html! { "Resolve one variation with a fallback." },
                        ),
                        (
                            "resolve(context, options?)",
                            html! { "Resolve several; options " code { "variations" } ", " code { "trackImpressions" } ", " code { "journey" } "." },
                        ),
                        ("track(conversion)", html! { "Queue a conversion." }),
                        (
                            "trackImpression(unitId, variation, { timestamp? })",
                            html! { "Queue an impression for a deferred variant." },
                        ),
                        (
                            "journey(options?)",
                            html! { "The page's journey in a browser, or a new one with " code { "sessionKey" } "." },
                        ),
                        (
                            "listVariations()",
                            html! { "Variations with their schemas and variants." },
                        ),
                        (
                            "listJourneyCatalog()",
                            html! { "The service's catalog; empty where journeys aren't served." },
                        ),
                        ("flush()", html! { "Send everything now." }),
                        ("close()", html! { "Flush and stop background work." }),
                    ],
                ),
            ),
            section(
                "exports",
                "Other exports",
                api_table(
                    ["Export", "Is"],
                    &[
                        (
                            "browserUnitId(storageKey?)",
                            html! { "A stable anonymous id in " code { "localStorage" } "." },
                        ),
                        ("randomId()", html! { "A random id." }),
                        (
                            "journeyContext(request)",
                            html! { "Journey context from a server request." },
                        ),
                        (
                            "normalizeRoute(path), matchRoute(path, routes)",
                            html! { "Route templates." },
                        ),
                        (
                            "fromUserAgent(ua)",
                            html! { "Device, OS and browser families." },
                        ),
                        (
                            "validatePayload(schema, payload)",
                            html! { "The runtime schema check; returns the problems." },
                        ),
                        (
                            "VariantError",
                            html! { "Errors passed to " code { "onError" } ", with an HTTP " code { "status" } " when there was one." },
                        ),
                        (
                            "generateTypes (from \"@vpegado/variant-client/codegen\")",
                            html! { "What " code { "variant-types" } " runs." },
                        ),
                    ],
                ),
            ),
            section(
                "skills",
                "Agent skills",
                html! {
                    p { "The package ships two Agent Skills for coding agents:" }
                    (api_table(["Skill", "Teaches the agent to"], &[
                        ("skills/variant-ab-testing", html! { "add Variant to an app: setup and generated types, stable unit ids, fallbacks, impressions, conversions and " code { "flush()" } "." }),
                        ("skills/variant-experiments", html! { "design, create, launch and read experiments with the MCP tools, launching only on the user's go-ahead." }),
                    ]))
                    (code("Shell", "mkdir -p .claude/skills\ncp -r node_modules/@vpegado/variant-client/skills/* .claude/skills/"))
                },
            ),
        ];
        (lede, sections)
    }
}

fn http() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "The four endpoints the clients call, for languages without a client. Authenticate with the service API key: " code { "Authorization: Bearer vk_…" } " (or " code { "X-Variant-Key" } ", or " code { "?apiKey=" } " for " code { "sendBeacon" } "). Bodies are JSON and CORS is open." }
    };
    let sections = vec![
        section(
            "resolve",
            "POST /api/v1/resolve",
            html! {
                (code("Request", r#"{
  "unitId": "user-123",
  "attributes": { "country": "SE", "device": "desktop" },
  "variations": ["hero-headline"],
  "trackImpressions": true
}"#))
                (code("Response", r#"{
  "unitId": "user-123",
  "assignments": {
    "hero-headline": {
      "variant": "treatment",
      "payload": { "headline": "Your morning coffee, upgraded" },
      "inExperiment": true,
      "reason": "bucketed"
    }
  },
  "warnings": []
}"#))
                p { code { "variations" } " is optional (all of them by default). " code { "warnings" } " lists unknown variation keys and attributes of the wrong type." }
            },
        ),
        section(
            "events",
            "POST /api/v1/events",
            html! {
                (code("Request", r#"{
  "events": [
    { "type": "conversion", "unitId": "user-123", "goal": "purchase", "value": 49.0 },
    { "type": "conversion", "unitId": "user-123", "goal": "signup", "variations": ["hero-headline"] },
    { "type": "impression", "unitId": "user-123", "variation": "hero-headline" }
  ]
}"#))
                p { "Up to 500 events; " code { "timestamp" } " (ms, within 7 days) is optional. The response is " code { "{ accepted, recorded, rejected: [{ index, error }] }" } "." }
            },
        ),
        section(
            "variations",
            "GET /api/v1/variations",
            html! {
                p { "The service's variations with status, " code { "payloadSchema" } " and variants. " code { "variant-types" } " reads it." }
            },
        ),
        section(
            "journeys",
            "POST /api/v1/journeys",
            html! {
                (code("Request", r#"{
  "page": "p_3f9c1e7a5b2d4c6e8f0a1b2c3d4e5f60",
  "session": { "id": "k_…" },
  "context": { "device": "mobile", "language": "sv", "utm": { "source": "newsletter" } },
  "events": [
    { "type": "navigation", "seq": 0, "route": "/products/:id" },
    { "type": "exposure", "seq": 1, "variation": "hero-headline", "variant": "treatment" },
    { "type": "interaction", "seq": 2, "name": "add_to_cart", "props": { "position": "hero" } },
    { "type": "outcome", "seq": 3, "name": "checkout", "status": "error", "code": "card_declined" }
  ]
}"#))
                ul {
                    li { code { "page" } " is random per page load; " code { "seq" } " numbers its events, so a retried batch is recorded once." }
                    li { code { "session.id" } " is " code { "k_…" } " (an HMAC of the app's session key) or " code { "s_…" } " (an in-memory id). Without it the server derives the session." }
                    li { "The response has " code { "accepted" } ", " code { "rejected" } ", " code { "dropped" } " fields, and " code { "sampled" } ": " code { "false" } " means stop sending for this session." }
                }
                p { code { "GET /api/v1/journeys/catalog" } " lists the declared routes, interactions and outcomes." }
            },
        ),
        section(
            "manage",
            "Managing",
            html! {
                p { "Creating services and experiments uses a personal access token and the " a href="/features/agents" { "management API or MCP server" } ", described by " code { "/api/v1/manage/openapi.json" } "." }
            },
        ),
    ];
    (lede, sections)
}
