//! Members and roles (issue #7): every role against every dashboard route and
//! management API operation, plus member management, invites and the migration.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use variant_server::access::Level;
use variant_server::engine::Status;
use variant_server::{AppState, app, db, funnels, journeys};

// ---------------------------------------------------------------------------
// Fixture: organization acme with teams t1 and t2. t1 has service s with a
// draft variation (d) and a running one (r); t2 has service s2.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    InstanceAdmin,
    Owner,
    OrgAdmin,
    /// Organization member without a team role.
    Member,
    Maintainer,
    Editor,
    Viewer,
    /// Viewer in the other team (t2) only.
    OtherTeam,
    /// No membership at all.
    Outsider,
}

const ROLES: [Role; 9] = [
    Role::InstanceAdmin,
    Role::Owner,
    Role::OrgAdmin,
    Role::Member,
    Role::Maintainer,
    Role::Editor,
    Role::Viewer,
    Role::OtherTeam,
    Role::Outsider,
];

impl Role {
    fn email(self) -> String {
        format!("{self:?}@example.com").to_lowercase()
    }

    /// Level in organization acme (None: cannot see it).
    fn org_level(self) -> Option<Level> {
        match self {
            Role::InstanceAdmin | Role::Owner => Some(Level::Owner),
            Role::OrgAdmin => Some(Level::Admin),
            Role::Member | Role::Maintainer | Role::Editor | Role::Viewer | Role::OtherTeam => {
                Some(Level::View)
            }
            Role::Outsider => None,
        }
    }

    /// Level in team t1 (None: cannot see it).
    fn team_level(self) -> Option<Level> {
        match self {
            Role::InstanceAdmin | Role::Owner => Some(Level::Owner),
            Role::OrgAdmin => Some(Level::Admin),
            Role::Maintainer => Some(Level::Maintain),
            Role::Editor => Some(Level::Edit),
            Role::Viewer => Some(Level::View),
            Role::Member | Role::OtherTeam | Role::Outsider => None,
        }
    }
}

struct Fixture {
    app: Router,
    db: db::Db,
    org: i64,
    t1: i64,
    t2: i64,
    s: i64,
    d: i64,
    r: i64,
    /// A funnel of s.
    fu: i64,
    users: Vec<(Role, i64)>,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stored password hashes never verify here: these tests sign in with sessions.
const NO_PASSWORD: &str = "!";

async fn fixture() -> Fixture {
    let dir = std::env::temp_dir().join(format!("variant-roles-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("t.db").display()))
        .await
        .unwrap();
    // The first user of an installation is its instance admin.
    let mut users = Vec::new();
    for role in ROLES {
        db::upsert_user(&pool, &role.email(), NO_PASSWORD)
            .await
            .unwrap();
        let id = db::find_user_by_email(&pool, &role.email())
            .await
            .unwrap()
            .unwrap()
            .id;
        users.push((role, id));
    }
    let org = db::create_org(&pool, "Acme", "acme").await.unwrap();
    let t1 = db::create_team(&pool, org, "Team one", "t1").await.unwrap();
    let t2 = db::create_team(&pool, org, "Team two", "t2").await.unwrap();
    let s = db::create_service(&pool, t1, "Shop", "s", "")
        .await
        .unwrap();
    db::create_service(&pool, t2, "Other", "s2", "")
        .await
        .unwrap();
    let d = db::create_variation(&pool, s, "d", "Draft one", "")
        .await
        .unwrap();
    let r = db::create_variation(&pool, s, "r", "Running one", "")
        .await
        .unwrap();
    db::set_variation_status(&pool, r, Status::Running, None)
        .await
        .unwrap();
    for route in ["/", "/checkout"] {
        let spec: journeys::EntrySpec =
            serde_json::from_value(json!({ "kind": "route", "name": route })).unwrap();
        journeys::declare(&pool, s, &spec).await.unwrap();
    }
    let funnel: funnels::FunnelSpec = serde_json::from_value(json!({
        "name": "Checkout",
        "steps": [{ "kind": "navigation", "name": "/" }, { "kind": "navigation", "name": "/checkout" }]
    }))
    .unwrap();
    let fu = funnels::upsert(&pool, s, "f", &funnel).await.unwrap();
    let id = |role: Role| users.iter().find(|(r, _)| *r == role).unwrap().1;
    db::set_org_member(&pool, org, id(Role::Owner), "owner")
        .await
        .unwrap();
    db::set_org_member(&pool, org, id(Role::OrgAdmin), "admin")
        .await
        .unwrap();
    db::set_org_member(&pool, org, id(Role::Member), "member")
        .await
        .unwrap();
    db::set_team_member(&pool, org, t1, id(Role::Maintainer), "maintainer")
        .await
        .unwrap();
    db::set_team_member(&pool, org, t1, id(Role::Editor), "editor")
        .await
        .unwrap();
    db::set_team_member(&pool, org, t1, id(Role::Viewer), "viewer")
        .await
        .unwrap();
    db::set_team_member(&pool, org, t2, id(Role::OtherTeam), "viewer")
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
    Fixture {
        app: app(state),
        db: pool,
        org,
        t1,
        t2,
        s,
        d,
        r,
        fu,
        users,
        _dir: TempDir(dir),
    }
}

impl Fixture {
    fn user(&self, role: Role) -> i64 {
        self.users.iter().find(|(r, _)| *r == role).unwrap().1
    }

    async fn cookie(&self, role: Role) -> String {
        let token = db::create_session(
            &self.db,
            self.user(role),
            std::time::Duration::from_secs(600),
        )
        .await
        .unwrap();
        format!("variant_session={token}")
    }

    async fn token(&self, role: Role) -> String {
        db::create_access_token(
            &self.db,
            self.user(role),
            "agent",
            &["read", "write", "launch"],
        )
        .await
        .unwrap()
    }
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

/// A dashboard request as htmx sends it.
fn dash(method: &str, path: &str, form: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap()
}

fn api(method: &str, path: &str, body: Option<Value>, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap()
}

// ---------------------------------------------------------------------------
// The matrix

/// What a request needs.
#[derive(Debug, Clone, Copy)]
enum Need {
    SignedIn,
    InstanceAdmin,
    Org(Level),
    Team(Level),
}

#[derive(Debug, PartialEq, Eq)]
enum Expect {
    Allowed,
    /// Cannot see it: not found.
    Hidden,
    /// Can see it, but may not do this.
    Forbidden,
}

fn expect(role: Role, need: Need) -> Expect {
    let have = match need {
        Need::SignedIn => return Expect::Allowed,
        Need::InstanceAdmin => {
            return if role == Role::InstanceAdmin {
                Expect::Allowed
            } else {
                Expect::Forbidden
            };
        }
        Need::Org(l) => (role.org_level(), l),
        Need::Team(l) => (role.team_level(), l),
    };
    match have {
        (None, _) => Expect::Hidden,
        (Some(have), need) if have >= need => Expect::Allowed,
        _ => Expect::Forbidden,
    }
}

fn outcome(status: StatusCode) -> Expect {
    match status {
        StatusCode::NOT_FOUND => Expect::Hidden,
        StatusCode::FORBIDDEN => Expect::Forbidden,
        s if s.is_server_error() || s == StatusCode::UNAUTHORIZED => {
            panic!("unexpected {s}")
        }
        _ => Expect::Allowed,
    }
}

/// Every dashboard route, in an order where earlier requests do not change
/// what later ones need (deletions last, broadest last).
fn dashboard_requests(f: &Fixture) -> Vec<(&'static str, String, &'static str, Need)> {
    use Level::*;
    let (o, t1, t2, s, d, r, fu) = (f.org, f.t1, f.t2, f.s, f.d, f.r, f.fu);
    const FUNNEL: &str = "name=Second&steps=%2F%0A%2Fcheckout&ordered=1";
    vec![
        ("GET", "/dash".into(), "", Need::SignedIn),
        ("GET", "/dash/tokens".into(), "", Need::SignedIn),
        ("GET", format!("/dash/orgs/{o}"), "", Need::Org(View)),
        ("GET", format!("/dash/teams/{t1}"), "", Need::Team(View)),
        ("GET", format!("/dash/services/{s}"), "", Need::Team(View)),
        ("GET", format!("/dash/variations/{d}"), "", Need::Team(View)),
        (
            "GET",
            format!("/dash/services/{s}/journeys"),
            "",
            Need::Team(View),
        ),
        (
            "GET",
            format!("/dash/services/{s}/funnels/{fu}?by=device"),
            "",
            Need::Team(View),
        ),
        (
            "GET",
            format!("/dash/services/{s}/journeys/paths?from=%2Fcheckout&direction=previous"),
            "",
            Need::Team(View),
        ),
        (
            "POST",
            format!("/dash/services/{s}/funnels"),
            FUNNEL,
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/services/{s}/funnels/{fu}"),
            "name=Checkout&key=f&steps=%2F%0A%2Fcheckout",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/services/{s}/journeys/settings"),
            "min_group=20&utm_extended=1",
            Need::Team(Maintain),
        ),
        (
            "DELETE",
            format!("/dash/services/{s}/funnels/{fu}"),
            "",
            Need::Team(Edit),
        ),
        (
            "GET",
            format!("/dash/variations/{r}/stats"),
            "",
            Need::Team(View),
        ),
        // Editing a draft needs an editor, a variation that has run a maintainer.
        (
            "POST",
            format!("/dash/variations/{d}/targeting"),
            "traffic_percent=50",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{r}/targeting"),
            "traffic_percent=50",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/conditions"),
            "attribute=unitId&op=eq&value=x",
            Need::Team(Edit),
        ),
        (
            "DELETE",
            format!("/dash/variations/{d}/conditions/0"),
            "",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/overrides"),
            "attribute=unitId&value=qa&variant_id=0",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/variants"),
            "key=extra&name=Extra",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{r}/variants"),
            "key=extra&name=Extra",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/schema/fields"),
            "key=title&type=string",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/schema/infer"),
            "",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{d}/status"),
            "status=details&name=Renamed",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/variations/{r}/status"),
            "status=details&name=Renamed",
            Need::Team(Maintain),
        ),
        // Status changes need a maintainer, even on a draft.
        (
            "POST",
            format!("/dash/variations/{r}/status"),
            "status=paused",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/variations/{r}/reset"),
            "",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/services/{s}/variations"),
            "name=Created",
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("/dash/services/{s}/params"),
            "key=plan&kind=string",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/services/{s}/keys"),
            "name=k",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/teams/{t1}/services"),
            "name=Another",
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("/dash/teams/{t1}/members"),
            "email=new%40example.com&role=viewer",
            Need::Team(Admin),
        ),
        (
            "POST",
            format!("/dash/orgs/{o}/teams"),
            "name=Three",
            Need::Org(Admin),
        ),
        (
            "POST",
            format!("/dash/orgs/{o}/members"),
            "email=other%40example.com&role=member",
            Need::Org(Admin),
        ),
        (
            "POST",
            "/dash/orgs".into(),
            "name=Globex",
            Need::InstanceAdmin,
        ),
        (
            "POST",
            format!("/dash/variations/{d}/status"),
            "status=running",
            Need::Team(Maintain),
        ),
        (
            "DELETE",
            format!("/dash/variations/{d}"),
            "",
            Need::Team(Edit),
        ),
        (
            "DELETE",
            format!("/dash/teams/{t1}/services/{s}"),
            "",
            Need::Team(Maintain),
        ),
        (
            "DELETE",
            format!("/dash/orgs/{o}/teams/{t2}"),
            "",
            Need::Org(Admin),
        ),
        ("DELETE", format!("/dash/orgs/{o}"), "", Need::Org(Owner)),
    ]
}

#[tokio::test]
async fn every_dashboard_route_enforces_the_roles() {
    for role in ROLES {
        // A fresh fixture per role: allowed requests change things.
        let f = fixture().await;
        let cookie = f.cookie(role).await;
        for (method, path, form, need) in dashboard_requests(&f) {
            let (status, _, body) = send(&f.app, dash(method, &path, form, &cookie)).await;
            let got = std::panic::catch_unwind(|| outcome(status))
                .unwrap_or_else(|_| panic!("{role:?} {method} {path}: {status}\n{body}"));
            assert_eq!(
                got,
                expect(role, need),
                "{role:?} {method} {path} ({need:?}): {status}"
            );
        }
    }
}

fn api_requests(f: &Fixture) -> Vec<(&'static str, String, Option<Value>, Need)> {
    use Level::*;
    let s = f.s;
    let base = format!("/api/v1/manage/services/{s}");
    vec![
        ("GET", base.clone(), None, Need::Team(View)),
        (
            "GET",
            format!("{base}/variations/d"),
            None,
            Need::Team(View),
        ),
        (
            "GET",
            format!("{base}/variations/r/results"),
            None,
            Need::Team(View),
        ),
        ("GET", format!("{base}/types"), None, Need::Team(View)),
        ("GET", format!("{base}/activity"), None, Need::Team(View)),
        (
            "GET",
            format!("{base}/journeys/catalog"),
            None,
            Need::Team(View),
        ),
        (
            "GET",
            format!("{base}/journeys/overview?days=7"),
            None,
            Need::Team(View),
        ),
        ("GET", format!("{base}/funnels"), None, Need::Team(View)),
        (
            "GET",
            format!("{base}/journeys/paths?from=%2F"),
            None,
            Need::Team(View),
        ),
        (
            "GET",
            format!("{base}/funnels/f/results?by=variation:r"),
            None,
            Need::Team(View),
        ),
        (
            "PUT",
            format!("{base}/funnels/second"),
            Some(json!({ "name": "Second", "steps": [
                { "kind": "navigation", "name": "/checkout" }, { "kind": "navigation", "name": "/" }
            ] })),
            Need::Team(Edit),
        ),
        (
            "DELETE",
            format!("{base}/funnels/f"),
            None,
            Need::Team(Edit),
        ),
        (
            "POST",
            format!("{base}/journeys/catalog"),
            Some(json!({ "entries": [{ "kind": "interaction", "name": "buy_click" }] })),
            Need::Team(Maintain),
        ),
        (
            "PUT",
            format!("{base}/journeys/settings"),
            Some(json!({ "minGroupSize": 20 })),
            Need::Team(Maintain),
        ),
        (
            "PUT",
            format!("{base}/variations/d"),
            Some(json!({ "name": "D2" })),
            Need::Team(Edit),
        ),
        (
            "PUT",
            format!("{base}/variations/new-one"),
            Some(json!({ "name": "New" })),
            Need::Team(Edit),
        ),
        (
            "PUT",
            format!("{base}/variations/r"),
            Some(json!({ "name": "R2" })),
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("{base}/variations/r/status"),
            Some(json!({ "status": "paused" })),
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("{base}/context-parameters"),
            Some(json!({ "key": "plan", "type": "string" })),
            Need::Team(Maintain),
        ),
        (
            "POST",
            format!("{base}/api-keys"),
            Some(json!({})),
            Need::Team(Maintain),
        ),
        (
            "POST",
            "/api/v1/manage/services".into(),
            Some(json!({ "team": "acme/t1", "name": "Svc two" })),
            Need::Team(Maintain),
        ),
        (
            "POST",
            "/api/v1/manage/teams".into(),
            Some(json!({ "organization": "acme", "name": "Team three" })),
            Need::Org(Admin),
        ),
        (
            "POST",
            "/api/v1/manage/organizations".into(),
            Some(json!({ "name": "Globex" })),
            Need::InstanceAdmin,
        ),
    ]
}

#[tokio::test]
async fn every_api_operation_enforces_the_roles() {
    for role in ROLES {
        let f = fixture().await;
        let token = f.token(role).await;
        for (method, path, body, need) in api_requests(&f) {
            let (status, _, text) = send(&f.app, api(method, &path, body, &token)).await;
            let got = std::panic::catch_unwind(|| outcome(status))
                .unwrap_or_else(|_| panic!("{role:?} {method} {path}: {status}\n{text}"));
            assert_eq!(
                got,
                expect(role, need),
                "{role:?} {method} {path} ({need:?}): {status} {text}"
            );
            if got == Expect::Forbidden && !matches!(need, Need::InstanceAdmin) {
                assert!(text.contains("role"), "a refusal names the role: {text}");
            }
        }
    }
}

#[tokio::test]
async fn tokens_are_limited_by_scopes_and_roles() {
    let f = fixture().await;
    let path = format!("/api/v1/manage/services/{}/variations/r/status", f.s);
    let body = || Some(json!({ "status": "paused" }));
    // A launch-scoped token of an editor still cannot launch.
    let token = f.token(Role::Editor).await;
    let (status, _, text) = send(&f.app, api("POST", &path, body(), &token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        text.contains("maintainer role in team acme/t1") && text.contains("you are an editor"),
        "{text}"
    );
    // A maintainer's token without the launch scope cannot either.
    let read_only =
        db::create_access_token(&f.db, f.user(Role::Maintainer), "ro", &["read", "write"])
            .await
            .unwrap();
    let (status, _, text) = send(&f.app, api("POST", &path, body(), &read_only)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(text.contains("“launch” scope"), "{text}");
    // Both together can.
    let token = f.token(Role::Maintainer).await;
    assert_eq!(
        send(&f.app, api("POST", &path, body(), &token)).await.0,
        StatusCode::OK
    );

    // MCP tools go through the same checks.
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {}", f.token(Role::Viewer).await))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "upsert_variation", "arguments": { "service": f.s, "key": "d", "name": "Nope" } } })
            .to_string(),
        ))
        .unwrap();
    let (_, _, text) = send(&f.app, req).await;
    let reply: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text.contains("editor role"), "{text}");
}

// ---------------------------------------------------------------------------
// Listings show only what the user can see

async fn api_listing(f: &Fixture, role: Role) -> Vec<String> {
    let (_, _, text) = send(
        &f.app,
        api("GET", "/api/v1/manage/services", None, &f.token(role).await),
    )
    .await;
    let v: Value = serde_json::from_str(&text).unwrap();
    let mut paths = Vec::new();
    for org in v["organizations"].as_array().unwrap() {
        paths.push(org["slug"].as_str().unwrap().to_owned());
        for team in org["teams"].as_array().unwrap() {
            paths.push(team["path"].as_str().unwrap().to_owned());
        }
    }
    paths
}

#[tokio::test]
async fn listings_show_only_what_the_user_can_see() {
    let f = fixture().await;
    assert_eq!(
        api_listing(&f, Role::Owner).await,
        ["acme", "acme/t1", "acme/t2"]
    );
    assert_eq!(api_listing(&f, Role::Viewer).await, ["acme", "acme/t1"]);
    assert_eq!(api_listing(&f, Role::OtherTeam).await, ["acme", "acme/t2"]);
    assert_eq!(api_listing(&f, Role::Member).await, ["acme"]);
    assert!(api_listing(&f, Role::Outsider).await.is_empty());

    // Looking up a hidden service by path answers as if it did not exist.
    let (status, _, _) = send(
        &f.app,
        api(
            "GET",
            "/api/v1/manage/services/acme%2Ft2%2Fs2",
            None,
            &f.token(Role::Viewer).await,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The dashboard: the organization page lists only the viewer's team, and
    // offers no team management.
    let cookie = f.cookie(Role::Viewer).await;
    let (_, _, page) = send(
        &f.app,
        dash("GET", &format!("/dash/orgs/{}", f.org), "", &cookie),
    )
    .await;
    assert!(
        page.contains("Team one") && !page.contains("Team two"),
        "{page}"
    );
    assert!(!page.contains("Team name"), "no create form");
    // The service page offers no edits to a viewer.
    let (_, _, page) = send(
        &f.app,
        dash("GET", &format!("/dash/services/{}", f.s), "", &cookie),
    )
    .await;
    assert!(!page.contains("Create variation") && !page.contains("Create key"));
    // The variation page is read-only.
    let (_, _, page) = send(
        &f.app,
        dash("GET", &format!("/dash/variations/{}", f.d), "", &cookie),
    )
    .await;
    assert!(
        page.contains("<fieldset class=\"plain\" disabled"),
        "read-only fieldset"
    );
    assert!(!page.contains("Start experiment") && !page.contains("Reset collected data"));
    // An editor may edit the draft, but not start it.
    let cookie = f.cookie(Role::Editor).await;
    let (_, _, page) = send(
        &f.app,
        dash("GET", &format!("/dash/variations/{}", f.d), "", &cookie),
    )
    .await;
    assert!(!page.contains("disabled>") || page.contains("<fieldset class=\"plain\">"));
    assert!(page.contains("Edit details") && !page.contains("Start experiment"));

    // Someone without memberships sees an empty start page that says so.
    let cookie = f.cookie(Role::Outsider).await;
    let (status, _, page) = send(&f.app, dash("GET", "/dash", "", &cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("not a member of any organization") && !page.contains("Acme"));
}

// ---------------------------------------------------------------------------
// Managing members

async fn org_role(f: &Fixture, role: Role) -> Option<String> {
    db::org_role(&f.db, f.org, f.user(role)).await.unwrap()
}

#[tokio::test]
async fn the_last_owner_stays() {
    let f = fixture().await;
    let cookie = f.cookie(Role::Owner).await;
    let me = f.user(Role::Owner);
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members/{me}", f.org),
            "role=admin",
            &cookie,
        ),
    )
    .await;
    assert!(body.contains("always has an owner"), "{body}");
    let (_, _, body) = send(
        &f.app,
        dash(
            "DELETE",
            &format!("/dash/orgs/{}/members/{me}", f.org),
            "",
            &cookie,
        ),
    )
    .await;
    assert!(body.contains("always has an owner"), "{body}");
    assert_eq!(org_role(&f, Role::Owner).await.as_deref(), Some("owner"));

    // With a second owner, the first can step down.
    let admin = f.user(Role::OrgAdmin);
    send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members/{admin}", f.org),
            "role=owner",
            &cookie,
        ),
    )
    .await;
    assert_eq!(org_role(&f, Role::OrgAdmin).await.as_deref(), Some("owner"));
    send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members/{me}", f.org),
            "role=admin",
            &cookie,
        ),
    )
    .await;
    assert_eq!(org_role(&f, Role::Owner).await.as_deref(), Some("admin"));
}

#[tokio::test]
async fn admins_manage_members_but_not_owners() {
    let f = fixture().await;
    let cookie = f.cookie(Role::OrgAdmin).await;
    let member = f.user(Role::Member);
    let owner = f.user(Role::Owner);
    // Promote a member to admin: fine. To owner: refused.
    send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members/{member}", f.org),
            "role=admin",
            &cookie,
        ),
    )
    .await;
    assert_eq!(org_role(&f, Role::Member).await.as_deref(), Some("admin"));
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members/{member}", f.org),
            "role=owner",
            &cookie,
        ),
    )
    .await;
    assert!(body.contains("Only owners"), "{body}");
    assert_eq!(org_role(&f, Role::Member).await.as_deref(), Some("admin"));
    // Owners cannot be removed by an admin.
    let (_, _, body) = send(
        &f.app,
        dash(
            "DELETE",
            &format!("/dash/orgs/{}/members/{owner}", f.org),
            "",
            &cookie,
        ),
    )
    .await;
    assert!(body.contains("Only owners"), "{body}");
    assert_eq!(org_role(&f, Role::Owner).await.as_deref(), Some("owner"));

    // Team roles: change and remove.
    let editor = f.user(Role::Editor);
    send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/teams/{}/members/{editor}", f.t1),
            "role=maintainer",
            &cookie,
        ),
    )
    .await;
    let roles = db::team_members(&f.db, f.t1).await.unwrap();
    assert!(
        roles
            .iter()
            .any(|m| m.user_id == editor && m.role == "maintainer")
    );
    send(
        &f.app,
        dash(
            "DELETE",
            &format!("/dash/teams/{}/members/{editor}", f.t1),
            "",
            &cookie,
        ),
    )
    .await;
    let roles = db::team_members(&f.db, f.t1).await.unwrap();
    assert!(!roles.iter().any(|m| m.user_id == editor));

    // Removing someone from the organization removes them from its teams too.
    let viewer = f.user(Role::Viewer);
    db::set_org_member(&f.db, f.org, viewer, "member")
        .await
        .unwrap();
    send(
        &f.app,
        dash(
            "DELETE",
            &format!("/dash/orgs/{}/members/{viewer}", f.org),
            "",
            &cookie,
        ),
    )
    .await;
    assert!(org_role(&f, Role::Viewer).await.is_none());
    let roles = db::team_members(&f.db, f.t1).await.unwrap();
    assert!(!roles.iter().any(|m| m.user_id == viewer));

    // Every change is in the organization's audit log.
    let log = db::list_audit(&f.db, db::AuditScope::Organization(f.org), 50)
        .await
        .unwrap();
    let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
    assert!(
        actions.contains(&"member.role") && actions.contains(&"member.remove"),
        "{actions:?}"
    );
    assert!(log.iter().all(|e| e.token_name == "dashboard"));
    let (_, _, page) = send(
        &f.app,
        dash("GET", &format!("/dash/orgs/{}", f.org), "", &cookie),
    )
    .await;
    assert!(
        page.contains("Membership changes") && page.contains("from editor to maintainer"),
        "{page}"
    );
}

#[tokio::test]
async fn adding_an_existing_user_gives_the_role_at_once() {
    let f = fixture().await;
    let cookie = f.cookie(Role::OrgAdmin).await;
    let form = format!(
        "email={}&role=editor",
        Role::Outsider.email().replace('@', "%40")
    );
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/teams/{}/members", f.t1),
            &form,
            &cookie,
        ),
    )
    .await;
    assert!(
        !body.contains("/dash/invite/"),
        "no invite for an existing user"
    );
    // They are now an organization member and a team editor.
    assert_eq!(
        org_role(&f, Role::Outsider).await.as_deref(),
        Some("member")
    );
    let cookie = f.cookie(Role::Outsider).await;
    let (status, _, _) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/variations/{}/targeting", f.d),
            "traffic_percent=40",
            &cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

fn invite_token(body: &str) -> String {
    let start = body.find("/dash/invite/").expect("an invite link") + "/dash/invite/".len();
    body[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

#[tokio::test]
async fn invites_by_link_and_password() {
    let f = fixture().await;
    let cookie = f.cookie(Role::OrgAdmin).await;
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/teams/{}/members", f.t1),
            "email=newbie%40example.com&role=editor",
            &cookie,
        ),
    )
    .await;
    let token = invite_token(&body);
    assert!(body.contains("Pending invites") && body.contains("newbie@example.com"));

    // The link asks them to choose a password.
    let (status, _, page) = send(
        &f.app,
        Request::get(format!("/dash/invite/{token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("Join team Team one of Acme") && page.contains("Choose a password"),
        "{page}"
    );
    let accept = |form: &str| {
        Request::post(format!("/dash/invite/{token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap()
    };
    let (_, _, page) = send(&f.app, accept("password=longenough&confirm=different")).await;
    assert!(page.contains("differ"));
    let (status, headers, _) = send(&f.app, accept("password=longenough&confirm=longenough")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let (status, _, _) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/variations/{}/targeting", f.d),
            "traffic_percent=40",
            &cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "editor in t1 now");

    // The link works once.
    let (_, _, page) = send(
        &f.app,
        Request::get(format!("/dash/invite/{token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(page.contains("not valid"));
    let log = db::list_audit(&f.db, db::AuditScope::Organization(f.org), 50)
        .await
        .unwrap();
    let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
    assert!(
        actions.contains(&"invite.create") && actions.contains(&"invite.accept"),
        "{actions:?}"
    );
}

#[tokio::test]
async fn invites_apply_when_the_email_signs_in() {
    // Without opening the link: e.g. a user created later by `variant create-user`
    // or Cloudflare Access (see tests/cf_access.rs for Access itself).
    let f = fixture().await;
    let cookie = f.cookie(Role::Owner).await;
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members", f.org),
            "email=sso%40example.com&role=admin",
            &cookie,
        ),
    )
    .await;
    assert!(
        body.contains("sso@example.com") && body.contains("is applied when they first sign in")
    );

    // Their user appears later, with no rights of its own…
    db::upsert_user(&f.db, "sso@example.com", NO_PASSWORD)
        .await
        .unwrap();
    let user = db::find_user_by_email(&f.db, "sso@example.com")
        .await
        .unwrap()
        .unwrap();
    let m = db::memberships(&f.db, user.id).await.unwrap();
    assert!(!m.is_admin && m.orgs.is_empty() && m.teams.is_empty());
    // …and their first request applies the invite.
    let token = db::create_session(&f.db, user.id, std::time::Duration::from_secs(60))
        .await
        .unwrap();
    let (status, _, _) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/teams", f.org),
            "name=Four",
            &format!("variant_session={token}"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        db::org_role(&f.db, f.org, user.id)
            .await
            .unwrap()
            .as_deref(),
        Some("admin")
    );
}

#[tokio::test]
async fn revoked_and_owner_invites() {
    let f = fixture().await;
    let admin = f.cookie(Role::OrgAdmin).await;
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members", f.org),
            "email=boss%40example.com&role=owner",
            &admin,
        ),
    )
    .await;
    assert!(body.contains("Only owners can invite owners"), "{body}");
    let (_, _, body) = send(
        &f.app,
        dash(
            "POST",
            &format!("/dash/orgs/{}/members", f.org),
            "email=later%40example.com&role=member",
            &admin,
        ),
    )
    .await;
    let token = invite_token(&body);
    let invite = db::list_invites(&f.db, f.org, None).await.unwrap()[0].id;
    send(
        &f.app,
        dash(
            "DELETE",
            &format!("/dash/orgs/{}/invites/{invite}", f.org),
            "",
            &admin,
        ),
    )
    .await;
    assert!(
        db::list_invites(&f.db, f.org, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db::invite_by_token(&f.db, &token).await.unwrap().is_none());
}

// ---------------------------------------------------------------------------
// The migration keeps existing installations working

#[tokio::test]
async fn existing_users_keep_full_access_after_the_migration() {
    let dir = std::env::temp_dir().join(format!("variant-migrate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}", dir.join("t.db").display());
    // A database from before roles: migrations up to 0004, with users and organizations.
    {
        use sqlx::sqlite::SqliteConnectOptions;
        use std::str::FromStr;
        let pool = sqlx::SqlitePool::connect_with(
            SqliteConnectOptions::from_str(&url)
                .unwrap()
                .create_if_missing(true),
        )
        .await
        .unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations = old
            .migrations
            .iter()
            .filter(|m| m.version < 5)
            .cloned()
            .collect();
        old.run(&pool).await.unwrap();
        for (email, at) in [("first@example.com", 1), ("second@example.com", 2)] {
            sqlx::query(
                "INSERT INTO users (email, password_hash, created_at) VALUES (?1, '!', ?2)",
            )
            .bind(email)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        for slug in ["one", "two"] {
            sqlx::query("INSERT INTO organizations (name, slug, created_at) VALUES (?1, ?1, 0)")
                .bind(slug)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }
    let pool = db::connect(&url).await.unwrap();
    for email in ["first@example.com", "second@example.com"] {
        let user = db::find_user_by_email(&pool, email).await.unwrap().unwrap();
        let m = db::memberships(&pool, user.id).await.unwrap();
        assert_eq!(m.orgs.len(), 2, "{email} owns both organizations");
        assert!(m.orgs.iter().all(|(_, role)| role == "owner"));
        assert_eq!(
            m.is_admin,
            email == "first@example.com",
            "the first user runs the server"
        );
    }
    pool.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
