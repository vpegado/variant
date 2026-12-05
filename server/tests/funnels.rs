//! Funnels, the journey overview and journey settings (issue #9, phase 2).

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use variant_server::journeys::{JourneyState, TrustedProxy};
use variant_server::writer::DbWriter;
use variant_server::{AppState, app, db, rollups, seed};

const KEY: &str = "vk_test_key_123";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0) TestAgent/1.0";
const EDGE_SECRET: &str = "edge-secret-for-tests-0123456789abcdef";
const BASE: &str = "/api/v1/manage/services/acme%2Fweb%2Fstorefront";

struct Harness {
    app: Router,
    db: db::Db,
    writer: Arc<DbWriter>,
    token: String,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn harness() -> Harness {
    let dir = std::env::temp_dir().join(format!("variant-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("t.db").display()))
        .await
        .unwrap();
    db::upsert_user(&pool, "admin@example.com", "x")
        .await
        .unwrap();
    seed::seed_demo(&pool, Some(KEY)).await.unwrap();
    let user = db::find_user_by_email(&pool, "admin@example.com")
        .await
        .unwrap()
        .unwrap();
    let token = db::create_access_token(&pool, user.id, "test-agent", &["read", "write"])
        .await
        .unwrap();
    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: "http://localhost:8080".into(),
        edge_secret: Some(EDGE_SECRET.into()),
        cf_access: None,
        password_login: true,
        configs: Default::default(),
        writer: Default::default(),
        journeys: Arc::new(JourneyState::new(TrustedProxy::Forwarded)),
    };
    let writer = state.writer.clone();
    Harness {
        app: app(state),
        db: pool,
        writer,
        token,
        _dir: TempDir(dir),
    }
}

async fn send(h: &Harness, req: Request<Body>) -> (StatusCode, Value) {
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body).into_owned();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// One visit's batch, from its own address (so its own session).
async fn visit(h: &Harness, n: u32, context: Value, events: Value) -> Value {
    visit_page(h, n, &format!("p_visit{n:06}"), context, events).await
}

/// A page load of visit `n` (the visit's address picks its session).
async fn visit_page(h: &Harness, n: u32, page: &str, context: Value, events: Value) -> Value {
    let req = Request::post("/api/v1/journeys")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header(
            "x-forwarded-for",
            format!("198.51.{}.{}", n / 250, n % 250 + 1),
        )
        .header(header::USER_AGENT, UA)
        .body(Body::from(
            json!({ "page": page, "context": context, "events": events }).to_string(),
        ))
        .unwrap();
    let (status, out) = send(h, req).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(
        out["rejected"].as_array().is_none_or(Vec::is_empty),
        "{out}"
    );
    out
}

async fn manage(h: &Harness, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    h.writer.flush(&h.db).await.unwrap();
    let req = Request::builder()
        .method(method)
        .uri(format!("{BASE}{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", h.token))
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    send(h, req).await
}

fn nav(seq: i64, route: &str) -> Value {
    json!({ "type": "navigation", "seq": seq, "route": route })
}

fn expose(seq: i64, variant: &str) -> Value {
    json!({ "type": "exposure", "seq": seq, "variation": "hero-headline", "variant": variant })
}

fn buy(seq: i64, product: &str) -> Value {
    json!({ "type": "interaction", "seq": seq, "name": "buy_click", "props": { "product": product } })
}

fn purchase(seq: i64, status: &str) -> Value {
    json!({ "type": "outcome", "seq": seq, "name": "purchase", "status": status, "props": { "product": "ember" } })
}

const CHECKOUT: &str = "/funnels/checkout";

async fn define_checkout(h: &Harness) {
    let (status, out) = manage(
        h,
        "PUT",
        CHECKOUT,
        Some(json!({
            "name": "Checkout",
            "steps": [
                { "kind": "navigation", "name": "/" },
                { "kind": "interaction", "name": "buy_click" },
                { "kind": "outcome", "name": "purchase", "status": "success" }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

/// 100 visits split between control and treatment (50 each):
/// control: 30 click buy, 10 buy; treatment: 40 click, 30 buy. Every
/// second clicker who doesn't buy gets an error.
/// Desktop for most, 6 on tablets.
async fn traffic(h: &Harness) {
    for n in 0..100u32 {
        let treatment = n % 2 == 1;
        let i = n / 2; // 0..50 within the variant
        let device = if n < 6 { "tablet" } else { "desktop" };
        let mut events = vec![
            nav(0, "/"),
            expose(1, if treatment { "treatment" } else { "control" }),
        ];
        let (clicks, buys) = if treatment { (40, 30) } else { (30, 10) };
        if i < clicks {
            events.push(buy(2, "ember"));
        }
        if i < buys {
            events.push(purchase(3, "success"));
        } else if i < clicks && i % 2 == 0 {
            events.push(json!({ "type": "outcome", "seq": 3, "name": "purchase", "status": "error", "code": "payment_declined" }));
        }
        visit(h, n, json!({ "device": device }), Value::Array(events)).await;
    }
}

#[tokio::test]
async fn funnels_count_sessions_through_each_step() {
    let h = harness().await;
    define_checkout(&h).await;
    traffic(&h).await;

    let (status, out) = manage(&h, "GET", &format!("{CHECKOUT}/results"), None).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let steps = &out["total"]["steps"];
    assert_eq!(out["sessions"], 100);
    assert_eq!(steps[0]["sessions"], 100);
    assert_eq!(steps[1]["sessions"], 70);
    assert_eq!(steps[2]["sessions"], 40);
    assert_eq!(steps[2]["fromStart"], 0.4);
    assert_eq!(steps[2]["fromPrevious"], 40.0 / 70.0);
    assert_eq!(out["steps"][2], "purchase → success");

    // Split by variant: control and treatment compared, first step to last.
    let (_, out) = manage(
        &h,
        "GET",
        &format!("{CHECKOUT}/results?by=variation:hero-headline"),
        None,
    )
    .await;
    let groups = out["groups"].as_array().unwrap();
    let labels: Vec<&str> = groups
        .iter()
        .map(|g| g["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["control", "treatment", "urgency"], "{out}");
    assert_eq!(groups[0]["control"], true);
    assert_eq!(groups[0]["steps"][2]["sessions"], 10);
    assert_eq!(groups[1]["steps"][2]["sessions"], 30);
    let v = &groups[1]["versusControl"];
    assert!((v["uplift"].as_f64().unwrap() - 2.0).abs() < 1e-9, "{out}");
    assert_eq!(v["significant"], true, "{out}");
    // Nobody saw urgency: listed, but with nothing to show.
    assert_eq!(groups[2]["steps"][0]["sessions"], Value::Null);
    assert!(groups[2].get("versusControl").is_none());
}

#[tokio::test]
async fn small_counts_are_hidden_and_small_groups_merged() {
    let h = harness().await;
    define_checkout(&h).await;
    traffic(&h).await;

    // 6 tablet sessions: fewer than the default 10, merged into Other, which
    // is itself too small to show.
    let (_, out) = manage(&h, "GET", &format!("{CHECKOUT}/results?by=device"), None).await;
    let groups = out["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{out}");
    assert_eq!(groups[0]["label"], "desktop");
    assert_eq!(groups[0]["steps"][0]["sessions"], 94);
    assert_eq!(out["mergedGroups"], 1);
    assert!(!out.to_string().contains("tablet"), "{out}");

    // Raise k above the buyers in control: their count and rate disappear.
    let (status, out) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "minGroupSize": 11 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["settings"]["minGroupSize"], 11);
    let (_, out) = manage(
        &h,
        "GET",
        &format!("{CHECKOUT}/results?by=variation:hero-headline"),
        None,
    )
    .await;
    let control = &out["groups"][0];
    assert_eq!(control["steps"][2]["sessions"], Value::Null, "{out}");
    assert_eq!(control["steps"][2]["fromStart"], Value::Null);
    assert!(out["groups"][1].get("versusControl").is_none(), "{out}");

    // A minimum below 5 is refused.
    let (status, _) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "minGroupSize": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ordered_funnels_need_steps_in_order() {
    let h = harness().await;
    define_checkout(&h).await;
    for n in 0..12u32 {
        // A purchase before the click doesn't finish an ordered funnel.
        visit(
            &h,
            n,
            json!({}),
            json!([nav(0, "/"), purchase(1, "success"), buy(2, "ember")]),
        )
        .await;
    }
    let (_, out) = manage(&h, "GET", &format!("{CHECKOUT}/results"), None).await;
    assert_eq!(out["total"]["steps"][1]["sessions"], 12);
    assert_eq!(out["total"]["steps"][2]["sessions"], Value::Null, "{out}");

    let (_, out) = manage(
        &h,
        "PUT",
        CHECKOUT,
        Some(json!({
            "name": "Checkout", "ordered": false,
            "steps": [
                { "kind": "navigation", "name": "/" },
                { "kind": "interaction", "name": "buy_click", "props": { "product": "ember" } },
                { "kind": "outcome", "name": "purchase", "status": "success" }
            ]
        })),
    )
    .await;
    assert_eq!(out["ordered"], false, "{out}");
    let (_, out) = manage(&h, "GET", &format!("{CHECKOUT}/results"), None).await;
    assert_eq!(out["total"]["steps"][2]["sessions"], 12, "{out}");
}

#[tokio::test]
async fn funnel_definitions_are_checked_against_the_catalog() {
    let h = harness().await;
    let put = |steps: Value| {
        let h = &h;
        async move {
            manage(
                h,
                "PUT",
                "/funnels/bad",
                Some(json!({ "name": "Bad", "steps": steps })),
            )
            .await
        }
    };
    let home = json!({ "kind": "navigation", "name": "/" });
    for (steps, error) in [
        (json!([home]), "2–10 steps"),
        (
            json!([home, { "kind": "interaction", "name": "nope" }]),
            "no interaction “nope”",
        ),
        (
            json!([home, { "kind": "interaction", "name": "buy_click", "props": { "product": "tea" } }]),
            "product = tea",
        ),
        (
            json!([home, { "kind": "interaction", "name": "buy_click", "status": "success" }]),
            "only outcome steps",
        ),
    ] {
        let (status, out) = put(steps).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
        assert!(out.to_string().contains(error), "{error}: {out}");
    }

    define_checkout(&h).await;
    let (_, out) = manage(&h, "GET", "/funnels", None).await;
    assert_eq!(out["funnels"][0]["key"], "checkout");
    assert_eq!(out["funnels"][0]["steps"].as_array().unwrap().len(), 3);
    let (status, _) = manage(&h, "DELETE", CHECKOUT, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = manage(&h, "GET", &format!("{CHECKOUT}/results"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_overview_shows_sessions_routes_and_outcomes() {
    let h = harness().await;
    traffic(&h).await;
    let (status, out) = manage(&h, "GET", "/journeys/overview?days=7", None).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["sessions"], 100);
    assert_eq!(out["sessionsPerDay"].as_array().unwrap().len(), 7);
    assert_eq!(out["sessionsPerDay"][6], 100);
    assert_eq!(
        out["landingRoutes"],
        json!([{ "name": "/", "sessions": 100 }])
    );
    assert_eq!(out["exitRoutes"], json!([{ "name": "/", "sessions": 100 }]));
    let purchase = &out["outcomes"][0];
    assert_eq!(purchase["name"], "purchase");
    assert_eq!(purchase["success"], 40);
    // Errors: every second clicker who didn't buy: 10 in control, 5 in treatment.
    assert_eq!(purchase["error"], 15, "{out}");
    assert_eq!(purchase["abandoned"], Value::Null);
    assert_eq!(
        out["errorCodes"],
        json!([{ "outcome": "purchase", "code": "payment_declined", "count": 15 }])
    );
}

#[tokio::test]
async fn safe_attributes_and_extended_utm_are_kept_only_when_allowed() {
    let h = harness().await;
    let context = json!({
        "utm": { "source": "news", "term": "blue-mugs", "content": "hero-link" },
        "attributes": { "returning": true, "country": "SE" }
    });
    visit(&h, 1, context.clone(), json!([nav(0, "/")])).await;

    let (status, out) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "utmTermAndContent": true, "contextAttributes": ["returning"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["settings"]["contextAttributes"], json!(["returning"]));
    let (status, _) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "contextAttributes": ["nope"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    visit(&h, 2, context, json!([nav(0, "/")])).await;
    h.writer.flush(&h.db).await.unwrap();
    let rows: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT utm_term, utm_content, attributes FROM journey_sessions ORDER BY id",
    )
    .fetch_all(&h.db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (None, None, None),
            (
                Some("blue-mugs".into()),
                Some("hero-link".into()),
                Some(r#"{"returning":true}"#.into())
            ),
        ]
    );

    // Attributes kept on sessions can split a funnel; others can't.
    define_checkout(&h).await;
    let (status, _) = manage(
        &h,
        "GET",
        &format!("{CHECKOUT}/results?by=attr:returning"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, out) = manage(
        &h,
        "GET",
        &format!("{CHECKOUT}/results?by=attr:country"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
}

#[tokio::test]
async fn paths_show_what_came_next_and_before() {
    let h = harness().await;
    for n in 0..27u32 {
        let mut events = vec![nav(0, "/"), nav(1, "/")]; // a reload counts once
        if n < 24 {
            events.push(buy(2, "ember"));
            events.push(purchase(3, if n < 12 { "success" } else { "error" }));
        }
        visit(&h, n, json!({}), Value::Array(events)).await;
    }
    let (status, out) = manage(
        &h,
        "GET",
        "/journeys/paths?from=interaction%20buy_click",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["sessions"], 24);
    assert_eq!(
        out["firstSteps"],
        json!([
            { "steps": ["purchase → error"], "sessions": 12, "share": 0.5 },
            { "steps": ["purchase → success"], "sessions": 12, "share": 0.5 }
        ])
    );
    assert_eq!(
        out["paths"][0]["steps"],
        json!(["purchase → error", "(exit)"])
    );

    let (_, out) = manage(&h, "GET", "/journeys/paths?from=%2F&depth=2", None).await;
    assert_eq!(out["sessions"], 27);
    let paths: Vec<(Value, i64)> = out["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["steps"].clone(), p["sessions"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        paths,
        vec![
            (json!(["buy_click", "purchase → error"]), 12),
            (json!(["buy_click", "purchase → success"]), 12),
        ],
        "{out}"
    );
    // The 3 sessions that left right away are too few to show.
    assert_eq!(out["other"], Value::Null);

    let (_, out) = manage(
        &h,
        "GET",
        "/journeys/paths?from=outcome%20purchase%20success&direction=previous&depth=2",
        None,
    )
    .await;
    assert_eq!(out["paths"][0]["steps"], json!(["/", "buy_click"]), "{out}");
    let (status, out) = manage(&h, "GET", "/journeys/paths?from=interaction%20nope", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
}

const DAY: i64 = 86_400_000;

/// Move every journey `days` into the past.
async fn age(h: &Harness, days: i64) {
    h.writer.flush(&h.db).await.unwrap();
    for sql in [
        "UPDATE journey_sessions SET started_at = started_at - ?1, last_seen_at = last_seen_at - ?1",
        "UPDATE journey_events SET at = at - ?1",
        "UPDATE journey_pages SET created_at = created_at - ?1",
    ] {
        sqlx::query(sql)
            .bind(days * DAY)
            .execute(&h.db)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn the_overview_outlives_raw_data() {
    let h = harness().await;
    traffic(&h).await;
    age(&h, 40).await;
    let (_, before) = manage(&h, "GET", "/journeys/overview?days=90", None).await;
    assert_eq!(before["sessions"], 100, "{before}");

    let now = db::now_ms();
    let report = rollups::maintain(&h.db, &h.writer, now).await.unwrap();
    assert_eq!(report.days_rolled_up, 1);
    assert_eq!(report.sessions_deleted, 100, "kept 30 days by default");
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM journey_sessions")
        .fetch_one(&h.db)
        .await
        .unwrap();
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM journey_events")
        .fetch_one(&h.db)
        .await
        .unwrap();
    assert_eq!((sessions, events), (0, 0));

    let (_, after) = manage(&h, "GET", "/journeys/overview?days=90", None).await;
    assert_eq!(after, before);
    // Running again changes nothing.
    let report = rollups::maintain(&h.db, &h.writer, now).await.unwrap();
    assert_eq!(report, rollups::MaintenanceReport::default());

    // Funnels need single sessions: none are left.
    define_checkout(&h).await;
    let (_, out) = manage(&h, "GET", &format!("{CHECKOUT}/results?days=90"), None).await;
    assert_eq!(out["days"], 30);
    assert_eq!(out["sessions"], Value::Null);
}

#[tokio::test]
async fn recent_days_are_rolled_up_but_kept() {
    let h = harness().await;
    traffic(&h).await;
    age(&h, 2).await;
    let (_, before) = manage(&h, "GET", "/journeys/overview?days=7", None).await;
    let report = rollups::maintain(&h.db, &h.writer, db::now_ms())
        .await
        .unwrap();
    assert_eq!(report.days_rolled_up, 1);
    assert_eq!(report.sessions_deleted, 0);
    let (_, after) = manage(&h, "GET", "/journeys/overview?days=7", None).await;
    assert_eq!(after, before);
    // Today's sessions aren't final yet: not rolled up.
    traffic(&h).await;
    let report = rollups::maintain(&h.db, &h.writer, db::now_ms())
        .await
        .unwrap();
    assert_eq!(report.days_rolled_up, 0);
}

#[tokio::test]
async fn a_sample_keeps_whole_sessions() {
    let h = harness().await;
    let (status, out) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "sampleRate": 0.5 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mut kept = 0;
    for n in 0..200u32 {
        let first = visit_page(
            &h,
            n,
            &format!("p_first{n:06}"),
            json!({}),
            json!([nav(0, "/")]),
        )
        .await;
        let second = visit_page(
            &h,
            n,
            &format!("p_second{n:06}"),
            json!({}),
            json!([nav(0, "/")]),
        )
        .await;
        // Both page loads of a visit get the same answer.
        assert_eq!(first["sampled"], second["sampled"], "{first} {second}");
        assert_eq!(first["accepted"], 1);
        if first["sampled"] == true {
            kept += 1;
        }
    }
    assert!((60..=140).contains(&kept), "{kept} of 200 sampled at 50 %");
    h.writer.flush(&h.db).await.unwrap();
    let rows: Vec<(i64, i64)> =
        sqlx::query_as("SELECT COUNT(*), MIN(events) FROM journey_sessions")
            .fetch_all(&h.db)
            .await
            .unwrap();
    assert_eq!(rows, vec![(kept, 2)]);

    let (status, _) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "sampleRate": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = manage(
        &h,
        "PUT",
        "/journeys/settings",
        Some(json!({ "retentionDays": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn edge(h: &Harness, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {EDGE_SECRET}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    send(h, req).await
}

fn edge_hash(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

#[tokio::test]
async fn the_edge_delivers_journeys_with_sessions_it_derived() {
    let h = harness().await;
    let service: i64 = sqlx::query_scalar("SELECT id FROM services WHERE slug = 'storefront'")
        .fetch_one(&h.db)
        .await
        .unwrap();
    let today = db::now_ms().div_euclid(86_400_000);
    let (status, _) = edge(
        &h,
        "GET",
        &format!("/api/v1/edge/journeys/salt?day={}", today - 1),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "only today's salt");
    let (status, out) = edge(
        &h,
        "GET",
        &format!("/api/v1/edge/journeys/salt?day={today}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let salt = out["salt"].as_str().unwrap();
    let derived = edge_hash(&[salt, &service.to_string(), "203.0.113.7", UA]);

    let record = |seq: i64, page: &str| {
        json!({
            "seq": seq,
            "at": db::now_ms(),
            "request": { "page": page, "context": { "device": "mobile" }, "events": [nav(0, "/")] },
            "derived": derived,
            "country": "se",
        })
    };
    let path = format!("/api/v1/edge/services/{service}/journeys");
    let body = json!({ "source": "do-1:journeys", "records": [record(1, "p_edge000001"), record(2, "p_edge000002")] });
    let (status, out) = edge(&h, "POST", &path, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["ackedSeq"], 2);
    assert_eq!(out["recorded"], 2);
    // Sent again after a lost response: skipped.
    let (_, out) = edge(&h, "POST", &path, Some(body)).await;
    assert_eq!(out["skipped"], 2);
    // The server's own requests from that client join the same visit.
    let req = Request::post("/api/v1/journeys")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header("x-forwarded-for", "203.0.113.7")
        .header(header::USER_AGENT, UA)
        .body(Body::from(
            json!({ "page": "p_direct0001", "events": [nav(0, "/")] }).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&h, req).await.0, StatusCode::OK);

    // A malformed batch is acknowledged and counted as refused, so it doesn't block the outbox.
    let bad = json!({ "source": "do-1:journeys", "records": [{ "seq": 3, "at": 0, "request": { "page": "nope", "events": [] } }] });
    let (_, out) = edge(&h, "POST", &path, Some(bad)).await;
    assert_eq!(
        (out["ackedSeq"].as_i64(), out["refused"].as_i64()),
        (Some(3), Some(1))
    );

    h.writer.flush(&h.db).await.unwrap();
    let sessions: Vec<(String, Option<String>, i64)> =
        sqlx::query_as("SELECT key_kind, country, events FROM journey_sessions")
            .fetch_all(&h.db)
            .await
            .unwrap();
    assert_eq!(
        sessions,
        vec![("derived".into(), Some("SE".into()), 3)],
        "one session"
    );
}
