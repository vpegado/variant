//! The management API (`/api/v1/manage`), the MCP server (`/mcp`) and access tokens.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

use variant_server::writer::DbWriter;
use variant_server::{AppState, app, db, seed, web};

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
    let dir = std::env::temp_dir().join(format!("variant-mgmt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("test.db").display()))
        .await
        .unwrap();
    seed::seed_demo(&pool, Some("vk_test_key_123"))
        .await
        .unwrap();
    db::upsert_user(
        &pool,
        "admin@example.com",
        &web::auth::hash_password("correct horse").unwrap(),
    )
    .await
    .unwrap();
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
    Harness {
        writer: state.writer.clone(),
        app: app(state),
        db: pool,
        _dir: TempDir(dir),
    }
}

async fn token(h: &Harness, scopes: &[&str]) -> String {
    let user = db::find_user_by_email(&h.db, "admin@example.com")
        .await
        .unwrap()
        .unwrap();
    db::create_access_token(&h.db, user.id, "test-agent", scopes)
        .await
        .unwrap()
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn call(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let (status, text) = send(app, req).await;
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
async fn needs_an_access_token_not_an_api_key() {
    let h = harness().await;
    let (status, body) = call(
        &h.app,
        "vk_test_key_123",
        "GET",
        "/api/v1/manage/services",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body["error"].as_str().unwrap().contains("Access tokens"),
        "{body}"
    );
    let (status, _) = call(&h.app, "vpat_wrong", "GET", "/api/v1/manage/services", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let t = token(&h, &["read", "write"]).await;
    let user = db::find_user_by_email(&h.db, "admin@example.com")
        .await
        .unwrap()
        .unwrap();
    let id = db::list_access_tokens(&h.db, user.id).await.unwrap()[0].id;
    let (status, body) = call(&h.app, &t, "GET", "/api/v1/manage/services", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["organizations"][0]["teams"][0]["services"][0]["path"],
        "acme/web/storefront"
    );
    db::revoke_access_token(&h.db, user.id, id).await.unwrap();
    let (status, _) = call(&h.app, &t, "GET", "/api/v1/manage/services", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn agent_builds_a_service_and_an_experiment() {
    let h = harness().await;
    let t = token(&h, &["read", "write"]).await;

    let (status, org) = call(
        &h.app,
        &t,
        "POST",
        "/api/v1/manage/organizations",
        Some(json!({ "name": "Globex Corp" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{org}");
    assert_eq!(org["slug"], "globex-corp");
    let (status, _) = call(
        &h.app,
        &t,
        "POST",
        "/api/v1/manage/organizations",
        Some(json!({ "name": "Globex Corp" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, team) = call(
        &h.app,
        &t,
        "POST",
        "/api/v1/manage/teams",
        Some(json!({ "organization": "globex-corp", "name": "Growth" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, service) = call(&h.app, &t, "POST", "/api/v1/manage/services",
        Some(json!({ "team": "globex-corp/growth", "name": "Checkout", "description": "Web checkout" }))).await;
    assert_eq!(status, StatusCode::CREATED, "{service}");
    assert_eq!(service["path"], "globex-corp/growth/checkout");
    let app_key = service["apiKey"].as_str().unwrap().to_owned();
    assert!(app_key.starts_with("vk_"));

    let path = "/api/v1/manage/services/globex-corp%2Fgrowth%2Fcheckout";
    let (status, _) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/context-parameters"),
        Some(json!({ "key": "country", "type": "string" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Mistakes come back as readable errors and change nothing.
    let spec = json!({
        "name": "Pay button",
        "description": "A clearer button label gets more people to pay.",
        "primaryGoal": "purchase",
        "fields": [
            { "key": "label", "type": "string", "required": true, "description": "Button text" },
            { "key": "color", "type": "color", "default": "#1F2937" }
        ],
        "variants": [
            { "key": "control", "payload": { "label": "Continue" } },
            { "key": "pay-now", "name": "Pay now", "payload": { "label": "Pay now", "colour": "#16a34a" } }
        ],
        "targeting": [{ "attribute": "country", "op": "in", "value": ["SE", "NO"] }]
    });
    let (status, err) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/variations/pay-button"),
        Some(spec.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("“colour” is not a field (fields: label, color)"),
        "{err}"
    );
    let (status, _) = call(
        &h.app,
        &t,
        "GET",
        &format!("{path}/variations/pay-button"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing was created");
    let (status, err) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/variations/pay-button"),
        Some(json!({ "nmae": "typo" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("unknown field `nmae`"),
        "{err}"
    );

    let mut spec = spec;
    spec["variants"][1]["payload"] = json!({ "label": "Pay now", "color": "#16A34A" });
    let (status, v) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/variations/pay-button"),
        Some(spec.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "draft");
    assert_eq!(v["readyToStart"], true, "{v}");
    assert_eq!(v["createdBy"], "test-agent");
    assert_eq!(
        v["fields"][1]["default"], "#1f2937",
        "colors are normalized"
    );
    assert_eq!(
        v["variants"][1]["payload"],
        json!({ "label": "Pay now", "color": "#16a34a" })
    );
    assert_eq!(v["variants"][0]["control"], true);
    assert_eq!(
        v["variants"].as_array().unwrap().len(),
        2,
        "the default treatment was replaced"
    );
    assert_eq!(v["warnings"], json!([]));
    assert!(v["next"].as_str().unwrap().contains("set_variation_status"));
    assert!(
        v["dashboardUrl"]
            .as_str()
            .unwrap()
            .starts_with("http://localhost:8080/dash/variations/")
    );

    // Same request again: nothing changes (idempotent).
    let (_, again) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/variations/pay-button"),
        Some(spec),
    )
    .await;
    assert_eq!(again["variants"], v["variants"]);
    assert!(
        again["summary"].as_str().unwrap().contains("unchanged"),
        "{again}"
    );

    // Targeting an undeclared attribute is allowed, with a warning.
    let (_, v) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/variations/pay-button"),
        Some(json!({ "targeting": [{ "attribute": "plan", "op": "eq", "value": "pro" }] })),
    )
    .await;
    assert!(
        v["warnings"][0]
            .as_str()
            .unwrap()
            .contains("“plan”, which is not a context parameter"),
        "{v}"
    );

    // Types for the app, identical to what variant-types writes.
    let req = Request::get(format!("{path}/types"))
        .header(header::AUTHORIZATION, format!("Bearer {t}"))
        .body(Body::empty())
        .unwrap();
    let (status, code) = send(&h.app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        code.contains("\"pay-button\": {\n    variant: \"control\" | \"pay-now\";"),
        "{code}"
    );
    assert!(code.contains("      color: string;"), "{code}");

    // Without the launch scope it stays a draft.
    let (status, err) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/variations/pay-button/status"),
        Some(json!({ "status": "running" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        err["error"].as_str().unwrap().contains("“launch” scope"),
        "{err}"
    );

    // The app's key resolves the draft to control.
    let req = Request::post("/api/v1/resolve")
        .header(header::AUTHORIZATION, format!("Bearer {app_key}"))
        .body(Body::from(
            json!({ "unitId": "u1", "attributes": { "plan": "pro" } }).to_string(),
        ))
        .unwrap();
    let (_, body) = send(&h.app, req).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["assignments"]["pay-button"]["variant"], "control");
    assert_eq!(body["assignments"]["pay-button"]["reason"], "not_running");

    // Every change is in the audit log.
    let (_, log) = call(&h.app, &t, "GET", &format!("{path}/activity"), None).await;
    let summaries: Vec<&str> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["summary"].as_str().unwrap())
        .collect();
    assert!(
        summaries.contains(
            &"Created variation pay-button in globex-corp/growth/checkout with 2 variants"
        ),
        "{summaries:?}"
    );
    assert!(
        summaries
            .contains(&"Updated targeting of variation pay-button in globex-corp/growth/checkout"),
        "{summaries:?}"
    );
    assert!(
        summaries.contains(&"Created API key “test-agent” for globex-corp/growth/checkout"),
        "{summaries:?}"
    );
}

#[tokio::test]
async fn launching_and_the_running_lock() {
    let h = harness().await;
    let t = token(&h, &["read", "write", "launch"]).await;
    let path = "/api/v1/manage/services/acme%2Fweb%2Fstorefront/variations";

    // Draft with a missing required value cannot start.
    let (_, v) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/banner"),
        Some(json!({
            "fields": [{ "key": "text", "type": "string", "required": true }],
            "variants": [{ "key": "control", "payload": { "text": "Hi" } }, { "key": "b" }]
        })),
    )
    .await;
    assert_eq!(v["readyToStart"], false);
    assert!(
        v["problems"][0]
            .as_str()
            .unwrap()
            .contains("b: “text” is required"),
        "{v}"
    );
    let (status, err) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/banner/status"),
        Some(json!({ "status": "running" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("cannot start “banner”"),
        "{err}"
    );

    let (_, _) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/banner"),
        Some(json!({
            "variants": [{ "key": "control" }, { "key": "b", "payload": { "text": "Hello" } }]
        })),
    )
    .await;
    let (status, v) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/banner/status"),
        Some(json!({ "status": "running" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "running");

    // Running: payloads, fields and the set of variants are locked; weights are not.
    let (status, err) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/banner"),
        Some(json!({
            "variants": [{ "key": "control" }, { "key": "b", "payload": { "text": "Changed" } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        err["error"].as_str().unwrap().contains("Pause it first"),
        "{err}"
    );
    let (status, _) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/banner"),
        Some(json!({ "variants": [{ "key": "control" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, v) = call(
        &h.app,
        &t,
        "PUT",
        &format!("{path}/banner"),
        Some(json!({
            "variants": [{ "key": "control", "weight": 3 }, { "key": "b" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["variants"][0]["weight"], 3);

    // Results with a verdict.
    let (status, r) = call(
        &h.app,
        &t,
        "GET",
        &format!("{path}/hero-headline/results"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["variants"].as_array().unwrap().len(), 3);
    assert!(
        r["verdict"].as_str().unwrap().starts_with("No data yet"),
        "{r}"
    );

    // Completing needs a valid winner; invalid transitions are explained.
    let (status, err) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/banner/status"),
        Some(json!({ "status": "completed" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err["error"].as_str().unwrap().contains("one of control, b"),
        "{err}"
    );
    let (status, v) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/banner/status"),
        Some(json!({ "status": "completed", "winner": "b" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["winner"], "b");
    let (status, err) = call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/banner/status"),
        Some(json!({ "status": "paused" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("a completed variation can go to: running"),
        "{err}"
    );
}

#[tokio::test]
async fn variants_with_data_are_not_removed() {
    let h = harness().await;
    let t = token(&h, &["read", "write", "launch"]).await;
    let path = "/api/v1/manage/services/1/variations/hero-headline";
    // The seeded variation is running; pause it and generate some data first.
    let req = Request::post("/api/v1/resolve")
        .header(header::AUTHORIZATION, "Bearer vk_test_key_123")
        .body(Body::from(json!({ "unitId": "someone" }).to_string()))
        .unwrap();
    send(&h.app, req).await;
    call(
        &h.app,
        &t,
        "POST",
        &format!("{path}/status"),
        Some(json!({ "status": "paused" })),
    )
    .await;
    let (_, v) = call(&h.app, &t, "GET", path, None).await;
    // Resolve's impressions are written in the background.
    h.writer.flush(&h.db).await.unwrap();
    let with_data: Vec<String> = {
        let ids: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT variant_id FROM events")
            .fetch_all(&h.db)
            .await
            .unwrap();
        let variants = db::list_variants(&h.db, 1).await.unwrap();
        variants
            .into_iter()
            .filter(|x| ids.contains(&x.id))
            .map(|x| x.key)
            .collect()
    };
    let keep: Vec<Value> = v["variants"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| !with_data.contains(&x["key"].as_str().unwrap().to_owned()))
        .map(|x| json!({ "key": x["key"] }))
        .collect();
    let (status, err) = call(&h.app, &t, "PUT", path, Some(json!({ "variants": keep }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("has collected data"),
        "{err}"
    );
}

async fn mcp(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, text) = send(app, req).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn mcp_server() {
    let h = harness().await;
    let t = token(&h, &["read", "write"]).await;

    let req = Request::post("/mcp").body(Body::from("{}")).unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::UNAUTHORIZED);

    let (status, init) = mcp(&h.app, &t, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "variant");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("Ask the user before")
    );

    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {t}"))
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::ACCEPTED);

    let (_, list) = mcp(
        &h.app,
        &t,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"upsert_variation")
            && names.contains(&"get_results")
            && names.contains(&"generate_types"),
        "{names:?}"
    );

    let (_, created) = mcp(&h.app, &t, json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "upsert_variation",
        "arguments": {
            "service": "acme/web/storefront", "key": "free-shipping",
            "description": "Showing free shipping up front raises purchases.", "primaryGoal": "purchase",
            "fields": [{ "key": "banner", "type": "string" }],
            "variants": [{ "key": "control" }, { "key": "banner", "payload": { "banner": "Free shipping over 500 kr" } }]
        } } })).await;
    let result = &created["result"];
    assert_eq!(result["isError"], false, "{created}");
    assert_eq!(
        result["structuredContent"]["variants"][1]["payload"]["banner"],
        "Free shipping over 500 kr"
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"key\": \"free-shipping\"")
    );

    // Tool errors are results the agent can read, not protocol errors.
    let (_, denied) = mcp(&h.app, &t, json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
        "name": "set_variation_status", "arguments": { "service": 1, "key": "free-shipping", "status": "running" } } })).await;
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("“launch” scope"),
        "{denied}"
    );

    let (_, types) = mcp(
        &h.app,
        &t,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
        "name": "generate_types", "arguments": { "service": "acme/web/storefront" } } }),
    )
    .await;
    assert!(
        types["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"free-shipping\": {"),
        "{types}"
    );

    let (_, unknown) = mcp(
        &h.app,
        &t,
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "nope" } }),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32602);
    let (_, unknown) = mcp(
        &h.app,
        &t,
        json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/list" }),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);

    // Pages on other sites cannot drive it from a browser.
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {t}"))
        .header(header::HOST, "localhost:8080")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 8, "method": "ping" }).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&h.app, req).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn dashboard_creates_tokens_and_shows_agent_activity() {
    let h = harness().await;
    let req = Request::post("/dash/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(
            "email=admin%40example.com&password=correct+horse",
        ))
        .unwrap();
    let res = h.app.clone().oneshot(req).await.unwrap();
    let cookie = res.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let req = Request::post("/dash/tokens")
        .header(header::COOKIE, &cookie)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("name=claude-code&write=1"))
        .unwrap();
    let (status, html) = send(&h.app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("mcp add <span class=\"tok-kw\">--transport</span> http variant http://localhost:8080/mcp"), "{html}");
    let start = html.find("vpat_").unwrap();
    let t: String = html[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();

    let (status, _) = call(
        &h.app,
        &t,
        "PUT",
        "/api/v1/manage/services/1/variations/agent-made",
        Some(json!({ "name": "Agent made" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id: i64 = sqlx::query_scalar("SELECT id FROM variations WHERE key = 'agent-made'")
        .fetch_one(&h.db)
        .await
        .unwrap();
    let req = Request::get(format!("/dash/variations/{id}"))
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let (_, page) = send(&h.app, req).await;
    assert!(page.contains("created by claude-code"), "badge");
    assert!(
        page.contains("Agent activity") && page.contains("Created variation agent-made"),
        "activity"
    );

    let req = Request::get("/dash/tokens")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let (_, page) = send(&h.app, req).await;
    assert!(page.contains("claude-code") && page.contains("Recent activity"));
}

#[tokio::test]
async fn generated_types_match_the_reference_shop() {
    // The shop's committed file was written by the TypeScript CLI from the demo seed.
    let h = harness().await;
    let t = token(&h, &["read"]).await;
    let req = Request::get("/api/v1/manage/services/acme%2Fweb%2Fstorefront/types")
        .header(header::AUTHORIZATION, format!("Bearer {t}"))
        .body(Body::empty())
        .unwrap();
    let (status, code) = send(&h.app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        code,
        include_str!("../../examples/nextjs-shop/lib/variant-types.ts")
    );
}
