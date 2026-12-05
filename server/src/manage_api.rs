//! REST management API under `/api/v1/manage`, for scripts, CI and agents.
//!
//! Authenticated with a personal access token (`Authorization: Bearer vpat_…`)
//! created under Access tokens in the dashboard. Service API keys (`vk_…`) do
//! not work here: they can end up in browsers. A service is addressed by its id
//! or its URL-encoded path (`acme%2Fweb%2Fstorefront`).
//!
//! The same operations are offered as MCP tools at `/mcp` (see `mcp`).

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::AppState;
use crate::db;
use crate::manage::{Actor, ManageError, Manager, VariationSpec};

const OPENAPI: &str = include_str!("../assets/openapi.json");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/manage/openapi.json", get(openapi))
        .route(
            "/api/v1/manage/services",
            get(list_services).post(create_service),
        )
        .route("/api/v1/manage/organizations", post(create_organization))
        .route("/api/v1/manage/teams", post(create_team))
        .route("/api/v1/manage/activity", get(activity))
        .route("/api/v1/manage/services/{service}", get(get_service))
        .route(
            "/api/v1/manage/services/{service}/context-parameters",
            post(add_context_parameter),
        )
        .route(
            "/api/v1/manage/services/{service}/api-keys",
            post(create_api_key),
        )
        .route("/api/v1/manage/services/{service}/types", get(types))
        .route(
            "/api/v1/manage/services/{service}/journeys/catalog",
            get(journey_catalog).post(declare_journey_entries),
        )
        .route(
            "/api/v1/manage/services/{service}/journeys/catalog/{kind}",
            axum::routing::delete(remove_journey_entry),
        )
        .route(
            "/api/v1/manage/services/{service}/journeys/overview",
            get(journey_overview),
        )
        .route(
            "/api/v1/manage/services/{service}/journeys/settings",
            axum::routing::put(set_journey_settings),
        )
        .route(
            "/api/v1/manage/services/{service}/journeys/paths",
            get(journey_paths),
        )
        .route(
            "/api/v1/manage/services/{service}/funnels",
            get(list_funnels),
        )
        .route(
            "/api/v1/manage/services/{service}/funnels/{key}",
            axum::routing::put(upsert_funnel).delete(delete_funnel),
        )
        .route(
            "/api/v1/manage/services/{service}/funnels/{key}/results",
            get(funnel_results),
        )
        .route(
            "/api/v1/manage/services/{service}/activity",
            get(service_activity),
        )
        .route(
            "/api/v1/manage/services/{service}/variations/{key}",
            get(get_variation).put(upsert_variation),
        )
        .route(
            "/api/v1/manage/services/{service}/variations/{key}/status",
            post(set_status),
        )
        .route(
            "/api/v1/manage/services/{service}/variations/{key}/results",
            get(results),
        )
}

// ---------------------------------------------------------------------------
// Auth and errors

/// The caller, from a personal access token.
pub struct TokenAuth(pub Actor);

#[derive(Debug)]
pub struct AuthError;

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": "missing or invalid access token: send Authorization: Bearer vpat_… (create one under Access tokens in the dashboard; service API keys do not work here)" })),
        )
            .into_response()
    }
}

impl FromRequestParts<AppState> for TokenAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|t| t.starts_with(db::ACCESS_TOKEN_PREFIX))
            .ok_or_else(|| AuthError.into_response())?;
        match db::authenticate_access_token(&state.db, token).await {
            Ok(Some(t)) => match Actor::load(&state.db, &t).await {
                Ok(actor) => Ok(TokenAuth(actor)),
                Err(e) => Err(ApiError(ManageError::from(e)).into_response()),
            },
            Ok(None) => Err(AuthError.into_response()),
            Err(e) => Err(ApiError(ManageError::from(e)).into_response()),
        }
    }
}

pub struct ApiError(pub ManageError);

impl From<ManageError> for ApiError {
    fn from(e: ManageError) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            ManageError::NotFound(_) => StatusCode::NOT_FOUND,
            ManageError::Invalid(_) => StatusCode::BAD_REQUEST,
            ManageError::Conflict(_) => StatusCode::CONFLICT,
            ManageError::Forbidden(_) => StatusCode::FORBIDDEN,
            ManageError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({ "error": self.0.to_string() }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

/// Parse a JSON body with a readable error (unknown fields are named).
pub fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, ManageError> {
    let body: &[u8] = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body)
        .map_err(|e| ManageError::Invalid(format!("invalid JSON body: {e}")))
}

fn manager<'a>(state: &'a AppState, actor: &'a Actor) -> Manager<'a> {
    Manager {
        db: &state.db,
        public_url: &state.public_url,
        actor,
    }
}

// ---------------------------------------------------------------------------
// Handlers

async fn openapi() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI).into_response()
}

async fn list_services(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).list_services().await?))
}

async fn get_service(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).get_service(&service).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewOrg {
    name: String,
    slug: Option<String>,
}

async fn create_organization(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    body: Bytes,
) -> ApiResult<Response> {
    let b: NewOrg = parse(&body)?;
    let out = manager(&s, &a)
        .create_organization(&b.name, b.slug.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewTeam {
    organization: Value,
    name: String,
    slug: Option<String>,
}

async fn create_team(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    body: Bytes,
) -> ApiResult<Response> {
    let b: NewTeam = parse(&body)?;
    let out = manager(&s, &a)
        .create_team(&reference(&b.organization), &b.name, b.slug.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewService {
    pub team: Value,
    pub name: String,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub create_api_key: Option<bool>,
}

async fn create_service(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    body: Bytes,
) -> ApiResult<Response> {
    let b: NewService = parse(&body)?;
    let out = manager(&s, &a)
        .create_service(
            &reference(&b.team),
            &b.name,
            b.slug.as_deref(),
            b.description.as_deref(),
            b.create_api_key.unwrap_or(true),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewParam {
    key: String,
    #[serde(rename = "type")]
    kind: String,
    description: Option<String>,
}

async fn add_context_parameter(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let b: NewParam = parse(&body)?;
    let out = manager(&s, &a)
        .add_context_parameter(&service, &b.key, &b.kind, b.description.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewKey {
    name: Option<String>,
}

async fn create_api_key(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let b: NewKey = parse(&body)?;
    let out = manager(&s, &a)
        .create_api_key(&service, b.name.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

async fn types(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
) -> ApiResult<Response> {
    let code = manager(&s, &a).generate_types(&service).await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], code).into_response())
}

async fn journey_catalog(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).journey_catalog(&service).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declare {
    entries: Vec<crate::journeys::EntrySpec>,
}

async fn declare_journey_entries(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let b: Declare = parse(&body)?;
    Ok(Json(
        manager(&s, &a)
            .declare_journey_entries(&service, b.entries)
            .await?,
    ))
}

#[derive(Deserialize)]
struct EntryName {
    name: String,
}

async fn remove_journey_entry(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, kind)): Path<(String, String)>,
    Query(q): Query<EntryName>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .remove_journey_entry(&service, &kind, &q.name)
            .await?,
    ))
}

#[derive(Deserialize)]
struct Days {
    days: Option<i64>,
    by: Option<String>,
}

async fn journey_overview(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    Query(q): Query<Days>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a).journey_overview(&service, q.days).await?,
    ))
}

async fn set_journey_settings(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let change: crate::manage::JourneySettingsChange = parse(&body)?;
    Ok(Json(
        manager(&s, &a)
            .set_journey_settings(&service, change)
            .await?,
    ))
}

#[derive(Deserialize)]
struct PathsQuery {
    from: String,
    direction: Option<String>,
    depth: Option<usize>,
    days: Option<i64>,
}

async fn journey_paths(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    Query(q): Query<PathsQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .journey_paths(&service, &q.from, q.direction.as_deref(), q.depth, q.days)
            .await?,
    ))
}

async fn list_funnels(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).list_funnels(&service).await?))
}

async fn upsert_funnel(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let spec: crate::funnels::FunnelSpec = parse(&body)?;
    Ok(Json(
        manager(&s, &a).upsert_funnel(&service, &key, spec).await?,
    ))
}

async fn delete_funnel(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).delete_funnel(&service, &key).await?))
}

async fn funnel_results(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
    Query(q): Query<Days>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .funnel_results(&service, &key, q.by.as_deref(), q.days)
            .await?,
    ))
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<i64>,
}

async fn activity(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Query(q): Query<Limit>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .activity(None, q.limit.unwrap_or(50))
            .await?,
    ))
}

async fn service_activity(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path(service): Path<String>,
    Query(q): Query<Limit>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .activity(Some(&service), q.limit.unwrap_or(50))
            .await?,
    ))
}

async fn get_variation(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(manager(&s, &a).get_variation(&service, &key).await?))
}

async fn upsert_variation(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let spec: VariationSpec = parse(&body)?;
    Ok(Json(
        manager(&s, &a)
            .upsert_variation(&service, &key, spec)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusChange {
    pub status: String,
    pub winner: Option<String>,
}

async fn set_status(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let b: StatusChange = parse(&body)?;
    Ok(Json(
        manager(&s, &a)
            .set_status(&service, &key, &b.status, b.winner.as_deref())
            .await?,
    ))
}

#[derive(Deserialize)]
struct GoalQuery {
    goal: Option<String>,
}

async fn results(
    State(s): State<AppState>,
    TokenAuth(a): TokenAuth,
    Path((service, key)): Path<(String, String)>,
    Query(q): Query<GoalQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        manager(&s, &a)
            .results(&service, &key, q.goal.as_deref())
            .await?,
    ))
}

/// An id (number) or slug/path (string) given in a JSON body.
pub fn reference(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
