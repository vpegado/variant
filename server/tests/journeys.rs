//! User journeys: `POST /api/v1/journeys` (issue #9).

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use variant_server::journeys::{EntrySpec, JourneyState, TrustedProxy};
use variant_server::writer::DbWriter;
use variant_server::{AppState, app, db, journeys, seed};

const KEY: &str = "vk_test_key_123";
const UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0) TestAgent/1.0";

struct Harness {
    app: Router,
    db: db::Db,
    writer: Arc<DbWriter>,
    service_id: i64,
    path: std::path::PathBuf,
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
    let path = dir.join("test.db");
    let pool = db::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let service_id = seed::seed_demo(&pool, Some(KEY)).await.unwrap().service_id;
    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: "http://localhost:8080".into(),
        edge_secret: None,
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
        service_id,
        path,
        _dir: TempDir(dir),
    }
}

/// Post a batch from a client at `ip`.
async fn post(h: &Harness, ip: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/api/v1/journeys")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header("x-forwarded-for", format!("{ip}, 10.0.0.1"))
        .header(header::USER_AGENT, UA)
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn rows<T>(h: &Harness, sql: &'static str) -> Vec<T>
where
    T: Send + Unpin + for<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow>,
{
    h.writer.flush(&h.db).await.unwrap();
    sqlx::query_as(sql).fetch_all(&h.db).await.unwrap()
}

async fn count(h: &Harness, sql: &'static str) -> i64 {
    h.writer.flush(&h.db).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&h.db).await.unwrap()
}

type Text = Option<String>;

fn nav(seq: i64, route: &str) -> Value {
    json!({ "type": "navigation", "seq": seq, "route": route })
}

fn page(n: u32) -> String {
    format!("p_testpage{n:04}")
}

#[tokio::test]
async fn page_loads_of_a_visit_join_one_session_and_its_campaign() {
    let h = harness().await;
    // The landing page has UTM tags in its URL; the next pages don't.
    let (status, out) = post(
        &h,
        "203.0.113.7",
        json!({
            "page": page(1),
            "context": {
                "device": "mobile", "os": "iOS", "browser": "Safari", "viewport": "<480",
                "language": "sv-SE", "referrer": "google.com", "appVersion": "2026.12.1",
                "utm": { "source": "Newsletter", "medium": "email", "campaign": "dec-sale" }
            },
            "events": [nav(0, "/")]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["accepted"], 1, "{out}");
    for n in 2..=3 {
        let (_, out) = post(
            &h,
            "203.0.113.7",
            json!({ "page": page(n), "context": { "device": "mobile" }, "events": [nav(0, "/checkout")] }),
        )
        .await;
        assert_eq!(out["accepted"], 1, "{out}");
    }

    let sessions: Vec<(i64, String, Text, Text, Text, Text)> = rows(
        &h,
        "SELECT events, key_kind, utm_source, utm_campaign, referrer, language FROM journey_sessions",
    )
    .await;
    assert_eq!(
        sessions,
        vec![(
            3,
            "derived".into(),
            Some("newsletter".into()),
            Some("dec-sale".into()),
            Some("google.com".into()),
            Some("sv".into())
        )]
    );
    assert_eq!(count(&h, "SELECT COUNT(*) FROM journey_pages").await, 3);
    // The landing route is the first page's.
    assert_eq!(
        count(
            &h,
            "SELECT COUNT(*) FROM journey_sessions s JOIN journey_catalog c ON c.id = s.landing_route_id WHERE c.name = '/'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn another_campaign_or_address_starts_another_session() {
    let h = harness().await;
    let utm = |campaign: &str| json!({ "source": "ads", "medium": "cpc", "campaign": campaign });
    post(
        &h,
        "203.0.113.7",
        json!({ "page": page(1), "context": { "utm": utm("one") }, "events": [nav(0, "/")] }),
    )
    .await;
    // Same visitor, a page load without tags: same session.
    post(
        &h,
        "203.0.113.7",
        json!({ "page": page(2), "events": [nav(0, "/")] }),
    )
    .await;
    // Same visitor clicks another campaign's link: a new session.
    post(
        &h,
        "203.0.113.7",
        json!({ "page": page(3), "context": { "utm": utm("two") }, "events": [nav(0, "/")] }),
    )
    .await;
    // Someone else.
    post(
        &h,
        "198.51.100.2",
        json!({ "page": page(4), "events": [nav(0, "/")] }),
    )
    .await;

    let sessions: Vec<(Option<String>, i64, bool)> = rows(
        &h,
        "SELECT utm_campaign, events, key_hash IS NOT NULL FROM journey_sessions ORDER BY id",
    )
    .await;
    assert_eq!(
        sessions,
        vec![
            (Some("one".into()), 2, false), // ended: its key can't be matched again
            (Some("two".into()), 1, true),
            (None, 1, true),
        ]
    );
}

#[tokio::test]
async fn app_keys_and_in_memory_ids_choose_the_session() {
    let h = harness().await;
    // An app's keyed session id joins page loads whatever the address.
    for (n, ip) in [(1, "203.0.113.7"), (2, "198.51.100.2")] {
        let (status, out) = post(
            &h,
            ip,
            json!({ "page": page(n), "session": { "id": "k_0123456789abcdef" }, "events": [nav(0, "/")] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    // In-memory ids: one session per id.
    for n in 3..=4 {
        post(
            &h,
            "203.0.113.7",
            json!({ "page": page(n), "session": { "id": format!("s_inmemory{n:04}") }, "events": [nav(0, "/")] }),
        )
        .await;
    }
    let kinds: Vec<(String, i64)> = rows(
        &h,
        "SELECT key_kind, events FROM journey_sessions ORDER BY id",
    )
    .await;
    assert_eq!(
        kinds,
        vec![("app".into(), 2), ("page".into(), 1), ("page".into(), 1)]
    );
    let (status, _) = post(
        &h,
        "203.0.113.7",
        json!({ "page": page(5), "session": { "id": "anna@example.com" }, "events": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn retried_batches_are_recorded_once() {
    let h = harness().await;
    let batch = json!({ "page": page(1), "events": [nav(0, "/"), nav(1, "/checkout")] });
    post(&h, "203.0.113.7", batch.clone()).await;
    post(&h, "203.0.113.7", batch).await;
    assert_eq!(count(&h, "SELECT COUNT(*) FROM journey_events").await, 2);
    assert_eq!(count(&h, "SELECT events FROM journey_sessions").await, 2);
}

#[tokio::test]
async fn only_declared_properties_and_codes_are_kept() {
    let h = harness().await;
    let spec: EntrySpec = serde_json::from_value(json!({
        "kind": "interaction", "name": "add_to_cart",
        "properties": {
            "position": { "type": "enum", "values": ["hero", "grid"] },
            "quantity": { "type": "number", "buckets": [1, 2, 5] },
            "gift": { "type": "boolean" }
        }
    }))
    .unwrap();
    journeys::declare(&h.db, h.service_id, &spec).await.unwrap();

    let (_, out) = post(
        &h,
        "203.0.113.7",
        json!({ "page": page(1), "events": [
            { "type": "interaction", "seq": 0, "name": "add_to_cart",
              "props": { "position": "hero", "quantity": 3, "gift": true, "email": "x", "colour": "red" } },
            { "type": "interaction", "seq": 1, "name": "add_to_cart", "props": { "position": "sidebar" } },
            { "type": "outcome", "seq": 2, "name": "purchase", "status": "error", "code": "out_of_stock",
              "props": { "product": "oat" } },
            { "type": "outcome", "seq": 3, "name": "purchase", "status": "error", "code": "Card 4111 declined" },
            { "type": "interaction", "seq": 4, "name": "open_filters", "props": { "position": "hero" } }
        ] }),
    )
    .await;
    assert_eq!(out["accepted"], 5, "{out}");
    assert_eq!(
        out["dropped"],
        json!([
            { "index": 0, "fields": ["props.email", "props.colour"] },
            { "index": 1, "fields": ["props.position"] },
            { "index": 3, "fields": ["code"] },
            { "index": 4, "fields": ["props.position"] }
        ]),
        "{out}"
    );
    let events: Vec<(i64, Text, Text, Text)> = rows(
        &h,
        "SELECT e.seq, c.name, e.props, e.code FROM journey_events e
           LEFT JOIN journey_catalog c ON c.id = e.name_id ORDER BY e.seq",
    )
    .await;
    assert_eq!(
        events,
        vec![
            (
                0,
                Some("add_to_cart".into()),
                Some(r#"{"gift":true,"position":"hero","quantity":"2..5"}"#.into()),
                None
            ),
            (1, Some("add_to_cart".into()), None, None),
            (
                2,
                Some("purchase".into()),
                Some(r#"{"product":"oat"}"#.into()),
                Some("out_of_stock".into())
            ),
            (3, Some("purchase".into()), None, None),
            (4, Some("open_filters".into()), None, None),
        ]
    );
    // open_filters was new: listed as undeclared.
    assert_eq!(
        count(
            &h,
            "SELECT COUNT(*) FROM journey_catalog WHERE name = 'open_filters' AND declared = 0"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn concrete_paths_are_stored_as_their_template() {
    let h = harness().await;
    let spec: EntrySpec =
        serde_json::from_value(json!({ "kind": "route", "name": "/products/:id" })).unwrap();
    journeys::declare(&h.db, h.service_id, &spec).await.unwrap();
    let (_, out) = post(
        &h,
        "203.0.113.7",
        json!({ "page": page(1), "events": [nav(0, "/products/ember"), nav(1, "/products/:id")] }),
    )
    .await;
    assert_eq!(out["accepted"], 2, "{out}");
    assert_eq!(
        count(
            &h,
            "SELECT COUNT(*) FROM journey_events e JOIN journey_catalog c ON c.id = e.name_id WHERE c.name = '/products/:id'"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &h,
            "SELECT COUNT(*) FROM journey_catalog WHERE name LIKE '%ember%'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn exposures_attach_variants_to_the_session() {
    let h = harness().await;
    let (_, out) = post(
        &h,
        "203.0.113.7",
        json!({ "page": page(1), "events": [
            nav(0, "/"),
            { "type": "exposure", "seq": 1, "variation": "hero-headline", "variant": "treatment" },
            { "type": "exposure", "seq": 2, "variation": "nope", "variant": "treatment" }
        ] }),
    )
    .await;
    assert_eq!(out["accepted"], 2, "{out}");
    assert_eq!(out["rejected"][0]["index"], 2);
    let exposures: Vec<(String, String)> = rows(
        &h,
        "SELECT v.key, x.key FROM journey_exposures e
           JOIN variations v ON v.id = e.variation_id JOIN variants x ON x.id = e.variant_id",
    )
    .await;
    assert_eq!(
        exposures,
        vec![("hero-headline".into(), "treatment".into())]
    );
}

#[tokio::test]
async fn sessions_keep_at_most_a_thousand_events() {
    let h = harness().await;
    for n in 0..3 {
        let events: Vec<Value> = (0..400).map(|i| nav(i, "/")).collect();
        post(
            &h,
            "203.0.113.7",
            json!({ "page": page(n), "events": events }),
        )
        .await;
    }
    assert_eq!(count(&h, "SELECT events FROM journey_sessions").await, 1000);
    assert_eq!(
        count(
            &h,
            "SELECT count FROM journey_rejections WHERE reason = 'session_limit'"
        )
        .await,
        200
    );
}

/// Personal data in every string a client can send: none of it, nor the
/// client's address or user agent, may end up in the database file.
#[tokio::test]
async fn personal_data_is_never_stored() {
    let h = harness().await;
    let secrets = [
        "anna.svensson@example.com",
        "+46701234567",
        "4111111111111111",
        "3f2b8c1e-9a4d-4e2b-8f1a-2c3d4e5f6a7b",
        "a8f3k29dm3k2l9x0q7",
        "198.18.7.77",
        "198001011234",
    ];
    let [email, phone, card, uuid, token, ip, personnummer] = secrets;
    let (status, out) = post(
        &h,
        "203.0.113.99",
        json!({
            "page": page(1),
            "context": {
                "device": email, "os": phone, "language": card,
                "referrer": ip, "appVersion": token,
                "utm": { "source": email, "medium": personnummer, "campaign": format!("sale-{uuid}") }
            },
            "events": [
                nav(0, &format!("/users/{email}")),
                nav(1, &format!("/orders/{uuid}")),
                nav(2, &format!("/reset/{token}")),
                nav(3, &format!("/search?q={phone}")),
                { "type": "interaction", "seq": 4, "name": format!("call-{phone}") },
                { "type": "interaction", "seq": 5, "name": "buy_click", "props": { "product": email, "note": card } },
                { "type": "outcome", "seq": 6, "name": "signup", "status": "error", "code": email },
                { "type": "outcome", "seq": 7, "name": "signup", "status": "success", "props": { "email": email } },
                nav(8, "/")
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["accepted"], 4, "{out}");
    let rejected: Vec<i64> = out["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["index"].as_i64().unwrap())
        .collect();
    assert_eq!(rejected, vec![0, 1, 2, 3, 4]);

    let reasons: Vec<(String, i64)> = rows(
        &h,
        "SELECT reason, count FROM journey_rejections ORDER BY reason",
    )
    .await;
    let reason = |r: &str| reasons.iter().find(|(x, _)| x == r).map(|(_, n)| *n);
    assert_eq!(reason("email"), Some(1), "{reasons:?}");
    assert_eq!(reason("uuid"), Some(1), "{reasons:?}");
    assert_eq!(reason("token"), Some(1), "{reasons:?}");
    assert_eq!(reason("url"), Some(1), "{reasons:?}");
    assert_eq!(reason("digits"), Some(1), "{reasons:?}");
    assert!(reason("context_email").is_some(), "{reasons:?}");

    // Write everything back to the database file and search it.
    h.writer.flush(&h.db).await.unwrap();
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&h.db)
        .await
        .unwrap();
    let file = std::fs::read(&h.path).unwrap();
    let text = String::from_utf8_lossy(&file);
    for s in secrets
        .iter()
        .chain(&["203.0.113.99", "TestAgent", "iPhone OS"])
    {
        assert!(!text.contains(s), "{s} was stored");
    }
    // The context's safe fields were kept, the rest dropped.
    let session: Vec<(Option<String>, Option<String>, Option<String>)> = rows(
        &h,
        "SELECT utm_source, referrer, app_version FROM journey_sessions",
    )
    .await;
    assert_eq!(session, vec![(None, None, None)]);
}

#[tokio::test]
async fn the_catalog_is_listed_for_clients() {
    let h = harness().await;
    let req = Request::get("/api/v1/journeys/catalog")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .body(Body::empty())
        .unwrap();
    let res = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["buy_click", "purchase", "signup", "/"]);
}
