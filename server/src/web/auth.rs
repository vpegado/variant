//! Dashboard login, sessions and the auth middleware.

use std::time::Duration;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Form;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite};
use maud::html;
use serde::Deserialize;

use super::cf_access::{AccessError, CfAccess};
use super::{WebError, ui};
use crate::AppState;
use crate::db::{self, User};

const COOKIE: &str = "variant_session";
const SESSION_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 14);

#[derive(Clone)]
pub struct CurrentUser(pub User);

/// How the current user signed in: signing out of Access is different.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SignedInVia {
    Password,
    CloudflareAccess,
}

/// Stored for users created from Cloudflare Access: matches no password,
/// so they can only sign in through Access (until `variant create-user` sets one).
const NO_PASSWORD: &str = "!cloudflare-access";

/// Who Cloudflare Access signed in, if anyone: `Ok(None)` when the request
/// has no valid token.
async fn access_user(
    state: &AppState,
    access: &CfAccess,
    headers: &HeaderMap,
) -> Result<Option<AccessSignIn>, WebError> {
    let email = match access.email(headers).await {
        Ok(email) => email,
        Err(AccessError::Missing) => return Ok(None),
        Err(e @ AccessError::Invalid(_)) => {
            tracing::warn!(error = %e, "ignoring Cloudflare Access token");
            return Ok(None);
        }
        Err(e @ AccessError::Keys(_)) => {
            tracing::error!(error = %e, "cannot verify Cloudflare Access sign-in");
            return Err(WebError::Unavailable(
                "Signing in through Cloudflare Access is unavailable: the server cannot reach Cloudflare to check the sign-in.".into(),
            ));
        }
    };
    if let Some(user) = db::find_user_by_email(&state.db, &email).await? {
        return Ok(Some(AccessSignIn::User(user)));
    }
    if !access.config.create_users {
        return Ok(Some(AccessSignIn::NoAccount(email)));
    }
    db::upsert_user(&state.db, &email, NO_PASSWORD).await?;
    tracing::info!(%email, "created dashboard user from Cloudflare Access");
    Ok(db::find_user_by_email(&state.db, &email)
        .await?
        .map(AccessSignIn::User))
}

enum AccessSignIn {
    User(User),
    /// Access let them in, but there is no Variant user with that email.
    NoAccount(String),
}

fn no_account_page(email: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        ui::page(
            "No access",
            None,
            &[],
            html! {
                section.card.login {
                    h1 { "No Variant account" }
                    p { "Cloudflare signed you in as " strong { (email) } ", but there is no Variant user with that email." }
                    p.muted { "An administrator can add you with " code { "variant create-user --email " (email) } ", or let Cloudflare Access create users with " code { "VARIANT_CF_ACCESS_CREATE_USERS=true" } "." }
                    p { a href="/cdn-cgi/access/logout" { "Sign out of Cloudflare Access" } }
                }
            },
        ),
    )
        .into_response()
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hashing password: {e}"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

fn is_htmx(headers: &HeaderMap) -> bool {
    headers.get("hx-request").is_some_and(|v| v == "true")
}

/// Require a signed-in user. State-changing requests must also come from
/// htmx (custom `HX-Request` header), which a cross-site form cannot send.
pub async fn require_user(
    State(state): State<AppState>,
    jar: CookieJar,
    mut req: Request,
    next: Next,
) -> Result<Response, WebError> {
    let mut user = None;
    let mut via = SignedInVia::Password;
    if let Some(access) = &state.cf_access {
        match access_user(&state, access, req.headers()).await? {
            Some(AccessSignIn::User(u)) => {
                user = Some(u);
                via = SignedInVia::CloudflareAccess;
            }
            Some(AccessSignIn::NoAccount(email)) => return Ok(no_account_page(&email)),
            None => {}
        }
    }
    if user.is_none()
        && state.password_login
        && let Some(c) = jar.get(COOKIE)
    {
        user = db::session_user(&state.db, c.value()).await?;
    }
    let Some(user) = user else {
        return Ok(if is_htmx(req.headers()) {
            ([("HX-Redirect", "/dash/login")], StatusCode::UNAUTHORIZED).into_response()
        } else {
            Redirect::to("/dash/login").into_response()
        });
    };
    if req.method() != Method::GET && !is_htmx(req.headers()) {
        return Ok((
            StatusCode::FORBIDDEN,
            "state-changing requests must be sent by the dashboard",
        )
            .into_response());
    }
    accept_invites(&state, &user).await?;
    let perms = crate::access::Perms::load(&state.db, user.id).await?;
    req.extensions_mut().insert(CurrentUser(user));
    req.extensions_mut().insert(via);
    req.extensions_mut().insert(perms);
    Ok(next.run(req).await)
}

/// Apply pending invites for the user's email: they join where they were
/// invited the first time they sign in, by password or Cloudflare Access.
pub async fn accept_invites(state: &AppState, user: &User) -> Result<(), WebError> {
    for invite in db::accept_invites(&state.db, user).await? {
        let place = match &invite.team_name {
            Some(team) => format!("team {team} of {}", invite.org_name),
            None => invite.org_name.clone(),
        };
        db::audit(
            &state.db,
            db::NewAudit {
                user_id: user.id,
                token_name: db::DASHBOARD,
                action: "invite.accept",
                summary: &format!("{} joined {place} as {} (invited)", user.email, invite.role),
                organization_id: Some(invite.organization_id),
                service_id: None,
                variation_id: None,
            },
        )
        .await?;
        tracing::info!(email = %user.email, %place, role = %invite.role, "invite accepted");
    }
    Ok(())
}

pub async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    // Already signed in by Cloudflare Access: straight to the dashboard.
    if let Some(access) = &state.cf_access {
        match access_user(&state, access, &headers).await? {
            Some(AccessSignIn::User(_)) => return Ok(Redirect::to("/dash").into_response()),
            Some(AccessSignIn::NoAccount(email)) => return Ok(no_account_page(&email)),
            None => {}
        }
    }
    Ok(login_form(&state, None, "").into_response())
}

fn login_form(state: &AppState, error: Option<&str>, email: &str) -> maud::Markup {
    ui::page(
        "Sign in",
        None,
        &[],
        html! {
            section.card.login {
                h1 { "Sign in to Variant" }
                (ui::error_box(error))
                @if state.password_login {
                    form method="post" action="/dash/login" {
                        label { "Email" input type="email" name="email" value=(email) required autofocus autocomplete="username"; }
                        label { "Password" input type="password" name="password" required autocomplete="current-password"; }
                        button.primary type="submit" { "Sign in" }
                    }
                } @else {
                    p { "This dashboard signs people in with Cloudflare Access." }
                    p.muted { "If you are not asked to sign in, open it at its public address rather than directly." }
                }
                @if state.cf_access.is_some() && state.password_login {
                    p.muted.small { "Opened through Cloudflare Access, you are signed in automatically." }
                }
            }
        },
    )
}

#[derive(Deserialize)]
pub struct LoginForm {
    email: String,
    password: String,
}

pub async fn login(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<LoginForm>,
) -> Result<Response, WebError> {
    if !state.password_login {
        return Ok((StatusCode::FORBIDDEN, login_form(&state, None, "")).into_response());
    }
    let email = form.email.trim();
    let user = db::find_user_by_email(&state.db, email).await?;
    let ok = match &user {
        Some(u) => verify_password(&form.password, &u.password_hash),
        None => {
            // Spend comparable time so response timing does not reveal which emails exist.
            let _ = hash_password(&form.password);
            false
        }
    };
    let Some(user) = user.filter(|_| ok) else {
        return Ok((
            StatusCode::UNAUTHORIZED,
            login_form(&state, Some("Wrong email or password."), email),
        )
            .into_response());
    };
    let cookie = session_cookie(&state, user.id).await?;
    Ok((jar.add(cookie), Redirect::to("/dash")).into_response())
}

/// Start a password session for a user.
pub async fn session_cookie(state: &AppState, user_id: i64) -> Result<Cookie<'static>, WebError> {
    let token = db::create_session(&state.db, user_id, SESSION_TTL).await?;
    Ok(Cookie::build((COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.secure_cookies)
        .max_age(time_duration(SESSION_TTL))
        .build())
}

pub async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
    via: Option<axum::Extension<SignedInVia>>,
) -> Result<Response, WebError> {
    if let Some(c) = jar.get(COOKIE) {
        db::delete_session(&state.db, c.value()).await?;
    }
    let jar = jar.remove(Cookie::build(COOKIE).path("/"));
    // Signed in by Access: end that session too, or Access signs them straight back in.
    let to = match via.map(|v| v.0) {
        Some(SignedInVia::CloudflareAccess) => "/cdn-cgi/access/logout",
        _ => "/dash/login",
    };
    Ok((jar, [("HX-Redirect", to)], StatusCode::OK).into_response())
}

fn time_duration(d: Duration) -> time::Duration {
    time::Duration::seconds(d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrip() {
        let h = hash_password("hunter42").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password("hunter42", &h));
        assert!(!verify_password("hunter43", &h));
        assert!(!verify_password("x", "not-a-hash"));
    }
}
