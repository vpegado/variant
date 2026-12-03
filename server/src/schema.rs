//! Payload schemas: every variant of a variation shares one payload shape.
//!
//! A schema is a list of fields. Variant payloads are validated against it
//! when saved and before an experiment starts, and resolve fills in field
//! defaults, so apps always receive every field with the declared type.
//! An empty schema means free-form JSON (no validation).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    String,
    Number,
    Boolean,
    /// Any JSON value (object, array…), typed as `unknown` in TypeScript.
    Json,
    /// A `#rrggbb` color string, edited with a color picker.
    Color,
}

impl FieldType {
    pub const ALL: [FieldType; 5] = [
        FieldType::String,
        FieldType::Number,
        FieldType::Boolean,
        FieldType::Color,
        FieldType::Json,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FieldType::String => "string",
            FieldType::Number => "number",
            FieldType::Boolean => "boolean",
            FieldType::Json => "json",
            FieldType::Color => "color",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }

    pub fn accepts(self, v: &Value) -> bool {
        match self {
            FieldType::String => v.is_string(),
            FieldType::Number => v.is_number(),
            FieldType::Boolean => v.is_boolean(),
            FieldType::Json => true,
            FieldType::Color => v.as_str().is_some_and(is_color),
        }
    }

    fn of(v: &Value) -> Self {
        match v {
            Value::String(s) if is_color(s) => FieldType::Color,
            Value::String(_) => FieldType::String,
            Value::Number(_) => FieldType::Number,
            Value::Bool(_) => FieldType::Boolean,
            _ => FieldType::Json,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: FieldType,
    /// Every variant must set a value (unless there is a default).
    #[serde(default)]
    pub required: bool,
    /// Used when a variant leaves the field empty. `null` = no default.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub default: Value,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

impl Field {
    pub fn has_default(&self) -> bool {
        !self.default.is_null()
    }

    /// Always present in resolved payloads (required, or filled from the default).
    pub fn always_present(&self) -> bool {
        self.required || self.has_default()
    }
}

pub type Schema = Vec<Field>;

/// `#rrggbb`, the format of `<input type="color">`.
pub fn is_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Field keys must be identifiers so they map cleanly to TypeScript properties.
pub fn valid_field_key(key: &str) -> bool {
    let mut chars = key.chars();
    key.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Check a stored payload against the schema. Returns every problem found.
pub fn validate(schema: &[Field], payload: &Value) -> Vec<String> {
    if schema.is_empty() {
        return vec![];
    }
    let empty = Map::new();
    let obj = match payload {
        Value::Object(m) => m,
        Value::Null => &empty,
        _ => return vec!["payload must be an object".into()],
    };
    let mut problems = Vec::new();
    for f in schema {
        match obj.get(&f.key).filter(|v| !v.is_null()) {
            Some(v) if !f.kind.accepts(v) => {
                problems.push(format!("“{}” must be a {}", f.key, f.kind.as_str()))
            }
            None if f.required && !f.has_default() => {
                problems.push(format!("“{}” is required", f.key))
            }
            _ => {}
        }
    }
    for key in obj.keys() {
        if !schema.iter().any(|f| &f.key == key) {
            problems.push(format!("“{key}” is not in the schema"));
        }
    }
    problems
}

/// The payload apps receive: schema fields in schema order, defaults filled in.
/// Free-form payloads (empty schema) are returned unchanged.
pub fn resolve_payload(schema: &[Field], payload: &Value) -> Value {
    if schema.is_empty() {
        return payload.clone();
    }
    let obj = payload.as_object();
    let mut out = Map::new();
    for f in schema {
        let value = obj
            .and_then(|o| o.get(&f.key))
            .filter(|v| !v.is_null())
            .cloned();
        if let Some(v) = value.or_else(|| f.has_default().then(|| f.default.clone())) {
            out.insert(f.key.clone(), v);
        }
    }
    Value::Object(out)
}

/// Parse what was typed into a dashboard input for a field. Empty means unset.
pub fn parse_input(kind: FieldType, raw: &str) -> Result<Option<Value>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    match kind {
        FieldType::String => Ok(Some(Value::String(raw.to_owned()))),
        FieldType::Number => {
            if let Ok(i) = raw.parse::<i64>() {
                return Ok(Some(Value::from(i)));
            }
            match raw.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(Some(Value::from(f))),
                _ => Err(format!("“{raw}” is not a number")),
            }
        }
        FieldType::Boolean => match raw {
            "true" => Ok(Some(Value::Bool(true))),
            "false" => Ok(Some(Value::Bool(false))),
            _ => Err(format!("“{raw}” is not true or false")),
        },
        FieldType::Color => {
            // Accept #rgb shorthand too; store the lowercase #rrggbb form.
            let hex = raw.strip_prefix('#').unwrap_or(raw);
            let full = match hex.len() {
                3 => hex.chars().flat_map(|c| [c, c]).collect(),
                _ => hex.to_owned(),
            };
            let color = format!("#{}", full.to_ascii_lowercase());
            if is_color(&color) {
                Ok(Some(Value::String(color)))
            } else {
                Err(format!("“{raw}” is not a color like #ea580c"))
            }
        }
        FieldType::Json => serde_json::from_str(raw)
            .map(Some)
            .map_err(|e| format!("invalid JSON: {e}")),
    }
}

/// Render a value back into an input (inverse of `parse_input`).
pub fn format_input(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Derive a schema from existing free-form payloads: the union of their keys,
/// typed by the first non-null value, required when every variant sets it.
pub fn infer(payloads: &[Value]) -> Schema {
    let mut fields: Vec<Field> = Vec::new();
    for p in payloads {
        let Some(obj) = p.as_object() else { continue };
        for (key, v) in obj {
            if v.is_null() || !valid_field_key(key) || fields.iter().any(|f| &f.key == key) {
                continue;
            }
            let required = payloads
                .iter()
                .all(|p| p.get(key).is_some_and(|v| !v.is_null()));
            fields.push(Field {
                key: key.clone(),
                kind: FieldType::of(v),
                required,
                default: Value::Null,
                description: String::new(),
            });
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field(key: &str, kind: FieldType, required: bool, default: Value) -> Field {
        Field {
            key: key.into(),
            kind,
            required,
            default,
            description: String::new(),
        }
    }

    fn hero() -> Schema {
        vec![
            field("headline", FieldType::String, true, Value::Null),
            field("sub", FieldType::String, false, json!("Handmade in Sweden")),
            field("badge", FieldType::String, false, Value::Null),
            field("discount", FieldType::Number, false, Value::Null),
        ]
    }

    #[test]
    fn valid_payload() {
        assert!(validate(&hero(), &json!({"headline": "Hi", "discount": 10})).is_empty());
        assert!(validate(&[], &json!({"anything": [1, 2]})).is_empty());
    }

    #[test]
    fn reports_every_problem() {
        let problems = validate(&hero(), &json!({"headlin": "typo", "discount": "10"}));
        assert_eq!(
            problems,
            vec![
                "“headline” is required",
                "“discount” must be a number",
                "“headlin” is not in the schema"
            ]
        );
        assert_eq!(
            validate(&hero(), &json!("text")),
            vec!["payload must be an object"]
        );
        assert_eq!(
            validate(&hero(), &Value::Null),
            vec!["“headline” is required"]
        );
    }

    #[test]
    fn required_field_with_default_may_be_omitted() {
        let schema = vec![field("color", FieldType::String, true, json!("#111"))];
        assert!(validate(&schema, &json!({})).is_empty());
        assert_eq!(
            resolve_payload(&schema, &json!({})),
            json!({"color": "#111"})
        );
    }

    #[test]
    fn resolve_fills_defaults_in_schema_order() {
        let resolved = resolve_payload(
            &hero(),
            &json!({"badge": "New", "headline": "Hi", "sub": null}),
        );
        assert_eq!(
            resolved,
            json!({"headline": "Hi", "sub": "Handmade in Sweden", "badge": "New"})
        );
        let keys: Vec<_> = resolved.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["headline", "sub", "badge"]);
        // Free-form payloads pass through.
        assert_eq!(resolve_payload(&[], &json!([1])), json!([1]));
    }

    #[test]
    fn parses_inputs() {
        assert_eq!(parse_input(FieldType::Number, "12"), Ok(Some(json!(12))));
        assert_eq!(parse_input(FieldType::Number, "1.5"), Ok(Some(json!(1.5))));
        assert!(parse_input(FieldType::Number, "ten").is_err());
        assert_eq!(
            parse_input(FieldType::Boolean, "false"),
            Ok(Some(json!(false)))
        );
        assert_eq!(parse_input(FieldType::String, "  "), Ok(None));
        assert_eq!(
            parse_input(FieldType::Json, "{\"a\":[1]}"),
            Ok(Some(json!({"a": [1]})))
        );
        assert!(parse_input(FieldType::Json, "{").is_err());
        assert_eq!(
            parse_input(FieldType::Color, "#EA580C"),
            Ok(Some(json!("#ea580c")))
        );
        assert_eq!(
            parse_input(FieldType::Color, "f0a"),
            Ok(Some(json!("#ff00aa")))
        );
        assert!(parse_input(FieldType::Color, "orange").is_err());
        assert!(FieldType::Color.accepts(&json!("#1f2937")));
        assert!(!FieldType::Color.accepts(&json!("red")));
        assert_eq!(format_input(&json!({"a": 1})), "{\"a\":1}");
    }

    #[test]
    fn infers_from_existing_payloads() {
        let schema = infer(&[
            json!({"headline": "A", "badge": "x"}),
            json!({"headline": "B", "n": 2}),
            Value::Null,
        ]);
        assert_eq!(
            schema,
            vec![
                field("headline", FieldType::String, false, Value::Null),
                field("badge", FieldType::String, false, Value::Null),
                field("n", FieldType::Number, false, Value::Null),
            ]
        );
        assert_eq!(infer(&[json!({"bg": "#ffffff"})])[0].kind, FieldType::Color);
        let schema = infer(&[json!({"headline": "A"}), json!({"headline": "B"})]);
        assert!(schema[0].required);
    }

    #[test]
    fn field_keys() {
        assert!(valid_field_key("headline"));
        assert!(valid_field_key("_x1"));
        assert!(!valid_field_key("1x"));
        assert!(!valid_field_key("my-field"));
    }
}
