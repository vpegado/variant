//! User journeys: navigation, interactions, outcomes and exposures, grouped
//! into sessions, for funnels and flows (issue #9).
//!
//! The data is only useful in aggregate, so the API is built to make personal
//! data hard to send and impossible to link to a person:
//!
//! - **No identifiers.** Nothing a journey stores is a unit id, user id, IP,
//!   user agent or cookie, and the client keeps nothing in browser storage.
//! - **Sessions from hashes.** A batch finds its session by a key: a keyed
//!   hash of the app's own session id (`k_…`, server-side apps), a random id
//!   that lives in one page's memory (`s_…`, single-page apps), or, by
//!   default, `sha256(daily salt, service, IP, user agent)`. The salt is random,
//!   changes every UTC day and the old one is deleted, so the hash can't be
//!   reversed or linked across days. Only hashes are stored.
//! - **Allow-list.** Names, routes, properties and error codes must be in the
//!   service's catalog. Unknown names are kept without properties and listed
//!   as undeclared; unknown properties and codes are dropped.
//! - **PII guard.** Every free string (routes, names, UTM values, referrers)
//!   is checked for email addresses, URLs with query strings, UUIDs, long
//!   digit runs and token-like strings, and refused if it has any. Refusals
//!   are counted per reason in `journey_rejections`.
//!
//! UTM tags are sent only by the page load whose URL has them; later page
//! loads of the visit hash to the same session and so join its campaign. A
//! page load with a different campaign starts a new session.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Mutex;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqliteConnection};

use crate::AppState;
use crate::api::{ApiError, ServiceAuth, parse_body};
use crate::config_cache::ServiceConfig;
use crate::db::{self, Db, Write};

/// Events per request.
pub const MAX_EVENTS: usize = 500;
/// Events per session; more are dropped and counted.
pub const MAX_SESSION_EVENTS: i64 = 1_000;
/// Properties kept per event.
pub const MAX_PROPS: usize = 8;
/// Inactivity after which a session ends.
pub const SESSION_IDLE_MS: i64 = 30 * 60 * 1000;
/// A session ends this long after it started, active or not.
pub const SESSION_MAX_MS: i64 = 4 * 3600 * 1000;
/// Undeclared names kept per service; past it, events keep no name.
pub const MAX_UNDECLARED: i64 = 1_000;
/// Client timestamps older than this are replaced by the server's time.
const MAX_EVENT_AGE_MS: i64 = 24 * 3600 * 1000;
const DAY_MS: i64 = 24 * 3600 * 1000;

// ---------------------------------------------------------------------------
// Where requests come from

/// Which headers carry the client's address, set with `VARIANT_TRUSTED_PROXY`.
/// Only the session hash uses it, and it is never stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrustedProxy {
    /// No proxy: the TCP peer's address.
    #[default]
    None,
    /// Cloudflare: `CF-Connecting-IP`, and the country from `CF-IPCountry`.
    Cloudflare,
    /// A reverse proxy that sets `X-Forwarded-For` (its first address).
    Forwarded,
}

impl TrustedProxy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Some(Self::None),
            "cloudflare" => Some(Self::Cloudflare),
            "forwarded" | "x-forwarded-for" => Some(Self::Forwarded),
            _ => None,
        }
    }
}

/// Shared state of the journeys API.
#[derive(Debug, Default)]
pub struct JourneyState {
    pub trusted_proxy: TrustedProxy,
    /// Today's salt, once read: (UTC day, salt).
    salt: Mutex<Option<(i64, String)>>,
}

impl JourneyState {
    pub fn new(trusted_proxy: TrustedProxy) -> Self {
        Self {
            trusted_proxy,
            salt: Mutex::default(),
        }
    }

    /// The salt for `day`, made on first use. Older salts are deleted then.
    async fn salt(&self, db: &Db, day: i64) -> sqlx::Result<String> {
        if let Some((d, salt)) = self.salt.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && *d == day
        {
            return Ok(salt.clone());
        }
        let fresh = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        // Another process may have made today's salt first: keep that one.
        sqlx::query("INSERT OR IGNORE INTO journey_salts (day, salt) VALUES (?1, ?2)")
            .bind(day)
            .bind(&fresh)
            .execute(db)
            .await?;
        let salt: String = sqlx::query_scalar("SELECT salt FROM journey_salts WHERE day = ?1")
            .bind(day)
            .fetch_one(db)
            .await?;
        sqlx::query("DELETE FROM journey_salts WHERE day < ?1")
            .bind(day)
            .execute(db)
            .await?;
        *self.salt.lock().unwrap_or_else(|e| e.into_inner()) = Some((day, salt.clone()));
        Ok(salt)
    }
}

/// The client's address, user agent and country, used for the session hash
/// and the country, then dropped.
pub struct ClientMeta {
    ip: Option<String>,
    user_agent: String,
    country: Option<String>,
}

impl FromRequestParts<AppState> for ClientMeta {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(client_meta(
            &parts.headers,
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
            state.journeys.trusted_proxy,
        ))
    }
}

fn client_meta(headers: &HeaderMap, peer: Option<SocketAddr>, proxy: TrustedProxy) -> ClientMeta {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let ip = match proxy {
        TrustedProxy::None => peer.map(|p| p.ip().to_string()),
        TrustedProxy::Cloudflare => header("cf-connecting-ip").map(str::to_owned),
        TrustedProxy::Forwarded => header("x-forwarded-for")
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
    };
    let country = match proxy {
        TrustedProxy::Cloudflare => header("cf-ipcountry")
            .filter(|c| c.len() == 2 && c.chars().all(|c| c.is_ascii_alphabetic()))
            // XX: unknown; T1: Tor.
            .filter(|c| !c.eq_ignore_ascii_case("xx") && !c.eq_ignore_ascii_case("t1"))
            .map(str::to_ascii_uppercase),
        _ => None,
    };
    ClientMeta {
        ip,
        user_agent: header("user-agent").unwrap_or_default().to_owned(),
        country,
    }
}

// ---------------------------------------------------------------------------
// The PII guard

/// Why a string looks like it carries personal data, if it does.
pub fn pii(s: &str) -> Option<&'static str> {
    let lower = s.to_ascii_lowercase();
    if looks_like_email(&lower) {
        return Some("email");
    }
    if lower.contains("://") || ['?', '=', '&'].iter().any(|c| lower.contains(*c)) {
        return Some("url");
    }
    if has_uuid(&lower) {
        return Some("uuid");
    }
    if has_ipv4(&lower) {
        return Some("ip");
    }
    if longest_digit_run(&lower) >= 9 {
        return Some("digits");
    }
    if has_token(&lower) {
        return Some("token");
    }
    None
}

fn looks_like_email(s: &str) -> bool {
    let s = s.replace("%40", "@");
    s.match_indices('@').any(|(i, _)| {
        let before = &s[..i];
        let after = &s[i + 1..];
        before
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
            && after
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
                .next()
                .is_some_and(|domain| {
                    domain
                        .split_once('.')
                        .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
                })
    })
}

fn has_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(36).any(|w| {
        w.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
    })
}

/// Four numbers of 1–3 digits up to 255 joined by dots, like 192.0.2.1.
fn has_ipv4(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .any(|chunk| {
            let mut run = 0;
            for part in chunk.split('.') {
                let octet =
                    (1..=3).contains(&part.len()) && part.parse::<u16>().is_ok_and(|n| n <= 255);
                run = if octet { run + 1 } else { 0 };
                if run == 4 {
                    return true;
                }
            }
            false
        })
}

/// The most digits in a row, where spaces, dashes, dots, plus signs and
/// brackets between them don't break the row (phone and card numbers).
fn longest_digit_run(s: &str) -> usize {
    let (mut best, mut run) = (0, 0);
    for c in s.chars() {
        if c.is_ascii_digit() {
            run += 1;
            best = best.max(run);
        } else if !" -.+()".contains(c) {
            run = 0;
        }
    }
    best
}

/// 16 or more letters and digits in a row, mixing both: an id or a token.
fn has_token(s: &str) -> bool {
    s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        w.len() >= 16
            && w.chars().any(|c| c.is_ascii_digit())
            && w.chars().any(|c| c.is_ascii_alphabetic())
    })
}

// ---------------------------------------------------------------------------
// The catalog

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Route,
    Interaction,
    Outcome,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Route => "route",
            Kind::Interaction => "interaction",
            Kind::Outcome => "outcome",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "route" => Some(Kind::Route),
            "interaction" => Some(Kind::Interaction),
            "outcome" => Some(Kind::Outcome),
            _ => None,
        }
    }
}

/// What values a property may have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum PropSpec {
    /// One of the declared strings.
    Enum {
        values: Vec<String>,
    },
    Boolean,
    /// A number, stored as the bucket it falls in: with buckets `[1, 5]`,
    /// `<1`, `1..5` (1 ≤ n < 5) or `5+`.
    Number {
        buckets: Vec<f64>,
    },
}

/// A catalog entry as people declare it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EntrySpec {
    pub kind: Kind,
    /// A route template (`/products/:id`), or an interaction or outcome name.
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub properties: BTreeMap<String, PropSpec>,
    /// Error codes an outcome may carry.
    #[serde(default)]
    pub codes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub id: i64,
    pub declared: bool,
    pub spec: EntrySpec,
}

#[derive(FromRow)]
struct CatalogRow {
    id: i64,
    kind: String,
    name: String,
    declared: bool,
    description: String,
    properties: String,
    codes: String,
}

impl CatalogRow {
    fn into_entry(self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            id: self.id,
            declared: self.declared,
            spec: EntrySpec {
                kind: Kind::parse(&self.kind)?,
                name: self.name,
                description: self.description,
                properties: serde_json::from_str(&self.properties).unwrap_or_default(),
                codes: serde_json::from_str(&self.codes).unwrap_or_default(),
            },
        })
    }
}

/// A service's catalog entries, declared ones first, each kind by name.
pub async fn list_catalog(db: &Db, service_id: i64) -> db::Result<Vec<CatalogEntry>> {
    let rows: Vec<CatalogRow> = sqlx::query_as(
        "SELECT id, kind, name, declared, description, properties, codes FROM journey_catalog
          WHERE service_id = ?1 ORDER BY declared DESC, kind, name",
    )
    .bind(service_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(CatalogRow::into_entry)
        .collect())
}

/// Declare an entry, or change a declared one. An undeclared entry of the
/// same name becomes declared, keeping its id and so its events.
pub async fn declare(db: &Db, service_id: i64, spec: &EntrySpec) -> db::Result<()> {
    sqlx::query(
        "INSERT INTO journey_catalog (service_id, kind, name, declared, description, properties, codes, created_at)
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7)
         ON CONFLICT (service_id, kind, name) DO UPDATE SET
           declared = 1, description = excluded.description,
           properties = excluded.properties, codes = excluded.codes",
    )
    .bind(service_id)
    .bind(spec.kind.as_str())
    .bind(&spec.name)
    .bind(&spec.description)
    .bind(serde_json::to_string(&spec.properties).expect("serializable"))
    .bind(serde_json::to_string(&spec.codes).expect("serializable"))
    .bind(db::now_ms())
    .execute(db)
    .await?;
    Ok(())
}

/// Remove a declared entry. Its events stay, without a name.
pub async fn remove(db: &Db, service_id: i64, kind: Kind, name: &str) -> db::Result<bool> {
    let done = sqlx::query(
        "DELETE FROM journey_catalog WHERE service_id = ?1 AND kind = ?2 AND name = ?3",
    )
    .bind(service_id)
    .bind(kind.as_str())
    .bind(name)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Check an entry before it is declared.
pub fn check_entry(spec: &EntrySpec) -> Result<(), String> {
    let name = spec.name.as_str();
    match spec.kind {
        Kind::Route => check_route_template(name)?,
        Kind::Interaction | Kind::Outcome => {
            if !valid_name(name) {
                return Err(format!(
                    "“{name}”: names are 1–64 letters, digits, _ . : and -, starting with a letter or digit"
                ));
            }
        }
    }
    if let Some(reason) = pii(name) {
        return Err(format!("“{name}” looks like personal data ({reason})"));
    }
    if spec.description.chars().count() > 200 {
        return Err(format!(
            "“{name}”: description is longer than 200 characters"
        ));
    }
    if spec.kind == Kind::Route && !spec.properties.is_empty() {
        return Err(format!("route “{name}”: routes have no properties"));
    }
    if spec.kind != Kind::Outcome && !spec.codes.is_empty() {
        return Err(format!("“{name}”: only outcomes have error codes"));
    }
    if spec.properties.len() > MAX_PROPS {
        return Err(format!("“{name}”: at most {MAX_PROPS} properties"));
    }
    for (key, prop) in &spec.properties {
        if !valid_prop_key(key) {
            return Err(format!(
                "“{name}”: property “{key}” must start with a letter and use letters, digits and _ (max 32)"
            ));
        }
        match prop {
            PropSpec::Boolean => {}
            PropSpec::Enum { values } => {
                if values.is_empty() || values.len() > 50 {
                    return Err(format!("“{name}”.{key}: an enum has 1–50 values"));
                }
                for v in values {
                    if !valid_value(v) {
                        return Err(format!(
                            "“{name}”.{key}: value “{v}” must be 1–64 letters, digits, _ . : / and -"
                        ));
                    }
                    if let Some(reason) = pii(v) {
                        return Err(format!(
                            "“{name}”.{key}: value “{v}” looks like personal data ({reason})"
                        ));
                    }
                }
                if values.iter().collect::<HashSet<_>>().len() != values.len() {
                    return Err(format!("“{name}”.{key}: enum values repeat"));
                }
            }
            PropSpec::Number { buckets } => {
                if buckets.is_empty() || buckets.len() > 20 {
                    return Err(format!(
                        "“{name}”.{key}: a number has 1–20 bucket bounds (it is stored as its bucket, never as itself)"
                    ));
                }
                if buckets.iter().any(|b| !b.is_finite())
                    || buckets.windows(2).any(|w| w[0] >= w[1])
                {
                    return Err(format!(
                        "“{name}”.{key}: bucket bounds must be finite and increasing"
                    ));
                }
            }
        }
    }
    if spec.codes.len() > 100 {
        return Err(format!("“{name}”: at most 100 error codes"));
    }
    for code in &spec.codes {
        if !valid_value(code) || code.contains('/') {
            return Err(format!(
                "“{name}”: code “{code}” must be 1–64 letters, digits, _ . : and -"
            ));
        }
        if let Some(reason) = pii(code) {
            return Err(format!(
                "“{name}”: code “{code}” looks like personal data ({reason})"
            ));
        }
    }
    Ok(())
}

fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    (1..=64).contains(&s.len())
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

fn valid_prop_key(s: &str) -> bool {
    let mut chars = s.chars();
    (1..=32).contains(&s.len())
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn valid_value(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.:/-".contains(c))
}

/// A path segment: letters, digits, `. _ ~ -`, and `%` for percent-encoded
/// characters (the guard decodes `%40`).
fn valid_segment(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "._~-%".contains(c))
}

/// `/`, `/products/:id`, `/blog/:slug/comments`.
fn check_route_template(t: &str) -> Result<(), String> {
    let ok = t.starts_with('/')
        && t.len() <= 200
        && t[1..].split('/').enumerate().all(|(i, seg)| {
            (seg.is_empty() && i == 0 && t == "/")
                || seg
                    .strip_prefix(':')
                    .map(valid_prop_key)
                    .unwrap_or_else(|| !seg.is_empty() && valid_segment(seg))
        });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "route “{t}”: a route template starts with /, has no query string, and its segments are letters, digits, . _ ~ - or a :param"
        ))
    }
}

/// The declared catalog, as the API validates against it.
#[derive(Debug, Default)]
pub struct Catalog {
    entries: HashMap<(Kind, String), CatalogEntry>,
    /// Route templates split into segments, `None` for a `:param`.
    routes: Vec<(Vec<Option<String>>, i64)>,
}

impl Catalog {
    pub async fn load(db: &Db, service_id: i64) -> db::Result<Self> {
        let mut catalog = Catalog::default();
        for entry in list_catalog(db, service_id).await? {
            if !entry.declared {
                continue;
            }
            if entry.spec.kind == Kind::Route {
                let segments = route_segments(&entry.spec.name)
                    .map(|s| (!s.starts_with(':')).then(|| s.to_owned()))
                    .collect();
                catalog.routes.push((segments, entry.id));
            }
            catalog
                .entries
                .insert((entry.spec.kind, entry.spec.name.clone()), entry);
        }
        // Literal segments win over parameters: /products/new before /products/:id.
        catalog
            .routes
            .sort_by_key(|(segs, _)| segs.iter().filter(|s| s.is_none()).count());
        Ok(catalog)
    }

    fn get(&self, kind: Kind, name: &str) -> Option<&CatalogEntry> {
        self.entries.get(&(kind, name.to_owned()))
    }

    /// The declared template a route is, or that a concrete path matches.
    fn match_route(&self, route: &str) -> Option<i64> {
        if let Some(e) = self.get(Kind::Route, route) {
            return Some(e.id);
        }
        let path: Vec<&str> = route_segments(route).collect();
        self.routes
            .iter()
            .find(|(segs, _)| {
                segs.len() == path.len()
                    && segs
                        .iter()
                        .zip(&path)
                        .all(|(s, p)| s.as_deref().is_none_or(|lit| lit == *p) && !p.is_empty())
            })
            .map(|(_, id)| *id)
    }
}

fn route_segments(route: &str) -> impl Iterator<Item = &str> {
    route
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Session context

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Utm {
    pub source: Option<String>,
    pub medium: Option<String>,
    pub campaign: Option<String>,
    /// Only when the service keeps them (they often carry search terms).
    pub term: Option<String>,
    pub content: Option<String>,
}

impl Utm {
    fn is_empty(&self) -> bool {
        self.source.is_none()
            && self.medium.is_none()
            && self.campaign.is_none()
            && self.term.is_none()
            && self.content.is_none()
    }
}

/// A service's journey settings.
#[derive(Debug, Clone, Copy)]
pub struct JourneySettings {
    /// Counts drawn from fewer sessions are hidden.
    pub min_group: i64,
    /// Keep utm_term and utm_content.
    pub utm_extended: bool,
    /// Raw sessions and events are kept this many days (rollups for good).
    pub retention_days: i64,
    /// Share of sessions recorded, in (0, 1].
    pub sample_rate: f64,
}

impl PartialEq for JourneySettings {
    fn eq(&self, other: &Self) -> bool {
        self.min_group == other.min_group
            && self.utm_extended == other.utm_extended
            && self.retention_days == other.retention_days
            && self.sample_rate.to_bits() == other.sample_rate.to_bits()
    }
}

impl Eq for JourneySettings {}

impl JourneySettings {
    /// Why these settings can't be saved, if they can't.
    pub fn check(&self) -> Result<(), String> {
        if !(LOWEST_MIN_GROUP..=1000).contains(&self.min_group) {
            return Err(format!(
                "the minimum group size is {LOWEST_MIN_GROUP}–1000 sessions"
            ));
        }
        if !(1..=MAX_RETENTION_DAYS).contains(&self.retention_days) {
            return Err(format!("raw journeys are kept 1–{MAX_RETENTION_DAYS} days"));
        }
        if !(LOWEST_SAMPLE_RATE..=1.0).contains(&self.sample_rate) {
            return Err("the sample rate is 0.01–1 (1–100 % of sessions)".into());
        }
        Ok(())
    }
}

pub const DEFAULT_RETENTION_DAYS: i64 = 30;
pub const MAX_RETENTION_DAYS: i64 = 400;
/// The lowest sample rate a service can set (1 %).
pub const LOWEST_SAMPLE_RATE: f64 = 0.01;

/// Whether a session with this key is recorded at `rate`: the same answer for
/// every batch of the session, and for every session of a derived key that day.
pub fn sampled(key_hash: &str, rate: f64) -> bool {
    if rate >= 1.0 {
        return true;
    }
    let bucket = u32::from_str_radix(key_hash.get(..8).unwrap_or("0"), 16).unwrap_or(0);
    (f64::from(bucket) / f64::from(u32::MAX)) < rate
}

impl Default for JourneySettings {
    fn default() -> Self {
        Self {
            min_group: DEFAULT_MIN_GROUP,
            utm_extended: false,
            retention_days: DEFAULT_RETENTION_DAYS,
            sample_rate: 1.0,
        }
    }
}

pub const DEFAULT_MIN_GROUP: i64 = 10;
/// The smallest minimum group size a service can set: 1 would show single sessions.
pub const LOWEST_MIN_GROUP: i64 = 5;

pub async fn load_settings(db: &Db, service_id: i64) -> db::Result<JourneySettings> {
    let row: Option<(i64, bool, i64, f64)> = sqlx::query_as(
        "SELECT journey_min_group, journey_utm_extended, journey_retention_days, journey_sample_rate
           FROM services WHERE id = ?1",
    )
    .bind(service_id)
    .fetch_optional(db)
    .await?;
    Ok(row
        .map(
            |(min_group, utm_extended, retention_days, sample_rate)| JourneySettings {
                min_group,
                utm_extended,
                retention_days,
                sample_rate,
            },
        )
        .unwrap_or_default())
}

pub async fn save_settings(db: &Db, service_id: i64, s: JourneySettings) -> db::Result<()> {
    sqlx::query(
        "UPDATE services SET journey_min_group = ?2, journey_utm_extended = ?3,
           journey_retention_days = ?4, journey_sample_rate = ?5 WHERE id = ?1",
    )
    .bind(service_id)
    .bind(s.min_group)
    .bind(s.utm_extended)
    .bind(s.retention_days)
    .bind(s.sample_rate)
    .execute(db)
    .await?;
    Ok(())
}

/// Mark which context parameters are safe to keep on journey sessions.
pub async fn set_journey_attributes(db: &Db, service_id: i64, keys: &[String]) -> db::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE context_params SET journeys = 0 WHERE service_id = ?1 AND journeys = 1")
        .bind(service_id)
        .execute(&mut *tx)
        .await?;
    for key in keys {
        sqlx::query("UPDATE context_params SET journeys = 1 WHERE service_id = ?1 AND key = ?2")
            .bind(service_id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionContext {
    pub device: Option<&'static str>,
    pub os: Option<&'static str>,
    pub browser: Option<&'static str>,
    pub viewport: Option<&'static str>,
    pub language: Option<String>,
    pub country: Option<String>,
    pub utm: Utm,
    pub referrer: Option<String>,
    pub app_version: Option<String>,
    /// JSON object of the context attributes marked safe for journeys.
    pub attributes: Option<String>,
}

const DEVICES: [&str; 4] = ["mobile", "tablet", "desktop", "other"];
const OSES: [&str; 7] = [
    "iOS", "Android", "Windows", "macOS", "Linux", "ChromeOS", "other",
];
const BROWSERS: [&str; 7] = [
    "Chrome", "Safari", "Firefox", "Edge", "Samsung", "Opera", "other",
];
const VIEWPORTS: [&str; 5] = ["<480", "480-767", "768-1023", "1024-1439", ">=1440"];

/// Read the context a client sent. Fields that are missing, malformed or
/// look like personal data are left out; the reasons go to `dropped`.
fn read_context(
    raw: Option<&Value>,
    meta: &ClientMeta,
    config: &ServiceConfig,
    dropped: &mut Vec<String>,
) -> SessionContext {
    let mut ctx = SessionContext {
        country: meta.country.clone(),
        ..Default::default()
    };
    let Some(Value::Object(raw)) = raw else {
        return ctx;
    };
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::trim);
    let one_of = |key: &str, allowed: &[&'static str]| -> Option<&'static str> {
        let v = text(key)?;
        Some(
            allowed
                .iter()
                .find(|a| a.eq_ignore_ascii_case(v))
                .copied()
                .unwrap_or("other"),
        )
        .filter(|v| allowed.contains(v))
    };
    ctx.device = one_of("device", &DEVICES);
    ctx.os = one_of("os", &OSES);
    ctx.browser = one_of("browser", &BROWSERS);
    ctx.viewport = text("viewport").and_then(|v| VIEWPORTS.iter().find(|a| **a == v).copied());
    ctx.language = text("language")
        .map(|l| {
            l.split(['-', '_'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        })
        .filter(|l| (2..=3).contains(&l.len()) && l.chars().all(|c| c.is_ascii_lowercase()));
    if let Some(Value::Object(utm)) = raw.get("utm") {
        let field = |k: &str| utm.get(k).and_then(Value::as_str);
        let is_tag = |v: &str| !v.chars().any(char::is_control);
        ctx.utm = Utm {
            source: checked("utm.source", field("source"), 64, true, is_tag, dropped),
            medium: checked("utm.medium", field("medium"), 64, true, is_tag, dropped),
            campaign: checked("utm.campaign", field("campaign"), 64, true, is_tag, dropped),
            ..Utm::default()
        };
        if config.journey_settings.utm_extended {
            ctx.utm.term = checked("utm.term", field("term"), 64, true, is_tag, dropped);
            ctx.utm.content = checked("utm.content", field("content"), 64, true, is_tag, dropped);
        }
    }
    if let Some(Value::Object(attrs)) = raw.get("attributes") {
        ctx.attributes = read_attributes(attrs, config, dropped);
    }
    let is_domain = |r: &str| {
        r == "direct"
            || (r.contains('.')
                && r.split('.').all(|label| {
                    !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
                // A top-level domain has letters: not an IP address.
                && r.rsplit('.').next().is_some_and(|tld| tld.chars().any(|c| c.is_ascii_alphabetic())))
    };
    ctx.referrer = checked("referrer", text("referrer"), 100, true, is_domain, dropped);
    let is_version = |v: &str| {
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
    };
    ctx.app_version = checked(
        "appVersion",
        text("appVersion"),
        32,
        false,
        is_version,
        dropped,
    );
    ctx
}

/// The context attributes marked safe for journeys, type-checked; strings
/// pass the PII guard. Others are dropped.
fn read_attributes(
    attrs: &Map<String, Value>,
    config: &ServiceConfig,
    dropped: &mut Vec<String>,
) -> Option<String> {
    let mut kept = BTreeMap::new();
    for (key, value) in attrs {
        let field = format!("attributes.{key}");
        let Some(param) = config
            .context_params
            .iter()
            .find(|p| &p.key == key && p.journeys)
        else {
            dropped.push(format!("context.{field}: not marked safe for journeys"));
            continue;
        };
        let v = match (param.kind.as_str(), value) {
            ("boolean", Value::Bool(_)) => Some(value.clone()),
            ("number", Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => {
                Some(value.clone())
            }
            ("string", Value::String(s)) => checked(
                &field,
                Some(s),
                64,
                false,
                |v| !v.chars().any(char::is_control),
                dropped,
            )
            .map(Value::String),
            (_, Value::Null) => None,
            _ => {
                dropped.push(format!("context.{field}: invalid"));
                None
            }
        };
        if let Some(v) = v {
            kept.insert(key.clone(), v);
        }
    }
    (!kept.is_empty()).then(|| serde_json::to_string(&kept).expect("serializable"))
}

/// A free-text context value, if it passes the PII guard, `max` and `valid`;
/// otherwise the reason goes to `dropped`.
fn checked(
    field: &str,
    value: Option<&str>,
    max: usize,
    lower: bool,
    valid: impl Fn(&str) -> bool,
    dropped: &mut Vec<String>,
) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    let v = if lower {
        v.to_lowercase()
    } else {
        v.to_owned()
    };
    if let Some(reason) = pii(&v) {
        dropped.push(format!("context.{field}: {reason}"));
        return None;
    }
    if v.chars().count() > max || !valid(&v) {
        dropped.push(format!("context.{field}: invalid"));
        return None;
    }
    Some(v)
}

// ---------------------------------------------------------------------------
// Events

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum EventIn {
    Navigation {
        seq: i64,
        t: Option<f64>,
        route: String,
    },
    Interaction {
        seq: i64,
        t: Option<f64>,
        name: String,
        props: Option<Map<String, Value>>,
    },
    Outcome {
        seq: i64,
        t: Option<f64>,
        name: String,
        status: Status,
        code: Option<String>,
        props: Option<Map<String, Value>>,
    },
    Exposure {
        seq: i64,
        t: Option<f64>,
        variation: String,
        variant: String,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Success,
    Error,
    Abandoned,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Success => "success",
            Status::Error => "error",
            Status::Abandoned => "abandoned",
        }
    }
}

/// An event's name: declared (catalog id), or undeclared and to be added.
#[derive(Debug, Clone, PartialEq)]
pub enum Name {
    None,
    Id(i64),
    Undeclared(Kind, String),
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub seq: i64,
    pub at: i64,
    pub kind: &'static str,
    pub name: Name,
    pub status: Option<&'static str>,
    pub code: Option<String>,
    pub props: Option<String>,
    pub variation_id: Option<i64>,
    pub variant_id: Option<i64>,
}

/// Why an event was refused: a message for the client, and the reason it is
/// counted under.
struct Refusal(String, &'static str);

fn refuse(reason: &'static str, msg: impl Into<String>) -> Refusal {
    Refusal(msg.into(), reason)
}

fn event_time(t: Option<f64>, now: i64) -> i64 {
    t.filter(|t| t.is_finite())
        .map(|t| t as i64)
        .filter(|t| *t > now - MAX_EVENT_AGE_MS && *t <= now + 60_000)
        .unwrap_or(now)
}

/// Check one event. Properties and codes that aren't declared are dropped
/// and named in `dropped`.
fn read_event(
    raw: Value,
    config: &ServiceConfig,
    now: i64,
    dropped: &mut Vec<String>,
) -> Result<EventRow, Refusal> {
    let event: EventIn =
        serde_json::from_value(raw).map_err(|e| refuse("invalid", e.to_string()))?;
    let catalog = &config.catalog;
    let (seq, t) = match &event {
        EventIn::Navigation { seq, t, .. }
        | EventIn::Interaction { seq, t, .. }
        | EventIn::Outcome { seq, t, .. }
        | EventIn::Exposure { seq, t, .. } => (*seq, *t),
    };
    if !(0..=1_000_000).contains(&seq) {
        return Err(refuse("invalid", "seq must be a number from 0 to 1000000"));
    }
    let mut row = EventRow {
        seq,
        at: event_time(t, now),
        kind: "navigation",
        name: Name::None,
        status: None,
        code: None,
        props: None,
        variation_id: None,
        variant_id: None,
    };
    match event {
        EventIn::Navigation { route, .. } => {
            row.name = read_route(&route, catalog)?;
        }
        EventIn::Interaction { name, props, .. } => {
            row.kind = "interaction";
            let (name, entry) = read_name(Kind::Interaction, &name, catalog)?;
            row.name = name;
            row.props = read_props(props, entry, dropped);
        }
        EventIn::Outcome {
            name,
            status,
            code,
            props,
            ..
        } => {
            row.kind = "outcome";
            let (name, entry) = read_name(Kind::Outcome, &name, catalog)?;
            row.name = name;
            row.status = Some(status.as_str());
            row.props = read_props(props, entry, dropped);
            if let Some(code) = code {
                if entry.is_some_and(|e| e.spec.codes.contains(&code)) {
                    row.code = Some(code);
                } else {
                    dropped.push("code".into());
                }
            }
        }
        EventIn::Exposure {
            variation, variant, ..
        } => {
            row.kind = "exposure";
            let v = config
                .variations
                .iter()
                .find(|c| c.key == variation)
                .ok_or_else(|| refuse("invalid", format!("unknown variation “{variation}”")))?;
            let x = v
                .variants
                .iter()
                .find(|x| x.key == variant)
                .ok_or_else(|| {
                    refuse(
                        "invalid",
                        format!("“{variation}” has no variant “{variant}”"),
                    )
                })?;
            row.variation_id = Some(v.id);
            row.variant_id = Some(x.id);
        }
    }
    Ok(row)
}

fn read_route(route: &str, catalog: &Catalog) -> Result<Name, Refusal> {
    if route.contains(['?', '#']) || route.contains("://") {
        return Err(refuse(
            "url",
            "a route is a path template like /products/:id, without query string or fragment",
        ));
    }
    if !route.starts_with('/') || route.len() > 200 {
        return Err(refuse(
            "invalid",
            "a route starts with / and has at most 200 characters",
        ));
    }
    // A concrete path that matches a declared template is stored as the
    // template, so the values in it are never kept.
    if let Some(id) = catalog.match_route(route) {
        return Ok(Name::Id(id));
    }
    for segment in route_segments(route) {
        if let Some(reason) = pii(segment).or_else(|| pii(route)) {
            return Err(refuse(
                reason,
                format!(
                    "route segment looks like personal data or an id ({reason}); send the template, like /orders/:id"
                ),
            ));
        }
        if !(segment.starts_with(':') && valid_prop_key(&segment[1..])) && !valid_segment(segment) {
            return Err(refuse(
                "invalid",
                "route segments are letters, digits, . _ ~ - or a :param",
            ));
        }
    }
    Ok(Name::Undeclared(Kind::Route, route.to_owned()))
}

fn read_name<'c>(
    kind: Kind,
    name: &str,
    catalog: &'c Catalog,
) -> Result<(Name, Option<&'c CatalogEntry>), Refusal> {
    if let Some(entry) = catalog.get(kind, name) {
        return Ok((Name::Id(entry.id), Some(entry)));
    }
    if let Some(reason) = pii(name) {
        return Err(refuse(
            reason,
            format!("name looks like personal data ({reason})"),
        ));
    }
    if !valid_name(name) {
        return Err(refuse(
            "invalid",
            "names are 1–64 letters, digits, _ . : and -, starting with a letter or digit",
        ));
    }
    Ok((Name::Undeclared(kind, name.to_owned()), None))
}

/// Keep the declared properties with valid values, numbers as their bucket.
fn read_props(
    props: Option<Map<String, Value>>,
    entry: Option<&CatalogEntry>,
    dropped: &mut Vec<String>,
) -> Option<String> {
    let props = props.filter(|p| !p.is_empty())?;
    // Sorted, so equal properties are equal JSON.
    let mut kept = BTreeMap::new();
    for (key, value) in props {
        let spec = entry.and_then(|e| e.spec.properties.get(&key));
        let stored = match (spec, &value) {
            (Some(PropSpec::Boolean), Value::Bool(b)) => Some(Value::Bool(*b)),
            (Some(PropSpec::Enum { values }), Value::String(s)) if values.contains(s) => {
                Some(Value::String(s.clone()))
            }
            (Some(PropSpec::Number { buckets }), Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| Value::String(bucket(f, buckets))),
            _ => None,
        };
        match stored {
            Some(v) if kept.len() < MAX_PROPS => {
                kept.insert(key, v);
            }
            _ => dropped.push(format!("props.{key}")),
        }
    }
    (!kept.is_empty()).then(|| serde_json::to_string(&kept).expect("serializable"))
}

/// The bucket a number falls in: `<1`, `1..5` or `5+` for bounds `[1, 5]`.
pub fn bucket(n: f64, bounds: &[f64]) -> String {
    let fmt = |b: f64| {
        if b.fract() == 0.0 && b.abs() < 1e15 {
            format!("{}", b as i64)
        } else {
            b.to_string()
        }
    };
    match bounds.iter().position(|b| n < *b) {
        Some(0) => format!("<{}", fmt(bounds[0])),
        Some(i) => format!("{}..{}", fmt(bounds[i - 1]), fmt(bounds[i])),
        None => format!("{}+", fmt(*bounds.last().expect("buckets are not empty"))),
    }
}

// ---------------------------------------------------------------------------
// The endpoint

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyRequest {
    /// Random per page load (or per Journey object on a server).
    page: String,
    #[serde(default)]
    session: Option<SessionIn>,
    #[serde(default)]
    context: Option<Value>,
    events: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct SessionIn {
    id: Option<String>,
}

#[derive(Debug, Serialize)]
struct Rejected {
    index: usize,
    error: String,
}

#[derive(Debug, Serialize)]
struct Dropped {
    /// The event's index, or null for the context.
    index: Option<usize>,
    fields: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct JourneyResponse {
    accepted: usize,
    rejected: Vec<Rejected>,
    dropped: Vec<Dropped>,
    /// False when the session is outside the service's sample: its events
    /// were checked but not kept, and the client can stop sending them.
    sampled: bool,
}

/// What one request writes: see [`insert`].
#[derive(Debug, Clone)]
pub struct JourneyWrite {
    pub service_id: i64,
    pub day: i64,
    /// (reason, count) to add to `journey_rejections`.
    pub rejections: Vec<(String, i64)>,
    pub batch: Option<Batch>,
}

#[derive(Debug, Clone)]
pub struct Batch {
    pub key_hash: String,
    pub key_kind: &'static str,
    pub page_key: String,
    pub context: SessionContext,
    pub events: Vec<EventRow>,
}

fn sha256_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

/// A client-made id: a prefix and 8–64 letters, digits, _ or -.
fn valid_client_id(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|rest| {
        (8..=64).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

pub async fn ingest(
    State(state): State<AppState>,
    ServiceAuth(service_id): ServiceAuth,
    meta: ClientMeta,
    body: Bytes,
) -> Result<Json<JourneyResponse>, ApiError> {
    let req: JourneyRequest = parse_body(&body)?;
    let now = db::now_ms();
    // Without a session id the session is derived from the request: a hash
    // of the day's salt, the service, the address and the user agent.
    let derived = match (&req.session, &meta.ip) {
        (Some(SessionIn { id: Some(_) }), _) | (_, None) => None,
        (_, Some(ip)) => {
            let salt = state
                .journeys
                .salt(&state.db, now.div_euclid(DAY_MS))
                .await?;
            Some(sha256_hex(&[
                &salt,
                &service_id.to_string(),
                ip,
                &meta.user_agent,
            ]))
        }
    };
    Ok(Json(
        process(&state, service_id, req, meta.country, derived, now).await?,
    ))
}

/// Today's salt, for the edge, which derives sessions itself so that client
/// addresses never leave it. Only today's: yesterday's is deleted.
pub async fn salt_for_edge(state: &AppState, day: i64) -> Result<Option<String>, sqlx::Error> {
    let today = db::now_ms().div_euclid(DAY_MS);
    if day != today {
        return Ok(None);
    }
    state.journeys.salt(&state.db, day).await.map(Some)
}

/// One batch the edge recorded: the client's request, with the session the
/// edge derived (if it did) and the country Cloudflare saw.
pub async fn ingest_from_edge(
    state: &AppState,
    service_id: i64,
    request: Value,
    derived: Option<String>,
    country: Option<String>,
    at: i64,
) -> Result<JourneyResponse, ApiError> {
    let req: JourneyRequest = serde_json::from_value(request)
        .map_err(|e| ApiError::bad_request(format!("invalid journey batch: {e}")))?;
    let derived = derived.filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
    let country = country
        .filter(|c| c.len() == 2 && c.chars().all(|c| c.is_ascii_alphabetic()))
        .map(|c| c.to_ascii_uppercase());
    process(state, service_id, req, country, derived, at).await
}

/// Check and record one batch. `derived` is the session hash when the client
/// sent no session id (else the page is its own session).
async fn process(
    state: &AppState,
    service_id: i64,
    req: JourneyRequest,
    country: Option<String>,
    derived: Option<String>,
    now: i64,
) -> Result<JourneyResponse, ApiError> {
    let meta = ClientMeta {
        ip: None,
        user_agent: String::new(),
        country,
    };
    if req.events.len() > MAX_EVENTS {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_EVENTS} events per request"
        )));
    }
    if !valid_client_id(&req.page, "p_") {
        return Err(ApiError::bad_request(
            "page must be p_ and 8–64 random letters, digits, _ or -, made once per page load",
        ));
    }
    let day = now.div_euclid(DAY_MS);
    let page = req.page.as_str();
    let sid = service_id.to_string();
    let (key_hash, key_kind) = match req.session.and_then(|s| s.id) {
        Some(id) if valid_client_id(&id, "k_") => (sha256_hex(&["app", &sid, &id]), "app"),
        Some(id) if valid_client_id(&id, "s_") => (sha256_hex(&["page", &sid, &id]), "page"),
        Some(_) => {
            return Err(ApiError::bad_request(
                "session.id must be k_ (a keyed hash of the app's session id) or s_ (a random in-memory id), then 8–64 letters, digits, _ or -",
            ));
        }
        None => match derived {
            Some(hash) => (hash, "derived"),
            // Without an address there is nothing to stitch page loads with:
            // the page is its own session.
            None => (sha256_hex(&["page", &sid, page]), "page"),
        },
    };
    let config = state.configs.get(&state.db, service_id).await?;

    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut dropped = Vec::new();
    let mut context_dropped = Vec::new();
    let context = read_context(req.context.as_ref(), &meta, &config, &mut context_dropped);
    for d in &context_dropped {
        let reason = d.rsplit(": ").next().unwrap_or("invalid");
        *counts
            .entry(format!("context_{}", reason_key(reason)))
            .or_default() += 1;
    }
    if !context_dropped.is_empty() {
        dropped.push(Dropped {
            index: None,
            fields: context_dropped,
        });
    }

    let mut rejected = Vec::new();
    let mut events = Vec::new();
    for (index, raw) in req.events.into_iter().enumerate() {
        let mut fields = Vec::new();
        match read_event(raw, &config, now, &mut fields) {
            Ok(row) => events.push(row),
            Err(Refusal(error, reason)) => {
                *counts.entry(reason.to_owned()).or_default() += 1;
                rejected.push(Rejected { index, error });
            }
        }
        if !fields.is_empty() {
            *counts.entry("dropped_field".into()).or_default() += fields.len() as i64;
            dropped.push(Dropped {
                index: Some(index),
                fields,
            });
        }
    }
    let accepted = events.len();
    let sampled = self::sampled(&key_hash, config.journey_settings.sample_rate);
    if !sampled {
        // Not in the sample: validated (and refusals counted) but not kept.
        events.clear();
    }
    let write = JourneyWrite {
        service_id,
        day,
        rejections: counts.into_iter().collect(),
        batch: (!events.is_empty()).then(|| Batch {
            key_hash,
            key_kind,
            page_key: sha256_hex(&["pageload", &sid, page]),
            context,
            events,
        }),
    };
    if write.batch.is_some() || !write.rejections.is_empty() {
        state
            .writer
            .write(&state.db, vec![Write::Journey(Box::new(write))])
            .await?;
    }
    Ok(JourneyResponse {
        accepted,
        rejected,
        dropped,
        sampled,
    })
}

/// A context drop reason as a counter name: the guard's reasons as they
/// are, anything else as `invalid`.
fn reason_key(reason: &str) -> &'static str {
    ["email", "url", "uuid", "ip", "digits", "token"]
        .into_iter()
        .find(|r| *r == reason)
        .unwrap_or("invalid")
}

/// `GET /api/v1/journeys/catalog`: the declared catalog, for clients and
/// `variant-types`.
pub async fn catalog(
    State(state): State<AppState>,
    ServiceAuth(service_id): ServiceAuth,
) -> Result<Json<Value>, ApiError> {
    let entries: Vec<EntrySpec> = list_catalog(&state.db, service_id)
        .await?
        .into_iter()
        .filter(|e| e.declared)
        .map(|e| e.spec)
        .collect();
    Ok(Json(json!({ "entries": entries })))
}

// ---------------------------------------------------------------------------
// Writing (inside the writer's transaction)

#[derive(FromRow)]
struct OpenSession {
    id: i64,
    started_at: i64,
    utm_source: Option<String>,
    utm_medium: Option<String>,
    utm_campaign: Option<String>,
    utm_term: Option<String>,
    utm_content: Option<String>,
    referrer: Option<String>,
    attributes: Option<String>,
}

impl OpenSession {
    fn utm(&self) -> Utm {
        Utm {
            source: self.utm_source.clone(),
            medium: self.utm_medium.clone(),
            campaign: self.utm_campaign.clone(),
            term: self.utm_term.clone(),
            content: self.utm_content.clone(),
        }
    }
}

/// Write one request's journey rows. Runs in the writer, one at a time, so
/// finding and starting sessions can't race.
pub async fn insert(conn: &mut SqliteConnection, w: &JourneyWrite) -> sqlx::Result<()> {
    let now = db::now_ms();
    let mut rejections = w.rejections.clone();
    if let Some(b) = &w.batch {
        let (session_id, page_id) = session_for(conn, w.service_id, b, now).await?;

        let mut names: HashMap<(Kind, &str), Option<i64>> = HashMap::new();
        for e in &b.events {
            if let Name::Undeclared(kind, name) = &e.name
                && !names.contains_key(&(*kind, name.as_str()))
            {
                let id = undeclared_id(conn, w.service_id, *kind, name, now).await?;
                if id.is_none() {
                    rejections.push(("undeclared_limit".into(), 1));
                }
                names.insert((*kind, name.as_str()), id);
            }
        }
        let name_id = |e: &EventRow| match &e.name {
            Name::None => None,
            Name::Id(id) => Some(*id),
            Name::Undeclared(kind, name) => names[&(*kind, name.as_str())],
        };

        let used: i64 = sqlx::query_scalar("SELECT events FROM journey_sessions WHERE id = ?1")
            .bind(session_id)
            .fetch_one(&mut *conn)
            .await?;
        let room = (MAX_SESSION_EVENTS - used).max(0) as usize;
        let events = &b.events[..room.min(b.events.len())];
        if events.len() < b.events.len() {
            rejections.push((
                "session_limit".into(),
                (b.events.len() - events.len()) as i64,
            ));
        }

        let mut inserted = 0;
        for chunk in events.chunks(400) {
            let sql = format!(
                "INSERT OR IGNORE INTO journey_events
                   (session_id, page_id, seq, at, kind, name_id, status, code, props, variation_id, variant_id)
                 VALUES {}",
                vec!["(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(", ")
            );
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
            for e in chunk {
                q = q
                    .bind(session_id)
                    .bind(page_id)
                    .bind(e.seq)
                    .bind(e.at)
                    .bind(e.kind)
                    .bind(name_id(e))
                    .bind(e.status)
                    .bind(&e.code)
                    .bind(&e.props)
                    .bind(e.variation_id)
                    .bind(e.variant_id);
            }
            inserted += q.execute(&mut *conn).await?.rows_affected() as i64;
        }

        for e in events.iter().filter(|e| e.kind == "exposure") {
            sqlx::query(
                "INSERT OR IGNORE INTO journey_exposures (session_id, variation_id, variant_id) VALUES (?1, ?2, ?3)",
            )
            .bind(session_id)
            .bind(e.variation_id)
            .bind(e.variant_id)
            .execute(&mut *conn)
            .await?;
        }

        let landing = events
            .iter()
            .filter(|e| e.kind == "navigation")
            .min_by_key(|e| (e.at, e.seq))
            .and_then(name_id);
        sqlx::query(
            "UPDATE journey_sessions
                SET last_seen_at = MAX(last_seen_at, ?2), events = events + ?3,
                    landing_route_id = COALESCE(landing_route_id, ?4)
              WHERE id = ?1",
        )
        .bind(session_id)
        .bind(now)
        .bind(inserted)
        .bind(landing)
        .execute(&mut *conn)
        .await?;
    }

    for (reason, count) in &rejections {
        sqlx::query(
            "INSERT INTO journey_rejections (service_id, day, reason, count) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (service_id, day, reason) DO UPDATE SET count = count + excluded.count",
        )
        .bind(w.service_id)
        .bind(w.day)
        .bind(reason)
        .bind(count)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The session and page a batch belongs to, starting either when needed.
async fn session_for(
    conn: &mut SqliteConnection,
    service_id: i64,
    b: &Batch,
    now: i64,
) -> sqlx::Result<(i64, i64)> {
    // Later batches of a page load stay in the session its first one joined.
    let page: Option<(i64, i64)> = sqlx::query_as(
        "SELECT session_id, id FROM journey_pages WHERE service_id = ?1 AND page_key = ?2",
    )
    .bind(service_id)
    .bind(&b.page_key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(found) = page {
        return Ok(found);
    }

    let open: Option<OpenSession> = sqlx::query_as(
        "SELECT id, started_at, utm_source, utm_medium, utm_campaign, utm_term, utm_content, referrer, attributes FROM journey_sessions
          WHERE service_id = ?1 AND key_hash = ?2 AND last_seen_at >= ?3
          ORDER BY id DESC LIMIT 1",
    )
    .bind(service_id)
    .bind(&b.key_hash)
    .bind(now - SESSION_IDLE_MS)
    .fetch_optional(&mut *conn)
    .await?;
    let ctx = &b.context;
    // A session belongs to one campaign: other UTM values start a new one.
    let joinable = open.filter(|s| {
        let utm = s.utm();
        s.started_at >= now - SESSION_MAX_MS
            && (ctx.utm.is_empty() || utm.is_empty() || utm == ctx.utm)
    });
    let session_id = match joinable {
        Some(s) => {
            if s.utm().is_empty() && !ctx.utm.is_empty() {
                sqlx::query(
                    "UPDATE journey_sessions SET utm_source = ?2, utm_medium = ?3, utm_campaign = ?4,
                       utm_term = ?5, utm_content = ?6 WHERE id = ?1",
                )
                .bind(s.id)
                .bind(&ctx.utm.source)
                .bind(&ctx.utm.medium)
                .bind(&ctx.utm.campaign)
                .bind(&ctx.utm.term)
                .bind(&ctx.utm.content)
                .execute(&mut *conn)
                .await?;
            }
            if s.attributes.is_none() && ctx.attributes.is_some() {
                sqlx::query("UPDATE journey_sessions SET attributes = ?2 WHERE id = ?1")
                    .bind(s.id)
                    .bind(&ctx.attributes)
                    .execute(&mut *conn)
                    .await?;
            }
            if s.referrer.is_none() && ctx.referrer.is_some() {
                sqlx::query("UPDATE journey_sessions SET referrer = ?2 WHERE id = ?1")
                    .bind(s.id)
                    .bind(&ctx.referrer)
                    .execute(&mut *conn)
                    .await?;
            }
            s.id
        }
        None => {
            // End earlier sessions with this key: they can't be joined again.
            sqlx::query(
                "UPDATE journey_sessions SET key_hash = NULL WHERE service_id = ?1 AND key_hash = ?2",
            )
            .bind(service_id)
            .bind(&b.key_hash)
            .execute(&mut *conn)
            .await?;
            sqlx::query_scalar(
                "INSERT INTO journey_sessions
                   (service_id, key_hash, key_kind, started_at, last_seen_at, device, os, browser, viewport,
                    language, country, utm_source, utm_medium, utm_campaign, referrer, app_version,
                    utm_term, utm_content, attributes)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 RETURNING id",
            )
            .bind(service_id)
            .bind(&b.key_hash)
            .bind(b.key_kind)
            .bind(now)
            .bind(ctx.device)
            .bind(ctx.os)
            .bind(ctx.browser)
            .bind(ctx.viewport)
            .bind(&ctx.language)
            .bind(&ctx.country)
            .bind(&ctx.utm.source)
            .bind(&ctx.utm.medium)
            .bind(&ctx.utm.campaign)
            .bind(&ctx.referrer)
            .bind(&ctx.app_version)
            .bind(&ctx.utm.term)
            .bind(&ctx.utm.content)
            .bind(&ctx.attributes)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    let page_id: i64 = sqlx::query_scalar(
        "INSERT INTO journey_pages (service_id, page_key, session_id, created_at) VALUES (?1, ?2, ?3, ?4) RETURNING id",
    )
    .bind(service_id)
    .bind(&b.page_key)
    .bind(session_id)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok((session_id, page_id))
}

/// The catalog id of an undeclared name, added on first sight unless the
/// service already has [`MAX_UNDECLARED`] of them.
async fn undeclared_id(
    conn: &mut SqliteConnection,
    service_id: i64,
    kind: Kind,
    name: &str,
    now: i64,
) -> sqlx::Result<Option<i64>> {
    let find = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT id FROM journey_catalog WHERE service_id = ?1 AND kind = ?2 AND name = ?3",
        )
        .bind(service_id)
        .bind(kind.as_str())
        .bind(name)
    };
    if let Some(id) = find().fetch_optional(&mut *conn).await? {
        return Ok(Some(id));
    }
    let undeclared: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM journey_catalog WHERE service_id = ?1 AND declared = 0",
    )
    .bind(service_id)
    .fetch_one(&mut *conn)
    .await?;
    if undeclared >= MAX_UNDECLARED {
        return Ok(None);
    }
    let id = sqlx::query_scalar(
        "INSERT INTO journey_catalog (service_id, kind, name, declared, created_at)
         VALUES (?1, ?2, ?3, 0, ?4) RETURNING id",
    )
    .bind(service_id)
    .bind(kind.as_str())
    .bind(name)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(id))
}

// ---------------------------------------------------------------------------
// Rejection counts, for the dashboard and management API

/// Refusals and drops per reason over the last `days` days.
pub async fn rejection_counts(
    db: &Db,
    service_id: i64,
    days: i64,
) -> db::Result<Vec<(String, i64)>> {
    let since = db::now_ms().div_euclid(DAY_MS) - days + 1;
    sqlx::query_as(
        "SELECT reason, SUM(count) FROM journey_rejections WHERE service_id = ?1 AND day >= ?2
          GROUP BY reason ORDER BY 2 DESC",
    )
    .bind(service_id)
    .bind(since)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_catches_personal_data() {
        for (s, reason) in [
            ("anna@example.com", "email"),
            ("/users/anna%40example.com", "email"),
            ("newsletter?email=x", "url"),
            ("https://evil.example", "url"),
            ("/orders/3f2b8c1e-9a4d-4e2b-8f1a-2c3d4e5f6a7b", "uuid"),
            ("+46 70 123 45 67", "digits"),
            ("4111 1111 1111 1111", "digits"),
            ("19800101-1234", "digits"),
            ("/reset/a8f3k29dm3k2l9x0", "token"),
            ("198.18.7.77", "ip"),
            ("/from/10.0.0.1/x", "ip"),
        ] {
            assert_eq!(pii(s), Some(reason), "{s}");
        }
        for s in [
            "/products/:id",
            "spring-sale-2026",
            "newsletter",
            "add_to_cart",
            "/blog/2026/12/hello-world",
            "internationalization",
            "google.com",
            "v1.2.3",
            "2026.12.1",
        ] {
            assert_eq!(pii(s), None, "{s}");
        }
    }

    #[tokio::test]
    async fn each_day_has_its_own_salt_and_old_ones_are_deleted() {
        let dir = std::env::temp_dir().join(format!("variant-salt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = db::connect(&format!("sqlite://{}", dir.join("t.db").display()))
            .await
            .unwrap();
        let state = JourneyState::default();
        let monday = state.salt(&db, 100).await.unwrap();
        assert_eq!(state.salt(&db, 100).await.unwrap(), monday);
        // Another process (no cache) gets the same salt for the same day.
        assert_eq!(
            JourneyState::default().salt(&db, 100).await.unwrap(),
            monday
        );
        let tuesday = state.salt(&db, 101).await.unwrap();
        assert_ne!(tuesday, monday);
        let days: Vec<i64> = sqlx::query_scalar("SELECT day FROM journey_salts")
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(days, vec![101]);
        // So the same visitor's key differs across the change of day.
        let key = |salt: &str| sha256_hex(&[salt, "1", "203.0.113.7", "UA"]);
        assert_ne!(key(&monday), key(&tuesday));
        db.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn numbers_are_stored_as_buckets() {
        let b = [1.0, 5.0, 10.5];
        assert_eq!(bucket(0.5, &b), "<1");
        assert_eq!(bucket(1.0, &b), "1..5");
        assert_eq!(bucket(7.0, &b), "5..10.5");
        assert_eq!(bucket(99.0, &b), "10.5+");
    }

    #[test]
    fn concrete_paths_match_declared_templates() {
        let mut catalog = Catalog::default();
        for (name, id) in [("/products/:id", 1), ("/products/new", 2), ("/", 3)] {
            catalog.routes.push((
                route_segments(name)
                    .map(|s| (!s.starts_with(':')).then(|| s.to_owned()))
                    .collect(),
                id,
            ));
        }
        catalog
            .routes
            .sort_by_key(|(segs, _)| segs.iter().filter(|s| s.is_none()).count());
        assert_eq!(catalog.match_route("/products/42"), Some(1));
        assert_eq!(catalog.match_route("/products/new"), Some(2));
        assert_eq!(catalog.match_route("/"), Some(3));
        assert_eq!(catalog.match_route("/products/42/reviews"), None);
    }

    #[test]
    fn catalog_entries_are_checked() {
        let entry = |kind, name: &str| EntrySpec {
            kind,
            name: name.into(),
            description: String::new(),
            properties: BTreeMap::new(),
            codes: vec![],
        };
        assert!(check_entry(&entry(Kind::Route, "/products/:id")).is_ok());
        assert!(check_entry(&entry(Kind::Route, "/")).is_ok());
        assert!(check_entry(&entry(Kind::Route, "/search?q=:q")).is_err());
        assert!(check_entry(&entry(Kind::Route, "products")).is_err());
        assert!(check_entry(&entry(Kind::Interaction, "add_to_cart")).is_ok());
        assert!(check_entry(&entry(Kind::Interaction, "Add to cart")).is_err());
        let mut e = entry(Kind::Outcome, "checkout");
        e.codes = vec!["card_declined".into()];
        e.properties.insert(
            "items".into(),
            PropSpec::Number {
                buckets: vec![1.0, 2.0, 5.0],
            },
        );
        assert!(check_entry(&e).is_ok());
        e.properties
            .insert("bad".into(), PropSpec::Number { buckets: vec![] });
        assert!(check_entry(&e).is_err());
    }

    #[test]
    fn prop_specs_read_as_declared() {
        let p: BTreeMap<String, PropSpec> = serde_json::from_value(json!({
            "position": { "type": "enum", "values": ["hero", "grid"] },
            "loggedIn": { "type": "boolean" },
            "items": { "type": "number", "buckets": [1, 5] }
        }))
        .unwrap();
        assert_eq!(p["loggedIn"], PropSpec::Boolean);
        assert_eq!(
            p["items"],
            PropSpec::Number {
                buckets: vec![1.0, 5.0]
            }
        );
    }
}
