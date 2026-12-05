//! Rust client for [Variant](https://github.com/vpegado/variant), the
//! self-hosted A/B testing service.
//!
//! ```no_run
//! use serde::Deserialize;
//! use variant_client::{Context, Conversion, Fallback, VariantClient};
//!
//! #[derive(Deserialize)]
//! struct Hero {
//!     headline: String,
//!     sub: Option<String>,
//! }
//!
//! # async fn run() -> Result<(), variant_client::Error> {
//! let variant = VariantClient::builder("http://localhost:8080", std::env::var("VARIANT_API_KEY").unwrap()).build()?;
//! let ctx = Context::new("user-123").attr("country", "SE");
//!
//! // Never fails: if Variant is unreachable, or the payload does not fit `Hero`,
//! // the fallback (your control experience) is returned.
//! let hero = variant
//!     .get_variant("hero-headline", &ctx, Fallback::new("control", Hero { headline: "Handmade ceramic mugs".into(), sub: None }))
//!     .await;
//! println!("{}", hero.payload.headline);
//!
//! variant.track(Conversion::new("user-123", "purchase").value(49.0));
//! variant.flush().await; // before a short-lived process exits
//! # Ok(())
//! # }
//! ```
//!
//! Resolving records an impression for units in a running experiment. Events
//! (conversions, deferred impressions) are queued and sent in batches by a
//! background task on the current Tokio runtime; call [`VariantClient::flush`]
//! (or [`VariantClient::close`]) before the process or handler ends.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

mod journey;
pub use journey::{
    Journey, JourneyContext, JourneyOptions, NO_PROPS, OutcomeStatus, Utm, from_user_agent,
    normalize_route,
};

/// Most events kept while the server is unreachable; the oldest are dropped first.
const MAX_QUEUE: usize = 1000;
/// The server accepts at most this many events per request.
const MAX_EVENTS_PER_REQUEST: usize = 500;

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The builder was given an unusable configuration.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// Network failure, before any response.
    #[error("request to {path} failed: {source}")]
    Network {
        path: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("request to {path} timed out after {timeout:?}")]
    Timeout { path: String, timeout: Duration },
    /// The server answered with an error status.
    #[error("{path}: HTTP {status}: {message}")]
    Api {
        path: String,
        status: u16,
        message: String,
    },
    /// The response or a payload could not be decoded.
    #[error("{0}")]
    Decode(String),
    /// The server reported a problem that did not stop the request (unknown
    /// variation, mistyped attribute, rejected event).
    #[error("warning: {0}")]
    Warning(String),
}

impl Error {
    /// Network errors and 5xx responses are worth retrying; bad requests are not.
    fn retryable(&self) -> bool {
        match self {
            Error::Network { .. } | Error::Timeout { .. } => true,
            Error::Api { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

type ErrorHook = Arc<dyn Fn(&Error) + Send + Sync>;

// ---------------------------------------------------------------------------
// Requests and results

/// Who is asking: a stable unit id (user, device, session…) and targeting attributes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    pub unit_id: String,
    pub attributes: Map<String, Value>,
}

impl Context {
    pub fn new(unit_id: impl Into<String>) -> Self {
        Self {
            unit_id: unit_id.into(),
            attributes: Map::new(),
        }
    }

    /// Add a targeting attribute, e.g. `.attr("country", "SE").attr("returning", true)`.
    /// Use the context parameters declared on the service.
    pub fn attr(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }
}

/// Why a unit got its variant. `Error` means the service could not be reached
/// (or the payload did not decode) and the fallback was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Override,
    NotRunning,
    Completed,
    TargetingMismatch,
    TrafficExcluded,
    Sticky,
    Bucketed,
    NoVariants,
    Error,
    /// A reason added to the server after this client was released.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment<P = Value> {
    /// Variant key, or `None` if the variation has no variants.
    pub variant: Option<String>,
    /// The payload configured for the variant (defaults filled in).
    pub payload: P,
    /// True when the unit is part of the experiment and is being measured.
    pub in_experiment: bool,
    pub reason: Reason,
}

impl<P> Assignment<P> {
    /// Whether the unit got this variant, e.g. `hero.is("treatment")`.
    pub fn is(&self, variant: &str) -> bool {
        self.variant.as_deref() == Some(variant)
    }
}

/// What to serve when Variant is unreachable, the variation is unknown, or its
/// payload does not decode: normally your control experience.
#[derive(Debug, Clone)]
pub struct Fallback<P> {
    pub variant: String,
    pub payload: P,
}

impl<P> Fallback<P> {
    pub fn new(variant: impl Into<String>, payload: P) -> Self {
        Self {
            variant: variant.into(),
            payload,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    /// Only resolve these variation keys (default: all of the service's variations).
    pub variations: Option<Vec<String>>,
    /// Record an impression for units in an experiment (default true). Set to
    /// false when resolving ahead of rendering, and call
    /// [`VariantClient::track_impression`] once the variant is shown.
    pub track_impressions: Option<bool>,
    /// Add exposures for the variants this unit is in to a journey (with
    /// impressions; when deferred, call [`Journey::expose`] as they are shown).
    pub journey: Option<Journey>,
}

impl ResolveOptions {
    /// Record the exposures on this journey too.
    pub fn with_journey(mut self, journey: &Journey) -> Self {
        self.journey = Some(journey.clone());
        self
    }

    pub fn only<I, S>(variations: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            variations: Some(variations.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    pub fn without_impressions(mut self) -> Self {
        self.track_impressions = Some(false);
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResolveResult {
    pub unit_id: String,
    /// Missing entries: unknown variation or failed request.
    pub assignments: BTreeMap<String, Assignment>,
    pub warnings: Vec<String>,
    /// Set when the request failed; `assignments` is then empty.
    pub error: Option<Arc<Error>>,
}

impl ResolveResult {
    /// One assignment with its payload decoded into `P`, or the fallback when
    /// it is missing or does not decode.
    pub fn get<P: DeserializeOwned>(
        &self,
        variation: &str,
        fallback: Fallback<P>,
    ) -> Assignment<P> {
        self.decode(variation, fallback).0
    }

    fn decode<P: DeserializeOwned>(
        &self,
        variation: &str,
        fallback: Fallback<P>,
    ) -> (Assignment<P>, Option<Error>) {
        let fallback_assignment = |fallback: Fallback<P>| Assignment {
            variant: Some(fallback.variant),
            payload: fallback.payload,
            in_experiment: false,
            reason: Reason::Error,
        };
        let Some(a) = self.assignments.get(variation) else {
            return (fallback_assignment(fallback), None);
        };
        match P::deserialize(&a.payload) {
            Ok(payload) => (
                Assignment {
                    variant: a.variant.clone(),
                    payload,
                    in_experiment: a.in_experiment,
                    reason: a.reason,
                },
                None,
            ),
            Err(e) => (
                fallback_assignment(fallback),
                Some(Error::Decode(format!(
                    "payload of \"{variation}\" (variant {:?}) does not match the expected type: {e}; serving the fallback",
                    a.variant.as_deref().unwrap_or("none")
                ))),
            ),
        }
    }
}

/// A conversion: the unit reached a goal.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conversion {
    pub unit_id: String,
    /// Name of the goal, e.g. "purchase" or "signup".
    pub goal: String,
    /// Optional numeric value such as revenue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// Limit attribution to these variations (default: every variation the unit is in).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variations: Option<Vec<String>>,
    /// When it happened, in ms since the epoch (default now). Accepted up to 7 days back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
}

impl Conversion {
    pub fn new(unit_id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            unit_id: unit_id.into(),
            goal: goal.into(),
            value: None,
            variations: None,
            timestamp: None,
        }
    }

    pub fn value(mut self, value: f64) -> Self {
        self.value = Some(value);
        self
    }

    pub fn variations<I, S>(mut self, variations: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.variations = Some(variations.into_iter().map(Into::into).collect());
        self
    }

    pub fn at(mut self, timestamp_ms: i64) -> Self {
        self.timestamp = Some(timestamp_ms);
        self
    }
}

/// A variation as `GET /api/v1/variations` lists it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariationInfo {
    pub key: String,
    pub status: String,
    pub payload_schema: Vec<PayloadField>,
    pub variants: Vec<VariantInfo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantInfo {
    pub key: String,
    pub weight: u32,
    pub is_control: bool,
    pub payload: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PayloadField {
    pub key: String,
    /// string, number, boolean, color or json.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Value,
    #[serde(default)]
    pub description: String,
}

// ---------------------------------------------------------------------------
// The client

/// Configures a [`VariantClient`].
pub struct Builder {
    base_url: String,
    api_key: String,
    timeout: Duration,
    flush_interval: Duration,
    max_batch_size: usize,
    on_error: Option<ErrorHook>,
    http: Option<reqwest::Client>,
}

impl Builder {
    /// Resolve requests are abandoned after this long (default 1.5 s).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// How often queued events are sent (default 1 s). Zero sends at once.
    pub fn flush_interval(mut self, interval: Duration) -> Self {
        self.flush_interval = interval;
        self
    }

    /// Send as soon as this many events are queued (default 50).
    pub fn max_batch_size(mut self, size: usize) -> Self {
        self.max_batch_size = size.max(1);
        self
    }

    /// Called for network and API errors, warnings and payloads that do not
    /// decode. Defaults to logging on stderr.
    pub fn on_error(mut self, hook: impl Fn(&Error) + Send + Sync + 'static) -> Self {
        self.on_error = Some(Arc::new(hook));
        self
    }

    /// Use your own `reqwest::Client` (proxies, TLS roots, connection pool).
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }

    pub fn build(self) -> Result<VariantClient, Error> {
        let base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(Error::Config(format!(
                "base URL must start with http:// or https://, got {base_url:?}"
            )));
        }
        if self.api_key.trim().is_empty() {
            return Err(Error::Config("an API key is required".into()));
        }
        Ok(VariantClient {
            inner: Arc::new(Inner {
                http: self.http.unwrap_or_default(),
                base_url,
                api_key: self.api_key.trim().to_owned(),
                timeout: self.timeout,
                flush_interval: self.flush_interval,
                max_batch_size: self.max_batch_size,
                on_error: self
                    .on_error
                    .unwrap_or_else(|| Arc::new(|e: &Error| eprintln!("[variant] {e}"))),
                queue: Mutex::new(Vec::new()),
                wake: Arc::new(Notify::new()),
                worker_started: Mutex::new(false),
                send_lock: tokio::sync::Mutex::new(()),
                journeys: Mutex::new(Vec::new()),
            }),
        })
    }
}

/// A client for one service. Cheap to clone; share one per process.
#[derive(Clone)]
pub struct VariantClient {
    inner: Arc<Inner>,
}

impl fmt::Debug for VariantClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VariantClient")
            .field("base_url", &self.inner.base_url)
            .finish_non_exhaustive()
    }
}

struct Inner {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    timeout: Duration,
    flush_interval: Duration,
    max_batch_size: usize,
    on_error: ErrorHook,
    queue: Mutex<Vec<QueuedEvent>>,
    /// Wakes the background task early (a full batch, or the client dropped).
    wake: Arc<Notify>,
    worker_started: Mutex<bool>,
    /// Sends one batch at a time, so events arrive in order.
    send_lock: tokio::sync::Mutex<()>,
    /// Journeys with events to send; kept until they are sent, so a handler
    /// can drop its journey.
    journeys: Mutex<Vec<Arc<journey::Shared>>>,
}

#[derive(Debug, Clone)]
struct QueuedEvent {
    body: Value,
    retried: bool,
}

impl VariantClient {
    /// Start configuring a client for a Variant server and a service API key.
    pub fn builder(base_url: impl Into<String>, api_key: impl Into<String>) -> Builder {
        Builder {
            base_url: base_url.into(),
            api_key: api_key.into(),
            timeout: Duration::from_millis(1500),
            flush_interval: Duration::from_secs(1),
            max_batch_size: 50,
            on_error: None,
            http: None,
        }
    }

    /// A client with the default settings.
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Result<Self, Error> {
        Self::builder(base_url, api_key).build()
    }

    /// Resolve variants for a unit. Never fails: on error, `error` is set and
    /// `assignments` is empty, so callers fall back to their default experience.
    pub async fn resolve(&self, context: &Context, options: ResolveOptions) -> ResolveResult {
        let body = json!({
            "unitId": context.unit_id,
            "attributes": context.attributes,
            "variations": options.variations,
            "trackImpressions": options.track_impressions.unwrap_or(true),
        });
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            unit_id: String,
            #[serde(default)]
            assignments: BTreeMap<String, Assignment>,
            #[serde(default)]
            warnings: Vec<String>,
        }
        match self
            .inner
            .request::<Response>(
                reqwest::Method::POST,
                "/api/v1/resolve",
                Some(&body),
                self.inner.timeout,
            )
            .await
        {
            Ok(r) => {
                for w in &r.warnings {
                    self.inner.report(&Error::Warning(w.clone()));
                }
                let result = ResolveResult {
                    unit_id: r.unit_id,
                    assignments: r.assignments,
                    warnings: r.warnings,
                    error: None,
                };
                if let Some(journey) = &options.journey
                    && options.track_impressions != Some(false)
                {
                    journey.expose_result(&result);
                }
                result
            }
            Err(e) => {
                self.inner.report(&e);
                ResolveResult {
                    unit_id: context.unit_id.clone(),
                    error: Some(Arc::new(e)),
                    ..Default::default()
                }
            }
        }
    }

    /// Resolve one variation with its payload decoded into `P` (a struct with
    /// the variation's payload fields, or `serde_json::Value`). Never fails:
    /// the fallback is served when the service is unreachable, the variation
    /// is unknown, or the payload does not decode into `P`.
    pub async fn get_variant<P: DeserializeOwned>(
        &self,
        variation: &str,
        context: &Context,
        fallback: Fallback<P>,
    ) -> Assignment<P> {
        self.get_variant_with(variation, context, fallback, true)
            .await
    }

    /// Like [`get_variant`](Self::get_variant), without recording an impression:
    /// call [`track_impression`](Self::track_impression) when the variant is shown.
    pub async fn get_variant_deferred<P: DeserializeOwned>(
        &self,
        variation: &str,
        context: &Context,
        fallback: Fallback<P>,
    ) -> Assignment<P> {
        self.get_variant_with(variation, context, fallback, false)
            .await
    }

    async fn get_variant_with<P: DeserializeOwned>(
        &self,
        variation: &str,
        context: &Context,
        fallback: Fallback<P>,
        track_impressions: bool,
    ) -> Assignment<P> {
        let mut options = ResolveOptions::only([variation]);
        options.track_impressions = Some(track_impressions);
        let result = self.resolve(context, options).await;
        let (assignment, problem) = result.decode(variation, fallback);
        if let Some(e) = problem {
            self.inner.report(&e);
        }
        assignment
    }

    /// Start a journey: one per page load or request. See [`Journey`].
    pub fn journey(&self, options: JourneyOptions) -> Journey {
        self.ensure_worker();
        Journey::new(&self.inner, &self.inner.api_key, options)
    }

    /// List the service's variations with their payload schemas.
    pub async fn list_variations(&self) -> Result<Vec<VariationInfo>, Error> {
        #[derive(Deserialize)]
        struct Response {
            variations: Vec<VariationInfo>,
        }
        let r: Response = self
            .inner
            .request(
                reqwest::Method::GET,
                "/api/v1/variations",
                None,
                Duration::from_secs(10),
            )
            .await?;
        Ok(r.variations)
    }

    /// Record that a unit actually saw its variant (after resolving without impressions).
    pub fn track_impression(&self, unit_id: impl Into<String>, variation: impl Into<String>) {
        self.enqueue(json!({
            "type": "impression",
            "unitId": unit_id.into(),
            "variation": variation.into(),
            "timestamp": now_ms(),
        }));
    }

    /// Queue a conversion. Sent in batches; `flush().await` before a
    /// short-lived process or request handler ends.
    pub fn track(&self, conversion: Conversion) {
        if conversion.unit_id.trim().is_empty() || conversion.goal.trim().is_empty() {
            self.inner
                .report(&Error::Config("track() needs a unit id and a goal".into()));
            return;
        }
        let mut body = serde_json::to_value(&conversion).expect("conversion serializes");
        body["type"] = json!("conversion");
        if conversion.timestamp.is_none() {
            body["timestamp"] = json!(now_ms());
        }
        self.enqueue(body);
    }

    /// Send all queued events now. Returns once they are delivered (or dropped
    /// after an error that will not be retried).
    pub async fn flush(&self) {
        self.inner.flush().await;
    }

    /// Flush the queue. The background task stops when the last clone is dropped.
    pub async fn close(&self) {
        self.flush().await;
    }

    /// Events waiting to be sent.
    pub fn pending_events(&self) -> usize {
        self.inner.queue.lock().expect("queue lock").len()
    }

    fn enqueue(&self, body: Value) {
        let len = {
            let mut q = self.inner.queue.lock().expect("queue lock");
            if q.len() >= MAX_QUEUE {
                q.remove(0);
            }
            q.push(QueuedEvent {
                body,
                retried: false,
            });
            q.len()
        };
        self.ensure_worker();
        if len >= self.inner.max_batch_size || self.inner.flush_interval.is_zero() {
            self.inner.wake.notify_one();
        }
    }

    /// Start the background sender on the current Tokio runtime, once. Outside
    /// a runtime, events wait for an explicit `flush()`.
    fn ensure_worker(&self) {
        let mut started = self.inner.worker_started.lock().expect("worker lock");
        if *started {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        *started = true;
        // The task holds only a weak reference, so it ends once every clone of
        // the client is dropped (Inner's Drop wakes it to notice).
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        let wake = Arc::clone(&self.inner.wake);
        let interval = self.inner.flush_interval;
        handle.spawn(async move {
            loop {
                if interval.is_zero() {
                    wake.notified().await;
                } else {
                    let _ = tokio::time::timeout(interval, wake.notified()).await;
                }
                let Some(inner) = weak.upgrade() else { return };
                inner.flush().await;
            }
        });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

impl Inner {
    fn report(&self, e: &Error) {
        (self.on_error)(e);
    }

    /// Keep a journey that has events until they are sent.
    fn watch_journey(&self, journey: &Journey) {
        let mut list = self.journeys.lock().expect("journeys lock");
        if !list.iter().any(|j| Arc::ptr_eq(j, journey.shared())) {
            list.push(Arc::clone(journey.shared()));
        }
    }

    async fn flush(&self) {
        self.flush_events().await;
        let journeys: Vec<Arc<journey::Shared>> =
            self.journeys.lock().expect("journeys lock").clone();
        for j in &journeys {
            j.flush().await;
        }
        // Forget journeys that are sent; a journey still in use registers again.
        self.journeys
            .lock()
            .expect("journeys lock")
            .retain(|j| j.has_pending());
    }

    async fn flush_events(&self) {
        let _guard = self.send_lock.lock().await;
        loop {
            let batch: Vec<QueuedEvent> = {
                let mut q = self.queue.lock().expect("queue lock");
                let n = q.len().min(MAX_EVENTS_PER_REQUEST);
                q.drain(..n).collect()
            };
            if batch.is_empty() {
                return;
            }
            let body = json!({ "events": batch.iter().map(|e| &e.body).collect::<Vec<_>>() });
            #[derive(Deserialize)]
            struct Rejected {
                index: usize,
                error: String,
            }
            #[derive(Deserialize)]
            struct Response {
                #[serde(default)]
                rejected: Vec<Rejected>,
            }
            match self
                .request::<Response>(
                    reqwest::Method::POST,
                    "/api/v1/events",
                    Some(&body),
                    Duration::from_secs(10),
                )
                .await
            {
                Ok(r) => {
                    for x in r.rejected {
                        let kind = batch
                            .get(x.index)
                            .and_then(|e| e.body["type"].as_str())
                            .unwrap_or("?");
                        self.report(&Error::Warning(format!(
                            "{kind} event rejected: {}",
                            x.error
                        )));
                    }
                }
                Err(e) => {
                    self.report(&e);
                    // Retry once, on the next flush, for network and server errors.
                    if e.retryable() && !batch.iter().any(|x| x.retried) {
                        let mut q = self.queue.lock().expect("queue lock");
                        let retry = batch
                            .into_iter()
                            .map(|x| QueuedEvent { retried: true, ..x });
                        let rest: Vec<_> = q.drain(..).collect();
                        q.extend(retry);
                        q.extend(rest);
                        q.truncate(MAX_QUEUE);
                    }
                    return;
                }
            }
        }
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<T, Error> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base_url))
            .bearer_auth(&self.api_key)
            .timeout(timeout);
        if let Some(body) = body {
            req = req.json(body);
        }
        let res = req.send().await.map_err(|e| {
            if e.is_timeout() {
                Error::Timeout {
                    path: path.into(),
                    timeout,
                }
            } else {
                Error::Network {
                    path: path.into(),
                    source: e,
                }
            }
        })?;
        let status = res.status();
        let text = res.text().await.map_err(|e| {
            if e.is_timeout() {
                Error::Timeout {
                    path: path.into(),
                    timeout,
                }
            } else {
                Error::Network {
                    path: path.into(),
                    source: e,
                }
            }
        })?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_owned());
            return Err(Error::Api {
                path: path.into(),
                status: status.as_u16(),
                message,
            });
        }
        serde_json::from_str(&text)
            .map_err(|e| Error::Decode(format!("{path}: unexpected response: {e}")))
    }
}

/// A random id for an anonymous unit (store it, e.g. in a cookie, and reuse it).
pub fn random_unit_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_validates() {
        assert!(matches!(
            VariantClient::new("localhost:8080", "vk_x"),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            VariantClient::new("http://x", " "),
            Err(Error::Config(_))
        ));
        assert!(VariantClient::new("http://x/", "vk_x").is_ok());
    }

    #[test]
    fn decode_falls_back() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct P {
            headline: String,
        }
        let mut result = ResolveResult::default();
        result.assignments.insert(
            "hero".into(),
            Assignment {
                variant: Some("b".into()),
                payload: json!({ "headline": 3 }),
                in_experiment: true,
                reason: Reason::Bucketed,
            },
        );
        let (a, problem) = result.decode(
            "hero",
            Fallback::new(
                "control",
                P {
                    headline: "Hi".into(),
                },
            ),
        );
        assert_eq!(a.payload.headline, "Hi");
        assert_eq!(a.reason, Reason::Error);
        assert!(
            problem
                .unwrap()
                .to_string()
                .contains("does not match the expected type")
        );
        let a = result.get("missing", Fallback::new("control", json!(null)));
        assert!(a.is("control"));
    }

    #[test]
    fn unknown_reasons_parse() {
        let r: Reason = serde_json::from_value(json!("something_new")).unwrap();
        assert_eq!(r, Reason::Unknown);
        let r: Reason = serde_json::from_value(json!("targeting_mismatch")).unwrap();
        assert_eq!(r, Reason::TargetingMismatch);
    }
}
