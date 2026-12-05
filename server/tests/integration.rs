use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use variant_server::writer::DbWriter;
use variant_server::{AppState, app, db, seed, web};

const KEY: &str = "vk_test_key_123";

struct Harness {
    app: Router,
    db: db::Db,
    writer: Arc<DbWriter>,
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
    let url = format!("sqlite://{}", dir.join("test.db").display());
    let pool = db::connect(&url).await.unwrap();
    seed::seed_demo(&pool, Some(KEY)).await.unwrap();
    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: "http://localhost:8080".into(),
        edge_secret: None,
        cf_access: None,
        password_login: true,
        configs: Default::default(),
        writer: Default::default(),
        journeys: Default::default(),
    };
    let writer = state.writer.clone();
    Harness {
        app: app(state),
        db: pool,
        writer,
        _dir: TempDir(dir),
    }
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

async fn api(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, body) = send(app, req).await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// Count rows, after the writer has written what resolve queued.
async fn count(h: &Harness, sql: &'static str) -> i64 {
    h.writer.flush(&h.db).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&h.db).await.unwrap()
}

#[tokio::test]
async fn rejects_missing_or_wrong_key() {
    let h = harness().await;
    let req = Request::post("/api/v1/resolve")
        .body(Body::from(r#"{"unitId":"u"}"#))
        .unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::UNAUTHORIZED);
    let req = Request::post("/api/v1/resolve")
        .header(header::AUTHORIZATION, "Bearer vk_nope")
        .body(Body::from(r#"{"unitId":"u"}"#))
        .unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn resolve_is_sticky_and_tracks_impressions() {
    let h = harness().await;
    let body = json!({ "unitId": "user-1", "attributes": { "device": "desktop" } });
    let (status, first) = api(&h.app, "/api/v1/resolve", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let hero = &first["assignments"]["hero-headline"];
    assert_eq!(hero["inExperiment"], true);
    assert_eq!(hero["reason"], "bucketed");
    assert!(hero["payload"]["headline"].is_string());
    assert_eq!(first["assignments"]["cta-color"]["inExperiment"], true);

    let (_, second) = api(&h.app, "/api/v1/resolve", body).await;
    assert_eq!(
        second["assignments"]["hero-headline"]["variant"],
        hero["variant"]
    );
    assert_eq!(second["assignments"]["hero-headline"]["reason"], "sticky");

    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        4
    );
    assert_eq!(count(&h, "SELECT COUNT(*) FROM assignments").await, 2);
}

/// Resolve caches each service's configuration; every kind of change, made
/// by any writer (here plain SQL), must show on the next resolve.
#[tokio::test]
async fn resolve_sees_every_configuration_change() {
    let h = harness().await;
    let resolve = |body: Value| {
        let app = h.app.clone();
        async move { api(&app, "/api/v1/resolve", body).await.1 }
    };
    let exec = |sql: &'static str| {
        let db = h.db.clone();
        async move { sqlx::query(sql).execute(&db).await.unwrap() }
    };
    let unit =
        json!({ "unitId": "cache-1", "attributes": { "device": "desktop", "tier": "gold" } });
    let first = resolve(unit.clone()).await;
    assert_eq!(first["assignments"]["hero-headline"]["reason"], "bucketed");
    assert!(first["warnings"].as_array().unwrap().is_empty(), "{first}");

    // A variant's payload.
    exec(
        "UPDATE variants SET payload = json_set(payload, '$.headline', 'Changed')
          WHERE variation_id = (SELECT id FROM variations WHERE key = 'hero-headline')",
    )
    .await;
    let res = resolve(unit.clone()).await;
    assert_eq!(
        res["assignments"]["hero-headline"]["payload"]["headline"],
        "Changed"
    );

    // An override.
    exec("INSERT INTO overrides (variation_id, attribute, value, variant_id)
          SELECT v.id, 'tier', 'gold', x.id FROM variations v JOIN variants x ON x.variation_id = v.id
          WHERE v.key = 'cta-color' AND x.is_control = 1").await;
    let res = resolve(unit.clone()).await;
    assert_eq!(res["assignments"]["cta-color"]["reason"], "override");

    // A context parameter, added and removed.
    exec(
        "INSERT INTO context_params (service_id, key, kind, description)
          SELECT service_id, 'tier', 'number', '' FROM variations WHERE key = 'cta-color'",
    )
    .await;
    let res = resolve(unit.clone()).await;
    assert_eq!(res["warnings"][0], "attribute \"tier\" should be a number");
    exec("DELETE FROM context_params WHERE key = 'tier'").await;
    assert!(
        resolve(unit.clone()).await["warnings"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // The variation's status, then the variation itself.
    exec("UPDATE variations SET status = 'paused' WHERE key = 'hero-headline'").await;
    let res = resolve(unit.clone()).await;
    assert_eq!(res["assignments"]["hero-headline"]["reason"], "not_running");
    exec("DELETE FROM variations WHERE key = 'hero-headline'").await;
    let res = resolve(unit).await;
    assert!(res["assignments"].get("hero-headline").is_none(), "{res}");
    assert!(res["assignments"].get("cta-color").is_some());
}

/// Many requests at once: the writer groups their rows into few
/// transactions, and every response still reports exactly what it recorded.
#[tokio::test]
async fn concurrent_writes_are_grouped_and_all_recorded() {
    let h = harness().await;
    let mut tasks = Vec::new();
    for i in 0..40 {
        let app = h.app.clone();
        tasks.push(tokio::spawn(async move {
            let unit = format!("g-{i}");
            let body = json!({ "unitId": unit, "attributes": { "device": "desktop" } });
            let (status, _) = api(&app, "/api/v1/resolve", body).await;
            assert_eq!(status, StatusCode::OK);
            // The conversion finds the assignments resolve just made.
            let (status, res) = api(
                &app,
                "/api/v1/events",
                json!({ "events": [{ "type": "conversion", "unitId": unit, "goal": "purchase", "value": 1 }] }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            res["recorded"].as_i64().unwrap()
        }));
    }
    let mut recorded = 0;
    for t in tasks {
        recorded += t.await.unwrap();
    }
    assert_eq!(recorded, 80);
    assert_eq!(count(&h, "SELECT COUNT(*) FROM assignments").await, 80);
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        80
    );
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM events WHERE kind = 'conversion'").await,
        80
    );
}

/// A job that fails (here: a variation that doesn't exist) fails alone; the
/// jobs committed with it are kept.
#[tokio::test]
async fn a_failing_write_does_not_take_its_batch_down() {
    let h = harness().await;
    let (variation, variant): (i64, i64) =
        sqlx::query_as("SELECT variation_id, id FROM variants LIMIT 1")
            .fetch_one(&h.db)
            .await
            .unwrap();
    let row = |variation_id: i64, unit: &str| db::Write::Impression {
        variation_id,
        variant_id: variant,
        unit_id: unit.into(),
        at: 1,
    };
    let (good, bad, also_good) = tokio::join!(
        h.writer.write(&h.db, vec![row(variation, "ok-1")]),
        h.writer.write(&h.db, vec![row(999_999, "missing")]),
        h.writer.write(&h.db, vec![row(variation, "ok-2")]),
    );
    assert!(good.is_ok() && also_good.is_ok());
    assert!(bad.unwrap_err().to_string().contains("FOREIGN KEY"));
    assert_eq!(count(&h, "SELECT COUNT(*) FROM events").await, 2);
}

#[tokio::test]
async fn targeting_mismatch_gets_control_and_is_not_counted() {
    let h = harness().await;
    let (_, res) = api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "m1", "attributes": { "device": "mobile" }, "variations": ["cta-color", "nope"] }),
    )
    .await;
    let cta = &res["assignments"]["cta-color"];
    assert_eq!(cta["variant"], "control");
    assert_eq!(cta["reason"], "targeting_mismatch");
    assert_eq!(cta["inExperiment"], false);
    assert!(res["assignments"].get("hero-headline").is_none());
    assert_eq!(res["warnings"][0], "unknown variation \"nope\"");
    assert_eq!(count(&h, "SELECT COUNT(*) FROM events").await, 0);
}

#[tokio::test]
async fn warns_about_mistyped_attributes() {
    let h = harness().await;
    let (_, res) = api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "u", "attributes": { "returning": "yes" } }),
    )
    .await;
    assert_eq!(
        res["warnings"][0],
        "attribute \"returning\" should be a boolean"
    );
}

#[tokio::test]
async fn conversions_are_attributed_to_assigned_variants() {
    let h = harness().await;
    api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "buyer", "attributes": { "device": "desktop" } }),
    )
    .await;
    let (status, res) = api(
        &h.app,
        "/api/v1/events",
        json!({ "events": [
            { "type": "conversion", "unitId": "buyer", "goal": "purchase", "value": 25.0 },
            { "type": "conversion", "unitId": "buyer", "goal": "signup", "variations": ["hero-headline"] },
            { "type": "conversion", "unitId": "stranger", "goal": "purchase" },
            { "type": "conversion", "unitId": "buyer" },
            { "type": "bogus", "unitId": "buyer" },
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["accepted"], 3);
    // purchase → 2 variations, signup → 1, stranger → none
    assert_eq!(res["recorded"], 3);
    let rejected: Vec<i64> = res["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["index"].as_i64().unwrap())
        .collect();
    assert_eq!(rejected, vec![3, 4]);
    assert_eq!(
        count(
            &h,
            "SELECT CAST(SUM(value) AS INTEGER) FROM events WHERE kind = 'conversion'"
        )
        .await,
        50
    );
}

#[tokio::test]
async fn deferred_impressions() {
    let h = harness().await;
    api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "lazy", "variations": ["hero-headline"], "trackImpressions": false }),
    )
    .await;
    assert_eq!(count(&h, "SELECT COUNT(*) FROM events").await, 0);
    let (_, res) = api(
        &h.app,
        "/api/v1/events",
        json!({ "events": [
            { "type": "impression", "unitId": "lazy", "variation": "hero-headline" },
            { "type": "impression", "unitId": "nobody", "variation": "hero-headline" },
        ]}),
    )
    .await;
    assert_eq!(res["accepted"], 1);
    assert_eq!(res["rejected"][0]["index"], 1);
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM events WHERE kind = 'impression'").await,
        1
    );
}

#[tokio::test]
async fn beacon_style_request_with_query_key_and_text_body() {
    let h = harness().await;
    api(&h.app, "/api/v1/resolve", json!({ "unitId": "b" })).await;
    let req = Request::post(format!("/api/v1/events?apiKey={KEY}"))
        .header(header::CONTENT_TYPE, "text/plain;charset=UTF-8")
        .body(Body::from(
            json!({ "events": [{ "type": "conversion", "unitId": "b", "goal": "g" }] }).to_string(),
        ))
        .unwrap();
    let (status, _, body) = send(&h.app, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn cors_preflight_is_allowed() {
    let h = harness().await;
    let req = Request::options("/api/v1/resolve")
        .header(header::ORIGIN, "http://localhost:3000")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization,content-type",
        )
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = send(&h.app, req).await;
    assert!(status.is_success());
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
}

// ---------------------------------------------------------------------------
// Dashboard

async fn login(h: &Harness) -> String {
    db::upsert_user(
        &h.db,
        "admin@example.com",
        &web::auth::hash_password("correct horse").unwrap(),
    )
    .await
    .unwrap();
    let req = Request::post("/dash/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(
            "email=admin%40example.com&password=correct+horse",
        ))
        .unwrap();
    let (status, headers, _) = send(&h.app, req).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

#[tokio::test]
async fn dashboard_requires_login() {
    let h = harness().await;
    // The dashboard lives under /dash; the root and /dash/ point there.
    for old in ["/", "/dash/"] {
        let (status, headers, _) =
            send(&h.app, Request::get(old).body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::PERMANENT_REDIRECT, "{old}");
        assert_eq!(headers[header::LOCATION], "/dash");
    }
    let (status, headers, _) =
        send(&h.app, Request::get("/dash").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/dash/login");
    let req = Request::post("/dash/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("email=x%40y.z&password=nope"))
        .unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_pages_render_and_mutations_need_htmx() {
    let h = harness().await;
    let cookie = login(&h).await;
    let get = |path: &str| {
        Request::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap()
    };

    let (status, _, body) = send(&h.app, get("/dash")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Acme Inc") && body.contains("/dash/assets/htmx-4.0.2.min.js"));
    let (status, _, _) = send(&h.app, get("/dash/assets/htmx-4.0.2.min.js")).await;
    assert_eq!(status, StatusCode::OK);

    // Generate some data so the results render with a chart.
    for i in 0..30 {
        api(
            &h.app,
            "/api/v1/resolve",
            json!({ "unitId": format!("u{i}"), "attributes": { "device": "desktop" } }),
        )
        .await;
    }
    api(&h.app, "/api/v1/events", json!({ "events": (0..10).map(|i| json!({"type":"conversion","unitId":format!("u{i}"),"goal":"purchase","value":10})).collect::<Vec<_>>() })).await;

    let hero_id: i64 = sqlx::query_scalar("SELECT id FROM variations WHERE key = 'hero-headline'")
        .fetch_one(&h.db)
        .await
        .unwrap();
    let (status, _, body) = send(&h.app, get(&format!("/dash/variations/{hero_id}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Cumulative conversion rate"), "chart missing");
    assert!(body.contains("Value / unit"));
    let (status, _, body) = send(
        &h.app,
        get(&format!("/dash/variations/{hero_id}/stats?goal=purchase")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("<section"));

    // Mutations without the htmx header are refused (CSRF guard).
    let post = |path: &str, form: &str, htmx: bool| {
        let mut r = Request::post(path)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if htmx {
            r = r.header("HX-Request", "true");
        }
        r.body(Body::from(form.to_owned())).unwrap()
    };
    assert_eq!(
        send(&h.app, post("/dash/orgs", "name=Evil", false)).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, _, body) = send(&h.app, post("/dash/orgs", "name=Globex+Corp&slug=", true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("globex-corp"));
    let (_, _, body) = send(&h.app, post("/dash/orgs", "name=Globex+Corp&slug=", true)).await;
    assert!(body.contains("already exists"));

    // Variants: with a schema, a new variant starts from the control's payload.
    let (_, _, body) = send(
        &h.app,
        post(
            &format!("/dash/variations/{hero_id}/variants"),
            "key=d&weight=2",
            true,
        ),
    )
    .await;
    assert!(body.contains("<code>d</code>"), "{body}");
    assert!(
        !body.contains("class=\"invalid\""),
        "copied payload should be valid"
    );

    // Targeting condition round-trip.
    let (_, _, body) = send(
        &h.app,
        post(
            &format!("/dash/variations/{hero_id}/conditions"),
            "attribute=country&op=in&value=SE%2C+NO",
            true,
        ),
    )
    .await;
    assert!(body.contains("SE, NO"));
    let v = db::get_variation(&h.db, hero_id).await.unwrap().unwrap();
    assert_eq!(v.conditions().len(), 1);

    // Status: completing requires a winner and is then served to everyone.
    let control_id: i64 =
        sqlx::query_scalar("SELECT id FROM variants WHERE variation_id = ?1 AND key = 'treatment'")
            .bind(hero_id)
            .fetch_one(&h.db)
            .await
            .unwrap();
    let (_, _, body) = send(
        &h.app,
        post(
            &format!("/dash/variations/{hero_id}/status"),
            &format!("status=completed&winner={control_id}"),
            true,
        ),
    )
    .await;
    assert!(body.contains("badge-completed"));
    let (_, res) = api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "late", "variations": ["hero-headline"] }),
    )
    .await;
    assert_eq!(res["assignments"]["hero-headline"]["variant"], "treatment");
    assert_eq!(res["assignments"]["hero-headline"]["reason"], "completed");
}

// ---------------------------------------------------------------------------
// Payload schemas

async fn variation_id(db: &db::Db, key: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM variations WHERE key = ?1")
        .bind(key)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn variant_id(db: &db::Db, variation: i64, key: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM variants WHERE variation_id = ?1 AND key = ?2")
        .bind(variation)
        .bind(key)
        .fetch_one(db)
        .await
        .unwrap()
}

fn htmx_post(cookie: &str, path: &str, form: &str) -> Request<Body> {
    Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("HX-Request", "true")
        .body(Body::from(form.to_owned()))
        .unwrap()
}

#[tokio::test]
async fn resolve_fills_schema_defaults() {
    let h = harness().await;
    let (_, res) = api(
        &h.app,
        "/api/v1/resolve",
        json!({ "unitId": "d1", "attributes": { "device": "desktop" } }),
    )
    .await;
    let cta = &res["assignments"]["cta-color"]["payload"];
    assert_eq!(cta["label"], "Buy", "default filled in: {cta}");
    assert!(cta["color"].as_str().unwrap().starts_with('#'));
    // Optional field without default is simply absent.
    let hero = &res["assignments"]["hero-headline"]["payload"];
    assert!(hero["headline"].is_string() && hero["sub"].is_string());
}

#[tokio::test]
async fn variations_endpoint_exposes_schema() {
    let h = harness().await;
    let req = Request::get("/api/v1/variations")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .body(Body::empty())
        .unwrap();
    let (_, _, body) = send(&h.app, req).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let hero = v["variations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "hero-headline")
        .unwrap();
    assert_eq!(
        hero["payloadSchema"][0],
        json!({"key": "headline", "type": "string", "required": true, "description": "Main heading"})
    );
    let cta = v["variations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "cta-color")
        .unwrap();
    assert_eq!(cta["payloadSchema"][1]["default"], "Buy");
    assert_eq!(cta["variants"][0]["payload"]["label"], "Buy");
}

#[tokio::test]
async fn payloads_are_locked_while_running_and_validated() {
    let h = harness().await;
    let cookie = login(&h).await;
    let hero = variation_id(&h.db, "hero-headline").await;
    let treatment = variant_id(&h.db, hero, "treatment").await;
    let variant_url = format!("/dash/variations/{hero}/variants/{treatment}");

    // Running: payload and schema edits are refused, name/weight edits are fine.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &variant_url,
            "name=B&weight=1&field.headline=Hacked&field.sub=x",
        ),
    )
    .await;
    assert!(body.contains("locked while the experiment runs"));
    let (_, _, body) = send(
        &h.app,
        htmx_post(&cookie, &variant_url, "name=Benefit&weight=3"),
    )
    .await;
    assert!(!body.contains("class=\"error\""), "{body}");
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/schema/fields"),
            "key=x&type=string",
        ),
    )
    .await;
    assert!(body.contains("locked while the experiment runs"));

    // Pause, then edit.
    send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/status"),
            "status=paused",
        ),
    )
    .await;
    // A row is saved cell by cell: an incomplete payload is stored and marked
    // invalid, while a value that cannot be parsed is rejected.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &variant_url,
            "name=B&weight=1&field.headline=&field.sub=x",
        ),
    )
    .await;
    assert!(!body.contains("not saved"), "{body}");
    assert!(
        body.contains("“headline” is required"),
        "row marked invalid"
    );
    let cell = body
        .find("v2-f-headline")
        .map(|i| &body[i.saturating_sub(120)..i])
        .unwrap_or("");
    assert!(
        cell.contains("col-field invalid"),
        "cell highlighted: {cell}"
    );
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &variant_url,
            "name=B&weight=1&field.headline=New&field.sub=Sub&field.badge=Hot",
        ),
    )
    .await;
    assert!(!body.contains("class=\"error\""), "{body}");
    let stored: String = sqlx::query_scalar("SELECT payload FROM variants WHERE id = ?1")
        .bind(treatment)
        .fetch_one(&h.db)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap(),
        json!({"headline": "New", "sub": "Sub", "badge": "Hot"})
    );

    // A typed field rejects bad input; a default must parse too.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/schema/fields"),
            "key=discount&type=number&default=ten",
        ),
    )
    .await;
    assert!(
        body.contains("Default of “discount”: “ten” is not a number"),
        "{body}"
    );
    // Adding a required field without default makes every variant invalid, so starting is blocked.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/schema/fields"),
            "key=discount&type=number&required=true",
        ),
    )
    .await;
    assert!(body.contains("“discount” is required"));
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/status"),
            "status=running",
        ),
    )
    .await;
    assert!(
        body.contains("Cannot start yet: fix the payloads first"),
        "{body}"
    );

    // Removing the field also strips it from payloads; the experiment can resume.
    let (_, _, body) = send(
        &h.app,
        Request::delete(format!("/dash/variations/{hero}/schema/fields/3"))
            .header(header::COOKIE, &cookie)
            .header("HX-Request", "true")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(!body.contains("<code>discount</code>"));
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{hero}/status"),
            "status=running",
        ),
    )
    .await;
    assert!(body.contains("badge-running"), "{body}");
}

#[tokio::test]
async fn schema_can_be_inferred_from_free_form_payloads() {
    let h = harness().await;
    let cookie = login(&h).await;
    let service: i64 = sqlx::query_scalar("SELECT id FROM services WHERE slug = 'storefront'")
        .fetch_one(&h.db)
        .await
        .unwrap();
    let id = db::create_variation(&h.db, service, "free", "Free form", "")
        .await
        .unwrap();
    let variants = db::list_variants(&h.db, id).await.unwrap();
    db::update_variant(
        &h.db,
        id,
        variants[0].id,
        "A",
        1,
        r#"{"title":"A","limit":3}"#,
    )
    .await
    .unwrap();
    db::update_variant(&h.db, id, variants[1].id, "B", 1, r#"{"title":"B"}"#)
        .await
        .unwrap();
    let (_, _, body) = send(
        &h.app,
        htmx_post(&cookie, &format!("/dash/variations/{id}/schema/infer"), ""),
    )
    .await;
    assert!(
        body.contains("value=\"title\"") && body.contains("value=\"limit\""),
        "{body}"
    );
    let schema = db::get_variation(&h.db, id)
        .await
        .unwrap()
        .unwrap()
        .schema();
    assert_eq!(
        (schema[0].key.as_str(), schema[0].required),
        ("title", true)
    );
    assert_eq!(
        (schema[1].key.as_str(), schema[1].required),
        ("limit", false)
    );
}

#[tokio::test]
async fn column_headings_rename_and_retype_fields() {
    let h = harness().await;
    let cookie = login(&h).await;
    let cta = variation_id(&h.db, "cta-color").await;
    let treatment = variant_id(&h.db, cta, "treatment").await;
    send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/status"),
            "status=paused",
        ),
    )
    .await;

    // Add a string column, fill a numeric-looking value, then retype it to number.
    send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/schema/fields"),
            "key=size&type=string",
        ),
    )
    .await;
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/variants/{treatment}"),
            "name=Orange&weight=1&field.color=%23ea580c&field.label=Buy&field.size=12",
        ),
    )
    .await;
    assert!(!body.contains("not saved"), "{body}");
    // Bad number in a number column is rejected and the cell highlighted.
    send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/schema/fields/2"),
            "key=size&type=number",
        ),
    )
    .await;
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/variants/{treatment}"),
            "name=Orange&weight=1&field.color=%23ea580c&field.size=ten",
        ),
    )
    .await;
    assert!(
        body.contains("treatment not saved: size: “ten” is not a number"),
        "{body}"
    );
    assert!(body.contains("row-error"));

    // Rename moves the value; the earlier "12" was converted to a number.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/schema/fields/2"),
            "key=fontSize&type=number&required=true&default=14",
        ),
    )
    .await;
    assert!(body.contains("value=\"fontSize\""), "{body}");
    let stored: String = sqlx::query_scalar("SELECT payload FROM variants WHERE id = ?1")
        .bind(treatment)
        .fetch_one(&h.db)
        .await
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["fontSize"], json!(12));
    assert!(stored.get("size").is_none());
    let schema = db::get_variation(&h.db, cta)
        .await
        .unwrap()
        .unwrap()
        .schema();
    assert_eq!(
        (
            schema[2].key.as_str(),
            schema[2].required,
            &schema[2].default
        ),
        ("fontSize", true, &json!(14))
    );
    // Description survives heading edits.
    assert_eq!(schema[0].description, "Button background");

    // Renaming onto an existing field is refused.
    let (_, _, body) = send(
        &h.app,
        htmx_post(
            &cookie,
            &format!("/dash/variations/{cta}/schema/fields/2"),
            "key=color&type=string",
        ),
    )
    .await;
    assert!(body.contains("There is already a field “color”"));
}
