//! The client against a real Variant server, started in-process with the demo seed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use variant_client::{
    Context, Conversion, Error, Fallback, JourneyContext, JourneyOptions, OutcomeStatus, Reason,
    ResolveOptions, VariantClient,
};
use variant_server::{AppState, app, db, seed};

const KEY: &str = "vk_test_key_123";

struct Server {
    url: String,
    db: db::Db,
    writer: Arc<variant_server::writer::DbWriter>,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn server() -> Server {
    let dir = std::env::temp_dir().join(format!(
        "variant-rust-client-{}",
        variant_client::random_unit_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("test.db").display()))
        .await
        .unwrap();
    seed::seed_demo(&pool, Some(KEY)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: url.clone(),
        edge_secret: None,
        cf_access: None,
        password_login: true,
        configs: Default::default(),
        writer: Default::default(),
        journeys: Default::default(),
    };
    let writer = state.writer.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    Server {
        url,
        db: pool,
        writer,
        _dir: TempDir(dir),
    }
}

/// A client whose errors are collected for assertions.
fn client(url: &str) -> (VariantClient, Arc<Mutex<Vec<String>>>) {
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&errors);
    let c = VariantClient::builder(url, KEY)
        .on_error(move |e: &Error| sink.lock().unwrap().push(e.to_string()))
        .build()
        .unwrap();
    (c, errors)
}

/// Count rows once everything queued for the writer is written.
async fn count(s: &Server, sql: &'static str) -> i64 {
    s.writer.flush(&s.db).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&s.db).await.unwrap()
}

#[derive(Debug, Deserialize)]
struct Hero {
    headline: String,
    sub: String,
    badge: Option<String>,
}

fn hero_fallback() -> Fallback<Hero> {
    Fallback::new(
        "control",
        Hero {
            headline: "Default".into(),
            sub: "Default sub".into(),
            badge: None,
        },
    )
}

#[tokio::test]
async fn typed_variants_are_sticky_and_counted() {
    let s = server().await;
    let (variant, errors) = client(&s.url);
    let ctx = Context::new("user-1").attr("device", "desktop");

    let first = variant
        .get_variant("hero-headline", &ctx, hero_fallback())
        .await;
    assert!(first.in_experiment);
    assert_eq!(first.reason, Reason::Bucketed);
    assert_ne!(first.payload.headline, "Default");
    assert!(!first.payload.sub.is_empty());
    let again = variant
        .get_variant("hero-headline", &ctx, hero_fallback())
        .await;
    assert_eq!(again.variant, first.variant);
    assert_eq!(again.reason, Reason::Sticky);
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        2
    );
    assert!(errors.lock().unwrap().is_empty(), "{errors:?}");

    // Several variations at once, untyped.
    let all = variant.resolve(&ctx, ResolveOptions::default()).await;
    assert!(all.error.is_none());
    assert!(all.assignments.contains_key("cta-color"));
    #[derive(Deserialize)]
    struct Cta {
        color: String,
        label: String,
    }
    let cta = all.get(
        "cta-color",
        Fallback::new(
            "control",
            Cta {
                color: "#000000".into(),
                label: "Buy".into(),
            },
        ),
    );
    assert!(cta.payload.color.starts_with('#') && !cta.payload.label.is_empty());
    let _ = first.payload.badge;
}

#[tokio::test]
async fn fallback_when_unreachable_or_mistyped() {
    // Nothing listens on this port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (variant, errors) = client(&dead);
    let hero = variant
        .get_variant("hero-headline", &Context::new("u"), hero_fallback())
        .await;
    assert_eq!(hero.payload.headline, "Default");
    assert_eq!(hero.reason, Reason::Error);
    assert!(hero.is("control"));
    assert!(
        errors.lock().unwrap()[0].contains("/api/v1/resolve"),
        "{errors:?}"
    );

    // A payload that does not fit the type: fallback, and the problem is reported.
    let s = server().await;
    let (variant, errors) = client(&s.url);
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Wrong {
        price: f64,
    }
    let w = variant
        .get_variant(
            "hero-headline",
            &Context::new("u"),
            Fallback::new("control", Wrong { price: 1.0 }),
        )
        .await;
    assert_eq!(w.reason, Reason::Error);
    assert!(
        errors.lock().unwrap()[0].contains("does not match the expected type"),
        "{errors:?}"
    );

    // Unknown variations come back as warnings.
    let (variant, errors) = client(&s.url);
    let r = variant
        .resolve(&Context::new("u"), ResolveOptions::only(["nope"]))
        .await;
    assert_eq!(r.warnings, ["unknown variation \"nope\""]);
    assert!(errors.lock().unwrap()[0].starts_with("warning: unknown variation"));
}

#[tokio::test]
async fn conversions_are_batched_and_flushed() {
    let s = server().await;
    let (variant, errors) = client(&s.url);
    let ctx = Context::new("buyer").attr("device", "desktop");
    variant
        .get_variant("hero-headline", &ctx, hero_fallback())
        .await;

    variant.track(Conversion::new("buyer", "purchase").value(49.0));
    variant.track(Conversion::new("buyer", "signup").variations(["hero-headline"]));
    assert_eq!(variant.pending_events(), 2);
    variant.flush().await;
    assert_eq!(variant.pending_events(), 0);
    // The unit is only in hero-headline (the one variation it resolved).
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM events WHERE kind = 'conversion'").await,
        2
    );
    assert_eq!(
        count(
            &s,
            "SELECT CAST(SUM(value) AS INTEGER) FROM events WHERE goal = 'purchase'"
        )
        .await,
        49
    );
    assert!(errors.lock().unwrap().is_empty(), "{errors:?}");

    // Without an explicit flush, the background task sends them.
    let variant = VariantClient::builder(&s.url, KEY)
        .flush_interval(Duration::from_millis(50))
        .build()
        .unwrap();
    variant.track(Conversion::new("buyer", "purchase"));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(variant.pending_events(), 0);
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM events WHERE kind = 'conversion'").await,
        3
    );

    // Invalid events are rejected locally.
    let (variant, errors) = client(&s.url);
    variant.track(Conversion::new("", "purchase"));
    assert_eq!(variant.pending_events(), 0);
    assert!(errors.lock().unwrap()[0].contains("needs a unit id"));
}

#[tokio::test]
async fn deferred_impressions() {
    let s = server().await;
    let (variant, errors) = client(&s.url);
    let ctx = Context::new("later");
    let hero = variant
        .get_variant_deferred("hero-headline", &ctx, hero_fallback())
        .await;
    assert!(hero.in_experiment);
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        0
    );
    variant.track_impression("later", "hero-headline");
    variant.flush().await;
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        1
    );
    assert!(errors.lock().unwrap().is_empty(), "{errors:?}");
}

#[tokio::test]
async fn failed_sends_are_retried_once() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (variant, errors) = client(&dead);
    variant.track(Conversion::new("u", "purchase"));
    variant.flush().await;
    assert_eq!(variant.pending_events(), 1, "kept for one retry");
    variant.flush().await;
    assert_eq!(variant.pending_events(), 0, "dropped after the retry");
    assert_eq!(errors.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn lists_variations_with_schemas() {
    let s = server().await;
    let (variant, _) = client(&s.url);
    let list = variant.list_variations().await.unwrap();
    let cta = list.iter().find(|v| v.key == "cta-color").unwrap();
    assert_eq!(cta.status, "running");
    assert!(
        cta.payload_schema
            .iter()
            .any(|f| f.key == "color" && f.kind == "color")
    );
    assert_eq!(cta.variants.iter().filter(|x| x.is_control).count(), 1);

    let bad = VariantClient::new(&s.url, "vk_wrong").unwrap();
    match bad.list_variations().await {
        Err(Error::Api {
            status, message, ..
        }) => {
            assert_eq!(status, 401);
            assert!(message.contains("API key"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn journeys_are_sent_with_exposures_and_context() {
    let s = server().await;
    let (variant, errors) = client(&s.url);
    let options = || JourneyOptions {
        session_key: Some("visit-1".into()),
        context: JourneyContext::from_request(
            Some("https://shop.example/?utm_source=News"),
            Some("https://www.google.com/"),
            Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Mobile Safari/604.1"),
            Some("sv-SE"),
        ),
    };
    // Two requests of one visit: the same session key joins them.
    let first = variant.journey(options());
    first.navigate("/");
    variant
        .resolve(
            &Context::new("unit-1"),
            ResolveOptions::only(["hero-headline"]).with_journey(&first),
        )
        .await;
    first.interact("buy_click", [("product", "ember")]);
    drop(first); // a handler's journey can go before its events are sent
    variant.flush().await;
    let second = variant.journey(options());
    second.outcome(
        "purchase",
        OutcomeStatus::Error,
        Some("out_of_stock"),
        [("product", "oat")],
    );
    variant.flush().await;
    assert_eq!(second.pending_events(), 0);
    assert!(
        errors.lock().unwrap().is_empty(),
        "{:?}",
        errors.lock().unwrap()
    );

    assert_eq!(count(&s, "SELECT COUNT(*) FROM journey_sessions").await, 1);
    assert_eq!(count(&s, "SELECT events FROM journey_sessions").await, 4);
    assert_eq!(count(&s, "SELECT COUNT(*) FROM journey_exposures").await, 1);
    assert_eq!(
        count(&s, "SELECT COUNT(*) FROM journey_sessions WHERE key_kind = 'app' AND device = 'mobile' AND utm_source = 'news' AND referrer = 'google.com' AND language = 'sv'").await,
        1
    );
    assert_eq!(
        count(
            &s,
            "SELECT COUNT(*) FROM journey_events WHERE kind = 'outcome' AND code = 'out_of_stock'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn undeclared_journey_names_are_reported() {
    let s = server().await;
    let (variant, errors) = client(&s.url);
    let journey = variant.journey(JourneyOptions::default());
    journey.interact("buy_click", [("colour", "red")]);
    variant.flush().await;
    let errors = errors.lock().unwrap();
    assert!(errors[0].contains("dropped props.colour"), "{errors:?}");
}
