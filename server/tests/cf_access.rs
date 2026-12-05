//! Dashboard sign-in through Cloudflare Access, against a fake Access team
//! that serves the public half of tests/fixtures/cf-access-test-key.pem.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::json;
use tower::ServiceExt;
use variant_server::web::cf_access::{CfAccess, CfAccessConfig};
use variant_server::{AppState, app, db, seed, web};

const AUD: &str = "test-application-aud-tag";
const USER: &str = "owner@example.com";
const PASSWORD: &str = "owner-password-1";

struct Harness {
    app: Router,
    db: db::Db,
    team_url: String,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Options {
    create_users: bool,
    password_login: bool,
    /// Serve keys from a team that does not answer.
    keys_down: bool,
}

const DEFAULTS: Options = Options {
    create_users: false,
    password_login: true,
    keys_down: false,
};

async fn harness(o: Options) -> Harness {
    let dir = std::env::temp_dir().join(format!("variant-cf-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.join("test.db").display()))
        .await
        .unwrap();
    seed::seed_demo(&pool, None).await.unwrap();
    db::upsert_user(&pool, USER, &web::auth::hash_password(PASSWORD).unwrap())
        .await
        .unwrap();

    // The fake Access team: /cdn-cgi/access/certs serves the test key set.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let team_url = format!("http://{}", listener.local_addr().unwrap());
    if o.keys_down {
        drop(listener);
    } else {
        let certs = Router::new().route(
            "/cdn-cgi/access/certs",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    include_str!("fixtures/cf-access-test-jwks.json"),
                )
            }),
        );
        tokio::spawn(async move { axum::serve(listener, certs).await.unwrap() });
    }

    let state = AppState {
        db: pool.clone(),
        secure_cookies: false,
        public_url: "http://localhost:8080".into(),
        edge_secret: None,
        cf_access: Some(
            CfAccess::new(CfAccessConfig::new(&team_url, AUD, o.create_users)).unwrap(),
        ),
        password_login: o.password_login,
        configs: Default::default(),
        writer: Default::default(),
        journeys: Default::default(),
    };
    Harness {
        app: app(state),
        db: pool,
        team_url,
        _dir: TempDir(dir),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A token like the ones Access issues; `tweak` changes its claims.
fn token(h: &Harness, email: &str, tweak: impl FnOnce(&mut serde_json::Value)) -> String {
    sign(
        include_bytes!("fixtures/cf-access-test-key.pem"),
        h,
        email,
        tweak,
    )
}

fn sign(
    pem: &[u8],
    h: &Harness,
    email: &str,
    tweak: impl FnOnce(&mut serde_json::Value),
) -> String {
    let mut claims = json!({
        "aud": [AUD],
        "email": email,
        "exp": now() + 3600,
        "iat": now(),
        "iss": h.team_url,
        "sub": "9f2a…",
        "type": "app",
    });
    tweak(&mut claims);
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key-1".into());
    encode(&header, &claims, &EncodingKey::from_rsa_pem(pem).unwrap()).unwrap()
}

async fn send(h: &Harness, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn with_token(method: &str, path: &str, jwt: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("cf-access-jwt-assertion", jwt)
        .header("hx-request", "true")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn a_valid_access_token_signs_the_user_in() {
    let h = harness(DEFAULTS).await;
    let jwt = token(&h, USER, |_| {});
    let (status, _, body) = send(&h, with_token("GET", "/dash", &jwt)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Acme Inc"));

    // The sign-in page sends them straight on.
    let (status, headers, _) = send(&h, with_token("GET", "/dash/login", &jwt)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/dash");

    // Signing out ends the Access session too.
    let (status, headers, _) = send(&h, with_token("POST", "/dash/logout", &jwt)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["hx-redirect"], "/cdn-cgi/access/logout");
}

#[tokio::test]
async fn tokens_that_do_not_verify_are_refused() {
    let h = harness(DEFAULTS).await;
    let bad = [
        (
            "another application",
            token(&h, USER, |c| c["aud"] = json!(["someone-elses-app"])),
        ),
        (
            "another team",
            token(&h, USER, |c| {
                c["iss"] = json!("https://evil.cloudflareaccess.com")
            }),
        ),
        (
            "expired",
            token(&h, USER, |c| c["exp"] = json!(now() - 600)),
        ),
        (
            "no email (service token)",
            token(&h, USER, |c| {
                c.as_object_mut().unwrap().retain(|k, _| k != "email")
            }),
        ),
        (
            "signed with another key",
            sign(
                include_bytes!("fixtures/cf-access-other-key.pem"),
                &h,
                USER,
                |_| {},
            ),
        ),
        ("not a token", "garbage".into()),
    ];
    for (what, jwt) in bad {
        let (status, headers, _) = send(
            &h,
            Request::get("/dash")
                .header("cf-access-jwt-assertion", jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{what}");
        assert_eq!(headers[header::LOCATION], "/dash/login", "{what}");
    }
}

#[tokio::test]
async fn unknown_emails_need_an_account_unless_users_are_created() {
    let h = harness(DEFAULTS).await;
    let jwt = token(&h, "new@example.com", |_| {});
    let (status, _, body) = send(&h, with_token("GET", "/dash", &jwt)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("No Variant account") && body.contains("new@example.com"));
    assert!(
        db::find_user_by_email(&h.db, "new@example.com")
            .await
            .unwrap()
            .is_none()
    );

    let h = harness(Options {
        create_users: true,
        ..DEFAULTS
    })
    .await;
    let jwt = token(&h, "new@example.com", |_| {});
    let (status, _, _) = send(&h, with_token("GET", "/dash", &jwt)).await;
    assert_eq!(status, StatusCode::OK);
    let created = db::find_user_by_email(&h.db, "new@example.com")
        .await
        .unwrap()
        .unwrap();
    // Such users have no password: only Access signs them in.
    assert!(!web::auth::verify_password("", &created.password_hash));
    let (status, _, _) = send(
        &h,
        Request::post("/dash/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(
                "email=new%40example.com&password=%21cloudflare-access",
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn password_sign_in_can_be_turned_off() {
    let login = || {
        Request::post("/dash/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "email={}&password={PASSWORD}",
                USER.replace('@', "%40")
            )))
            .unwrap()
    };
    // On: the password works, and the session is enough.
    let h = harness(DEFAULTS).await;
    let (status, headers, _) = send(&h, login()).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let (status, _, _) = send(
        &h,
        Request::get("/dash")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Off: no password form, the right password is refused, sessions are ignored.
    let h = harness(Options {
        password_login: false,
        ..DEFAULTS
    })
    .await;
    let (_, _, page) = send(&h, Request::get("/dash/login").body(Body::empty()).unwrap()).await;
    assert!(!page.contains("type=\"password\"") && page.contains("Cloudflare Access"));
    let (status, _, _) = send(&h, login()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send(
        &h,
        Request::get("/dash")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // Access still works.
    let (status, _, _) = send(&h, with_token("GET", "/dash", &token(&h, USER, |_| {}))).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn says_so_when_access_keys_cannot_be_fetched() {
    let h = harness(Options {
        keys_down: true,
        ..DEFAULTS
    })
    .await;
    let jwt = token(&h, USER, |_| {});
    let (status, _, body) = send(&h, with_token("GET", "/dash", &jwt)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("cannot reach Cloudflare"));
}

#[tokio::test]
async fn changes_still_need_the_dashboard() {
    // A valid token is not enough for a cross-site form post: HX-Request is still required.
    let h = harness(DEFAULTS).await;
    let jwt = token(&h, USER, |_| {});
    let req = Request::post("/dash/orgs")
        .header("cf-access-jwt-assertion", &jwt)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("name=Evil"))
        .unwrap();
    let (status, _, _) = send(&h, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn access_users_start_without_rights_and_join_by_invite() {
    // Password sign-in off: Access is the only way in, and invites have no password link.
    let h = harness(Options {
        create_users: true,
        password_login: false,
        ..DEFAULTS
    })
    .await;
    // A new Access user has no memberships: an empty start page that says so.
    let newcomer = token(&h, "newcomer@example.com", |_| {});
    let (status, _, page) = send(&h, with_token("GET", "/dash", &newcomer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("not a member of any organization") && !page.contains("Acme Inc"),
        "{page}"
    );
    let user = db::find_user_by_email(&h.db, "newcomer@example.com")
        .await
        .unwrap()
        .unwrap();
    let m = db::memberships(&h.db, user.id).await.unwrap();
    assert!(!m.is_admin && m.orgs.is_empty() && m.teams.is_empty());

    // The instance admin (the first user) invites someone who has never signed in.
    let org = db::list_orgs(&h.db).await.unwrap()[0].id;
    let admin = token(&h, USER, |_| {});
    let req = Request::post(format!("/dash/orgs/{org}/members"))
        .header("cf-access-jwt-assertion", &admin)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("email=invited%40example.com&role=admin"))
        .unwrap();
    let (status, _, body) = send(&h, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("/dash/invite/"), "no password link: {body}");
    assert!(body.contains("Access policy must also let"), "{body}");

    // Their first visit through Access creates their user and applies the invite.
    let invited = token(&h, "invited@example.com", |_| {});
    let (_, _, page) = send(&h, with_token("GET", "/dash", &invited)).await;
    assert!(page.contains("Acme Inc"), "{page}");
    let user = db::find_user_by_email(&h.db, "invited@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db::org_role(&h.db, org, user.id).await.unwrap().as_deref(),
        Some("admin")
    );
}
