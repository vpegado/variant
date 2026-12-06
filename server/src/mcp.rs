//! MCP server at `/mcp` (Streamable HTTP transport, stateless, JSON responses).
//!
//! Agents connect with a personal access token:
//!
//! ```sh
//! claude mcp add --transport http variant https://variant.example/mcp \
//!   --header "Authorization: Bearer vpat_…"
//! ```
//!
//! Each tool wraps one `manage` operation, so the tools, the REST API and their
//! validation stay identical. No session is kept: every POST carries one
//! JSON-RPC message and gets one JSON response (or 202 for notifications).

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use crate::AppState;
use crate::manage::{ManageError, Manager, VariationSpec};
use crate::manage_api::{StatusChange, TokenAuth, reference};

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

const INSTRUCTIONS: &str = "Variant is a self-hosted A/B testing service. Hierarchy: organization > team > service > variation. \
A variation is one A/B test (experiment): variants (control = the current experience, plus treatments) with weights, typed payload fields \
whose values the app renders, and optional targeting on context parameters the app sends. \
Start with list_services. Create tests with upsert_variation: they are created as drafts that serve the control and collect nothing. \
Ask the user before calling set_variation_status (starting exposes real users; it needs the launch scope). \
You act as the token's user and can do only what their roles allow: viewers read, editors create and edit draft variations, \
maintainers also launch experiments, edit ones that have run, and manage services and API keys; organization admins and owners manage teams. \
list_services shows only what the user can see, with their role (yourRole). When a call is refused for a role, tell the user which role is needed; don't retry. \
After changing fields or variants, update the app's generated types with generate_types. \
Read results with get_results and report its verdict; don't declare a winner the verdict does not support. \
Apps can also send anonymous user journeys (navigation, interactions, outcomes) for funnels: declare what they send with declare_journey_events, \
using route templates and enum, boolean or bucketed number properties, never anything that identifies a person. \
Define funnels with upsert_funnel and read them with get_funnel_results (split by variation:<key> to compare an experiment's variants), get_journey_overview, \
or get_journey_paths (the most common steps after or before one step); \
counts below the service's minimum group size come back null: say they are hidden, never estimate them.";

pub fn router() -> Router<AppState> {
    Router::new().route("/mcp", post(handle).get(no_stream).delete(no_stream))
}

/// No server-initiated stream and no sessions to end.
async fn no_stream() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

async fn handle(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: Result<TokenAuth, Response>,
    body: Bytes,
) -> Response {
    // Browsers send Origin; refuse cross-site pages (DNS rebinding).
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        let origin_host = origin.split("://").nth(1).unwrap_or(origin);
        if origin_host != host {
            return (
                StatusCode::FORBIDDEN,
                "cross-origin requests are not allowed",
            )
                .into_response();
        }
    }
    let TokenAuth(actor) = match auth {
        Ok(a) => a,
        Err(rejection) => return rejection,
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return rpc_error(Value::Null, -32700, &format!("parse error: {e}")),
    };
    if message.is_array() {
        return rpc_error(
            Value::Null,
            -32600,
            "batches are not supported; send one message per request",
        );
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response to a server request: we never send any.
        return StatusCode::ACCEPTED.into_response();
    };
    let Some(id) = message.get("id").cloned() else {
        // Notifications (initialized, cancelled…) need no answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let manager = Manager {
        db: &state.db,
        public_url: &state.public_url,
        actor: &actor,
    };
    let result = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let version = PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "variant", "title": "Variant A/B testing", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(&manager, name, &args).await {
                Ok(ToolOutput::Json(v)) => json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).expect("json") }],
                    "structuredContent": v,
                    "isError": false,
                }),
                Ok(ToolOutput::Text(t)) => {
                    json!({ "content": [{ "type": "text", "text": t }], "isError": false })
                }
                Err(CallError::UnknownTool) => {
                    return rpc_error(id, -32602, &format!("unknown tool “{name}”"));
                }
                Err(CallError::Failed(e)) => json!({
                    "content": [{ "type": "text", "text": format!("Error: {e}") }],
                    "isError": true,
                }),
            }
        }
        other => return rpc_error(id, -32601, &format!("method not found: {other}")),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .into_response()
}

enum ToolOutput {
    Json(Value),
    Text(String),
}

enum CallError {
    UnknownTool,
    Failed(ManageError),
}

impl From<ManageError> for CallError {
    fn from(e: ManageError) -> Self {
        CallError::Failed(e)
    }
}

fn arg<'a>(args: &'a Value, name: &str) -> Result<&'a Value, ManageError> {
    args.get(name)
        .filter(|v| !v.is_null())
        .ok_or_else(|| ManageError::Invalid(format!("missing argument “{name}”")))
}

fn str_arg(args: &Value, name: &str) -> Result<String, ManageError> {
    arg(args, name).map(reference)
}

fn opt_str<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

async fn call_tool(m: &Manager<'_>, name: &str, args: &Value) -> Result<ToolOutput, CallError> {
    use ToolOutput::Json as J;
    Ok(match name {
        "list_services" => J(m.list_services().await?),
        "get_service" => J(m.get_service(&str_arg(args, "service")?).await?),
        "create_organization" => J(m
            .create_organization(&str_arg(args, "name")?, opt_str(args, "slug"))
            .await?),
        "create_team" => J(m
            .create_team(
                &str_arg(args, "organization")?,
                &str_arg(args, "name")?,
                opt_str(args, "slug"),
            )
            .await?),
        "create_service" => J(m
            .create_service(
                &str_arg(args, "team")?,
                &str_arg(args, "name")?,
                opt_str(args, "slug"),
                opt_str(args, "description"),
                args.get("createApiKey")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )
            .await?),
        "add_context_parameter" => J(m
            .add_context_parameter(
                &str_arg(args, "service")?,
                &str_arg(args, "key")?,
                &str_arg(args, "type")?,
                opt_str(args, "description"),
            )
            .await?),
        "create_api_key" => J(m
            .create_api_key(&str_arg(args, "service")?, opt_str(args, "name"))
            .await?),
        "get_variation" => J(m
            .get_variation(&str_arg(args, "service")?, &str_arg(args, "key")?)
            .await?),
        "upsert_variation" => {
            let service = str_arg(args, "service")?;
            let key = str_arg(args, "key")?;
            let mut rest = args.as_object().cloned().unwrap_or_default();
            rest.remove("service");
            rest.remove("key");
            let spec: VariationSpec = serde_json::from_value(Value::Object(rest))
                .map_err(|e| ManageError::Invalid(format!("invalid arguments: {e}")))?;
            J(m.upsert_variation(&service, &key, spec).await?)
        }
        "set_variation_status" => {
            let change = StatusChange {
                status: str_arg(args, "status")?,
                winner: opt_str(args, "winner").map(str::to_owned),
            };
            J(m.set_status(
                &str_arg(args, "service")?,
                &str_arg(args, "key")?,
                &change.status,
                change.winner.as_deref(),
            )
            .await?)
        }
        "get_results" => J(m
            .results(
                &str_arg(args, "service")?,
                &str_arg(args, "key")?,
                opt_str(args, "goal"),
            )
            .await?),
        "get_journey_catalog" => J(m.journey_catalog(&str_arg(args, "service")?).await?),
        "declare_journey_events" => {
            let entries = serde_json::from_value(arg(args, "entries")?.clone())
                .map_err(|e| ManageError::Invalid(format!("invalid entries: {e}")))?;
            J(
                m.declare_journey_entries(&str_arg(args, "service")?, entries)
                    .await?,
            )
        }
        "remove_journey_event" => J(m
            .remove_journey_entry(
                &str_arg(args, "service")?,
                &str_arg(args, "kind")?,
                &str_arg(args, "name")?,
            )
            .await?),
        "list_funnels" => J(m.list_funnels(&str_arg(args, "service")?).await?),
        "upsert_funnel" => {
            let service = str_arg(args, "service")?;
            let key = str_arg(args, "key")?;
            let mut rest = args.as_object().cloned().unwrap_or_default();
            rest.remove("service");
            rest.remove("key");
            let spec = serde_json::from_value(Value::Object(rest))
                .map_err(|e| ManageError::Invalid(format!("invalid arguments: {e}")))?;
            J(m.upsert_funnel(&service, &key, spec).await?)
        }
        "delete_funnel" => J(m
            .delete_funnel(&str_arg(args, "service")?, &str_arg(args, "key")?)
            .await?),
        "get_funnel_results" => J(m
            .funnel_results(
                &str_arg(args, "service")?,
                &str_arg(args, "key")?,
                opt_str(args, "by"),
                args.get("days").and_then(Value::as_i64),
            )
            .await?),
        "get_journey_overview" => J(m
            .journey_overview(
                &str_arg(args, "service")?,
                args.get("days").and_then(Value::as_i64),
            )
            .await?),
        "get_journey_paths" => J(m
            .journey_paths(
                &str_arg(args, "service")?,
                &str_arg(args, "from")?,
                opt_str(args, "direction"),
                args.get("depth")
                    .and_then(Value::as_u64)
                    .map(|d| d as usize),
                args.get("days").and_then(Value::as_i64),
            )
            .await?),
        "set_journey_settings" => {
            let service = str_arg(args, "service")?;
            let mut rest = args.as_object().cloned().unwrap_or_default();
            rest.remove("service");
            let change = serde_json::from_value(Value::Object(rest))
                .map_err(|e| ManageError::Invalid(format!("invalid arguments: {e}")))?;
            J(m.set_journey_settings(&service, change).await?)
        }
        "generate_types" => ToolOutput::Text(m.generate_types(&str_arg(args, "service")?).await?),
        "list_activity" => J(m
            .activity(
                opt_str(args, "service"),
                args.get("limit").and_then(Value::as_i64).unwrap_or(30),
            )
            .await?),
        _ => return Err(CallError::UnknownTool),
    })
}

fn service_prop() -> Value {
    json!({ "type": ["string", "integer"], "description": "Service id, or its path like acme/web/storefront (from list_services)." })
}

fn key_prop() -> Value {
    json!({ "type": "string", "description": "Variation key apps use, e.g. hero-headline (lowercase letters, digits, - and _)." })
}

fn read_only() -> Value {
    json!({ "readOnlyHint": true, "openWorldHint": false })
}

fn tools() -> Vec<Value> {
    let field = json!({
        "type": "object",
        "required": ["key", "type"],
        "additionalProperties": false,
        "properties": {
            "key": { "type": "string", "description": "Identifier used in code: letters, digits and _, e.g. headline, buttonLabel." },
            "type": { "enum": ["string", "number", "boolean", "color", "json"], "description": "color = \"#rrggbb\" string, edited with a color picker." },
            "required": { "type": "boolean", "description": "Every variant must set it (unless there is a default)." },
            "default": { "description": "Used when a variant leaves the field empty." },
            "description": { "type": "string", "description": "Shown in the dashboard and in generated types." }
        }
    });
    let variant = json!({
        "type": "object",
        "required": ["key"],
        "additionalProperties": false,
        "properties": {
            "key": { "type": "string", "description": "e.g. control, benefit-led (lowercase letters, digits, - and _)." },
            "name": { "type": "string" },
            "weight": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "Relative share of traffic (default 1)." },
            "control": { "type": "boolean", "description": "The current experience; exactly one variant is the control (default: the first)." },
            "payload": { "description": "Field values, e.g. {\"headline\": \"…\"}. Left out: kept as is." }
        }
    });
    let condition = json!({
        "type": "object",
        "required": ["attribute", "op"],
        "properties": {
            "attribute": { "type": "string", "description": "A context parameter of the service, or unitId." },
            "op": { "enum": ["eq", "neq", "in", "not_in", "contains", "starts_with", "gt", "gte", "lt", "lte", "exists", "not_exists"] },
            "value": { "description": "The value to compare with; an array for in / not_in." }
        }
    });
    let property = json!({
        "oneOf": [
            { "type": "object", "required": ["type", "values"], "additionalProperties": false, "properties": {
                "type": { "const": "enum" }, "values": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 50 } } },
            { "type": "object", "required": ["type"], "additionalProperties": false, "properties": { "type": { "const": "boolean" } } },
            { "type": "object", "required": ["type", "buckets"], "additionalProperties": false, "properties": {
                "type": { "const": "number" },
                "buckets": { "type": "array", "items": { "type": "number" }, "minItems": 1, "maxItems": 20,
                    "description": "Increasing bounds; the number is stored as its bucket: [1, 5] gives <1, 1..5 or 5+." } } }
        ]
    });
    let journey_entry = json!({
        "type": "object",
        "required": ["kind", "name"],
        "additionalProperties": false,
        "properties": {
            "kind": { "enum": ["route", "interaction", "outcome"] },
            "name": { "type": "string", "description": "A route template (/, /products/:id) or a name (add_to_cart, checkout: letters, digits, _ . : -)." },
            "description": { "type": "string" },
            "properties": { "type": "object", "additionalProperties": property, "description": "Up to 8, for interactions and outcomes." },
            "codes": { "type": "array", "items": { "type": "string" }, "description": "Error codes an outcome may carry, e.g. card_declined." }
        }
    });
    let funnel_step = json!({
        "type": "object",
        "required": ["kind", "name"],
        "additionalProperties": false,
        "properties": {
            "kind": { "enum": ["navigation", "interaction", "outcome"] },
            "name": { "type": "string", "description": "A route template for navigation (/checkout), else the interaction or outcome name." },
            "status": { "enum": ["success", "error", "abandoned"], "description": "Outcomes only." },
            "props": { "type": "object", "description": "Declared property values to match, e.g. {\"product\": \"oat\"}; numbers by their bucket label (1..5)." }
        }
    });
    vec![
        json!({
            "name": "list_services",
            "title": "List services",
            "description": "List every organization, team and service, with each service's variations (key, name, status). Start here to find a service's path.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_service",
            "title": "Get service",
            "description": "A service's context parameters (attributes apps send, usable in targeting), its variations with exposure counts, and its API keys (prefixes only).",
            "inputSchema": { "type": "object", "required": ["service"], "properties": { "service": service_prop() } },
            "annotations": read_only(),
        }),
        json!({
            "name": "create_organization",
            "title": "Create organization",
            "description": "Create an organization (top level). The slug defaults to a slug of the name.",
            "inputSchema": { "type": "object", "required": ["name"], "properties": {
                "name": { "type": "string" }, "slug": { "type": "string" } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "create_team",
            "title": "Create team",
            "description": "Create a team in an organization.",
            "inputSchema": { "type": "object", "required": ["organization", "name"], "properties": {
                "organization": { "type": ["string", "integer"], "description": "Organization id or slug." },
                "name": { "type": "string" }, "slug": { "type": "string" } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "create_service",
            "title": "Create service",
            "description": "Create a service (one app or backend that runs experiments) in a team. By default also creates an API key for the app, returned once as apiKey: hand it to the app as the VARIANT_API_KEY secret, never commit it.",
            "inputSchema": { "type": "object", "required": ["team", "name"], "properties": {
                "team": { "type": ["string", "integer"], "description": "Team id or path like acme/web." },
                "name": { "type": "string" }, "slug": { "type": "string" },
                "description": { "type": "string" },
                "createApiKey": { "type": "boolean", "description": "Default true." } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "add_context_parameter",
            "title": "Add context parameter",
            "description": "Declare an attribute the app sends when resolving (country, device, plan…), so it can be used in targeting and is type-checked.",
            "inputSchema": { "type": "object", "required": ["service", "key", "type"], "properties": {
                "service": service_prop(),
                "key": { "type": "string", "description": "e.g. country, plan_tier." },
                "type": { "enum": ["string", "number", "boolean"] },
                "description": { "type": "string" } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "create_api_key",
            "title": "Create API key",
            "description": "Create another API key for apps to call the service (shown once). Use when the app needs a key and none is available.",
            "inputSchema": { "type": "object", "required": ["service"], "properties": {
                "service": service_prop(), "name": { "type": "string", "description": "e.g. the app or environment." } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "get_variation",
            "title": "Get variation",
            "description": "One variation in full: fields, variants with payloads, targeting, status, and whether it can start (readyToStart, problems).",
            "inputSchema": { "type": "object", "required": ["service", "key"], "properties": { "service": service_prop(), "key": key_prop() } },
            "annotations": read_only(),
        }),
        json!({
            "name": "upsert_variation",
            "title": "Create or update variation",
            "description": "Create an A/B test, or bring an existing one to the given state. New variations are drafts: they serve the control and record nothing until started. \
        Every argument besides service and key is optional and what is left out is kept; fields, variants and targeting replace the current lists. \
        Put what differs between variants in payload fields (e.g. headline, color) so the app renders from the payload. \
        While a variation runs, its fields, payloads and set of variants are locked. Returns the variation, warnings and the next step.",
            "inputSchema": { "type": "object", "required": ["service", "key"], "additionalProperties": false, "properties": {
                "service": service_prop(),
                "key": key_prop(),
                "name": { "type": "string", "description": "Human name, e.g. Hero headline." },
                "description": { "type": "string", "description": "The hypothesis: what changes, for whom, and why it should move the goal." },
                "primaryGoal": { "type": "string", "description": "The conversion goal this should move, as the app tracks it, e.g. purchase or signup." },
                "fields": { "type": "array", "items": field, "description": "Payload fields every variant has, in order." },
                "variants": { "type": "array", "items": variant, "description": "All variants, in order. Usually the current experience as control plus one or two treatments." },
                "trafficPercent": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Share of matching units in the test (default 100)." },
                "targeting": { "type": "array", "items": condition, "description": "Only units matching every condition are in the test; others get the control." }
            } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "set_variation_status",
            "title": "Start, pause or complete",
            "description": "Change a variation's status: running (start or resume: real users are bucketed and measured), paused (everyone gets control), or completed (the winner is served to everyone). \
        Only do this when the user has asked for it. Needs the launch scope.",
            "inputSchema": { "type": "object", "required": ["service", "key", "status"], "properties": {
                "service": service_prop(), "key": key_prop(),
                "status": { "enum": ["running", "paused", "completed"] },
                "winner": { "type": "string", "description": "Variant key; required for completed." } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "get_results",
            "title": "Get results",
            "description": "Per-variant impressions, exposed and converted units, conversion rate, uplift and p-value against control, and a plain-language verdict including the sample size still needed.",
            "inputSchema": { "type": "object", "required": ["service", "key"], "properties": {
                "service": service_prop(), "key": key_prop(),
                "goal": { "type": "string", "description": "Conversion goal (default: the primary goal, else all goals)." } } },
            "annotations": read_only(),
        }),
        json!({
            "name": "generate_types",
            "title": "Generate TypeScript types",
            "description": "The TypeScript module `variant-types` writes for a service (Variations interface and payloadSchemas for @vpegado/variant-client). Write it to the app's generated types file, e.g. src/variant-types.ts.",
            "inputSchema": { "type": "object", "required": ["service"], "properties": { "service": service_prop() } },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_journey_catalog",
            "title": "Get journey catalog",
            "description": "The routes, interactions and outcomes a service's apps may send as user journeys (with their properties and error codes), names apps sent that aren't declared yet, and how many values were refused in the last 7 days by reason (email, url, uuid, digits, token: personal data the guard caught).",
            "inputSchema": { "type": "object", "required": ["service"], "properties": { "service": service_prop() } },
            "annotations": read_only(),
        }),
        json!({
            "name": "declare_journey_events",
            "title": "Declare journey events",
            "description": "Declare routes (templates like /products/:id), interactions (add_to_cart) and outcomes (checkout, with error codes) that apps send as user journeys, or change declared ones. \
        Journeys are anonymous and only read in aggregate: properties are enums, booleans or numbers stored as buckets, never free text, ids or anything about a person. \
        Undeclared names are kept without properties; undeclared properties and codes are dropped. Afterwards, update the app's types with generate_types.",
            "inputSchema": { "type": "object", "required": ["service", "entries"], "properties": {
                "service": service_prop(),
                "entries": { "type": "array", "minItems": 1, "maxItems": 200, "items": journey_entry } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "remove_journey_event",
            "title": "Remove journey event",
            "description": "Remove a route, interaction or outcome from the journey catalog. Recorded events stay, without a name.",
            "inputSchema": { "type": "object", "required": ["service", "kind", "name"], "properties": {
                "service": service_prop(),
                "kind": { "enum": ["route", "interaction", "outcome"] },
                "name": { "type": "string" } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "list_funnels",
            "title": "List funnels",
            "description": "A service's funnels over user journeys: their steps, order and time limit.",
            "inputSchema": { "type": "object", "required": ["service"], "properties": { "service": service_prop() } },
            "annotations": read_only(),
        }),
        json!({
            "name": "upsert_funnel",
            "title": "Create or update funnel",
            "description": "Define a funnel: 2–10 steps, each a route, interaction or outcome from the journey catalog (declared, or a name apps have sent), \
        optionally an outcome's status and up to 3 declared property values. Sessions reach a step when they have matched every step before it, in order unless ordered is false. Replaces the funnel with this key.",
            "inputSchema": { "type": "object", "required": ["service", "key", "name", "steps"], "additionalProperties": false, "properties": {
                "service": service_prop(),
                "key": { "type": "string", "description": "e.g. checkout (lowercase letters, digits, - and _)." },
                "name": { "type": "string", "description": "e.g. Checkout." },
                "description": { "type": "string" },
                "steps": { "type": "array", "minItems": 2, "maxItems": 10, "items": funnel_step },
                "ordered": { "type": "boolean", "description": "Each step after the one before it (default true); false: in any order." },
                "maxGapMinutes": { "type": "integer", "minimum": 1, "maximum": 1440, "description": "Ordered funnels: the most time between two steps." }
            } },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "delete_funnel",
            "title": "Delete funnel",
            "description": "Delete a funnel definition. No journey data is deleted.",
            "inputSchema": { "type": "object", "required": ["service", "key"], "properties": { "service": service_prop(), "key": { "type": "string" } } },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "get_funnel_results",
            "title": "Get funnel results",
            "description": "Sessions reaching each step of a funnel over the last days, with conversion from the start and from the previous step and the median time to the next step, \
        optionally split by a session field, a context attribute or the variant of an experiment (with uplift and p-value against control, first step to last). \
        Counts from fewer sessions than the service's minimum group size are null; report them as hidden, never estimate them.",
            "inputSchema": { "type": "object", "required": ["service", "key"], "properties": {
                "service": service_prop(),
                "key": { "type": "string", "description": "The funnel's key." },
                "by": { "type": "string", "description": "device, os, browser, viewport, language, country, utm_source, utm_medium, utm_campaign, utm_term, utm_content, referrer, landing, app_version, attr:<context parameter> or variation:<key>." },
                "days": { "type": "integer", "minimum": 1, "maximum": 90, "description": "Default 30." } } },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_journey_overview",
            "title": "Get journey overview",
            "description": "User journeys at a glance: sessions per day, top landing and exit routes, success, error and abandoned counts per outcome (with daily success rates), and the most common error codes. Small counts are hidden.",
            "inputSchema": { "type": "object", "required": ["service"], "properties": {
                "service": service_prop(), "days": { "type": "integer", "minimum": 1, "maximum": 90, "description": "Default 30." } } },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_journey_paths",
            "title": "Get journey paths",
            "description": "From a step, the most common 1–3 steps sessions took next (or before), each session counted once from the first time it reached the step. \
        Repeats of the same step count once; (exit) and (entry) mark where sessions ended or began. Paths below the minimum group size are merged into other.",
            "inputSchema": { "type": "object", "required": ["service", "from"], "properties": {
                "service": service_prop(),
                "from": { "type": "string", "description": "The step, as a funnel line: /checkout, interaction buy_click, outcome purchase error, with optional key=value filters." },
                "direction": { "enum": ["next", "previous"], "description": "Default next." },
                "depth": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Default 3." },
                "days": { "type": "integer", "minimum": 1, "maximum": 90, "description": "Default 30." } } },
            "annotations": read_only(),
        }),
        json!({
            "name": "set_journey_settings",
            "title": "Set journey settings",
            "description": "Change a service's journey settings: the minimum group size below which counts are hidden, how long raw journeys are kept, the share of sessions recorded, whether utm_term and utm_content are kept (they often carry search terms), \
        and which context parameters are kept on sessions for breakdowns (only ones that can't identify anyone, like plan or tier). Arguments left out keep their value. Needs the maintainer role.",
            "inputSchema": { "type": "object", "required": ["service"], "properties": {
                "service": service_prop(),
                "minGroupSize": { "type": "integer", "minimum": 5, "maximum": 1000, "description": "Default 10." },
                "utmTermAndContent": { "type": "boolean" },
                "retentionDays": { "type": "integer", "minimum": 1, "maximum": 400, "description": "Days raw sessions and events are kept (default 30); daily overview totals are kept for good." },
                "sampleRate": { "type": "number", "minimum": 0.01, "maximum": 1, "description": "Share of sessions recorded (default 1)." },
                "contextAttributes": { "type": "array", "items": { "type": "string" }, "description": "All context parameter keys to keep (replaces the list)." } }, "additionalProperties": false },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "list_activity",
            "title": "List activity",
            "description": "Recent changes made with access tokens (by agents and scripts), newest first.",
            "inputSchema": { "type": "object", "properties": {
                "service": service_prop(), "limit": { "type": "integer", "minimum": 1, "maximum": 200 } } },
            "annotations": read_only(),
        }),
    ]
}
