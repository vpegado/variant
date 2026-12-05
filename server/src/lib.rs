//! Variant: a self-hosted A/B testing service.

pub mod access;
pub mod api;
pub mod codegen;
pub mod config_cache;
pub mod db;
pub mod edge;
pub mod engine;
pub mod funnels;
pub mod journeys;
pub mod manage;
pub mod manage_api;
pub mod mcp;
pub mod paths;
pub mod rollups;
pub mod schema;
pub mod seed;
pub mod stats;
pub mod web;
pub mod writer;

use axum::Router;
use axum::routing::get;

#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
    /// Set the `Secure` flag on the session cookie (serve the dashboard over HTTPS).
    pub secure_cookies: bool,
    /// Public base URL, shown in integration snippets.
    pub public_url: String,
    /// Shared secret of the edge (edge/); the edge endpoints exist only when set.
    pub edge_secret: Option<String>,
    /// Sign dashboard users in with Cloudflare Access.
    pub cf_access: Option<std::sync::Arc<web::cf_access::CfAccess>>,
    /// Allow signing in with email and password.
    pub password_login: bool,
    /// Each service's resolve configuration, reloaded when it changes.
    pub configs: std::sync::Arc<config_cache::ConfigCache>,
    /// Writes the app API's rows with group commit.
    pub writer: std::sync::Arc<writer::DbWriter>,
    /// User journeys: which proxy to trust for client addresses, and the day's salt.
    pub journeys: std::sync::Arc<journeys::JourneyState>,
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(api::router())
        .merge(edge::router())
        .merge(manage_api::router())
        .merge(mcp::router())
        .merge(web::router(state.clone()))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
