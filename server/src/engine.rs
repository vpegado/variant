//! Variant resolution: targeting, overrides, traffic allocation and
//! deterministic weighted bucketing. Pure logic, no I/O.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Attribute name that always refers to the unit id passed to resolve.
pub const UNIT_ID_ATTRIBUTE: &str = "unitId";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Draft,
    Running,
    Paused,
    Completed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Draft => "draft",
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Completed => "completed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(Status::Draft),
            "running" => Some(Status::Running),
            "paused" => Some(Status::Paused),
            "completed" => Some(Status::Completed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Eq,
    Neq,
    In,
    NotIn,
    Contains,
    StartsWith,
    Gt,
    Gte,
    Lt,
    Lte,
    Exists,
    NotExists,
}

impl Op {
    pub const ALL: [Op; 12] = [
        Op::Eq,
        Op::Neq,
        Op::In,
        Op::NotIn,
        Op::Contains,
        Op::StartsWith,
        Op::Gt,
        Op::Gte,
        Op::Lt,
        Op::Lte,
        Op::Exists,
        Op::NotExists,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Op::Eq => "eq",
            Op::Neq => "neq",
            Op::In => "in",
            Op::NotIn => "not_in",
            Op::Contains => "contains",
            Op::StartsWith => "starts_with",
            Op::Gt => "gt",
            Op::Gte => "gte",
            Op::Lt => "lt",
            Op::Lte => "lte",
            Op::Exists => "exists",
            Op::NotExists => "not_exists",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Op::Eq => "=",
            Op::Neq => "≠",
            Op::In => "in",
            Op::NotIn => "not in",
            Op::Contains => "contains",
            Op::StartsWith => "starts with",
            Op::Gt => ">",
            Op::Gte => "≥",
            Op::Lt => "<",
            Op::Lte => "≤",
            Op::Exists => "is set",
            Op::NotExists => "is not set",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Op::ALL.into_iter().find(|op| op.as_str() == s)
    }

    pub fn takes_value(self) -> bool {
        !matches!(self, Op::Exists | Op::NotExists)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Condition {
    pub attribute: String,
    pub op: Op,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Clone)]
pub struct VariantConfig {
    pub id: i64,
    pub key: String,
    pub weight: u32,
    pub is_control: bool,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct OverrideConfig {
    pub attribute: String,
    pub value: String,
    pub variant_id: i64,
}

#[derive(Debug, Clone)]
pub struct VariationConfig {
    pub id: i64,
    pub key: String,
    pub status: Status,
    pub traffic_percent: u8,
    pub targeting: Vec<Condition>,
    pub salt: String,
    pub winner_variant_id: Option<i64>,
    pub variants: Vec<VariantConfig>,
    pub overrides: Vec<OverrideConfig>,
    /// Shared payload shape; variant payloads above already have defaults applied.
    pub payload_schema: crate::schema::Schema,
}

impl VariationConfig {
    fn variant(&self, id: i64) -> Option<&VariantConfig> {
        self.variants.iter().find(|v| v.id == id)
    }

    /// The variant served to units that are not part of the experiment.
    pub fn fallback(&self) -> Option<&VariantConfig> {
        self.variants
            .iter()
            .find(|v| v.is_control)
            .or_else(|| self.variants.first())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A forced override matched the context.
    Override,
    /// The variation is a draft or paused: everyone gets the control.
    NotRunning,
    /// The variation is completed: everyone gets the winner (or control).
    Completed,
    /// The context did not match the targeting conditions.
    TargetingMismatch,
    /// The unit fell outside the traffic allocation.
    TrafficExcluded,
    /// The unit was assigned earlier and keeps its variant.
    Sticky,
    /// The unit was bucketed into a variant just now.
    Bucketed,
    /// The variation has no variants with weight.
    NoVariants,
}

#[derive(Debug, Clone)]
pub struct Decision<'a> {
    pub variant: Option<&'a VariantConfig>,
    /// True when the unit is part of the experiment; only then are
    /// impressions and conversions counted.
    pub in_experiment: bool,
    pub reason: Reason,
}

/// Decide which variant `unit_id` sees.
///
/// `sticky_variant_id` is the variant the unit was assigned to earlier, if
/// any. Running experiments keep units in their first variant even if
/// weights change later.
pub fn decide<'a>(
    variation: &'a VariationConfig,
    unit_id: &str,
    attributes: &Map<String, Value>,
    sticky_variant_id: Option<i64>,
) -> Decision<'a> {
    let lookup = |name: &str| -> Option<Value> {
        if name == UNIT_ID_ATTRIBUTE {
            Some(Value::String(unit_id.to_owned()))
        } else {
            attributes.get(name).cloned()
        }
    };

    for o in &variation.overrides {
        if let Some(actual) = lookup(&o.attribute)
            && value_to_string(&actual) == o.value
            && let Some(v) = variation.variant(o.variant_id)
        {
            return Decision {
                variant: Some(v),
                in_experiment: false,
                reason: Reason::Override,
            };
        }
    }

    let outside = |reason| Decision {
        variant: variation.fallback(),
        in_experiment: false,
        reason,
    };

    match variation.status {
        Status::Draft | Status::Paused => return outside(Reason::NotRunning),
        Status::Completed => {
            let winner = variation
                .winner_variant_id
                .and_then(|id| variation.variant(id));
            return Decision {
                variant: winner.or_else(|| variation.fallback()),
                in_experiment: false,
                reason: Reason::Completed,
            };
        }
        Status::Running => {}
    }

    if !variation
        .targeting
        .iter()
        .all(|c| matches(c, lookup(&c.attribute).as_ref()))
    {
        return outside(Reason::TargetingMismatch);
    }

    if let Some(v) = sticky_variant_id.and_then(|id| variation.variant(id)) {
        return Decision {
            variant: Some(v),
            in_experiment: true,
            reason: Reason::Sticky,
        };
    }

    let traffic = f64::from(variation.traffic_percent.min(100)) / 100.0;
    if bucket(&variation.salt, "traffic", unit_id) >= traffic {
        return outside(Reason::TrafficExcluded);
    }

    match pick_weighted(
        &variation.variants,
        bucket(&variation.salt, "variant", unit_id),
    ) {
        Some(v) => Decision {
            variant: Some(v),
            in_experiment: true,
            reason: Reason::Bucketed,
        },
        None => outside(Reason::NoVariants),
    }
}

/// Deterministic number in [0, 1) for a unit.
pub fn bucket(salt: &str, purpose: &str, unit_id: &str) -> f64 {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(purpose.as_bytes());
    hasher.update(b":");
    hasher.update(unit_id.as_bytes());
    let digest = hasher.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    // Use the top 53 bits so the result is exactly representable as f64 and stays below 1.0.
    (u64::from_be_bytes(first) >> 11) as f64 / (1u64 << 53) as f64
}

fn pick_weighted(variants: &[VariantConfig], point: f64) -> Option<&VariantConfig> {
    let total: u64 = variants.iter().map(|v| u64::from(v.weight)).sum();
    if total == 0 {
        return None;
    }
    let target = point * total as f64;
    let mut cumulative = 0.0;
    for v in variants.iter().filter(|v| v.weight > 0) {
        cumulative += f64::from(v.weight);
        if target < cumulative {
            return Some(v);
        }
    }
    variants.iter().rev().find(|v| v.weight > 0)
}

/// Evaluate a targeting condition against the attribute's value.
pub fn matches(condition: &Condition, actual: Option<&Value>) -> bool {
    let actual = actual.filter(|v| !v.is_null());
    match condition.op {
        Op::Exists => actual.is_some(),
        Op::NotExists => actual.is_none(),
        Op::Neq => actual.is_none_or(|a| !loose_eq(a, &condition.value)),
        Op::NotIn => actual.is_none_or(|a| !list(&condition.value).iter().any(|e| loose_eq(a, e))),
        op => {
            let Some(a) = actual else { return false };
            let expected = &condition.value;
            match op {
                Op::Eq => loose_eq(a, expected),
                Op::In => list(expected).iter().any(|e| loose_eq(a, e)),
                Op::Contains => match a {
                    Value::Array(items) => items.iter().any(|i| loose_eq(i, expected)),
                    _ => value_to_string(a).contains(&value_to_string(expected)),
                },
                Op::StartsWith => value_to_string(a).starts_with(&value_to_string(expected)),
                Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
                    let ord = match (as_number(a), as_number(expected)) {
                        (Some(x), Some(y)) => x.partial_cmp(&y),
                        _ => Some(value_to_string(a).cmp(&value_to_string(expected))),
                    };
                    let Some(ord) = ord else { return false };
                    match op {
                        Op::Gt => ord.is_gt(),
                        Op::Gte => ord.is_ge(),
                        Op::Lt => ord.is_lt(),
                        _ => ord.is_le(),
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        // Allow "SE, NO, DK" as a convenience.
        Value::String(s) => s
            .split(',')
            .map(|p| Value::String(p.trim().to_owned()))
            .collect(),
        other => vec![other.clone()],
    }
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    match (as_number(a), as_number(b)) {
        (Some(x), Some(y)) => x == y,
        _ => value_to_string(a) == value_to_string(b),
    }
}

/// Render a JSON scalar the way a user would type it in the dashboard.
pub fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Parse a value typed into the dashboard into JSON. `in`/`not_in` take a
/// comma separated list; numbers and booleans are recognised.
pub fn parse_condition_value(op: Op, raw: &str) -> Value {
    fn scalar(s: &str) -> Value {
        let s = s.trim();
        if let Ok(n) = s.parse::<i64>() {
            return Value::from(n);
        }
        if let Ok(f) = s.parse::<f64>()
            && f.is_finite()
        {
            return Value::from(f);
        }
        match s {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(s.to_owned()),
        }
    }
    match op {
        Op::In | Op::NotIn => Value::Array(
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(scalar)
                .collect(),
        ),
        Op::Exists | Op::NotExists => Value::Null,
        _ => scalar(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn variant(id: i64, key: &str, weight: u32, control: bool) -> VariantConfig {
        VariantConfig {
            id,
            key: key.into(),
            weight,
            is_control: control,
            payload: Value::Null,
        }
    }

    fn variation() -> VariationConfig {
        VariationConfig {
            id: 1,
            key: "hero".into(),
            status: Status::Running,
            traffic_percent: 100,
            targeting: vec![],
            salt: "salt".into(),
            winner_variant_id: None,
            variants: vec![variant(10, "a", 1, true), variant(11, "b", 1, false)],
            overrides: vec![],
            payload_schema: vec![],
        }
    }

    fn attrs(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn bucketing_is_deterministic_and_in_range() {
        for i in 0..1000 {
            let unit = format!("user-{i}");
            let b = bucket("s", "variant", &unit);
            assert!((0.0..1.0).contains(&b));
            assert_eq!(b, bucket("s", "variant", &unit));
        }
        assert_ne!(bucket("s1", "variant", "u"), bucket("s2", "variant", "u"));
    }

    #[test]
    fn split_follows_weights() {
        let mut v = variation();
        v.variants = vec![variant(10, "a", 1, true), variant(11, "b", 3, false)];
        let n = 20_000;
        let b_count = (0..n)
            .filter(|i| {
                decide(&v, &format!("u{i}"), &Map::new(), None)
                    .variant
                    .unwrap()
                    .key
                    == "b"
            })
            .count();
        let share = b_count as f64 / n as f64;
        assert!((share - 0.75).abs() < 0.02, "share was {share}");
    }

    #[test]
    fn zero_weight_variant_is_never_picked() {
        let mut v = variation();
        v.variants = vec![variant(10, "a", 0, true), variant(11, "b", 5, false)];
        for i in 0..500 {
            assert_eq!(
                decide(&v, &format!("u{i}"), &Map::new(), None)
                    .variant
                    .unwrap()
                    .key,
                "b"
            );
        }
    }

    #[test]
    fn traffic_allocation_excludes_units() {
        let mut v = variation();
        v.traffic_percent = 20;
        let n = 10_000;
        let inside = (0..n)
            .filter(|i| decide(&v, &format!("u{i}"), &Map::new(), None).in_experiment)
            .count();
        let share = inside as f64 / n as f64;
        assert!((share - 0.2).abs() < 0.02, "share was {share}");
        v.traffic_percent = 0;
        let d = decide(&v, "u1", &Map::new(), None);
        assert_eq!(d.reason, Reason::TrafficExcluded);
        assert_eq!(d.variant.unwrap().key, "a");
    }

    #[test]
    fn non_running_serves_control_outside_experiment() {
        let mut v = variation();
        v.status = Status::Paused;
        let d = decide(&v, "u1", &Map::new(), Some(11));
        assert!(!d.in_experiment);
        assert_eq!(d.reason, Reason::NotRunning);
        assert_eq!(d.variant.unwrap().key, "a");
    }

    #[test]
    fn completed_serves_winner() {
        let mut v = variation();
        v.status = Status::Completed;
        v.winner_variant_id = Some(11);
        let d = decide(&v, "u1", &Map::new(), None);
        assert_eq!(d.variant.unwrap().key, "b");
        assert_eq!(d.reason, Reason::Completed);
    }

    #[test]
    fn sticky_assignment_wins_over_bucketing() {
        let v = variation();
        for i in 0..50 {
            let d = decide(&v, &format!("u{i}"), &Map::new(), Some(11));
            assert_eq!(d.variant.unwrap().key, "b");
            assert_eq!(d.reason, Reason::Sticky);
        }
    }

    #[test]
    fn overrides_match_unit_id_and_attributes() {
        let mut v = variation();
        v.overrides = vec![
            OverrideConfig {
                attribute: "unitId".into(),
                value: "qa".into(),
                variant_id: 11,
            },
            OverrideConfig {
                attribute: "beta".into(),
                value: "true".into(),
                variant_id: 10,
            },
        ];
        let d = decide(&v, "qa", &Map::new(), None);
        assert_eq!(
            (d.variant.unwrap().key.as_str(), d.reason),
            ("b", Reason::Override)
        );
        assert!(!d.in_experiment);
        let d = decide(&v, "x", &attrs(json!({"beta": true})), None);
        assert_eq!(
            (d.variant.unwrap().key.as_str(), d.reason),
            ("a", Reason::Override)
        );
    }

    #[test]
    fn targeting_gates_the_experiment() {
        let mut v = variation();
        v.targeting = vec![
            Condition {
                attribute: "country".into(),
                op: Op::In,
                value: json!(["SE", "NO"]),
            },
            Condition {
                attribute: "age".into(),
                op: Op::Gte,
                value: json!(18),
            },
        ];
        let ok = decide(&v, "u", &attrs(json!({"country": "SE", "age": 30})), None);
        assert!(ok.in_experiment);
        let young = decide(&v, "u", &attrs(json!({"country": "SE", "age": "17"})), None);
        assert_eq!(young.reason, Reason::TargetingMismatch);
        let missing = decide(&v, "u", &attrs(json!({"age": 40})), None);
        assert_eq!(missing.reason, Reason::TargetingMismatch);
    }

    #[test]
    fn condition_operators() {
        let c = |op, value| Condition {
            attribute: "x".into(),
            op,
            value,
        };
        assert!(matches(&c(Op::Eq, json!(5)), Some(&json!("5"))));
        assert!(matches(&c(Op::Eq, json!(true)), Some(&json!(true))));
        assert!(matches(&c(Op::Neq, json!("a")), None));
        assert!(matches(&c(Op::NotIn, json!(["a"])), Some(&json!("b"))));
        assert!(!matches(&c(Op::NotIn, json!(["a"])), Some(&json!("a"))));
        assert!(matches(&c(Op::In, json!("SE, NO")), Some(&json!("NO"))));
        assert!(matches(
            &c(Op::Contains, json!("pro")),
            Some(&json!("pro-annual"))
        ));
        assert!(matches(
            &c(Op::Contains, json!("x")),
            Some(&json!(["y", "x"]))
        ));
        assert!(matches(
            &c(Op::StartsWith, json!("/shop")),
            Some(&json!("/shop/1"))
        ));
        assert!(matches(&c(Op::Lt, json!(10)), Some(&json!(9.5))));
        assert!(matches(
            &c(Op::Gt, json!("2026-01-01")),
            Some(&json!("2026-06-01"))
        ));
        assert!(matches(&c(Op::Exists, Value::Null), Some(&json!(0))));
        assert!(!matches(&c(Op::Exists, Value::Null), Some(&Value::Null)));
        assert!(matches(&c(Op::NotExists, Value::Null), None));
    }

    /// The edge (edge/) has a TypeScript port of this engine. This fixture
    /// keeps the two identical: its inputs are hand-written, and every
    /// `expected` must be what this engine computes. Rewrite the expected
    /// values after a deliberate change with
    /// `UPDATE_EDGE_FIXTURE=1 cargo test engine`.
    #[test]
    fn matches_the_edge_fixture() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../edge/test/fixtures/engine.json"
        );
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut computed = stored.clone();

        for case in computed["buckets"].as_array_mut().unwrap() {
            let b = bucket(
                case["salt"].as_str().unwrap(),
                case["purpose"].as_str().unwrap(),
                case["unitId"].as_str().unwrap(),
            );
            case["expected"] = json!(b);
        }
        for case in computed["strings"].as_array_mut().unwrap() {
            case["expected"] = json!(value_to_string(&case["value"]));
        }
        for case in computed["conditions"].as_array_mut().unwrap() {
            let condition: Condition = serde_json::from_value(case["condition"].clone()).unwrap();
            let actual = case.get("actual").cloned();
            case["expected"] = json!(matches(&condition, actual.as_ref()));
        }
        for group in computed["decisions"].as_array_mut().unwrap() {
            let config = config_from_edge_json(&group["variation"]);
            for case in group["cases"].as_array_mut().unwrap() {
                let attributes = case
                    .get("attributes")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let d = decide(
                    &config,
                    case["unitId"].as_str().unwrap(),
                    &attributes,
                    case.get("sticky").and_then(Value::as_i64),
                );
                case["expected"] = json!({
                    "variant": d.variant.map(|v| v.key.clone()),
                    "inExperiment": d.in_experiment,
                    "reason": d.reason,
                });
            }
        }

        if std::env::var_os("UPDATE_EDGE_FIXTURE").is_some() {
            std::fs::write(
                path,
                serde_json::to_string_pretty(&computed).unwrap() + "\n",
            )
            .unwrap();
        } else {
            assert!(
                stored == computed,
                "edge/test/fixtures/engine.json is out of date: run UPDATE_EDGE_FIXTURE=1 cargo test engine"
            );
        }
    }

    /// A variation in the shape the edge's configuration endpoint serves.
    fn config_from_edge_json(v: &Value) -> VariationConfig {
        VariationConfig {
            id: v["id"].as_i64().unwrap(),
            key: v["key"].as_str().unwrap().into(),
            status: Status::parse(v["status"].as_str().unwrap()).unwrap(),
            traffic_percent: v["trafficPercent"].as_u64().unwrap() as u8,
            targeting: serde_json::from_value(v["targeting"].clone()).unwrap(),
            salt: v["salt"].as_str().unwrap().into(),
            winner_variant_id: v["winnerVariantId"].as_i64(),
            variants: v["variants"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| VariantConfig {
                    id: x["id"].as_i64().unwrap(),
                    key: x["key"].as_str().unwrap().into(),
                    weight: x["weight"].as_u64().unwrap() as u32,
                    is_control: x["isControl"].as_bool().unwrap(),
                    payload: x["payload"].clone(),
                })
                .collect(),
            overrides: v["overrides"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| OverrideConfig {
                    attribute: o["attribute"].as_str().unwrap().into(),
                    value: o["value"].as_str().unwrap().into(),
                    variant_id: o["variantId"].as_i64().unwrap(),
                })
                .collect(),
            payload_schema: vec![],
        }
    }

    #[test]
    fn parses_dashboard_values() {
        assert_eq!(parse_condition_value(Op::Eq, "42"), json!(42));
        assert_eq!(parse_condition_value(Op::Eq, "1.5"), json!(1.5));
        assert_eq!(parse_condition_value(Op::Eq, "true"), json!(true));
        assert_eq!(parse_condition_value(Op::Eq, "SE"), json!("SE"));
        assert_eq!(
            parse_condition_value(Op::In, "SE, NO,"),
            json!(["SE", "NO"])
        );
    }
}
