//! Variant: a self-hosted A/B testing service.

pub mod api;
pub mod db;
pub mod engine;
pub mod schema;
pub mod seed;
pub mod stats;
pub mod web;

use axum::Router;
use axum::routing::get;

#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
    /// Set the `Secure` flag on the session cookie (serve the dashboard over HTTPS).
    pub secure_cookies: bool,
    /// Public base URL, shown in integration snippets.
    pub public_url: String,
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(api::router())
        .merge(web::router(state.clone()))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
