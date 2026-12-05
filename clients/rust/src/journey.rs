//! Anonymous user journeys: navigation, interactions and outcomes, for funnels.
//!
//! ```no_run
//! # async fn run(variant: variant_client::VariantClient, session_id: &str, user_agent: &str) {
//! use variant_client::{JourneyContext, JourneyOptions, NO_PROPS, OutcomeStatus};
//!
//! // One journey per request, keyed by the app's own per-visit session id
//! // (sent only as an HMAC keyed with the API key).
//! let journey = variant.journey(JourneyOptions {
//!     session_key: Some(session_id.into()),
//!     context: JourneyContext::from_request(Some("https://shop.example/?utm_source=news"), None, Some(user_agent), None),
//! });
//! journey.navigate("/checkout");
//! journey.interact("add_to_cart", [("position", "hero")]);
//! journey.outcome("checkout", OutcomeStatus::Error, Some("card_declined"), NO_PROPS);
//! variant.flush().await;
//! # }
//! ```
//!
//! Nothing that identifies a person belongs in a journey: names, routes and
//! properties are declared in the service's catalog, routes are templates
//! (`/products/:id`), and errors are declared codes, never messages.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{Error, Inner, now_ms};

/// Most journey events kept per journey while the server is unreachable.
const MAX_QUEUE: usize = 1000;
const MAX_PER_REQUEST: usize = 500;

/// For an interaction or outcome without properties.
pub const NO_PROPS: [(&str, Value); 0] = [];

/// How an outcome ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutcomeStatus {
    Success,
    Error,
    Abandoned,
}

/// Campaign tags from the landing URL.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Utm {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub campaign: Option<String>,
    /// Read only with [`JourneyContext::with_utm_term_and_content`], kept only
    /// when the service allows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

impl Utm {
    fn is_empty(&self) -> bool {
        *self == Utm::default()
    }
}

/// Coarse facts about the visit. No field identifies anyone.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyContext {
    /// mobile, tablet, desktop or other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    /// Primary language subtag, e.g. "sv".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Utm::is_empty")]
    pub utm: Utm,
    /// The referring site's domain, e.g. "google.com".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// Context parameters the service keeps on journeys, e.g. `plan`.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub attributes: Map<String, Value>,
}

impl JourneyContext {
    /// Context from what a request carries: the full URL (only its `utm_*`
    /// parameters are read), the Referer header (only another site's domain is
    /// kept), the User-Agent (device class, OS and browser family only) and
    /// Accept-Language (the first language subtag).
    pub fn from_request(
        url: Option<&str>,
        referrer: Option<&str>,
        user_agent: Option<&str>,
        accept_language: Option<&str>,
    ) -> Self {
        Self::read(url, referrer, user_agent, accept_language, false)
    }

    /// Like [`from_request`](Self::from_request), also reading `utm_term` and
    /// `utm_content` (they often carry search terms: off unless asked for).
    pub fn with_utm_term_and_content(
        url: Option<&str>,
        referrer: Option<&str>,
        user_agent: Option<&str>,
        accept_language: Option<&str>,
    ) -> Self {
        Self::read(url, referrer, user_agent, accept_language, true)
    }

    fn read(
        url: Option<&str>,
        referrer: Option<&str>,
        user_agent: Option<&str>,
        accept_language: Option<&str>,
        extended_utm: bool,
    ) -> Self {
        let mut ctx = JourneyContext::default();
        if let Some(ua) = user_agent.filter(|u| !u.is_empty()) {
            let (device, os, browser) = from_user_agent(ua);
            ctx.device = Some(device.into());
            ctx.os = Some(os.into());
            ctx.browser = Some(browser.into());
        }
        ctx.language = accept_language
            .and_then(|l| l.split(',').next())
            .map(|l| {
                l.trim()
                    .split(['-', '_'])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase()
            })
            .filter(|l| !l.is_empty());
        let host = url.and_then(host_of);
        if let Some(query) = url
            .and_then(|u| u.split_once('?'))
            .map(|(_, q)| q.split('#').next().unwrap_or(""))
        {
            for pair in query.split('&') {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let v = percent_decode(&v.replace('+', " ")).trim().to_lowercase();
                if v.is_empty() {
                    continue;
                }
                let v: String = v.chars().take(64).collect();
                match k {
                    "utm_source" => ctx.utm.source = Some(v),
                    "utm_medium" => ctx.utm.medium = Some(v),
                    "utm_campaign" => ctx.utm.campaign = Some(v),
                    "utm_term" if extended_utm => ctx.utm.term = Some(v),
                    "utm_content" if extended_utm => ctx.utm.content = Some(v),
                    _ => {}
                }
            }
        }
        ctx.referrer = referrer
            .and_then(host_of)
            .filter(|r| Some(r) != host.as_ref())
            .map(|r| r.strip_prefix("www.").map(str::to_owned).unwrap_or(r));
        ctx
    }

    fn is_empty(&self) -> bool {
        *self == JourneyContext::default()
    }
}

/// A URL's lowercase hostname.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if host.starts_with('[') {
        host.split(']').next()?.trim_start_matches('[')
    } else {
        host.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("x"), 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Device class, OS family and browser family: never versions.
pub fn from_user_agent(ua: &str) -> (&'static str, &'static str, &'static str) {
    let has = |s: &str| ua.contains(s);
    let lower = ua.to_ascii_lowercase();
    let device = if lower.contains("ipad") || lower.contains("tablet") {
        "tablet"
    } else if lower.contains("mobi")
        || has("iPhone")
        || has("iPod")
        || (has("Android") && has("Mobile"))
    {
        "mobile"
    } else if has("Android") {
        "tablet"
    } else if lower.contains("bot") || lower.contains("crawl") || lower.contains("spider") {
        "other"
    } else {
        "desktop"
    };
    let os = if has("iPhone") || has("iPad") || has("iPod") {
        "iOS"
    } else if has("Android") {
        "Android"
    } else if has("CrOS") {
        "ChromeOS"
    } else if has("Windows") {
        "Windows"
    } else if has("Mac OS X") || has("Macintosh") {
        "macOS"
    } else if has("Linux") {
        "Linux"
    } else {
        "other"
    };
    let browser = if has("Edg/") {
        "Edge"
    } else if has("OPR/") || has("Opera") {
        "Opera"
    } else if has("SamsungBrowser") {
        "Samsung"
    } else if has("Firefox") || has("FxiOS") {
        "Firefox"
    } else if has("Chrome") || has("CriOS") || has("Chromium") {
        "Chrome"
    } else if has("Safari") {
        "Safari"
    } else {
        "other"
    };
    (device, os, browser)
}

/// A path reduced to a route template: the query string and fragment are
/// dropped, and id-like segments (numbers, UUIDs, emails, phone numbers,
/// long tokens) become `:id`.
pub fn normalize_route(path: &str) -> String {
    let bare = path.split(['?', '#']).next().unwrap_or("/");
    let segments: Vec<String> = bare
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with(':') || !id_like(s) {
                s.to_owned()
            } else {
                ":id".to_owned()
            }
        })
        .collect();
    format!("/{}", segments.join("/"))
}

fn id_like(segment: &str) -> bool {
    let s = percent_decode(segment);
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if has_uuid(&s) || s.contains('@') || has_phone(&s) {
        return true;
    }
    s.len() >= 16
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && s.chars().any(|c| c.is_ascii_digit())
        && s.chars().any(|c| c.is_ascii_alphabetic())
}

fn has_uuid(s: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let b = s.as_bytes();
    (0..b.len()).any(|start| {
        let mut i = start;
        for (g, len) in GROUPS.iter().enumerate() {
            if g > 0 {
                if b.get(i) != Some(&b'-') {
                    return false;
                }
                i += 1;
            }
            if i + len > b.len() || !b[i..i + len].iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            i += len;
        }
        true
    })
}

/// A digit, at least 7 digits or phone punctuation, then a digit.
fn has_phone(s: &str) -> bool {
    let allowed = |c: char| c.is_ascii_digit() || " ().+-".contains(c);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !allowed(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && allowed(chars[i]) {
            i += 1;
        }
        let run = &chars[start..i];
        let first = run.iter().position(char::is_ascii_digit);
        let last = run.iter().rposition(char::is_ascii_digit);
        if let (Some(a), Some(b)) = (first, last)
            && b >= a + 8
        {
            return true;
        }
    }
    false
}

/// HMAC-SHA256, hex encoded.
fn hmac_hex(key: &str, message: &str) -> String {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut k = key.as_bytes().to_vec();
    if k.len() > BLOCK {
        k = Sha256::digest(&k).to_vec();
    }
    k.resize(BLOCK, 0);
    let pad = |byte: u8| k.iter().map(|b| b ^ byte).collect::<Vec<u8>>();
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message.as_bytes())
        .finalize();
    let outer = Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize();
    outer.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// How a journey finds its session.
#[derive(Debug, Clone, Default)]
pub struct JourneyOptions {
    /// The app's own **per-visit** session id (never a user id: that would link
    /// visits). Sent only as an HMAC keyed with the API key. Without it the
    /// journey is its own session.
    pub session_key: Option<String>,
    /// Sent with the journey's first batch.
    pub context: JourneyContext,
}

/// One page load or request of a visit. Cheap to clone; events are sent with
/// the client's other events, and by [`VariantClient::flush`](crate::VariantClient::flush).
#[derive(Clone)]
pub struct Journey {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Journey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journey")
            .field("page", &self.shared.page)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Shared {
    client: Weak<Inner>,
    page: String,
    session_id: String,
    context: Option<Value>,
    state: Mutex<State>,
    /// One batch at a time, in order.
    send_lock: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    seq: i64,
    queue: Vec<Value>,
    retried: HashSet<i64>,
    unsampled: bool,
}

impl Journey {
    pub(crate) fn new(client: &Arc<Inner>, api_key: &str, options: JourneyOptions) -> Self {
        let session_id = match options.session_key.as_deref().map(str::trim) {
            Some(key) if !key.is_empty() => format!("k_{}", hmac_hex(api_key, key)),
            _ => format!("s_{}", random_token()),
        };
        let context = (!options.context.is_empty())
            .then(|| serde_json::to_value(&options.context).expect("context serializes"));
        Journey {
            shared: Arc::new(Shared {
                client: Arc::downgrade(client),
                page: format!("p_{}", random_token()),
                session_id,
                context,
                state: Mutex::new(State::default()),
                send_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Add an exposure for a [`get_variant`](crate::VariantClient::get_variant)
    /// result, if it is in an experiment.
    pub fn expose_assignment<P>(&self, variation: &str, assignment: &crate::Assignment<P>) {
        if assignment.in_experiment
            && let Some(variant) = &assignment.variant
        {
            self.expose(variation, variant);
        }
    }

    /// The user reached a screen. Pass the route template (`/products/:id`);
    /// a concrete path is reduced to one before it is sent.
    pub fn navigate(&self, route: &str) {
        self.push(json!({ "type": "navigation", "route": normalize_route(route) }));
    }

    /// The user did something: a declared interaction with declared properties.
    pub fn interact<K, V, I>(&self, name: &str, props: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<Value>,
    {
        let mut event = json!({ "type": "interaction", "name": name });
        add_props(&mut event, props);
        self.push(event);
    }

    /// A task ended: success, error (with a declared code, never a message) or abandoned.
    pub fn outcome<K, V, I>(&self, name: &str, status: OutcomeStatus, code: Option<&str>, props: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<Value>,
    {
        let mut event = json!({ "type": "outcome", "name": name, "status": status });
        if let Some(code) = code {
            event["code"] = json!(code);
        }
        add_props(&mut event, props);
        self.push(event);
    }

    /// The session saw a variant of a running experiment.
    pub fn expose(&self, variation: &str, variant: &str) {
        self.push(json!({ "type": "exposure", "variation": variation, "variant": variant }));
    }

    /// Add the exposures of a resolve result: assignments in an experiment.
    pub fn expose_result(&self, result: &crate::ResolveResult) {
        for (variation, a) in &result.assignments {
            if a.in_experiment
                && let Some(variant) = &a.variant
            {
                self.expose(variation, variant);
            }
        }
    }

    /// Events waiting to be sent.
    pub fn pending_events(&self) -> usize {
        self.shared.state.lock().expect("journey lock").queue.len()
    }

    /// Send this journey's queued events now.
    pub async fn flush(&self) {
        self.shared.flush().await;
    }

    fn push(&self, mut event: Value) {
        let Some(client) = self.shared.client.upgrade() else {
            return;
        };
        let len = {
            let mut s = self.shared.state.lock().expect("journey lock");
            if s.unsampled {
                return;
            }
            if s.queue.len() >= MAX_QUEUE {
                s.queue.remove(0);
            }
            event["seq"] = json!(s.seq);
            event["t"] = json!(now_ms());
            s.seq += 1;
            s.queue.push(event);
            s.queue.len()
        };
        client.watch_journey(self);
        if len >= client.max_batch_size || client.flush_interval.is_zero() {
            client.wake.notify_one();
        }
    }
}

fn add_props<K, V, I>(event: &mut Value, props: I)
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<Value>,
{
    let props: Map<String, Value> = props
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    if !props.is_empty() {
        event["props"] = Value::Object(props);
    }
}

impl Shared {
    pub(crate) fn has_pending(&self) -> bool {
        !self.state.lock().expect("journey lock").queue.is_empty()
    }

    pub(crate) async fn flush(&self) {
        let Some(client) = self.client.upgrade() else {
            return;
        };
        let _guard = self.send_lock.lock().await;
        loop {
            let events: Vec<Value> = {
                let mut s = self.state.lock().expect("journey lock");
                let n = s.queue.len().min(MAX_PER_REQUEST);
                s.queue.drain(..n).collect()
            };
            if events.is_empty() {
                return;
            }
            let mut body = json!({
                "page": self.page,
                "session": { "id": self.session_id },
                "events": events,
            });
            // The context goes with the first batch, and with its retry.
            if let Some(ctx) = &self.context
                && events.iter().any(|e| e["seq"] == 0)
            {
                body["context"] = ctx.clone();
            }
            #[derive(Deserialize)]
            struct Rejected {
                index: usize,
                error: String,
            }
            #[derive(Deserialize)]
            struct Dropped {
                index: Option<usize>,
                fields: Vec<String>,
            }
            #[derive(Deserialize)]
            struct Response {
                #[serde(default)]
                rejected: Vec<Rejected>,
                #[serde(default)]
                dropped: Vec<Dropped>,
                #[serde(default = "yes")]
                sampled: bool,
            }
            fn yes() -> bool {
                true
            }
            let kind = |i: usize| {
                events
                    .get(i)
                    .and_then(|e| e["type"].as_str())
                    .unwrap_or("?")
                    .to_owned()
            };
            match client
                .request::<Response>(
                    reqwest::Method::POST,
                    "/api/v1/journeys",
                    Some(&body),
                    Duration::from_secs(10),
                )
                .await
            {
                Ok(r) => {
                    for x in r.rejected {
                        client.report(&Error::Warning(format!(
                            "journey event {} rejected: {}",
                            kind(x.index),
                            x.error
                        )));
                    }
                    for d in r.dropped {
                        let what = d
                            .index
                            .map(|i| format!("journey event {}", kind(i)))
                            .unwrap_or("context".into());
                        client.report(&Error::Warning(format!(
                            "{what}: dropped {} (not in the catalog, or not allowed)",
                            d.fields.join(", ")
                        )));
                    }
                    let mut s = self.state.lock().expect("journey lock");
                    for e in &events {
                        if let Some(seq) = e["seq"].as_i64() {
                            s.retried.remove(&seq);
                        }
                    }
                    if !r.sampled {
                        // Outside the service's sample: nothing more is kept.
                        s.unsampled = true;
                        s.queue.clear();
                        return;
                    }
                }
                Err(e) => {
                    client.report(&e);
                    let mut s = self.state.lock().expect("journey lock");
                    let seqs: Vec<i64> = events.iter().filter_map(|e| e["seq"].as_i64()).collect();
                    // Same page and seqs: the server records a retried batch once.
                    if e.retryable() && !seqs.iter().any(|q| s.retried.contains(q)) {
                        s.retried.extend(seqs);
                        let rest = std::mem::take(&mut s.queue);
                        s.queue.extend(events);
                        s.queue.extend(rest);
                        s.queue.truncate(MAX_QUEUE);
                    } else {
                        for q in seqs {
                            s.retried.remove(&q);
                        }
                    }
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hmac_hex("Jefe", "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn paths_become_templates() {
        assert_eq!(
            normalize_route("/products/42?ref=mail#top"),
            "/products/:id"
        );
        assert_eq!(
            normalize_route("/u/anna%40example.com/orders"),
            "/u/:id/orders"
        );
        assert_eq!(
            normalize_route("/o/3f9c1e7a-5b2d-4c6e-8f0a-1b2c3d4e5f60"),
            "/o/:id"
        );
        assert_eq!(normalize_route("/call/+46 70-123 45 67"), "/call/:id");
        assert_eq!(normalize_route("/t/a1b2c3d4e5f6g7h8i9"), "/t/:id");
        assert_eq!(
            normalize_route("/products/:id/reviews"),
            "/products/:id/reviews"
        );
        assert_eq!(
            normalize_route("/blog/how-to-brew-coffee"),
            "/blog/how-to-brew-coffee"
        );
        assert_eq!(normalize_route(""), "/");
    }

    #[test]
    fn request_context_keeps_tags_and_another_sites_domain() {
        let ua = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1";
        let ctx = JourneyContext::from_request(
            Some(
                "https://shop.example/?utm_source=Newsletter&utm_campaign=dec-sale&utm_term=Blue+Mugs&email=a%40b.se",
            ),
            Some("https://www.google.com/search?q=mugs"),
            Some(ua),
            Some("sv-SE,sv;q=0.9"),
        );
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({
                "device": "mobile", "os": "iOS", "browser": "Safari", "language": "sv",
                "utm": { "source": "newsletter", "campaign": "dec-sale" },
                "referrer": "google.com"
            })
        );
        let ctx = JourneyContext::with_utm_term_and_content(
            Some("https://shop.example/?utm_term=Blue+Mugs"),
            Some("https://shop.example/cart"),
            None,
            None,
        );
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({ "utm": { "term": "blue mugs" } })
        );
    }

    #[test]
    fn user_agents_give_families_only() {
        assert_eq!(
            from_user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36 Edg/131.0"
            ),
            ("desktop", "Windows", "Edge")
        );
        assert_eq!(
            from_user_agent(
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) Chrome/131.0 Mobile Safari/537.36"
            ),
            ("mobile", "Android", "Chrome")
        );
    }
}
