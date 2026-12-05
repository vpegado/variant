//! The endpoints the Cloudflare edge (edge/) uses.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use variant_server::{AppState, app, db, seed};

const KEY: &str = "vk_test_key_123";
const SECRET: &str = "edge-secret-for-tests-0123456789abcdef";

struct Harness {
    app: Router,
    db: db::Db,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn harness(edge_secret: Option<&str>) -> Harness {
    let dir = std::env::temp_dir().join(format!("variant-edge-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("test.db").display()))
        .await
        .unwrap();
    seed::seed_demo(&pool, Some(KEY)).await.unwrap();
    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: "http://localhost:8080".into(),
        edge_secret: edge_secret.map(str::to_owned),
        cf_access: None,
        password_login: true,
        configs: Default::default(),
        writer: Default::default(),
        journeys: Default::default(),
    };
    Harness {
        app: app(state),
        db: pool,
        _dir: TempDir(dir),
    }
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    auth: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {auth}"));
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn edge(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(app, method, path, SECRET, body).await
}

async fn count(db: &db::Db, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

#[tokio::test]
async fn disabled_without_a_secret_and_guarded_with_one() {
    let off = harness(None).await;
    let (status, _) = edge(&off.app, "GET", "/api/v1/edge/services/1/config", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let on = harness(Some(SECRET)).await;
    let (status, body) = call(
        &on.app,
        "GET",
        "/api/v1/edge/services/1/config",
        "wrong",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // A service API key is not the edge secret.
    let (status, _) = call(&on.app, "GET", "/api/v1/edge/services/1/config", KEY, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = edge(&on.app, "GET", "/api/v1/edge/services/999/config", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn looks_up_keys_by_hash() {
    let h = harness(Some(SECRET)).await;
    let (status, body) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/keys",
        Some(json!({ "keyHash": db::sha256_hex(KEY) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["serviceId"], 1);
    let (status, _) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/keys",
        Some(json!({ "keyHash": db::sha256_hex("vk_nope") })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/keys",
        Some(json!({ "keyHash": "abc" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn serves_the_engine_configuration() {
    let h = harness(Some(SECRET)).await;
    let (status, body) = edge(&h.app, "GET", "/api/v1/edge/services/1/config", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["serviceId"], 1);
    let hero = body["variations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "hero-headline")
        .unwrap();
    assert_eq!(hero["status"], "running");
    assert!(hero["salt"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(hero["trafficPercent"].is_number());
    let variants = hero["variants"].as_array().unwrap();
    assert!(variants.len() >= 2);
    assert_eq!(
        variants.iter().filter(|v| v["isControl"] == true).count(),
        1
    );
    assert!(
        variants
            .iter()
            .all(|v| v["id"].is_i64() && v["payload"]["headline"].is_string())
    );
    assert!(
        body["contextParams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["key"] == "device")
    );
}

#[tokio::test]
async fn pages_through_existing_assignments() {
    let h = harness(Some(SECRET)).await;
    for unit in ["a", "b", "c"] {
        call(
            &h.app,
            "POST",
            "/api/v1/resolve",
            KEY,
            Some(json!({ "unitId": unit, "variations": ["hero-headline"] })),
        )
        .await;
    }
    let (_, first) = edge(
        &h.app,
        "GET",
        "/api/v1/edge/services/1/assignments?limit=2",
        None,
    )
    .await;
    assert_eq!(first["assignments"].as_array().unwrap().len(), 2);
    let next = first["next"].as_i64().expect("a next cursor");
    let (_, rest) = edge(
        &h.app,
        "GET",
        &format!("/api/v1/edge/services/1/assignments?limit=2&after={next}"),
        None,
    )
    .await;
    assert_eq!(rest["assignments"].as_array().unwrap().len(), 1);
    assert!(rest["next"].is_null());
    assert_eq!(rest["assignments"][0]["unitId"], "c");
}

#[tokio::test]
async fn ingests_each_record_once() {
    let h = harness(Some(SECRET)).await;
    let (_, config) = edge(&h.app, "GET", "/api/v1/edge/services/1/config", None).await;
    let hero = config["variations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "hero-headline")
        .unwrap();
    let variation = hero["id"].as_i64().unwrap();
    let variant = hero["variants"][1]["id"].as_i64().unwrap();
    let events_before = count(&h.db, "SELECT COUNT(*) FROM events").await;

    let record = |seq: i64, kind: &str| {
        json!({ "seq": seq, "kind": kind, "variationId": variation, "variantId": variant,
                "unitId": "edge-unit", "at": 1_700_000_000_000i64 })
    };
    let mut conversion = record(3, "conversion");
    conversion["goal"] = json!("purchase");
    conversion["value"] = json!(12.5);
    let batch = json!({ "source": "do-1", "records": [record(1, "assign"), record(2, "impression"), conversion] });
    let (status, body) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/services/1/ingest",
        Some(batch.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "ackedSeq": 3, "inserted": 3, "skipped": 0 }));
    assert_eq!(
        count(&h.db, "SELECT COUNT(*) FROM events").await,
        events_before + 2
    );
    assert_eq!(
        count(
            &h.db,
            "SELECT COUNT(*) FROM assignments WHERE unit_id = 'edge-unit'"
        )
        .await,
        1
    );

    // The same batch again (its response was lost): nothing is recorded twice.
    let (_, again) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/services/1/ingest",
        Some(batch),
    )
    .await;
    assert_eq!(again, json!({ "ackedSeq": 3, "inserted": 0, "skipped": 3 }));
    assert_eq!(
        count(&h.db, "SELECT COUNT(*) FROM events").await,
        events_before + 2
    );

    // Another source keeps its own sequence; a variant of another variation is skipped.
    let other = hero["id"].as_i64().unwrap() + 1000;
    let (_, body) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/services/1/ingest",
        Some(json!({ "source": "do-2", "records": [
            record(1, "impression"),
            { "seq": 2, "kind": "impression", "variationId": other, "variantId": variant, "unitId": "u", "at": 1 }
        ] })),
    )
    .await;
    assert_eq!(body, json!({ "ackedSeq": 2, "inserted": 1, "skipped": 1 }));

    let (status, _) = edge(
        &h.app,
        "POST",
        "/api/v1/edge/services/1/ingest",
        Some(json!({ "source": "do-1", "records": [record(4, "click")] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
