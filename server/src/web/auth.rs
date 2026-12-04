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

use super::{WebError, ui};
use crate::AppState;
use crate::db::{self, User};

const COOKIE: &str = "variant_session";
const SESSION_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 14);

#[derive(Clone)]
pub struct CurrentUser(pub User);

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
    let user = match jar.get(COOKIE) {
        Some(c) => db::session_user(&state.db, c.value()).await?,
        None => None,
    };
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
    req.extensions_mut().insert(CurrentUser(user));
    Ok(next.run(req).await)
}

pub async fn login_page() -> maud::Markup {
    login_form(None, "")
}

fn login_form(error: Option<&str>, email: &str) -> maud::Markup {
    ui::page(
        "Sign in",
        None,
        &[],
        html! {
            section.card.login {
                h1 { "Sign in to Variant" }
                (ui::error_box(error))
                form method="post" action="/dash/login" {
                    label { "Email" input type="email" name="email" value=(email) required autofocus autocomplete="username"; }
                    label { "Password" input type="password" name="password" required autocomplete="current-password"; }
                    button.primary type="submit" { "Sign in" }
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
            login_form(Some("Wrong email or password."), email),
        )
            .into_response());
    };
    let token = db::create_session(&state.db, user.id, SESSION_TTL).await?;
    let cookie = Cookie::build((COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.secure_cookies)
        .max_age(time_duration(SESSION_TTL))
        .build();
    Ok((jar.add(cookie), Redirect::to("/dash")).into_response())
}

pub async fn logout(State(state): State<AppState>, jar: CookieJar) -> Result<Response, WebError> {
    if let Some(c) = jar.get(COOKIE) {
        db::delete_session(&state.db, c.value()).await?;
    }
    let jar = jar.remove(Cookie::build(COOKIE).path("/"));
    Ok((jar, [("HX-Redirect", "/dash/login")], StatusCode::OK).into_response())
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
