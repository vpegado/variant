//! Funnels and the journey overview (issue #9, phase 2).
//!
//! A funnel is a list of steps, each matching journey events by kind and name
//! (and optionally an outcome's status and declared properties), computed
//! within sessions: a session reaches step *n* when it has a matching event
//! for every step up to *n*, in order unless the funnel says otherwise.
//!
//! Journeys are only shown in aggregate, so every count drawn from fewer
//! sessions than the service's minimum group size (*k*) is hidden, and so is
//! anything computed from it (rates, medians, comparisons). Breakdown groups
//! smaller than *k* are merged into "Other".

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db::{self, Db};
use crate::journeys::{self, CatalogEntry, JourneySettings, Kind, PropSpec};
use crate::stats::{self, Counts};

const DAY_MS: i64 = 24 * 3600 * 1000;
pub const MAX_STEPS: usize = 10;
pub const MAX_DAYS: i64 = 90;
pub const DEFAULT_DAYS: i64 = 30;
const MAX_STEP_PROPS: usize = 3;

// ---------------------------------------------------------------------------
// Definitions

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Navigation,
    Interaction,
    Outcome,
}

impl StepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StepKind::Navigation => "navigation",
            StepKind::Interaction => "interaction",
            StepKind::Outcome => "outcome",
        }
    }

    fn catalog_kind(self) -> Kind {
        match self {
            StepKind::Navigation => Kind::Route,
            StepKind::Interaction => Kind::Interaction,
            StepKind::Outcome => Kind::Outcome,
        }
    }
}

/// One step: events of `kind` named `name` (a route template for
/// navigation), optionally only outcomes with `status`, and only events whose
/// declared properties have these values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    pub kind: StepKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub props: BTreeMap<String, Value>,
}

impl Step {
    /// How the step reads in the dashboard: `buy_click (product = oat)`.
    pub fn label(&self) -> String {
        let mut label = self.name.clone();
        if let Some(status) = &self.status {
            label.push_str(&format!(" → {status}"));
        }
        if !self.props.is_empty() {
            let props: Vec<String> = self
                .props
                .iter()
                .map(|(k, v)| format!("{k} = {}", plain(v)))
                .collect();
            label.push_str(&format!(" ({})", props.join(", ")));
        }
        label
    }
}

fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A funnel as people define it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FunnelSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub steps: Vec<Step>,
    /// Each step after the one before it (default), or in any order.
    #[serde(default = "yes")]
    pub ordered: bool,
    /// The most time between two steps, in minutes (ordered funnels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gap_minutes: Option<i64>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct Funnel {
    pub id: i64,
    pub service_id: i64,
    pub key: String,
    pub spec: FunnelSpec,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
struct FunnelRow {
    id: i64,
    service_id: i64,
    key: String,
    name: String,
    description: String,
    steps: String,
    ordered: bool,
    max_gap_ms: Option<i64>,
    updated_at: i64,
}

impl From<FunnelRow> for Funnel {
    fn from(r: FunnelRow) -> Self {
        Funnel {
            id: r.id,
            service_id: r.service_id,
            key: r.key,
            spec: FunnelSpec {
                name: r.name,
                description: r.description,
                steps: serde_json::from_str(&r.steps).unwrap_or_default(),
                ordered: r.ordered,
                max_gap_minutes: r.max_gap_ms.map(|ms| ms / 60_000),
            },
            updated_at: r.updated_at,
        }
    }
}

const FUNNEL_COLUMNS: &str =
    "id, service_id, key, name, description, steps, ordered, max_gap_ms, updated_at";

pub async fn list(db: &Db, service_id: i64) -> db::Result<Vec<Funnel>> {
    let rows: Vec<FunnelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {FUNNEL_COLUMNS} FROM funnels WHERE service_id = ?1 ORDER BY name, id"
    )))
    .bind(service_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Funnel::from).collect())
}

pub async fn get(db: &Db, id: i64) -> db::Result<Option<Funnel>> {
    let row: Option<FunnelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {FUNNEL_COLUMNS} FROM funnels WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(Funnel::from))
}

pub async fn find(db: &Db, service_id: i64, key: &str) -> db::Result<Option<Funnel>> {
    let row: Option<FunnelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {FUNNEL_COLUMNS} FROM funnels WHERE service_id = ?1 AND key = ?2"
    )))
    .bind(service_id)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(row.map(Funnel::from))
}

/// Create a funnel, or replace the definition of the one with this key.
/// Returns its id.
pub async fn upsert(db: &Db, service_id: i64, key: &str, spec: &FunnelSpec) -> db::Result<i64> {
    let now = db::now_ms();
    sqlx::query_scalar(
        "INSERT INTO funnels (service_id, key, name, description, steps, ordered, max_gap_ms, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         ON CONFLICT (service_id, key) DO UPDATE SET
           name = excluded.name, description = excluded.description, steps = excluded.steps,
           ordered = excluded.ordered, max_gap_ms = excluded.max_gap_ms, updated_at = excluded.updated_at
         RETURNING id",
    )
    .bind(service_id)
    .bind(key)
    .bind(spec.name.trim())
    .bind(spec.description.trim())
    .bind(serde_json::to_string(&spec.steps).expect("serializable"))
    .bind(spec.ordered)
    .bind(spec.max_gap_minutes.map(|m| m * 60_000))
    .bind(now)
    .fetch_one(db)
    .await
}

pub async fn delete(db: &Db, id: i64) -> db::Result<bool> {
    let done = sqlx::query("DELETE FROM funnels WHERE id = ?1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Check a funnel against the service's catalog (declared and undeclared
/// entries: a funnel may use names apps already send).
pub fn check(spec: &FunnelSpec, catalog: &[CatalogEntry]) -> Result<(), String> {
    let name = spec.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err("a funnel's name has 1–100 characters".into());
    }
    if spec.description.chars().count() > 500 {
        return Err("the description is longer than 500 characters".into());
    }
    if !(2..=MAX_STEPS).contains(&spec.steps.len()) {
        return Err(format!("a funnel has 2–{MAX_STEPS} steps"));
    }
    if let Some(m) = spec.max_gap_minutes {
        if !spec.ordered {
            return Err("a most time between steps needs an ordered funnel".into());
        }
        if !(1..=24 * 60).contains(&m) {
            return Err("the most time between steps is 1–1440 minutes".into());
        }
    }
    for (i, step) in spec.steps.iter().enumerate() {
        let n = i + 1;
        let kind = step.kind.catalog_kind();
        let entry = catalog
            .iter()
            .find(|e| e.spec.kind == kind && e.spec.name == step.name)
            .ok_or_else(|| {
                format!(
                    "step {n}: the catalog has no {} “{}” (declare it, or use a name apps have sent)",
                    kind.as_str(),
                    step.name
                )
            })?;
        if let Some(status) = &step.status {
            if step.kind != StepKind::Outcome {
                return Err(format!("step {n}: only outcome steps have a status"));
            }
            if !["success", "error", "abandoned"].contains(&status.as_str()) {
                return Err(format!("step {n}: status is success, error or abandoned"));
            }
        }
        if step.props.len() > MAX_STEP_PROPS {
            return Err(format!(
                "step {n}: at most {MAX_STEP_PROPS} property filters"
            ));
        }
        for (key, value) in &step.props {
            let spec = entry.spec.properties.get(key).ok_or_else(|| {
                format!("step {n}: “{}” has no declared property “{key}”", step.name)
            })?;
            let ok = match (spec, value) {
                (PropSpec::Enum { values }, Value::String(s)) => values.contains(s),
                (PropSpec::Boolean, Value::Bool(_)) => true,
                (PropSpec::Number { buckets }, Value::String(s)) => {
                    bucket_labels(buckets).contains(s)
                }
                _ => false,
            };
            if !ok {
                let allowed = match spec {
                    PropSpec::Enum { values } => values.join(", "),
                    PropSpec::Boolean => "true, false".into(),
                    PropSpec::Number { buckets } => bucket_labels(buckets).join(", "),
                };
                return Err(format!(
                    "step {n}: {key} = {} is not a value it can have ({allowed})",
                    plain(value)
                ));
            }
        }
    }
    Ok(())
}

/// Every label numbers with these bounds are stored as.
fn bucket_labels(bounds: &[f64]) -> Vec<String> {
    let mut probes = vec![bounds[0] - 1.0];
    probes.extend(bounds.iter().copied());
    probes
        .into_iter()
        .map(|p| journeys::bucket(p, bounds))
        .collect()
}

// ---------------------------------------------------------------------------
// The dashboard's text format: one step per line.
//
//     /products/:id
//     interaction buy_click product=oat
//     outcome purchase success
//
// A line starting with / is a navigation step. `navigation /x` works too.

pub fn parse_steps(text: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let n = i + 1;
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        let (kind, name) = if first.starts_with('/') {
            (StepKind::Navigation, first.to_owned())
        } else {
            let kind = match first {
                "navigation" | "page" => StepKind::Navigation,
                "interaction" => StepKind::Interaction,
                "outcome" => StepKind::Outcome,
                other => {
                    return Err(format!(
                        "line {n}: “{other}”: start a line with a route (/checkout), interaction or outcome"
                    ));
                }
            };
            let name = words
                .next()
                .ok_or_else(|| format!("line {n}: a {} needs a name", kind.as_str()))?;
            (kind, name.to_owned())
        };
        let mut step = Step {
            kind,
            name,
            status: None,
            props: BTreeMap::new(),
        };
        for word in words {
            match word.split_once('=') {
                Some((k, v)) => {
                    let value = match v {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        other => Value::String(other.to_owned()),
                    };
                    step.props.insert(k.to_owned(), value);
                }
                None if kind == StepKind::Outcome && step.status.is_none() => {
                    step.status = Some(word.to_owned());
                }
                None => {
                    return Err(format!(
                        "line {n}: “{word}”: properties are written key=value"
                    ));
                }
            }
        }
        steps.push(step);
    }
    Ok(steps)
}

pub fn format_steps(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|s| {
            let mut line = match s.kind {
                StepKind::Navigation => s.name.clone(),
                kind => format!("{} {}", kind.as_str(), s.name),
            };
            if let Some(status) = &s.status {
                line.push_str(&format!(" {status}"));
            }
            for (k, v) in &s.props {
                line.push_str(&format!(" {k}={}", plain(v)));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Breakdowns

/// Session fields a funnel or overview can be split by.
pub const FIELDS: [(&str, &str, &str); 14] = [
    ("device", "Device", "s.device"),
    ("os", "OS", "s.os"),
    ("browser", "Browser", "s.browser"),
    ("viewport", "Viewport", "s.viewport"),
    ("language", "Language", "s.language"),
    ("country", "Country", "s.country"),
    ("utm_source", "UTM source", "s.utm_source"),
    ("utm_medium", "UTM medium", "s.utm_medium"),
    ("utm_campaign", "UTM campaign", "s.utm_campaign"),
    ("utm_term", "UTM term", "s.utm_term"),
    ("utm_content", "UTM content", "s.utm_content"),
    ("referrer", "Referrer", "s.referrer"),
    (
        "landing",
        "Landing route",
        "(SELECT c.name FROM journey_catalog c WHERE c.id = s.landing_route_id)",
    ),
    ("app_version", "App version", "s.app_version"),
];

#[derive(Debug, Clone, PartialEq)]
pub enum Breakdown {
    Field(&'static str),
    /// A context attribute marked safe for journeys.
    Attribute(String),
    /// The variant each session was exposed to.
    Variation {
        id: i64,
        key: String,
        /// (variant key, control), in position order.
        variants: Vec<(String, bool)>,
    },
}

impl Breakdown {
    /// `device`, `attr:plan` or `variation:hero-headline`, as the dashboard
    /// and APIs write it.
    pub async fn parse(db: &Db, service_id: i64, s: &str) -> Result<Option<Self>, String> {
        let s = s.trim();
        if s.is_empty() || s == "none" {
            return Ok(None);
        }
        if let Some(key) = s.strip_prefix("attr:") {
            let params = db::list_context_params(db, service_id)
                .await
                .map_err(|e| e.to_string())?;
            return match params.iter().find(|p| p.key == key && p.journeys) {
                Some(p) => Ok(Some(Breakdown::Attribute(p.key.clone()))),
                None => Err(format!(
                    "“{key}” is not a context parameter marked safe for journeys"
                )),
            };
        }
        if let Some(key) = s.strip_prefix("variation:") {
            let v = db::find_variation_by_key(db, service_id, key)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no variation “{key}”"))?;
            let variants = db::list_variants(db, v.id)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|x| (x.key, x.is_control))
                .collect();
            return Ok(Some(Breakdown::Variation {
                id: v.id,
                key: v.key,
                variants,
            }));
        }
        FIELDS
            .iter()
            .find(|(k, _, _)| *k == s)
            .map(|(k, _, _)| Some(Breakdown::Field(k)))
            .ok_or_else(|| {
                format!(
                    "split by one of {}, attr:<context parameter> or variation:<key>",
                    FIELDS.iter().map(|f| f.0).collect::<Vec<_>>().join(", ")
                )
            })
    }

    pub fn as_param(&self) -> String {
        match self {
            Breakdown::Field(f) => (*f).to_owned(),
            Breakdown::Attribute(a) => format!("attr:{a}"),
            Breakdown::Variation { key, .. } => format!("variation:{key}"),
        }
    }

    pub fn title(&self) -> String {
        match self {
            Breakdown::Field(f) => FIELDS
                .iter()
                .find(|x| x.0 == *f)
                .map(|x| x.1.to_owned())
                .unwrap_or_default(),
            Breakdown::Attribute(a) => a.clone(),
            Breakdown::Variation { key, .. } => format!("Variant of {key}"),
        }
    }
}

const NOT_EXPOSED: &str = "not in the experiment";
const NO_VALUE: &str = "(none)";
const OTHER: &str = "Other";

/// The sessions started in the window, each with its breakdown group.
async fn sessions(
    db: &Db,
    service_id: i64,
    window: Window,
    by: Option<&Breakdown>,
) -> db::Result<HashMap<i64, String>> {
    let (expr, extra): (String, Option<Value>) = match by {
        None => ("''".into(), None),
        Some(Breakdown::Field(f)) => {
            let col = FIELDS
                .iter()
                .find(|x| x.0 == *f)
                .map(|x| x.2)
                .unwrap_or("''");
            (col.to_owned(), None)
        }
        Some(Breakdown::Attribute(a)) => (
            "json_extract(s.attributes, ?4)".into(),
            Some(Value::String(format!("$.\"{a}\""))),
        ),
        Some(Breakdown::Variation { id, .. }) => (
            "(SELECT x.key FROM journey_exposures j JOIN variants x ON x.id = j.variant_id
               WHERE j.session_id = s.id AND j.variation_id = ?4)"
                .into(),
            Some(Value::from(*id)),
        ),
    };
    let sql = format!(
        "SELECT s.id, CAST({expr} AS TEXT) FROM journey_sessions s
          WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3"
    );
    let mut q = sqlx::query_as::<_, (i64, Option<String>)>(sqlx::AssertSqlSafe(sql))
        .bind(service_id)
        .bind(window.from)
        .bind(window.to);
    match extra {
        Some(Value::String(s)) => q = q.bind(s),
        Some(Value::Number(n)) => q = q.bind(n.as_i64()),
        _ => {}
    }
    let empty = match by {
        Some(Breakdown::Variation { .. }) => NOT_EXPOSED,
        Some(_) => NO_VALUE,
        None => "",
    };
    Ok(q.fetch_all(db)
        .await?
        .into_iter()
        .map(|(id, g)| (id, g.unwrap_or_else(|| empty.to_owned())))
        .collect())
}

/// Whole UTC days: the last `days`, today included.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub from: i64,
    pub to: i64,
    pub days: i64,
}

impl Window {
    pub fn last_days(days: i64) -> Self {
        let days = days.clamp(1, MAX_DAYS);
        let today = db::now_ms().div_euclid(DAY_MS);
        Window {
            from: (today - days + 1) * DAY_MS,
            to: (today + 1) * DAY_MS,
            days,
        }
    }

    fn day_labels(&self) -> Vec<String> {
        (0..self.days)
            .map(|i| crate::web::ui::fmt_day(self.from + i * DAY_MS))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Computing a funnel

/// A count shown only when drawn from at least *k* sessions.
fn shown(n: i64, k: i64) -> Option<i64> {
    (n >= k).then_some(n)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepCount {
    /// Sessions that reached the step; null when fewer than *k*.
    pub sessions: Option<i64>,
    /// Share of the first step's sessions.
    pub from_start: Option<f64>,
    /// Share of the previous step's sessions.
    pub from_previous: Option<f64>,
    /// Median time from this step to the next, among sessions that reached it.
    pub median_ms_to_next: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Versus {
    pub uplift: f64,
    pub p_value: f64,
    pub significant: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub label: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub control: bool,
    pub steps: Vec<StepCount>,
    /// First step to last, against control (variation breakdowns).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub versus_control: Option<Versus>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunnelResult {
    pub days: i64,
    pub min_group: i64,
    /// Sessions started in the window; null when fewer than *k*.
    pub sessions: Option<i64>,
    pub steps: Vec<String>,
    pub total: Group,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<String>,
    pub groups: Vec<Group>,
    /// Groups smaller than *k*, merged into "Other" (or hidden when that is small too).
    pub merged_groups: usize,
}

#[derive(Default, Clone)]
struct Acc {
    /// Sessions that reached each step.
    reached: Vec<i64>,
    /// Times from each step to the next.
    gaps: Vec<Vec<i64>>,
}

impl Acc {
    fn new(steps: usize) -> Self {
        Acc {
            reached: vec![0; steps],
            gaps: vec![Vec::new(); steps],
        }
    }

    fn add(&mut self, other: &Acc) {
        for (a, b) in self.reached.iter_mut().zip(&other.reached) {
            *a += b;
        }
        for (a, b) in self.gaps.iter_mut().zip(&other.gaps) {
            a.extend(b);
        }
    }

    fn group(&mut self, label: String, control: bool, k: i64) -> Group {
        let n = self.reached.len();
        let first = self.reached.first().copied().unwrap_or(0);
        let steps = (0..n)
            .map(|i| {
                let here = self.reached[i];
                let sessions = shown(here, k);
                let previous = if i == 0 { here } else { self.reached[i - 1] };
                // A rate is shown when both of its counts are.
                let rate = |of: i64| {
                    (sessions.is_some() && of >= k && of > 0).then(|| here as f64 / of as f64)
                };
                let gaps = &mut self.gaps[i];
                let median = (i + 1 < n && gaps.len() as i64 >= k).then(|| {
                    gaps.sort_unstable();
                    gaps[gaps.len() / 2]
                });
                StepCount {
                    sessions,
                    from_start: if i == 0 {
                        sessions.map(|_| 1.0)
                    } else {
                        rate(first)
                    },
                    from_previous: if i == 0 { None } else { rate(previous) },
                    median_ms_to_next: median,
                }
            })
            .collect();
        Group {
            label,
            control,
            steps,
            versus_control: None,
        }
    }
}

/// An event that matches some step: (session, at, page, seq, step indexes).
struct Hit {
    session: i64,
    at: i64,
    steps: Vec<usize>,
}

pub async fn compute(
    db: &Db,
    funnel: &Funnel,
    settings: JourneySettings,
    window: Window,
    by: Option<&Breakdown>,
) -> db::Result<FunnelResult> {
    let k = settings.min_group;
    let spec = &funnel.spec;
    let n = spec.steps.len();
    let sessions = sessions(db, funnel.service_id, window, by).await?;

    // The catalog ids the steps refer to.
    let catalog = journeys::list_catalog(db, funnel.service_id).await?;
    let ids: Vec<Option<i64>> = spec
        .steps
        .iter()
        .map(|s| {
            catalog
                .iter()
                .find(|e| e.spec.kind == s.kind.catalog_kind() && e.spec.name == s.name)
                .map(|e| e.id)
        })
        .collect();
    let wanted: HashSet<i64> = ids.iter().flatten().copied().collect();

    let mut hits: Vec<Hit> = Vec::new();
    if !wanted.is_empty() {
        let placeholders = vec!["?"; wanted.len()].join(", ");
        let sql = format!(
            "SELECT e.session_id, e.at, e.kind, e.name_id, e.status, e.props
               FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
              WHERE s.service_id = ? AND s.started_at >= ? AND s.started_at < ?
                AND e.name_id IN ({placeholders})
              ORDER BY e.session_id, e.at, e.page_id, e.seq"
        );
        type Row = (i64, i64, String, i64, Option<String>, Option<String>);
        let mut q = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql))
            .bind(funnel.service_id)
            .bind(window.from)
            .bind(window.to);
        for id in &wanted {
            q = q.bind(*id);
        }
        for (session, at, kind, name_id, status, props) in q.fetch_all(db).await? {
            let props: Map<String, Value> = props
                .as_deref()
                .and_then(|p| serde_json::from_str(p).ok())
                .unwrap_or_default();
            let steps: Vec<usize> = spec
                .steps
                .iter()
                .enumerate()
                .filter(|(i, s)| {
                    ids[*i] == Some(name_id)
                        && s.kind.as_str() == kind
                        && s.status
                            .as_deref()
                            .is_none_or(|st| Some(st) == status.as_deref())
                        && s.props.iter().all(|(k, v)| props.get(k) == Some(v))
                })
                .map(|(i, _)| i)
                .collect();
            if !steps.is_empty() {
                hits.push(Hit { session, at, steps });
            }
        }
    }

    // Walk each session's matching events.
    let max_gap = spec.max_gap_minutes.map(|m| m * 60_000);
    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    let mut i = 0;
    while i < hits.len() {
        let session = hits[i].session;
        let start = i;
        while i < hits.len() && hits[i].session == session {
            i += 1;
        }
        let Some(group) = sessions.get(&session) else {
            continue;
        };
        let times = walk(&hits[start..i], n, spec.ordered, max_gap);
        let acc = groups.entry(group.clone()).or_insert_with(|| Acc::new(n));
        for (step, t) in times.iter().enumerate() {
            acc.reached[step] += 1;
            if let Some(next) = times.get(step + 1) {
                acc.gaps[step].push(next - t);
            }
        }
    }

    let mut total = Acc::new(n);
    for acc in groups.values() {
        total.add(acc);
    }
    let mut result_groups = Vec::new();
    let mut merged = 0;
    match by {
        None => {}
        Some(Breakdown::Variation { variants, .. }) => {
            // Every variant is listed (control first), small or not: they are
            // compared, not merged.
            let mut ordered: Vec<(String, bool)> = variants.clone();
            ordered.sort_by_key(|(_, control)| !control);
            let control_acc = ordered
                .iter()
                .find(|(_, c)| *c)
                .and_then(|(key, _)| groups.get(key).cloned());
            for (key, control) in &ordered {
                let mut acc = groups.remove(key).unwrap_or_else(|| Acc::new(n));
                let raw = acc.clone();
                let mut g = acc.group(key.clone(), *control, k);
                if !control && let Some(c) = &control_acc {
                    g.versus_control = versus(c, &raw, k);
                }
                result_groups.push(g);
            }
            if let Some(mut rest) = groups.remove(NOT_EXPOSED) {
                result_groups.push(rest.group(NOT_EXPOSED.into(), false, k));
            }
        }
        Some(_) => {
            let mut other = Acc::new(n);
            let mut big: Vec<(String, Acc)> = Vec::new();
            for (label, acc) in groups {
                if acc.reached[0] >= k {
                    big.push((label, acc));
                } else {
                    merged += 1;
                    other.add(&acc);
                }
            }
            big.sort_by(|a, b| b.1.reached[0].cmp(&a.1.reached[0]).then(a.0.cmp(&b.0)));
            for (label, mut acc) in big {
                result_groups.push(acc.group(label, false, k));
            }
            if other.reached[0] >= k {
                result_groups.push(other.group(OTHER.into(), false, k));
            }
        }
    }
    Ok(FunnelResult {
        days: window.days,
        min_group: k,
        sessions: shown(sessions.len() as i64, k),
        steps: spec.steps.iter().map(Step::label).collect(),
        total: total.group("All sessions".into(), false, k),
        breakdown: by.map(Breakdown::as_param),
        groups: result_groups,
        merged_groups: merged,
    })
}

/// When a session reached each step (as many as it reached).
fn walk(hits: &[Hit], n: usize, ordered: bool, max_gap: Option<i64>) -> Vec<i64> {
    if !ordered {
        // Any order: the first time each step happened; reached up to the
        // first step that never did.
        let mut first: Vec<Option<i64>> = vec![None; n];
        for h in hits {
            for &s in &h.steps {
                first[s].get_or_insert(h.at);
            }
        }
        return first.into_iter().map_while(|t| t).collect();
    }
    let mut times: Vec<i64> = Vec::with_capacity(n);
    for h in hits {
        let next = times.len();
        if next < n && h.steps.contains(&next) {
            let in_time = next == 0 || max_gap.is_none_or(|g| h.at - times[next - 1] <= g);
            if in_time {
                times.push(h.at);
                continue;
            }
        }
        // A later first step restarts a funnel that is stuck on its second
        // step, so a time limit counts from the most recent start.
        if times.len() == 1 && h.steps.contains(&0) {
            times[0] = h.at;
        }
    }
    times
}

/// First step to last, against control, when every count involved is at least *k*.
fn versus(control: &Acc, treatment: &Acc, k: i64) -> Option<Versus> {
    let counts = |a: &Acc| Counts {
        exposed_units: a.reached[0],
        converted_units: *a.reached.last().expect("steps"),
        ..Counts::default()
    };
    let (c, t) = (counts(control), counts(treatment));
    if [
        c.exposed_units,
        c.converted_units,
        t.exposed_units,
        t.converted_units,
    ]
    .iter()
    .any(|x| *x < k)
    {
        return None;
    }
    stats::compare(&c, &t).map(|cmp| Versus {
        uplift: cmp.uplift,
        p_value: cmp.p_value,
        significant: cmp.significant(0.05),
    })
}

// ---------------------------------------------------------------------------
// The overview

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ranked {
    pub name: String,
    pub sessions: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeRow {
    pub name: String,
    pub success: Option<i64>,
    pub error: Option<i64>,
    pub abandoned: Option<i64>,
    pub success_rate: Option<f64>,
    /// Success rate per day; null on days with fewer than *k* outcomes.
    pub daily_success_rate: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorCode {
    pub outcome: String,
    pub code: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub days: i64,
    pub min_group: i64,
    pub day_labels: Vec<String>,
    /// Sessions started per day; null when fewer than *k*.
    pub sessions_per_day: Vec<Option<i64>>,
    pub sessions: Option<i64>,
    pub landing_routes: Vec<Ranked>,
    pub exit_routes: Vec<Ranked>,
    pub outcomes: Vec<OutcomeRow>,
    pub error_codes: Vec<ErrorCode>,
}

const TOP: usize = 10;

/// A query over a service's sessions started in the window (?1, ?2, ?3).
fn in_window<T>(
    sql: &'static str,
    service_id: i64,
    window: Window,
) -> sqlx::query::QueryAs<'static, sqlx::Sqlite, T, sqlx::sqlite::SqliteArguments>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow>,
{
    sqlx::query_as(sql)
        .bind(service_id)
        .bind(window.from)
        .bind(window.to)
}

pub async fn overview(
    db: &Db,
    service_id: i64,
    settings: JourneySettings,
    window: Window,
) -> db::Result<Overview> {
    let k = settings.min_group;
    let names: HashMap<i64, String> = journeys::list_catalog(db, service_id)
        .await?
        .into_iter()
        .map(|e| (e.id, e.spec.name))
        .collect();
    let name = |id: Option<i64>| {
        id.and_then(|id| names.get(&id).cloned())
            .unwrap_or_else(|| "(unnamed)".into())
    };

    let per_day: Vec<(i64, i64)> = in_window(
        "SELECT started_at / 86400000, COUNT(*) FROM journey_sessions
          WHERE service_id = ?1 AND started_at >= ?2 AND started_at < ?3 GROUP BY 1",
        service_id,
        window,
    )
    .fetch_all(db)
    .await?;
    let first_day = window.from.div_euclid(DAY_MS);
    let mut sessions_per_day = vec![0; window.days as usize];
    for (day, count) in &per_day {
        if let Some(slot) = sessions_per_day.get_mut((day - first_day) as usize) {
            *slot = *count;
        }
    }
    let total: i64 = sessions_per_day.iter().sum();

    let ranked = |rows: Vec<(Option<i64>, i64)>| -> Vec<Ranked> {
        let mut out: Vec<Ranked> = rows
            .into_iter()
            .filter(|(_, n)| *n >= k)
            .map(|(id, n)| Ranked {
                name: name(id),
                sessions: n,
            })
            .collect();
        out.sort_by(|a, b| b.sessions.cmp(&a.sessions).then(a.name.cmp(&b.name)));
        out.truncate(TOP);
        out
    };
    let landing = ranked(
        in_window(
            "SELECT landing_route_id, COUNT(*) FROM journey_sessions
              WHERE service_id = ?1 AND started_at >= ?2 AND started_at < ?3 AND landing_route_id IS NOT NULL
              GROUP BY 1",
            service_id,
            window,
        )
        .fetch_all(db)
        .await?,
    );
    let exits = ranked(
        in_window(
            "SELECT name_id, COUNT(*) FROM (
               SELECT e.name_id, ROW_NUMBER() OVER (
                        PARTITION BY e.session_id ORDER BY e.at DESC, e.page_id DESC, e.seq DESC) AS rn
                 FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
                WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
                  AND e.kind = 'navigation')
              WHERE rn = 1 GROUP BY 1",
            service_id,
            window,
        )
        .fetch_all(db)
        .await?,
    );

    // Outcomes by name, status and day.
    let rows: Vec<(Option<i64>, String, i64, i64)> = in_window(
        "SELECT e.name_id, e.status, e.at / 86400000, COUNT(*)
           FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
          WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3 AND e.kind = 'outcome'
          GROUP BY 1, 2, 3",
        service_id,
        window,
    )
    .fetch_all(db)
    .await?;
    #[derive(Default)]
    struct Tally {
        status: HashMap<String, i64>,
        days: Vec<(i64, i64)>, // (success, all) per day
    }
    let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
    for (id, status, day, count) in rows {
        let t = tallies.entry(name(id)).or_default();
        if t.days.is_empty() {
            t.days = vec![(0, 0); window.days as usize];
        }
        *t.status.entry(status.clone()).or_default() += count;
        if let Some(slot) = t.days.get_mut((day - first_day).max(0) as usize) {
            slot.1 += count;
            if status == "success" {
                slot.0 += count;
            }
        }
    }
    let outcomes = tallies
        .into_iter()
        .filter_map(|(name, t)| {
            let get = |s: &str| t.status.get(s).copied().unwrap_or(0);
            let all = get("success") + get("error") + get("abandoned");
            (all >= k).then(|| OutcomeRow {
                name,
                success: shown(get("success"), k),
                error: shown(get("error"), k),
                abandoned: shown(get("abandoned"), k),
                success_rate: (get("success") >= k).then(|| get("success") as f64 / all as f64),
                daily_success_rate: t
                    .days
                    .iter()
                    .map(|(ok, all)| (*all >= k).then(|| *ok as f64 / *all as f64))
                    .collect(),
            })
        })
        .collect();

    let codes: Vec<(Option<i64>, String, i64)> = in_window(
        "SELECT e.name_id, e.code, COUNT(*)
           FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
          WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
            AND e.kind = 'outcome' AND e.code IS NOT NULL
          GROUP BY 1, 2 ORDER BY 3 DESC",
        service_id,
        window,
    )
    .fetch_all(db)
    .await?;
    let error_codes = codes
        .into_iter()
        .filter(|(_, _, n)| *n >= k)
        .take(TOP)
        .map(|(id, code, count)| ErrorCode {
            outcome: name(id),
            code,
            count,
        })
        .collect();

    Ok(Overview {
        days: window.days,
        min_group: k,
        day_labels: window.day_labels(),
        sessions_per_day: sessions_per_day.iter().map(|n| shown(*n, k)).collect(),
        sessions: shown(total, k),
        landing_routes: landing,
        exit_routes: exits,
        outcomes,
        error_codes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(at: i64, steps: &[usize]) -> Hit {
        Hit {
            session: 1,
            at,
            steps: steps.to_vec(),
        }
    }

    #[test]
    fn ordered_funnels_need_each_step_after_the_last() {
        let hits = [
            hit(1, &[1]),
            hit(2, &[0]),
            hit(3, &[2]),
            hit(4, &[1]),
            hit(5, &[2]),
        ];
        assert_eq!(walk(&hits, 3, true, None), vec![2, 4, 5]);
        // Any order: all three happened.
        assert_eq!(walk(&hits, 3, false, None), vec![2, 1, 3]);
        let missing = [hit(1, &[0]), hit(2, &[2])];
        assert_eq!(walk(&missing, 3, true, None), vec![1]);
        assert_eq!(walk(&missing, 3, false, None), vec![1]);
    }

    #[test]
    fn a_time_limit_counts_from_the_latest_start() {
        let hits = [hit(0, &[0]), hit(100, &[0]), hit(150, &[1])];
        assert_eq!(walk(&hits, 2, true, Some(60)), vec![100, 150]);
        assert_eq!(
            walk(&[hit(0, &[0]), hit(100, &[1])], 2, true, Some(60)),
            vec![0]
        );
    }

    #[test]
    fn small_counts_and_what_comes_from_them_are_hidden() {
        let mut acc = Acc {
            reached: vec![100, 40, 4],
            gaps: vec![vec![1; 40], vec![2; 4], vec![]],
        };
        let g = acc.group("x".into(), false, 10);
        assert_eq!(g.steps[0].sessions, Some(100));
        assert_eq!(g.steps[1].from_start, Some(0.4));
        assert_eq!(
            g.steps[1].median_ms_to_next, None,
            "4 sessions reached step 3"
        );
        assert_eq!(g.steps[2].sessions, None);
        assert_eq!(g.steps[2].from_previous, None);
        assert_eq!(g.steps[0].median_ms_to_next, Some(1));
    }

    #[test]
    fn steps_read_and_write_as_text() {
        let text = "/\ninteraction buy_click product=oat\noutcome purchase error gift=true\nnavigation /checkout";
        let steps = parse_steps(text).unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].kind, StepKind::Navigation);
        assert_eq!(steps[1].props["product"], Value::String("oat".into()));
        assert_eq!(steps[2].status.as_deref(), Some("error"));
        assert_eq!(steps[2].props["gift"], Value::Bool(true));
        assert_eq!(
            format_steps(&steps),
            "/\ninteraction buy_click product=oat\noutcome purchase error gift=true\n/checkout"
        );
        assert!(parse_steps("click buy").is_err());
        assert!(parse_steps("interaction buy_click oat").is_err());
    }

    #[test]
    fn bucket_labels_are_every_bucket() {
        assert_eq!(bucket_labels(&[1.0, 5.0]), vec!["<1", "1..5", "5+"]);
    }
}
