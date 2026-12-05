//! Public API for apps: resolve variants and track events.
//!
//! Authenticated with a service API key, sent as `Authorization: Bearer <key>`,
//! `X-Variant-Key: <key>`, or (for `navigator.sendBeacon`, which cannot set
//! headers) an `apiKey` query parameter.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tower_http::cors::{Any, CorsLayer};

use crate::AppState;
use crate::db::{self, Write};
use crate::engine::{self, Reason};

const MAX_UNIT_ID_LEN: usize = 256;
const MAX_EVENTS: usize = 500;
const MAX_BODY_BYTES: usize = 256 * 1024;

pub fn router() -> Router<AppState> {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-variant-key"),
        ])
        .max_age(std::time::Duration::from_secs(3600));
    Router::new()
        .route("/api/v1/resolve", post(resolve))
        .route("/api/v1/events", post(events))
        .route("/api/v1/variations", get(list_variations))
        .route("/api/v1/journeys", post(crate::journeys::ingest))
        .route("/api/v1/journeys/catalog", get(crate::journeys::catalog))
        .layer(cors)
}

// ---------------------------------------------------------------------------
// Errors and auth

#[derive(Debug)]
pub struct ApiError(pub(crate) StatusCode, pub(crate) String);

impl ApiError {
    pub(crate) fn bad_request(msg: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "api database error");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// The service an API key belongs to.
pub struct ServiceAuth(pub i64);

impl FromRequestParts<AppState> for ServiceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let header_str = |v: &HeaderValue| v.to_str().ok().map(str::trim).map(str::to_owned);
        let key = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(header_str)
            .and_then(|v| v.strip_prefix("Bearer ").map(|k| k.trim().to_owned()))
            .or_else(|| parts.headers.get("x-variant-key").and_then(header_str))
            .or_else(|| {
                Query::<HashMap<String, String>>::try_from_uri(&parts.uri)
                    .ok()
                    .and_then(|q| q.0.get("apiKey").cloned())
            });
        let unauthorized = || {
            ApiError(
                StatusCode::UNAUTHORIZED,
                "missing or invalid API key".into(),
            )
        };
        let key = key.filter(|k| !k.is_empty()).ok_or_else(unauthorized)?;
        db::authenticate_api_key(&state.db, &key)
            .await?
            .map(ServiceAuth)
            .ok_or_else(unauthorized)
    }
}

/// Parse a JSON body regardless of content type (sendBeacon posts text/plain).
pub(crate) fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large".into(),
        ));
    }
    serde_json::from_slice(body)
        .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
}

fn check_unit_id(unit_id: &str) -> Result<(), String> {
    if unit_id.trim().is_empty() {
        Err("unitId is required".into())
    } else if unit_id.len() > MAX_UNIT_ID_LEN {
        Err(format!(
            "unitId is longer than {MAX_UNIT_ID_LEN} characters"
        ))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Resolve

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveRequest {
    pub unit_id: String,
    #[serde(default)]
    pub attributes: Map<String, Value>,
    /// Variation keys to resolve; all of the service's variations if omitted.
    pub variations: Option<Vec<String>>,
    /// Record an impression for units in an experiment (default true). Set to
    /// false to resolve early and send an `impression` event when actually shown.
    #[serde(default = "yes")]
    pub track_impressions: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignmentOut {
    /// Variant key, or null if the variation has no variants.
    pub variant: Option<String>,
    pub payload: Value,
    pub in_experiment: bool,
    pub reason: Reason,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveResponse {
    pub unit_id: String,
    pub assignments: BTreeMap<String, AssignmentOut>,
    pub warnings: Vec<String>,
}

async fn resolve(
    State(state): State<AppState>,
    ServiceAuth(service_id): ServiceAuth,
    body: Bytes,
) -> Result<Json<ResolveResponse>, ApiError> {
    let req: ResolveRequest = parse_body(&body)?;
    check_unit_id(&req.unit_id).map_err(ApiError::bad_request)?;

    let mut warnings = Vec::new();
    let config = state.configs.get(&state.db, service_id).await?;
    let selected: Vec<_> = match &req.variations {
        None => config.variations.iter().collect(),
        Some(keys) => keys
            .iter()
            .filter_map(|k| {
                let found = config.variations.iter().find(|c| &c.key == k);
                if found.is_none() {
                    warnings.push(format!("unknown variation \"{k}\""));
                }
                found
            })
            .collect(),
    };

    // Type-check attributes against the declared context parameters.
    for p in &config.context_params {
        if let Some(v) = req.attributes.get(&p.key).filter(|v| !v.is_null()) {
            let ok = match p.kind.as_str() {
                "number" => v.is_number(),
                "boolean" => v.is_boolean(),
                _ => v.is_string(),
            };
            if !ok {
                warnings.push(format!("attribute \"{}\" should be a {}", p.key, p.kind));
            }
        }
    }

    let sticky: HashMap<i64, i64> = db::unit_assignments(&state.db, service_id, &req.unit_id)
        .await?
        .into_iter()
        .map(|a| (a.variation_id, a.variant_id))
        .collect();

    let now = db::now_ms();
    let mut writes = Vec::new();
    let mut impressions = Vec::new();
    let mut assignments = BTreeMap::new();
    for config in selected {
        let decision = engine::decide(
            config,
            &req.unit_id,
            &req.attributes,
            sticky.get(&config.id).copied(),
        );
        if decision.in_experiment
            && let Some(variant) = decision.variant
        {
            if decision.reason == Reason::Bucketed {
                writes.push(Write::Assign {
                    variation_id: config.id,
                    variant_id: variant.id,
                    unit_id: req.unit_id.clone(),
                });
            }
            if req.track_impressions {
                impressions.push(Write::Impression {
                    variation_id: config.id,
                    variant_id: variant.id,
                    unit_id: req.unit_id.clone(),
                    at: now,
                });
            }
        }
        assignments.insert(
            config.key.clone(),
            AssignmentOut {
                variant: decision.variant.map(|v| v.key.clone()),
                payload: decision
                    .variant
                    .map(|v| v.payload.clone())
                    .unwrap_or(Value::Null),
                in_experiment: decision.in_experiment,
                reason: decision.reason,
            },
        );
    }
    // Wait for assignments (stickiness and conversions need them), not for impressions.
    state.writer.write(&state.db, writes).await?;
    state.writer.write_later(&state.db, impressions).await?;

    Ok(Json(ResolveResponse {
        unit_id: req.unit_id.clone(),
        assignments,
        warnings,
    }))
}

// ---------------------------------------------------------------------------
// Events

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum EventIn {
    /// The unit actually saw its variant (use with `trackImpressions: false`).
    Impression {
        unit_id: String,
        variation: String,
        timestamp: Option<f64>,
    },
    /// The unit converted. Attributed to the variants the unit is assigned to,
    /// optionally limited to `variations`.
    Conversion {
        unit_id: String,
        goal: String,
        value: Option<f64>,
        variations: Option<Vec<String>>,
        timestamp: Option<f64>,
    },
}

#[derive(Debug, Deserialize)]
struct EventsRequest {
    events: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rejected {
    index: usize,
    error: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsResponse {
    /// Valid events received.
    accepted: usize,
    /// Rows recorded against variants (a conversion can count for several variations).
    recorded: usize,
    rejected: Vec<Rejected>,
}

/// Client timestamps are honoured within a window, otherwise server time is used.
fn event_time(ts: Option<f64>, now: i64) -> i64 {
    const WEEK: i64 = 7 * 24 * 3600 * 1000;
    ts.filter(|t| t.is_finite())
        .map(|t| t as i64)
        .filter(|t| *t > now - WEEK && *t <= now + 60_000)
        .unwrap_or(now)
}

async fn events(
    State(state): State<AppState>,
    ServiceAuth(service_id): ServiceAuth,
    body: Bytes,
) -> Result<Json<EventsResponse>, ApiError> {
    let req: EventsRequest = parse_body(&body)?;
    if req.events.len() > MAX_EVENTS {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_EVENTS} events per request"
        )));
    }
    let now = db::now_ms();
    let mut rejected = Vec::new();
    let mut parsed = Vec::new();
    for (index, raw) in req.events.into_iter().enumerate() {
        let event = serde_json::from_value::<EventIn>(raw)
            .map_err(|e| e.to_string())
            .and_then(|e| {
                let (EventIn::Impression { unit_id, .. } | EventIn::Conversion { unit_id, .. }) =
                    &e;
                check_unit_id(unit_id)?;
                if let EventIn::Conversion { goal, value, .. } = &e {
                    if goal.trim().is_empty() || goal.len() > 100 {
                        return Err("goal is required (max 100 characters)".into());
                    }
                    if value.is_some_and(|v| !v.is_finite()) {
                        return Err("value must be a finite number".into());
                    }
                }
                Ok(e)
            });
        match event {
            Ok(e) => parsed.push((index, e)),
            Err(error) => rejected.push(Rejected { index, error }),
        }
    }

    // Look up assignments once per unit.
    let mut assignments: HashMap<String, Vec<db::Assignment>> = HashMap::new();
    for (_, e) in &parsed {
        let (EventIn::Impression { unit_id, .. } | EventIn::Conversion { unit_id, .. }) = e;
        if !assignments.contains_key(unit_id) {
            let a = db::unit_assignments(&state.db, service_id, unit_id).await?;
            assignments.insert(unit_id.clone(), a);
        }
    }

    let mut writes = Vec::new();
    let mut accepted = 0;
    for (index, e) in &parsed {
        match e {
            EventIn::Impression {
                unit_id,
                variation,
                timestamp,
            } => {
                match assignments[unit_id].iter().find(|a| &a.variation_key == variation && a.variation_status == "running") {
                    Some(a) => {
                        accepted += 1;
                        writes.push(Write::Impression {
                            variation_id: a.variation_id,
                            variant_id: a.variant_id,
                            unit_id: unit_id.clone(),
                            at: event_time(*timestamp, now),
                        });
                    }
                    None => rejected.push(Rejected {
                        index: *index,
                        error: format!("unit is not in an active experiment for \"{variation}\"; resolve it first"),
                    }),
                }
            }
            EventIn::Conversion {
                unit_id,
                goal,
                value,
                variations,
                timestamp,
            } => {
                accepted += 1;
                for a in &assignments[unit_id] {
                    if variations
                        .as_ref()
                        .is_none_or(|keys| keys.contains(&a.variation_key))
                    {
                        writes.push(Write::Conversion {
                            variation_id: a.variation_id,
                            variant_id: a.variant_id,
                            unit_id: unit_id.clone(),
                            goal: goal.trim().to_owned(),
                            value: *value,
                            at: event_time(*timestamp, now),
                        });
                    }
                }
            }
        }
    }
    rejected.sort_by_key(|r| r.index);
    let recorded = writes.len();
    state.writer.write(&state.db, writes).await?;
    Ok(Json(EventsResponse {
        accepted,
        recorded,
        rejected,
    }))
}

// ---------------------------------------------------------------------------
// Variations listing (for tooling and typed clients)

async fn list_variations(
    State(state): State<AppState>,
    ServiceAuth(service_id): ServiceAuth,
) -> Result<Json<Value>, ApiError> {
    let config = state.configs.get(&state.db, service_id).await?;
    let list: Vec<Value> = config
        .variations
        .iter()
        .map(|c| {
            json!({
                "key": c.key,
                "status": c.status,
                "payloadSchema": c.payload_schema,
                "variants": c.variants.iter().map(|v| json!({
                    "key": v.key, "weight": v.weight, "isControl": v.is_control, "payload": v.payload
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({ "variations": list })))
}
