//! Management operations for agents and scripts: create organizations, teams,
//! services and variations, change their status, and read results.
//!
//! Shared by the REST management API (`/api/v1/manage`, see `manage_api`) and
//! the MCP server (`/mcp`, see `mcp`). Callers authenticate with a personal
//! access token; every change is written to the audit log under its name.
//!
//! Results are JSON views meant to be read by people and agents: dashboard
//! links, readable problems and hints about the next step.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::access::{Denied, Level, Perms};
use crate::codegen::{self, TypeInput};
use crate::db::{self, Db, ServicePath, Variant, Variation};
use crate::engine::{self, Condition, Status};
use crate::funnels;
use crate::journeys::{self, EntrySpec, Kind};
use crate::schema::{self, Field, FieldType};
use crate::stats::{self, Counts};

// ---------------------------------------------------------------------------
// Callers and errors

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// List and read everything, including results.
    Read,
    /// Create and edit organizations, teams, services, keys and variations.
    Write,
    /// Start, pause, complete or reopen experiments.
    Launch,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::Read, Scope::Write, Scope::Launch];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Launch => "launch",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }
}

/// Who is calling: the access token's user, name and scopes, and the user's roles.
/// A token can do what both its scopes and its user's roles allow.
#[derive(Debug, Clone)]
pub struct Actor {
    pub user_id: i64,
    pub token_name: String,
    pub scopes: Vec<Scope>,
    pub perms: Perms,
}

impl Actor {
    pub async fn load(db: &Db, token: &db::AccessToken) -> db::Result<Self> {
        Ok(Self {
            user_id: token.user_id,
            token_name: token.name.clone(),
            scopes: token.scopes.split(',').filter_map(Scope::parse).collect(),
            perms: Perms::load(db, token.user_id).await?,
        })
    }

    pub fn require(&self, scope: Scope) -> Result<(), ManageError> {
        if self.scopes.contains(&scope) {
            Ok(())
        } else {
            Err(ManageError::Forbidden(format!(
                "the access token “{}” does not have the “{}” scope{}; ask the user to grant it (Access tokens in the dashboard) or to do this in the dashboard",
                self.token_name,
                scope.as_str(),
                if scope == Scope::Launch {
                    ", which is needed to start, pause or complete experiments"
                } else {
                    ""
                }
            )))
        }
    }
}

#[derive(Debug)]
pub enum ManageError {
    NotFound(String),
    /// The request is malformed or breaks a rule; the message says how to fix it.
    Invalid(String),
    /// The request conflicts with the current state (duplicate key, running experiment…).
    Conflict(String),
    Forbidden(String),
    Db(sqlx::Error),
}

impl fmt::Display for ManageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManageError::NotFound(m)
            | ManageError::Invalid(m)
            | ManageError::Conflict(m)
            | ManageError::Forbidden(m) => f.write_str(m),
            ManageError::Db(_) => f.write_str("internal error"),
        }
    }
}

impl From<sqlx::Error> for ManageError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "management database error");
        ManageError::Db(e)
    }
}

pub type ManageResult<T> = Result<T, ManageError>;

fn invalid<T>(msg: impl Into<String>) -> ManageResult<T> {
    Err(ManageError::Invalid(msg.into()))
}

/// A unique-key violation becomes a conflict; other errors bubble up.
fn conflict_on_duplicate(e: sqlx::Error, msg: String) -> ManageError {
    if db::is_unique_violation(&e) {
        ManageError::Conflict(msg)
    } else {
        e.into()
    }
}

const LOCKED: &str = "is running, so its payload fields and variant payloads are locked (results must never mix two versions of a variant); names, weights, details and targeting can still change. Pause it first with set_variation_status, after checking with the user";

/// The audit entries a user may see: of the services they see, and of the
/// organizations they see (membership changes, new teams). Everything for
/// instance admins.
pub async fn visible_audit(db: &Db, perms: &Perms, limit: i64) -> db::Result<Vec<db::AuditEntry>> {
    if perms.instance_admin {
        return db::list_audit(db, db::AuditScope::Visible(None), limit).await;
    }
    let services: Vec<i64> = db::all_services(db)
        .await?
        .into_iter()
        .filter(|s| perms.can_see_team(s.org_id, s.team_id))
        .map(|s| s.id)
        .collect();
    let orgs: Vec<i64> = db::list_orgs(db)
        .await?
        .into_iter()
        .filter(|o| perms.can_see_org(o.id))
        .map(|o| o.id)
        .collect();
    db::list_audit(db, db::AuditScope::Visible(Some((&services, &orgs))), limit).await
}

// ---------------------------------------------------------------------------
// Inputs

/// The desired state of a variation. Every part is optional: what is left out
/// keeps its current value (or the default for a new variation).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VariationSpec {
    pub name: Option<String>,
    /// The hypothesis: what should change and why.
    pub description: Option<String>,
    /// The conversion goal this experiment should move, e.g. "purchase".
    pub primary_goal: Option<String>,
    /// The payload fields every variant has, in order. Replaces the current fields.
    pub fields: Option<Vec<Field>>,
    /// All variants, in order. Replaces the current set (by key).
    pub variants: Option<Vec<VariantSpec>>,
    /// Share of matching units in the experiment, 0–100.
    pub traffic_percent: Option<i64>,
    /// Conditions on context attributes; every one must match. Replaces the current ones.
    pub targeting: Option<Vec<Condition>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VariantSpec {
    pub key: String,
    pub name: Option<String>,
    pub weight: Option<i64>,
    /// Mark this variant as the control (the current experience).
    pub control: Option<bool>,
    /// Field values. Replaces the variant's payload; leave out to keep it.
    pub payload: Option<Value>,
}

// ---------------------------------------------------------------------------
// The manager

/// A change to a service's journey settings; `None` keeps the value.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JourneySettingsChange {
    pub min_group_size: Option<i64>,
    pub utm_term_and_content: Option<bool>,
    pub retention_days: Option<i64>,
    pub sample_rate: Option<f64>,
    /// All context parameter keys to keep (replaces the list).
    pub context_attributes: Option<Vec<String>>,
}

pub struct Manager<'a> {
    pub db: &'a Db,
    pub public_url: &'a str,
    pub actor: &'a Actor,
}

impl Manager<'_> {
    /// A dashboard page's public address.
    fn url(&self, path: &str) -> String {
        format!(
            "{}{}{path}",
            self.public_url.trim_end_matches('/'),
            crate::web::BASE
        )
    }

    async fn audit(
        &self,
        action: &str,
        summary: &str,
        service_id: Option<i64>,
        variation_id: Option<i64>,
    ) -> ManageResult<()> {
        self.audit_in(action, summary, None, service_id, variation_id)
            .await
    }

    async fn audit_in(
        &self,
        action: &str,
        summary: &str,
        organization_id: Option<i64>,
        service_id: Option<i64>,
        variation_id: Option<i64>,
    ) -> ManageResult<()> {
        db::audit(
            self.db,
            db::NewAudit {
                user_id: self.actor.user_id,
                token_name: &self.actor.token_name,
                action,
                summary,
                organization_id,
                service_id,
                variation_id,
            },
        )
        .await?;
        Ok(())
    }

    // -- Roles --------------------------------------------------------------

    fn denied(d: Denied, what: &str) -> ManageError {
        match d {
            Denied::Hidden => ManageError::NotFound(d.message(what)),
            _ => ManageError::Forbidden(d.message(what)),
        }
    }

    fn need_team(&self, s: &ServicePath, need: Level) -> ManageResult<()> {
        self.actor
            .perms
            .require_team(s.org_id, s.team_id, need)
            .map(drop)
            .map_err(|d| Self::denied(d, &format!("team {}/{}", s.org_slug, s.team_slug)))
    }

    // -- Lookups ------------------------------------------------------------

    /// A service by id or by path (`org/team/service`).
    pub async fn find_service(&self, reference: &str) -> ManageResult<ServicePath> {
        let reference = reference.trim().trim_matches('/');
        let perms = &self.actor.perms;
        let mut visible = db::all_services(self.db)
            .await?
            .into_iter()
            .filter(|s| perms.can_see_team(s.org_id, s.team_id));
        let found = match reference.parse::<i64>() {
            Ok(id) => visible.find(|s| s.id == id),
            Err(_) => visible.find(|s| s.path() == reference),
        };
        found.ok_or_else(|| {
            ManageError::NotFound(format!(
                "no service “{reference}”; pass a service id or a path like acme/web/storefront (list_services shows them)"
            ))
        })
    }

    async fn find_org(&self, reference: &str) -> ManageResult<db::Organization> {
        let reference = reference.trim();
        let orgs = db::list_orgs(self.db).await?;
        let id = reference.parse::<i64>().ok();
        orgs.into_iter()
            .filter(|o| self.actor.perms.can_see_org(o.id))
            .find(|o| Some(o.id) == id || o.slug == reference)
            .ok_or_else(|| {
                ManageError::NotFound(format!(
                    "no organization “{reference}”; pass its id or slug (list_services shows them)"
                ))
            })
    }

    /// A team by id or by path (`org/team`).
    async fn find_team(&self, reference: &str) -> ManageResult<(db::Organization, db::Team)> {
        let reference = reference.trim().trim_matches('/');
        let not_found = || {
            ManageError::NotFound(format!(
                "no team “{reference}”; pass its id or a path like acme/web (list_services shows them)"
            ))
        };
        if let Ok(id) = reference.parse::<i64>() {
            let team = db::get_team(self.db, id).await?.ok_or_else(not_found)?;
            let org = db::get_org(self.db, team.organization_id)
                .await?
                .ok_or_else(not_found)?;
            if !self.actor.perms.can_see_team(org.id, team.id) {
                return Err(not_found());
            }
            return Ok((org, team));
        }
        let (org_slug, team_slug) = reference.split_once('/').ok_or_else(not_found)?;
        let org = self.find_org(org_slug).await.map_err(|_| not_found())?;
        let team = db::list_teams(self.db, org.id)
            .await?
            .into_iter()
            .find(|t| t.slug == team_slug)
            .filter(|t| self.actor.perms.can_see_team(org.id, t.id))
            .ok_or_else(not_found)?;
        Ok((org, team))
    }

    async fn find_variation(&self, service: &ServicePath, key: &str) -> ManageResult<Variation> {
        db::find_variation_by_key(self.db, service.id, key)
            .await?
            .ok_or_else(|| {
                ManageError::NotFound(format!(
                    "service {} has no variation “{key}” (get_service lists its variations)",
                    service.path()
                ))
            })
    }

    // -- Read ---------------------------------------------------------------

    /// Every organization, team and service, with each service's variations.
    pub async fn list_services(&self) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let mut orgs = Vec::new();
        let perms = &self.actor.perms;
        for org in db::list_orgs(self.db).await? {
            if !perms.can_see_org(org.id) {
                continue;
            }
            let mut teams = Vec::new();
            for team in db::list_teams(self.db, org.id).await? {
                if !perms.can_see_team(org.id, team.id) {
                    continue;
                }
                let mut services = Vec::new();
                for s in db::list_services(self.db, team.id).await? {
                    let variations: Vec<Value> = db::list_variation_summaries(self.db, s.id)
                        .await?
                        .into_iter()
                        .map(|v| json!({ "key": v.key, "name": v.name, "status": v.status }))
                        .collect();
                    services.push(json!({
                        "id": s.id,
                        "path": format!("{}/{}/{}", org.slug, team.slug, s.slug),
                        "name": s.name,
                        "description": s.description,
                        "variations": variations,
                    }));
                }
                teams.push(json!({
                    "id": team.id, "path": format!("{}/{}", org.slug, team.slug),
                    "name": team.name,
                    "yourRole": perms.team_level(org.id, team.id).map(Level::role_name),
                    "services": services,
                }));
            }
            orgs.push(json!({
                "id": org.id, "slug": org.slug, "name": org.name,
                "yourRole": perms.org_role(org.id).or(perms.instance_admin.then_some("instance admin")),
                "teams": teams,
            }));
        }
        Ok(json!({ "organizations": orgs }))
    }

    /// A service's context parameters, variations and API keys.
    pub async fn get_service(&self, reference: &str) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(reference).await?;
        self.service_view(&s).await
    }

    async fn service_view(&self, s: &ServicePath) -> ManageResult<Value> {
        let params: Vec<Value> = db::list_context_params(self.db, s.id)
            .await?
            .into_iter()
            .map(|p| json!({ "key": p.key, "type": p.kind, "description": p.description, "keptOnJourneys": p.journeys }))
            .collect();
        let variations: Vec<Value> = db::list_variation_summaries(self.db, s.id)
            .await?
            .into_iter()
            .map(|v| {
                json!({
                    "key": v.key, "name": v.name, "status": v.status,
                    "variants": v.variant_count, "exposedUnits": v.exposed_units,
                    "convertedUnits": v.converted_units,
                    "dashboardUrl": self.url(&format!("/variations/{}", v.id)),
                })
            })
            .collect();
        let keys: Vec<Value> = db::list_api_keys(self.db, s.id)
            .await?
            .into_iter()
            .map(|k| {
                json!({
                    "name": k.name, "prefix": k.prefix, "createdAt": iso(k.created_at),
                    "lastUsedAt": k.last_used_at.map(iso), "revoked": k.revoked_at.is_some(),
                })
            })
            .collect();
        Ok(json!({
            "id": s.id,
            "path": s.path(),
            "name": s.name,
            "description": s.description,
            "organization": s.org_name,
            "team": s.team_name,
            "contextParameters": params,
            "variations": variations,
            "apiKeys": keys,
            "dashboardUrl": self.url(&format!("/services/{}", s.id)),
        }))
    }

    pub async fn get_variation(&self, service: &str, key: &str) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let v = self.find_variation(&s, key).await?;
        self.variation_view(&s, &v).await
    }

    async fn variation_view(&self, s: &ServicePath, v: &Variation) -> ManageResult<Value> {
        let variants = db::list_variants(self.db, v.id).await?;
        let fields = v.schema();
        let problem = start_problem(&fields, &variants);
        let winner = v
            .winner_variant_id
            .and_then(|w| variants.iter().find(|x| x.id == w))
            .map(|x| x.key.clone());
        Ok(json!({
            "service": s.path(),
            "key": v.key,
            "name": v.name,
            "description": v.description,
            "primaryGoal": v.primary_goal,
            "status": v.status,
            "winner": winner,
            "fields": fields,
            "variants": variants.iter().map(|x| json!({
                "key": x.key, "name": x.name, "weight": x.weight, "control": x.is_control,
                "payload": serde_json::from_str::<Value>(&x.payload).unwrap_or(Value::Null),
            })).collect::<Vec<_>>(),
            "trafficPercent": v.traffic_percent,
            "targeting": v.conditions(),
            "readyToStart": problem.is_none(),
            "problems": problem.into_iter().collect::<Vec<_>>(),
            "createdBy": v.created_by,
            "createdAt": iso(v.created_at),
            "startedAt": v.started_at.map(iso),
            "endedAt": v.ended_at.map(iso),
            "dashboardUrl": self.url(&format!("/variations/{}", v.id)),
        }))
    }

    /// The TypeScript module `variant-types` would write for a service.
    pub async fn generate_types(&self, service: &str) -> ManageResult<String> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let configs = db::load_service_config(self.db, s.id).await?;
        let catalog: Vec<EntrySpec> = journeys::list_catalog(self.db, s.id)
            .await?
            .into_iter()
            .filter(|e| e.declared)
            .map(|e| e.spec)
            .collect();
        let inputs: Vec<TypeInput> = configs
            .iter()
            .map(|c| TypeInput {
                key: &c.key,
                schema: &c.payload_schema,
                variant_keys: c.variants.iter().map(|x| x.key.as_str()).collect(),
            })
            .collect();
        Ok(codegen::generate_types(&inputs, &catalog))
    }

    /// Per-variant results with significance against control and a verdict.
    pub async fn results(
        &self,
        service: &str,
        key: &str,
        goal: Option<&str>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let v = self.find_variation(&s, key).await?;
        let goal = goal
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .or(Some(v.primary_goal.as_str()).filter(|g| !g.is_empty()));
        let variants = db::list_variants(self.db, v.id).await?;
        let counts: BTreeMap<i64, Counts> = db::variant_counts(self.db, v.id, goal)
            .await?
            .into_iter()
            .collect();
        let get = |id: i64| counts.get(&id).cloned().unwrap_or_default();
        let control = variants.iter().find(|x| x.is_control);
        let control_counts = control.map(|c| get(c.id));

        let mut rows = Vec::new();
        let mut comparisons = Vec::new();
        for x in &variants {
            let c = get(x.id);
            let cmp = match (&control_counts, x.is_control) {
                (Some(cc), false) => stats::compare(cc, &c),
                _ => None,
            };
            if !x.is_control {
                comparisons.push((x.key.as_str(), c.clone(), cmp));
            }
            rows.push(json!({
                "key": x.key,
                "control": x.is_control,
                "weight": x.weight,
                "impressions": c.impressions,
                "exposedUnits": c.exposed_units,
                "conversions": c.conversions,
                "convertedUnits": c.converted_units,
                "conversionRate": c.conversion_rate(),
                "valuePerUnit": (c.value_sum != 0.0).then(|| c.value_per_unit()).flatten(),
                "upliftVsControl": cmp.map(|m| m.uplift),
                "pValue": cmp.map(|m| m.p_value),
                "significant": cmp.map(|m| m.significant(0.05)),
            }));
        }
        let verdict = verdict(
            v.status(),
            control.map(|c| c.key.as_str()),
            control_counts.as_ref(),
            &comparisons,
        );
        Ok(json!({
            "service": s.path(),
            "variation": v.key,
            "status": v.status,
            "goal": goal,
            "goals": db::goals(self.db, v.id).await?,
            "variants": rows,
            "verdict": verdict,
            "dashboardUrl": self.url(&format!("/variations/{}", v.id)),
        }))
    }

    /// Recent changes made with access tokens, newest first.
    pub async fn activity(&self, service: Option<&str>, limit: i64) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let limit = limit.clamp(1, 200);
        let entries = match service {
            Some(r) => {
                let id = self.find_service(r).await?.id;
                db::list_audit(self.db, db::AuditScope::Service(id), limit).await?
            }
            None => visible_audit(self.db, &self.actor.perms, limit).await?,
        };
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|e| {
                json!({
                    "at": iso(e.at), "token": e.token_name, "user": e.user_email,
                    "action": e.action, "summary": e.summary,
                })
            })
            .collect();
        Ok(json!({ "entries": entries }))
    }

    // -- Write: hierarchy ---------------------------------------------------

    pub async fn create_organization(&self, name: &str, slug: Option<&str>) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        self.actor
            .perms
            .require_instance_admin()
            .map_err(|d| Self::denied(d, "this server"))?;
        let (name, slug) = name_and_slug(name, slug)?;
        let id = db::create_org(self.db, &name, &slug).await.map_err(|e| {
            conflict_on_duplicate(
                e,
                format!("an organization with slug “{slug}” already exists"),
            )
        })?;
        // Whoever creates an organization owns it.
        db::set_org_member(self.db, id, self.actor.user_id, "owner").await?;
        self.audit_in(
            "organization.create",
            &format!("Created organization {slug}"),
            Some(id),
            None,
            None,
        )
        .await?;
        Ok(
            json!({ "id": id, "slug": slug, "name": name, "dashboardUrl": self.url(&format!("/orgs/{id}")) }),
        )
    }

    pub async fn create_team(
        &self,
        organization: &str,
        name: &str,
        slug: Option<&str>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let org = self.find_org(organization).await?;
        self.actor
            .perms
            .require_org(org.id, Level::Admin)
            .map_err(|d| Self::denied(d, &format!("organization {}", org.slug)))?;
        let (name, slug) = name_and_slug(name, slug)?;
        let id = db::create_team(self.db, org.id, &name, &slug)
            .await
            .map_err(|e| {
                conflict_on_duplicate(e, format!("{} already has a team “{slug}”", org.slug))
            })?;
        let path = format!("{}/{slug}", org.slug);
        self.audit_in(
            "team.create",
            &format!("Created team {path}"),
            Some(org.id),
            None,
            None,
        )
        .await?;
        Ok(
            json!({ "id": id, "path": path, "name": name, "dashboardUrl": self.url(&format!("/teams/{id}")) }),
        )
    }

    /// Create a service, and (by default) an API key for apps to use it.
    pub async fn create_service(
        &self,
        team: &str,
        name: &str,
        slug: Option<&str>,
        description: Option<&str>,
        with_api_key: bool,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let (org, team) = self.find_team(team).await?;
        self.actor
            .perms
            .require_team(org.id, team.id, Level::Maintain)
            .map_err(|d| Self::denied(d, &format!("team {}/{}", org.slug, team.slug)))?;
        let (name, slug) = name_and_slug(name, slug)?;
        let description = description.unwrap_or_default().trim();
        check_len("description", description, 500)?;
        let id = db::create_service(self.db, team.id, &name, &slug, description)
            .await
            .map_err(|e| {
                conflict_on_duplicate(
                    e,
                    format!("{}/{} already has a service “{slug}”", org.slug, team.slug),
                )
            })?;
        let path = format!("{}/{}/{slug}", org.slug, team.slug);
        self.audit(
            "service.create",
            &format!("Created service {path}"),
            Some(id),
            None,
        )
        .await?;
        let api_key = if with_api_key {
            Some(self.new_api_key(id, &path, &self.actor.token_name).await?)
        } else {
            None
        };
        let s = self.find_service(&id.to_string()).await?;
        let mut view = self.service_view(&s).await?;
        if let Some(key) = api_key {
            view["apiKey"] = json!(key);
            view["note"] = json!(API_KEY_NOTE);
        }
        Ok(view)
    }

    pub async fn add_context_parameter(
        &self,
        service: &str,
        key: &str,
        kind: &str,
        description: Option<&str>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        let key = key.trim();
        if !db::valid_attribute(key) || key == engine::UNIT_ID_ATTRIBUTE {
            return invalid(
                "context parameter keys use letters, digits, _ . and - (e.g. country, plan_tier), and cannot be unitId",
            );
        }
        if !["string", "number", "boolean"].contains(&kind) {
            return invalid("type must be string, number or boolean");
        }
        let description = description.unwrap_or_default().trim();
        check_len("description", description, 200)?;
        db::create_context_param(self.db, s.id, key, kind, description)
            .await
            .map_err(|e| {
                conflict_on_duplicate(
                    e,
                    format!("{} already has a context parameter “{key}”", s.path()),
                )
            })?;
        self.audit(
            "context_parameter.create",
            &format!("Added context parameter {key} ({kind}) to {}", s.path()),
            Some(s.id),
            None,
        )
        .await?;
        self.service_view(&s).await
    }

    // -- Journeys -----------------------------------------------------------

    /// The service's journey catalog: what apps may send, the undeclared names
    /// they sent anyway, and what was refused in the last 7 days.
    pub async fn journey_catalog(&self, service: &str) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        self.catalog_view(&s).await
    }

    async fn catalog_view(&self, s: &ServicePath) -> ManageResult<Value> {
        let (declared, undeclared): (Vec<_>, Vec<_>) = journeys::list_catalog(self.db, s.id)
            .await?
            .into_iter()
            .partition(|e| e.declared);
        let refused: Map<String, Value> = journeys::rejection_counts(self.db, s.id, 7)
            .await?
            .into_iter()
            .map(|(reason, n)| (reason, json!(n)))
            .collect();
        let settings = journeys::load_settings(self.db, s.id).await?;
        let attributes: Vec<String> = db::list_context_params(self.db, s.id)
            .await?
            .into_iter()
            .filter(|p| p.journeys)
            .map(|p| p.key)
            .collect();
        Ok(json!({
            "service": s.path(),
            "settings": {
                "minGroupSize": settings.min_group,
                "utmTermAndContent": settings.utm_extended,
                "retentionDays": settings.retention_days,
                "sampleRate": settings.sample_rate,
                "contextAttributes": attributes,
            },
            "declared": declared.into_iter().map(|e| e.spec).collect::<Vec<_>>(),
            "undeclared": undeclared.into_iter()
                .map(|e| json!({ "kind": e.spec.kind, "name": e.spec.name }))
                .collect::<Vec<_>>(),
            "refusedLast7Days": refused,
        }))
    }

    /// Declare routes, interactions and outcomes, or change declared ones.
    pub async fn declare_journey_entries(
        &self,
        service: &str,
        entries: Vec<EntrySpec>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        if entries.is_empty() || entries.len() > 200 {
            return invalid("send 1–200 entries");
        }
        let mut seen = HashSet::new();
        for e in &entries {
            journeys::check_entry(e).map_err(ManageError::Invalid)?;
            if !seen.insert((e.kind, e.name.as_str())) {
                return invalid(format!("{} “{}” is listed twice", e.kind.as_str(), e.name));
            }
        }
        for e in &entries {
            journeys::declare(self.db, s.id, e).await?;
        }
        let names: Vec<String> = entries
            .iter()
            .map(|e| format!("{} {}", e.kind.as_str(), e.name))
            .collect();
        self.audit(
            "journey_catalog.declare",
            &format!("Declared {} in {}", names.join(", "), s.path()),
            Some(s.id),
            None,
        )
        .await?;
        self.catalog_view(&s).await
    }

    /// The service's funnels.
    pub async fn list_funnels(&self, service: &str) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let list: Vec<Value> = funnels::list(self.db, s.id)
            .await?
            .iter()
            .map(|f| self.funnel_view(&s, f))
            .collect();
        Ok(json!({ "service": s.path(), "funnels": list }))
    }

    fn funnel_view(&self, s: &ServicePath, f: &funnels::Funnel) -> Value {
        let mut v = serde_json::to_value(&f.spec).expect("serializable");
        v["key"] = json!(f.key);
        v["dashboardUrl"] = json!(self.url(&format!("/services/{}/funnels/{}", s.id, f.id)));
        v
    }

    /// Create a funnel, or replace the one with this key.
    pub async fn upsert_funnel(
        &self,
        service: &str,
        key: &str,
        spec: funnels::FunnelSpec,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Edit)?;
        let key = key.trim();
        if !db::valid_key(key) {
            return invalid(
                "funnel keys use lowercase letters, digits, - and _ (e.g. checkout), starting with a letter or digit",
            );
        }
        let catalog = journeys::list_catalog(self.db, s.id).await?;
        funnels::check(&spec, &catalog).map_err(ManageError::Invalid)?;
        let existed = funnels::find(self.db, s.id, key).await?.is_some();
        let id = funnels::upsert(self.db, s.id, key, &spec).await?;
        self.audit(
            if existed {
                "funnel.update"
            } else {
                "funnel.create"
            },
            &format!(
                "{} funnel {key} ({} steps) in {}",
                if existed { "Updated" } else { "Created" },
                spec.steps.len(),
                s.path()
            ),
            Some(s.id),
            None,
        )
        .await?;
        let f = funnels::get(self.db, id).await?.ok_or_else(|| {
            ManageError::NotFound(format!("funnel {key} disappeared while saving"))
        })?;
        Ok(self.funnel_view(&s, &f))
    }

    pub async fn delete_funnel(&self, service: &str, key: &str) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Edit)?;
        let f = self.find_funnel(&s, key).await?;
        funnels::delete(self.db, f.id).await?;
        self.audit(
            "funnel.delete",
            &format!("Deleted funnel {key} in {}", s.path()),
            Some(s.id),
            None,
        )
        .await?;
        Ok(json!({ "service": s.path(), "deleted": key }))
    }

    async fn find_funnel(&self, s: &ServicePath, key: &str) -> ManageResult<funnels::Funnel> {
        funnels::find(self.db, s.id, key).await?.ok_or_else(|| {
            ManageError::NotFound(format!(
                "{} has no funnel “{key}” (list_funnels lists them)",
                s.path()
            ))
        })
    }

    /// A funnel's step counts and rates over the last `days`, optionally split
    /// by a session field, context attribute or variation.
    pub async fn funnel_results(
        &self,
        service: &str,
        key: &str,
        by: Option<&str>,
        days: Option<i64>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let f = self.find_funnel(&s, key).await?;
        let by = funnels::Breakdown::parse(self.db, s.id, by.unwrap_or_default())
            .await
            .map_err(ManageError::Invalid)?;
        let settings = journeys::load_settings(self.db, s.id).await?;
        let window = funnels::Window::last_days(days.unwrap_or(funnels::DEFAULT_DAYS));
        let result = funnels::compute(self.db, &f, settings, window, by.as_ref()).await?;
        let mut v = serde_json::to_value(&result).expect("serializable");
        v["funnel"] = self.funnel_view(&s, &f);
        v["note"] = json!(format!(
            "Counts from fewer than {} sessions are null (hidden), and so are rates and medians computed from them. \
             versusControl compares the first step to the last against control; don't call a difference real unless significant is true.",
            settings.min_group
        ));
        Ok(v)
    }

    /// The most common steps after (or before) a step.
    pub async fn journey_paths(
        &self,
        service: &str,
        from: &str,
        direction: Option<&str>,
        depth: Option<usize>,
        days: Option<i64>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let catalog = journeys::list_catalog(self.db, s.id).await?;
        let anchor = funnels::parse_one(from, &catalog).map_err(ManageError::Invalid)?;
        let direction = crate::paths::Direction::parse(direction.unwrap_or_default())
            .map_err(ManageError::Invalid)?;
        let settings = journeys::load_settings(self.db, s.id).await?;
        let window = funnels::Window::last_days(days.unwrap_or(funnels::DEFAULT_DAYS));
        let result = crate::paths::compute(
            self.db,
            s.id,
            &anchor,
            direction,
            depth.unwrap_or(crate::paths::MAX_DEPTH),
            settings,
            window,
        )
        .await?;
        let mut v = serde_json::to_value(&result).expect("serializable");
        v["service"] = json!(s.path());
        Ok(v)
    }

    /// Sessions per day, landing and exit routes, outcome rates and top error codes.
    pub async fn journey_overview(&self, service: &str, days: Option<i64>) -> ManageResult<Value> {
        self.actor.require(Scope::Read)?;
        let s = self.find_service(service).await?;
        let settings = journeys::load_settings(self.db, s.id).await?;
        let window = funnels::Window::last_days_up_to(
            days.unwrap_or(funnels::DEFAULT_DAYS),
            funnels::MAX_OVERVIEW_DAYS,
        );
        let overview = crate::rollups::overview(self.db, s.id, settings, window).await?;
        let mut v = serde_json::to_value(&overview).expect("serializable");
        v["service"] = json!(s.path());
        v["dashboardUrl"] = json!(self.url(&format!("/services/{}/journeys", s.id)));
        Ok(v)
    }

    /// Change journey settings; fields left out keep their value.
    pub async fn set_journey_settings(
        &self,
        service: &str,
        change: JourneySettingsChange,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        let mut settings = journeys::load_settings(self.db, s.id).await?;
        let mut changes = Vec::new();
        if let Some(k) = change.min_group_size {
            settings.min_group = k;
            changes.push(format!("minimum group size {k}"));
        }
        if let Some(on) = change.utm_term_and_content {
            settings.utm_extended = on;
            changes.push(format!(
                "utm_term and utm_content {}",
                if on { "kept" } else { "dropped" }
            ));
        }
        if let Some(days) = change.retention_days {
            settings.retention_days = days;
            changes.push(format!("raw journeys kept {days} days"));
        }
        if let Some(rate) = change.sample_rate {
            settings.sample_rate = rate;
            changes.push(format!("sample rate {rate}"));
        }
        settings.check().map_err(ManageError::Invalid)?;
        let context_attributes = change.context_attributes;
        journeys::save_settings(self.db, s.id, settings).await?;
        if let Some(keys) = &context_attributes {
            let params = db::list_context_params(self.db, s.id).await?;
            for key in keys {
                if !params.iter().any(|p| &p.key == key) {
                    return invalid(format!(
                        "{} has no context parameter “{key}” (add_context_parameter adds one)",
                        s.path()
                    ));
                }
            }
            journeys::set_journey_attributes(self.db, s.id, keys).await?;
            changes.push(format!(
                "context attributes kept: {}",
                if keys.is_empty() {
                    "none".into()
                } else {
                    keys.join(", ")
                }
            ));
        }
        if !changes.is_empty() {
            self.audit(
                "journey_settings.update",
                &format!("Journey settings of {}: {}", s.path(), changes.join("; ")),
                Some(s.id),
                None,
            )
            .await?;
        }
        self.catalog_view(&s).await
    }

    /// Remove a catalog entry. Events already recorded keep no name.
    pub async fn remove_journey_entry(
        &self,
        service: &str,
        kind: &str,
        name: &str,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        let kind: Kind = serde_json::from_value(json!(kind)).map_err(|_| {
            ManageError::Invalid("kind must be route, interaction or outcome".into())
        })?;
        if !journeys::remove(self.db, s.id, kind, name).await? {
            return Err(ManageError::NotFound(format!(
                "{} has no {} “{name}” in its journey catalog",
                s.path(),
                kind.as_str()
            )));
        }
        self.audit(
            "journey_catalog.remove",
            &format!("Removed {} {name} from {}", kind.as_str(), s.path()),
            Some(s.id),
            None,
        )
        .await?;
        self.catalog_view(&s).await
    }

    pub async fn create_api_key(&self, service: &str, name: Option<&str>) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        let name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.actor.token_name);
        check_len("name", name, 100)?;
        let key = self.new_api_key(s.id, &s.path(), name).await?;
        Ok(json!({ "service": s.path(), "name": name, "apiKey": key, "note": API_KEY_NOTE }))
    }

    async fn new_api_key(&self, service_id: i64, path: &str, name: &str) -> ManageResult<String> {
        let key = db::create_api_key(self.db, service_id, name, None).await?;
        self.audit(
            "api_key.create",
            &format!("Created API key “{name}” for {path}"),
            Some(service_id),
            None,
        )
        .await?;
        Ok(key)
    }

    // -- Write: variations --------------------------------------------------

    /// Create a variation, or bring an existing one to the given state.
    /// New variations are drafts: starting one needs the launch scope.
    pub async fn upsert_variation(
        &self,
        service: &str,
        key: &str,
        spec: VariationSpec,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Write)?;
        let s = self.find_service(service).await?;
        let key = key.trim();
        if !db::valid_key(key) {
            return invalid(
                "variation keys use lowercase letters, digits, - and _ and start with a letter or digit (e.g. hero-headline)",
            );
        }
        let existing = db::find_variation_by_key(self.db, s.id, key).await?;
        self.need_team(
            &s,
            Level::to_edit(existing.as_ref().map_or("draft", |v| v.status.as_str())),
        )?;
        let running = existing
            .as_ref()
            .is_some_and(|v| v.status() == Status::Running);
        let current_variants = match &existing {
            Some(v) => db::list_variants(self.db, v.id).await?,
            None => vec![],
        };
        let current_schema = existing.as_ref().map(Variation::schema).unwrap_or_default();

        // Validate everything before changing anything.
        if let Some(name) = &spec.name {
            if name.trim().is_empty() {
                return invalid("name cannot be empty");
            }
            check_len("name", name.trim(), 100)?;
        }
        check_len(
            "description",
            spec.description.as_deref().unwrap_or_default(),
            1000,
        )?;
        check_len(
            "primaryGoal",
            spec.primary_goal.as_deref().unwrap_or_default().trim(),
            100,
        )?;
        let fields = match &spec.fields {
            Some(fields) => Some(check_fields(fields)?),
            None => None,
        };
        let schema = fields.clone().unwrap_or_else(|| current_schema.clone());
        if running && fields.as_ref().is_some_and(|f| *f != current_schema) {
            return Err(ManageError::Conflict(format!("“{key}” {LOCKED}")));
        }
        let plan = match &spec.variants {
            Some(variants) => Some(
                self.plan_variants(key, variants, &schema, &current_variants, running)
                    .await?,
            ),
            None => None,
        };
        if let Some(p) = spec.traffic_percent
            && !(0..=100).contains(&p)
        {
            return invalid("trafficPercent must be between 0 and 100");
        }
        let mut warnings = Vec::new();
        if let Some(conditions) = &spec.targeting {
            check_conditions(conditions)?;
            let declared: HashSet<String> = db::list_context_params(self.db, s.id)
                .await?
                .into_iter()
                .map(|p| p.key)
                .collect();
            for c in conditions {
                if c.attribute != engine::UNIT_ID_ATTRIBUTE && !declared.contains(&c.attribute) {
                    warnings.push(format!(
                        "targeting uses “{}”, which is not a context parameter of {}; add it with add_context_parameter so apps know to send it",
                        c.attribute,
                        s.path()
                    ));
                }
            }
        }

        // Apply.
        let mut changed = Vec::new();
        let (id, created) = match &existing {
            Some(v) => (v.id, false),
            None => {
                let name = spec.name.as_deref().map(str::trim).unwrap_or(key);
                let id = db::create_variation(
                    self.db,
                    s.id,
                    key,
                    name,
                    spec.description.as_deref().unwrap_or_default().trim(),
                )
                .await
                .map_err(|e| {
                    conflict_on_duplicate(
                        e,
                        format!(
                            "“{key}” was just created by someone else; read it with get_variation"
                        ),
                    )
                })?;
                db::set_variation_created_by(self.db, id, &self.actor.token_name).await?;
                (id, true)
            }
        };
        let v = db::get_variation(self.db, id)
            .await?
            .ok_or_else(|| ManageError::NotFound(key.into()))?;
        let details = (
            spec.name.as_deref().map(str::trim).unwrap_or(&v.name),
            spec.description
                .as_deref()
                .map(str::trim)
                .unwrap_or(&v.description),
            spec.primary_goal
                .as_deref()
                .map(str::trim)
                .unwrap_or(&v.primary_goal),
        );
        if details
            != (
                v.name.as_str(),
                v.description.as_str(),
                v.primary_goal.as_str(),
            )
        {
            db::update_variation_details(self.db, id, details.0, details.1, details.2).await?;
            changed.push("details");
        }
        if let Some(fields) = &fields {
            let before = if created {
                vec![]
            } else {
                current_schema.clone()
            };
            if *fields != before {
                db::set_payload_schema(self.db, id, fields).await?;
                for old in &before {
                    if !fields.iter().any(|f| f.key == old.key) {
                        db::remove_payload_key(self.db, id, &old.key).await?;
                    }
                }
                changed.push("fields");
            }
        }
        if let Some(plan) = plan {
            // A new variation starts with control/treatment; the plan replaces them.
            let current = db::list_variants(self.db, id).await?;
            for (pos, p) in plan.iter().enumerate() {
                match current.iter().find(|x| x.key == p.key) {
                    Some(x) => {
                        db::update_variant(
                            self.db,
                            id,
                            x.id,
                            p.name.as_deref().unwrap_or(&x.name),
                            p.weight.unwrap_or(x.weight),
                            p.payload.as_deref().unwrap_or(&x.payload),
                        )
                        .await?
                    }
                    None => {
                        db::create_variant(
                            self.db,
                            id,
                            &p.key,
                            p.name.as_deref().unwrap_or(&p.key),
                            p.weight.unwrap_or(1),
                            p.payload.as_deref().unwrap_or(if schema.is_empty() {
                                "null"
                            } else {
                                "{}"
                            }),
                        )
                        .await?
                    }
                }
                db::set_variant_position(self.db, id, &p.key, pos as i64).await?;
            }
            for x in &current {
                if !plan.iter().any(|p| p.key == x.key) {
                    db::delete_variant(self.db, id, x.id).await?;
                }
            }
            let after = db::list_variants(self.db, id).await?;
            let control_key = plan
                .iter()
                .find(|p| p.control)
                .map(|p| p.key.as_str())
                .or_else(|| after.iter().find(|x| x.is_control).map(|x| x.key.as_str()))
                .unwrap_or(&plan[0].key);
            if let Some(x) = after.iter().find(|x| x.key == control_key) {
                db::set_control_variant(self.db, id, x.id).await?;
            }
            let after = db::list_variants(self.db, id).await?;
            if created || variant_state(&current) != variant_state(&after) {
                changed.push("variants");
            }
        }
        let traffic = spec.traffic_percent.unwrap_or(v.traffic_percent);
        let conditions = spec.targeting.clone().unwrap_or_else(|| v.conditions());
        if traffic != v.traffic_percent || conditions != v.conditions() {
            db::set_targeting(self.db, id, traffic, &conditions).await?;
            changed.push("targeting");
        }

        let v = db::get_variation(self.db, id)
            .await?
            .ok_or_else(|| ManageError::NotFound(key.into()))?;
        let summary = if created {
            let n = db::list_variants(self.db, id).await?.len();
            format!("Created variation {key} in {} with {n} variants", s.path())
        } else if changed.is_empty() {
            format!("Variation {key} in {} unchanged", s.path())
        } else {
            format!(
                "Updated {} of variation {key} in {}",
                changed.join(", "),
                s.path()
            )
        };
        if created || !changed.is_empty() {
            self.audit(
                if created {
                    "variation.create"
                } else {
                    "variation.update"
                },
                &summary,
                Some(s.id),
                Some(id),
            )
            .await?;
        }
        if v.primary_goal.is_empty() {
            warnings.push("no primaryGoal is set: results then count conversions of every goal; set the goal this experiment is meant to move".into());
        }
        let mut view = self.variation_view(&s, &v).await?;
        let next = if v.status() == Status::Draft {
            if view["readyToStart"] == json!(true) {
                "It is a draft: apps get the control variant. When the user approves, start it with set_variation_status (needs the launch scope) or the Start button in the dashboard. Regenerate the app's types with generate_types."
            } else {
                "It is a draft and cannot start until the problems are fixed."
            }
        } else {
            "Regenerate the app's types with generate_types if fields or variants changed."
        };
        view["summary"] = json!(summary);
        view["warnings"] = json!(warnings);
        view["next"] = json!(next);
        Ok(view)
    }

    async fn plan_variants(
        &self,
        variation: &str,
        specs: &[VariantSpec],
        schema: &[Field],
        current: &[Variant],
        running: bool,
    ) -> ManageResult<Vec<PlannedVariant>> {
        if specs.is_empty() {
            return invalid(
                "a variation needs at least one variant (usually control plus one or more treatments)",
            );
        }
        if specs.len() > 50 {
            return invalid("at most 50 variants");
        }
        if specs.iter().filter(|x| x.control == Some(true)).count() > 1 {
            return invalid("only one variant can be the control");
        }
        let mut seen = HashSet::new();
        let mut plan = Vec::new();
        for x in specs {
            let k = x.key.trim();
            if !db::valid_key(k) {
                return invalid(format!(
                    "variant key “{k}”: use lowercase letters, digits, - and _ (e.g. control, benefit-led)"
                ));
            }
            if !seen.insert(k.to_owned()) {
                return invalid(format!("variant “{k}” is listed twice"));
            }
            if let Some(w) = x.weight
                && !(0..=10_000).contains(&w)
            {
                return invalid(format!("variant “{k}”: weight must be between 0 and 10000"));
            }
            if let Some(n) = &x.name {
                check_len("variant name", n.trim(), 100)?;
            }
            let payload = match &x.payload {
                Some(p) => Some(
                    serde_json::to_string(&normalize_payload(k, schema, p)?)
                        .expect("payload serializes"),
                ),
                None => None,
            };
            let existing = current.iter().find(|c| c.key == k);
            if running {
                let Some(existing) = existing else {
                    return Err(ManageError::Conflict(format!(
                        "cannot add variant “{k}”: “{variation}” {LOCKED}"
                    )));
                };
                if let Some(p) = &payload
                    && serde_json::from_str::<Value>(p).ok()
                        != serde_json::from_str::<Value>(&existing.payload).ok()
                {
                    return Err(ManageError::Conflict(format!(
                        "cannot change the payload of “{k}”: “{variation}” {LOCKED}"
                    )));
                }
            }
            plan.push(PlannedVariant {
                key: k.to_owned(),
                name: x
                    .name
                    .as_ref()
                    .map(|n| n.trim().to_owned())
                    .filter(|n| !n.is_empty()),
                weight: x.weight,
                control: x.control == Some(true),
                payload,
            });
        }
        for c in current {
            if plan.iter().any(|p| p.key == c.key) {
                continue;
            }
            if running {
                return Err(ManageError::Conflict(format!(
                    "cannot remove variant “{}”: “{variation}” {LOCKED}",
                    c.key
                )));
            }
            if db::variant_has_data(self.db, c.id).await? {
                return Err(ManageError::Conflict(format!(
                    "variant “{}” has collected data, so it is not removed here: keep it in the list (weight 0 stops new traffic), or ask the user to delete it in the dashboard",
                    c.key
                )));
            }
        }
        Ok(plan)
    }

    pub async fn set_status(
        &self,
        service: &str,
        key: &str,
        status: &str,
        winner: Option<&str>,
    ) -> ManageResult<Value> {
        self.actor.require(Scope::Launch)?;
        let s = self.find_service(service).await?;
        self.need_team(&s, Level::Maintain)?;
        let v = self.find_variation(&s, key).await?;
        let Some(target) = Status::parse(status) else {
            return invalid(
                "status must be running, paused or completed (draft is only the initial state)",
            );
        };
        let from = v.status();
        let allowed = match from {
            Status::Draft => &[Status::Running][..],
            Status::Running => &[Status::Paused, Status::Completed],
            Status::Paused => &[Status::Running, Status::Completed],
            Status::Completed => &[Status::Running],
        };
        if target != from && !allowed.contains(&target) {
            return invalid(format!(
                "a {} variation can go to: {}",
                from.as_str(),
                allowed
                    .iter()
                    .map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let variants = db::list_variants(self.db, v.id).await?;
        if target == Status::Running
            && let Some(problem) = start_problem(&v.schema(), &variants)
        {
            return invalid(format!("cannot start “{key}”: {problem}"));
        }
        let winner_id = if target == Status::Completed {
            let w = winner.map(str::trim).unwrap_or_default();
            match variants.iter().find(|x| x.key == w) {
                Some(x) => Some(x.id),
                None => {
                    return invalid(format!(
                        "completing needs a winner: one of {}; it is then served to everyone",
                        variants
                            .iter()
                            .map(|x| x.key.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
        } else {
            None
        };
        if target != from || target == Status::Completed {
            db::set_variation_status(self.db, v.id, target, winner_id).await?;
            let summary = match target {
                Status::Running if from == Status::Draft => {
                    format!("Started {key} in {}", s.path())
                }
                Status::Running => format!("Resumed {key} in {}", s.path()),
                Status::Paused => format!("Paused {key} in {}", s.path()),
                Status::Completed => format!(
                    "Completed {key} in {} with winner {}",
                    s.path(),
                    winner.unwrap_or_default().trim()
                ),
                Status::Draft => unreachable!("draft is not a target"),
            };
            self.audit("variation.status", &summary, Some(s.id), Some(v.id))
                .await?;
        }
        let v = self.find_variation(&s, key).await?;
        self.variation_view(&s, &v).await
    }
}

/// What a variant looks like to apps, for telling whether an update changed anything.
fn variant_state(variants: &[Variant]) -> Vec<(String, String, i64, bool, Value)> {
    variants
        .iter()
        .map(|x| {
            (
                x.key.clone(),
                x.name.clone(),
                x.weight,
                x.is_control,
                serde_json::from_str(&x.payload).unwrap_or(Value::Null),
            )
        })
        .collect()
}

struct PlannedVariant {
    key: String,
    name: Option<String>,
    weight: Option<i64>,
    control: bool,
    /// Normalized JSON, ready to store.
    payload: Option<String>,
}

const API_KEY_NOTE: &str = "The API key is shown only once. Give it to the app as VARIANT_API_KEY (an environment variable or secret store), never commit it.";

/// Why a variation cannot start, if it can't. Shared with the dashboard.
pub fn start_problem(schema: &[Field], variants: &[Variant]) -> Option<String> {
    if !variants.iter().any(|x| x.weight > 0) {
        return Some("add at least one variant with a weight above 0".into());
    }
    let invalid: Vec<String> = variants
        .iter()
        .filter_map(|x| {
            let problems = schema::validate(
                schema,
                &serde_json::from_str(&x.payload).unwrap_or(Value::Null),
            );
            (!problems.is_empty()).then(|| format!("{}: {}", x.key, problems.join(", ")))
        })
        .collect();
    (!invalid.is_empty()).then(|| format!("fix the payloads first ({})", invalid.join("; ")))
}

fn verdict(
    status: Status,
    control_key: Option<&str>,
    control: Option<&Counts>,
    treatments: &[(&str, Counts, Option<stats::Comparison>)],
) -> String {
    let (Some(control_key), Some(control)) = (control_key, control) else {
        return "There is no control variant to compare against.".into();
    };
    let total: i64 =
        control.exposed_units + treatments.iter().map(|t| t.1.exposed_units).sum::<i64>();
    if total == 0 {
        return match status {
            Status::Draft => "No data yet: it is a draft. Start it to collect data.".into(),
            _ => {
                "No data yet: no unit has been exposed. Check that the app resolves this variation."
                    .into()
            }
        };
    }
    if control.converted_units == 0 {
        return format!(
            "Not enough data: {control_key} (control) has no conversions yet for this goal."
        );
    }
    let pct = |x: f64| format!("{:+.1} %", x * 100.0);
    let mut lines = Vec::new();
    for (key, counts, cmp) in treatments {
        match cmp {
            Some(c) if c.significant(0.05) => lines.push(format!(
                "{key} is {} than control: {} conversion rate (p = {:.3}).",
                if c.uplift > 0.0 { "better" } else { "worse" },
                pct(c.uplift),
                c.p_value
            )),
            Some(c) => {
                let needed = control
                    .conversion_rate()
                    .zip(counts.conversion_rate())
                    .and_then(|(p1, p2)| stats::sample_size_per_variant(p1, p2));
                let smallest = control.exposed_units.min(counts.exposed_units);
                lines.push(match needed {
                    Some(n) => format!(
                        "{key}: {} so far, not significant (p = {:.2}). Detecting a difference that size needs about {n} units per variant; the smaller group has {smallest}.",
                        pct(c.uplift),
                        c.p_value
                    ),
                    None => format!("{key}: no difference from control so far (p = {:.2}).", c.p_value),
                });
            }
            None => lines.push(format!("{key}: not enough data yet.")),
        }
    }
    lines.push(
        "Decide at a sample size planned up front: stopping as soon as p < 0.05 inflates false positives.".into(),
    );
    lines.join(" ")
}

// ---------------------------------------------------------------------------
// Validation helpers

fn name_and_slug(name: &str, slug: Option<&str>) -> ManageResult<(String, String)> {
    let name = name.trim();
    if name.is_empty() {
        return invalid("name is required");
    }
    check_len("name", name, 100)?;
    let slug = match slug.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None => db::slugify(name),
    };
    if !db::valid_key(&slug) {
        return invalid(format!(
            "slug “{slug}”: use lowercase letters, digits, - and _"
        ));
    }
    Ok((name.to_owned(), slug))
}

fn check_len(what: &str, value: &str, max: usize) -> ManageResult<()> {
    if value.chars().count() > max {
        return invalid(format!("{what} is longer than {max} characters"));
    }
    Ok(())
}

/// Validate field definitions and normalize their defaults (e.g. colors to `#rrggbb`).
fn check_fields(fields: &[Field]) -> ManageResult<Vec<Field>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        let key = f.key.trim();
        if !schema::valid_field_key(key) {
            return invalid(format!(
                "field “{key}”: names are identifiers (letters, digits and _, not starting with a digit), e.g. headline or buttonLabel"
            ));
        }
        if !seen.insert(key.to_owned()) {
            return invalid(format!("field “{key}” is listed twice"));
        }
        check_len("field description", f.description.trim(), 200)?;
        let default = if f.default.is_null() {
            Value::Null
        } else {
            normalize_value(f.kind, &f.default)
                .map_err(|e| ManageError::Invalid(format!("default of “{key}”: {e}")))?
        };
        out.push(Field {
            key: key.to_owned(),
            kind: f.kind,
            required: f.required,
            default,
            description: f.description.trim().to_owned(),
        });
    }
    Ok(out)
}

/// Check a payload against the fields; colors are normalized. Missing required
/// values are allowed in a draft (they show up as problems before starting).
fn normalize_payload(variant: &str, schema: &[Field], payload: &Value) -> ManageResult<Value> {
    if schema.is_empty() {
        return Ok(payload.clone());
    }
    let Some(obj) = payload.as_object() else {
        return invalid(format!(
            "variant “{variant}”: payload must be an object of field values"
        ));
    };
    let mut out = Map::new();
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let Some(field) = schema.iter().find(|f| &f.key == k) else {
            return invalid(format!(
                "variant “{variant}”: “{k}” is not a field (fields: {}); add it to fields first",
                schema
                    .iter()
                    .map(|f| f.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let value = normalize_value(field.kind, v)
            .map_err(|e| ManageError::Invalid(format!("variant “{variant}”, field “{k}”: {e}")))?;
        out.insert(k.clone(), value);
    }
    // Keep schema order, like the dashboard does.
    let mut ordered = Map::new();
    for f in schema {
        if let Some(v) = out.remove(&f.key) {
            ordered.insert(f.key.clone(), v);
        }
    }
    Ok(Value::Object(ordered))
}

fn normalize_value(kind: FieldType, v: &Value) -> Result<Value, String> {
    match (kind, v) {
        (FieldType::Color, Value::String(s)) => {
            schema::parse_input(FieldType::Color, s).map(|x| x.unwrap_or(Value::Null))
        }
        _ if kind.accepts(v) => Ok(v.clone()),
        _ => Err(match kind {
            FieldType::Color => "must be a color like \"#ea580c\"".into(),
            other => format!("must be a {}", other.as_str()),
        }),
    }
}

fn check_conditions(conditions: &[Condition]) -> ManageResult<()> {
    for c in conditions {
        if c.attribute != engine::UNIT_ID_ATTRIBUTE && !db::valid_attribute(&c.attribute) {
            return invalid(format!(
                "targeting attribute “{}” is not a valid context parameter key",
                c.attribute
            ));
        }
        if c.op.takes_value() && c.value.is_null() {
            return invalid(format!(
                "targeting on “{}” with {} needs a value",
                c.attribute,
                c.op.as_str()
            ));
        }
    }
    if conditions.len() > 20 {
        return invalid("at most 20 targeting conditions");
    }
    Ok(())
}

fn iso(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, kind: FieldType) -> Field {
        Field {
            key: key.into(),
            kind,
            required: false,
            default: Value::Null,
            description: String::new(),
        }
    }

    #[test]
    fn payloads_are_checked_and_normalized() {
        let schema = vec![
            field("headline", FieldType::String),
            field("bg", FieldType::Color),
        ];
        assert_eq!(
            normalize_payload(
                "a",
                &schema,
                &json!({"bg": "#FFF", "headline": "Hi", "x": null})
            )
            .unwrap(),
            json!({"headline": "Hi", "bg": "#ffffff"})
        );
        let err = normalize_payload("a", &schema, &json!({"headlin": "typo"}))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("“headlin” is not a field (fields: headline, bg)"),
            "{err}"
        );
        let err = normalize_payload("a", &schema, &json!({"bg": "red"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a color"), "{err}");
        assert!(normalize_payload("a", &schema, &json!([1])).is_err());
        assert_eq!(
            normalize_payload("a", &[], &json!([1])).unwrap(),
            json!([1])
        );
    }

    #[test]
    fn fields_are_validated() {
        let mut f = field("1x", FieldType::String);
        assert!(check_fields(&[f.clone()]).is_err());
        f.key = "accent".into();
        f.kind = FieldType::Color;
        f.default = json!("#ABC");
        assert_eq!(
            check_fields(&[f.clone()]).unwrap()[0].default,
            json!("#aabbcc")
        );
        assert!(check_fields(&[f.clone(), f]).is_err());
    }

    #[test]
    fn scopes() {
        let actor = Actor {
            user_id: 1,
            token_name: "agent".into(),
            scopes: vec![Scope::Read, Scope::Write],
            perms: Perms::without_roles(1),
        };
        assert!(actor.require(Scope::Write).is_ok());
        let err = actor.require(Scope::Launch).unwrap_err().to_string();
        assert!(err.contains("“launch” scope"), "{err}");
    }
}
