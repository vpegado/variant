//! Endpoints for the edge: the Cloudflare Worker and Durable Objects in
//! `edge/` that answer apps' resolve and event calls close to their users.
//!
//! The server stays the source of truth. The edge looks up API keys and
//! fetches each service's configuration here, imports the assignments made
//! before it took over, and delivers the assignments and events it records,
//! so the dashboard and statistics work as before.
//!
//! Disabled unless `VARIANT_EDGE_SECRET` is set; the edge sends that secret
//! as `Authorization: Bearer <secret>`.

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::db::{self, EdgeKind, EdgeRecord};

/// The shortest secret the server accepts.
pub const MIN_SECRET_LEN: usize = 32;
const MAX_RECORDS: usize = 5000;
const MAX_PAGE: i64 = 5000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/edge/keys", post(lookup_key))
        .route("/api/v1/edge/services/{id}/config", get(config))
        .route("/api/v1/edge/services/{id}/assignments", get(assignments))
        .route("/api/v1/edge/services/{id}/ingest", post(ingest))
        .route("/api/v1/edge/journeys/salt", get(journey_salt))
        .route("/api/v1/edge/services/{id}/journeys", post(ingest_journeys))
}

pub struct EdgeError(StatusCode, String);

impl IntoResponse for EdgeError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<sqlx::Error> for EdgeError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "edge database error");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

fn bad_request(msg: impl Into<String>) -> EdgeError {
    EdgeError(StatusCode::BAD_REQUEST, msg.into())
}

/// A request from the edge, carrying the shared secret.
pub struct EdgeAuth;

impl FromRequestParts<AppState> for EdgeAuth {
    type Rejection = EdgeError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Not configured: the endpoints do not exist.
        let Some(secret) = state.edge_secret.as_deref() else {
            return Err(EdgeError(StatusCode::NOT_FOUND, "not found".into()));
        };
        let sent = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        if same_secret(sent.trim(), secret) {
            Ok(EdgeAuth)
        } else {
            Err(EdgeError(
                StatusCode::UNAUTHORIZED,
                "missing or invalid edge secret".into(),
            ))
        }
    }
}

/// Compare digests in constant time, so the comparison reveals nothing about the secret.
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

async fn existing_service(state: &AppState, id: i64) -> Result<i64, EdgeError> {
    match db::get_service(&state.db, id).await? {
        Some(_) => Ok(id),
        None => Err(EdgeError(StatusCode::NOT_FOUND, "unknown service".into())),
    }
}

// ---------------------------------------------------------------------------
// API keys

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyLookup {
    /// sha256 of the API key, hex encoded: the edge never sends the key itself.
    key_hash: String,
}

async fn lookup_key(
    State(state): State<AppState>,
    _: EdgeAuth,
    Json(req): Json<KeyLookup>,
) -> Result<Json<Value>, EdgeError> {
    let hash = req.key_hash.trim().to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_request("keyHash must be a hex sha256"));
    }
    match db::service_for_key_hash(&state.db, &hash).await? {
        Some(id) => Ok(Json(json!({ "serviceId": id }))),
        None => Err(EdgeError(
            StatusCode::NOT_FOUND,
            "missing or invalid API key".into(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Configuration

/// Everything the edge needs to resolve a service's variations, as the engine sees it.
async fn config(
    State(state): State<AppState>,
    _: EdgeAuth,
    Path(id): Path<i64>,
) -> Result<Json<Value>, EdgeError> {
    let id = existing_service(&state, id).await?;
    let variations: Vec<Value> = db::load_service_config(&state.db, id)
        .await?
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "key": c.key,
                "status": c.status.as_str(),
                "trafficPercent": c.traffic_percent,
                "targeting": c.targeting,
                "salt": c.salt,
                "winnerVariantId": c.winner_variant_id,
                "variants": c.variants.iter().map(|v| json!({
                    "id": v.id,
                    "key": v.key,
                    "weight": v.weight,
                    "isControl": v.is_control,
                    "payload": v.payload,
                })).collect::<Vec<_>>(),
                "overrides": c.overrides.iter().map(|o| json!({
                    "attribute": o.attribute,
                    "value": o.value,
                    "variantId": o.variant_id,
                })).collect::<Vec<_>>(),
                "payloadSchema": c.payload_schema,
            })
        })
        .collect();
    let context_params: Vec<Value> = db::list_context_params(&state.db, id)
        .await?
        .iter()
        .map(|p| json!({ "key": p.key, "kind": p.kind }))
        .collect();
    let journeys = crate::journeys::load_settings(&state.db, id).await?;
    Ok(Json(json!({
        "serviceId": id,
        "variations": variations,
        "contextParams": context_params,
        "journeys": { "sampleRate": journeys.sample_rate },
    })))
}

// ---------------------------------------------------------------------------
// Assignments made before the edge took over

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    after: i64,
    limit: Option<i64>,
}

async fn assignments(
    State(state): State<AppState>,
    _: EdgeAuth,
    Path(id): Path<i64>,
    Query(page): Query<Page>,
) -> Result<Json<Value>, EdgeError> {
    let id = existing_service(&state, id).await?;
    let limit = page.limit.unwrap_or(1000).clamp(1, MAX_PAGE);
    let rows = db::assignments_page(&state.db, id, page.after, limit).await?;
    let next = (rows.len() as i64 == limit).then(|| rows.last().map(|r| r.cursor));
    Ok(Json(json!({
        "assignments": rows.iter().map(|r| json!({
            "variationId": r.variation_id,
            "unitId": r.unit_id,
            "variantId": r.variant_id,
        })).collect::<Vec<_>>(),
        "next": next.flatten(),
    })))
}

// ---------------------------------------------------------------------------
// Delivery of what the edge recorded

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestRequest {
    /// Identifies the Durable Object instance; its sequence numbers are its own.
    source: String,
    records: Vec<RecordIn>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordIn {
    seq: i64,
    kind: String,
    variation_id: i64,
    variant_id: i64,
    unit_id: String,
    at: i64,
    goal: Option<String>,
    value: Option<f64>,
}

async fn ingest(
    State(state): State<AppState>,
    _: EdgeAuth,
    Path(id): Path<i64>,
    Json(req): Json<IngestRequest>,
) -> Result<Json<Value>, EdgeError> {
    let id = existing_service(&state, id).await?;
    let source = req.source.trim();
    if source.is_empty() || source.len() > 100 {
        return Err(bad_request("source is required (max 100 characters)"));
    }
    if req.records.len() > MAX_RECORDS {
        return Err(bad_request(format!(
            "at most {MAX_RECORDS} records per request"
        )));
    }
    let records = req
        .records
        .into_iter()
        .map(|r| {
            if r.seq < 1 {
                return Err(bad_request("seq must be positive"));
            }
            if r.unit_id.trim().is_empty() || r.unit_id.len() > 256 {
                return Err(bad_request("unitId is required (max 256 bytes)"));
            }
            let kind = match r.kind.as_str() {
                "assign" => EdgeKind::Assign,
                "impression" => EdgeKind::Impression,
                "conversion" => {
                    let goal = r.goal.unwrap_or_default().trim().to_owned();
                    if goal.is_empty() || goal.len() > 100 {
                        return Err(bad_request("goal is required (max 100 characters)"));
                    }
                    if r.value.is_some_and(|v| !v.is_finite()) {
                        return Err(bad_request("value must be a finite number"));
                    }
                    EdgeKind::Conversion {
                        goal,
                        value: r.value,
                    }
                }
                other => return Err(bad_request(format!("unknown kind \"{other}\""))),
            };
            Ok(EdgeRecord {
                seq: r.seq,
                kind,
                variation_id: r.variation_id,
                variant_id: r.variant_id,
                unit_id: r.unit_id,
                at: r.at,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let out = db::ingest_edge(&state.db, id, source, &records).await?;
    Ok(Json(json!({
        "ackedSeq": out.acked_seq,
        "inserted": out.inserted,
        "skipped": out.skipped,
    })))
}

// ---------------------------------------------------------------------------
// User journeys
//
// The edge derives sessions itself, from the client's address and user agent
// with the day's salt, so neither leaves it; it delivers each batch with the
// hash. The server checks and records batches as it does its own requests.

#[derive(Deserialize)]
struct SaltQuery {
    day: i64,
}

/// Today's salt. The edge keeps it in memory only, for that day.
async fn journey_salt(
    State(state): State<AppState>,
    _: EdgeAuth,
    Query(q): Query<SaltQuery>,
) -> Result<Json<Value>, EdgeError> {
    match crate::journeys::salt_for_edge(&state, q.day).await? {
        Some(salt) => Ok(Json(json!({ "day": q.day, "salt": salt }))),
        None => Err(EdgeError(
            StatusCode::NOT_FOUND,
            "only today's salt is served (UTC)".into(),
        )),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JourneyIngest {
    source: String,
    records: Vec<JourneyRecord>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JourneyRecord {
    seq: i64,
    at: i64,
    /// The client's request body, as it sent it.
    request: Value,
    /// The session hash, when the client sent no session id.
    derived: Option<String>,
    country: Option<String>,
}

async fn ingest_journeys(
    State(state): State<AppState>,
    _: EdgeAuth,
    Path(id): Path<i64>,
    Json(req): Json<JourneyIngest>,
) -> Result<Json<Value>, EdgeError> {
    let id = existing_service(&state, id).await?;
    let source = req.source.trim();
    if source.is_empty() || source.len() > 100 {
        return Err(bad_request("source is required (max 100 characters)"));
    }
    if req.records.len() > MAX_RECORDS {
        return Err(bad_request(format!(
            "at most {MAX_RECORDS} records per request"
        )));
    }
    let last = db::edge_last_seq(&state.db, id, source).await?;
    let (mut acked, mut recorded, mut skipped, mut refused) = (last, 0, 0, 0);
    for r in req.records {
        acked = acked.max(r.seq);
        if r.seq <= last {
            skipped += 1;
            continue;
        }
        // Retried batches are also recorded once by (page, seq).
        match crate::journeys::ingest_from_edge(&state, id, r.request, r.derived, r.country, r.at)
            .await
        {
            Ok(_) => recorded += 1,
            Err(e) if e.0 == StatusCode::BAD_REQUEST => {
                tracing::debug!(error = %e.1, "journey batch from the edge refused");
                refused += 1;
            }
            Err(e) => return Err(EdgeError(e.0, e.1)),
        }
    }
    db::set_edge_last_seq(&state.db, id, source, acked).await?;
    Ok(Json(json!({
        "ackedSeq": acked,
        "recorded": recorded,
        "skipped": skipped,
        "refused": refused,
    })))
}
