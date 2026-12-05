//! Self-serve dashboard: server-rendered HTML driven by htmx 4.

pub mod auth;
mod authz;
pub mod cf_access;
mod chart;
mod hierarchy;
mod highlight;
mod journeys;
mod members;
mod tokens;
pub mod ui;
mod variation;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use maud::html;

use crate::AppState;

/// Where the dashboard lives. The rest of the root belongs to the APIs (/api, /mcp).
pub const BASE: &str = "/dash";

const HTMX_JS: &[u8] = include_bytes!("../../assets/htmx-4.0.2.min.js");
const APP_CSS: &str = include_str!("../../assets/app.css");

pub fn router(state: AppState) -> Router<AppState> {
    let protected = Router::new()
        .route("/", get(hierarchy::orgs_page))
        .route("/logout", post(auth::logout))
        .route("/orgs", post(hierarchy::create_org))
        .route(
            "/orgs/{id}",
            get(hierarchy::org_page).delete(hierarchy::delete_org),
        )
        .route("/orgs/{id}/teams", post(hierarchy::create_team))
        .route("/orgs/{id}/teams/{team_id}", delete(hierarchy::delete_team))
        .route("/teams/{id}", get(hierarchy::team_page))
        .route("/teams/{id}/services", post(hierarchy::create_service))
        .route(
            "/teams/{id}/services/{service_id}",
            delete(hierarchy::delete_service),
        )
        .route("/services/{id}", get(hierarchy::service_page))
        .route(
            "/services/{id}/variations",
            post(hierarchy::create_variation),
        )
        .route("/services/{id}/params", post(hierarchy::create_param))
        .route(
            "/services/{id}/params/{param_id}",
            delete(hierarchy::delete_param),
        )
        .route("/services/{id}/journeys", get(journeys::page))
        .route("/services/{id}/journeys/paths", get(journeys::paths_page))
        .route(
            "/services/{id}/journeys/settings",
            post(journeys::save_settings),
        )
        .route("/services/{id}/funnels", post(journeys::create_funnel))
        .route(
            "/services/{id}/funnels/{funnel_id}",
            get(journeys::funnel_page)
                .post(journeys::update_funnel)
                .delete(journeys::delete_funnel),
        )
        .route("/services/{id}/keys", post(hierarchy::create_key))
        .route(
            "/services/{id}/keys/{key_id}",
            delete(hierarchy::revoke_key),
        )
        .route(
            "/variations/{id}",
            get(variation::page).delete(variation::delete),
        )
        .route("/variations/{id}/status", post(variation::set_status))
        .route("/variations/{id}/variants", post(variation::create_variant))
        .route(
            "/variations/{id}/variants/{variant_id}",
            post(variation::update_variant).delete(variation::delete_variant),
        )
        .route(
            "/variations/{id}/variants/{variant_id}/control",
            post(variation::make_control),
        )
        .route("/variations/{id}/schema/fields", post(variation::add_field))
        .route(
            "/variations/{id}/schema/fields/{index}",
            post(variation::update_field).delete(variation::remove_field),
        )
        .route(
            "/variations/{id}/schema/infer",
            post(variation::infer_schema),
        )
        .route(
            "/variations/{id}/targeting",
            post(variation::update_traffic),
        )
        .route(
            "/variations/{id}/conditions",
            post(variation::add_condition),
        )
        .route(
            "/variations/{id}/conditions/{index}",
            delete(variation::remove_condition),
        )
        .route("/variations/{id}/overrides", post(variation::add_override))
        .route(
            "/variations/{id}/overrides/{override_id}",
            delete(variation::remove_override),
        )
        .route("/variations/{id}/stats", get(variation::stats))
        .route("/variations/{id}/reset", post(variation::reset))
        .route("/tokens", get(tokens::page).post(tokens::create))
        .route("/tokens/{id}", delete(tokens::revoke))
        // Members and invites.
        .route("/orgs/{id}/members", post(members::add_org_member))
        .route(
            "/orgs/{id}/members/{user_id}",
            post(members::set_org_role).delete(members::remove_org_member),
        )
        .route(
            "/orgs/{id}/invites/{invite_id}",
            delete(members::revoke_invite),
        )
        .route("/teams/{id}/members", post(members::add_team_member))
        .route(
            "/teams/{id}/members/{user_id}",
            post(members::set_team_role).delete(members::remove_team_member),
        )
        // Inner layer: runs after require_user, once the route is known.
        .route_layer(from_fn_with_state(state.clone(), authz::authorize))
        .layer(from_fn_with_state(state, auth::require_user));

    let dashboard = Router::new()
        .route("/login", get(auth::login_page).post(auth::login))
        .route(
            "/invite/{token}",
            get(members::invite_page).post(members::accept_invite),
        )
        .route(&ui::HTMX_PATH[BASE.len()..], get(htmx_js))
        .route("/assets/app.css", get(app_css))
        .merge(protected);

    Router::new()
        .nest(BASE, dashboard)
        .route("/", get(|| async { Redirect::permanent(BASE) }))
        .route("/dash/", get(|| async { Redirect::permanent(BASE) }))
}

async fn htmx_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        HTMX_JS,
    )
        .into_response()
}

async fn app_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            // Pages link it with a content hash (ui::CSS_PATH), so it never goes stale.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        APP_CSS,
    )
        .into_response()
}

#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("not found")]
    NotFound,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
    /// A dependency is down; the message is shown to the user.
    #[error("{0}")]
    Unavailable(String),
    /// The user may not do this; the message says why.
    #[error("{0}")]
    Forbidden(String),
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            WebError::NotFound => (
                StatusCode::NOT_FOUND,
                "That page does not exist (any more).",
            ),
            WebError::Unavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message.as_str()),
            WebError::Forbidden(message) => (StatusCode::FORBIDDEN, message.as_str()),
            other => {
                tracing::error!(error = %other, "dashboard request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Something went wrong. The error has been logged.",
                )
            }
        };
        let body = ui::page(
            status.canonical_reason().unwrap_or("Error"),
            None,
            &[],
            html! { section.card { h1 { (status.as_u16()) } p { (message) } p { a href=(BASE) { "Back to start" } } } },
        );
        (status, body).into_response()
    }
}

pub type WebResult<T> = Result<T, WebError>;

/// Unwrap an optional row or produce a 404.
pub trait OrNotFound<T> {
    fn or_404(self) -> WebResult<T>;
}

impl<T> OrNotFound<T> for Option<T> {
    fn or_404(self) -> WebResult<T> {
        self.ok_or(WebError::NotFound)
    }
}

/// Turn a constraint violation into a message for the form, or bubble other errors.
pub fn conflict_message(e: sqlx::Error, what: &str) -> WebResult<String> {
    if crate::db::is_unique_violation(&e) {
        Ok(format!("A {what} with that key already exists."))
    } else {
        Err(e.into())
    }
}
