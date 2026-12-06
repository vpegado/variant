//! Organization > team > service pages, and the service's variations,
//! context parameters and API keys.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::auth::CurrentUser;
use super::authz::Here;
use super::members;
use super::ui::{self, Crumb, Lang};
use super::{OrNotFound, WebResult, conflict_message};
use crate::AppState;
use crate::access::{Level, Perms};
use crate::db::{self, Db, Organization, Service, Team};

#[derive(Deserialize)]
pub struct NameForm {
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    description: String,
}

impl NameForm {
    /// Validated (name, slug); the slug defaults to a slugified name.
    fn validate(&self) -> Result<(String, String), &'static str> {
        let name = self.name.trim().to_owned();
        if name.is_empty() || name.len() > 100 {
            return Err("Name is required (max 100 characters).");
        }
        let slug = if self.slug.trim().is_empty() {
            db::slugify(&name)
        } else {
            self.slug.trim().to_owned()
        };
        if !db::valid_key(&slug) {
            return Err("Slug may only contain lowercase letters, digits, - and _.");
        }
        Ok((name, slug))
    }
}

fn delete_button(url: &str, confirm: &str) -> Markup {
    html! {
        button.link.danger hx-delete=(url) hx-confirm=(confirm) hx-target="closest section" hx-swap="outerHTML" { "Delete" }
    }
}

fn create_form(
    action: &str,
    placeholder: &str,
    error: Option<&str>,
    with_description: bool,
) -> Markup {
    html! {
        form.create hx-post=(action) hx-target="closest section" hx-swap="outerHTML" {
            (ui::error_box(error))
            div.row {
                input name="name" placeholder=(placeholder) required maxlength="100";
                input name="slug" placeholder="slug (optional)" pattern="[a-z0-9][a-z0-9_\\-]*";
                @if with_description { input.grow name="description" placeholder="Description (optional)"; }
                button.primary type="submit" { "Create" }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Organizations

pub async fn orgs_page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(perms): Extension<Perms>,
) -> WebResult<Markup> {
    let orgs = visible_orgs(&s.db, &perms).await?;
    Ok(ui::page(
        "Organizations",
        Some(&user.email),
        &[Crumb::here("Organizations")],
        html! {
            div.page-head { h1 { "Organizations" } p.muted { "Organizations hold teams, teams own services, services run variations." } }
            (orgs_section(&orgs, &perms, None))
        },
    ))
}

async fn visible_orgs(db: &Db, perms: &Perms) -> WebResult<Vec<Organization>> {
    Ok(db::list_orgs(db)
        .await?
        .into_iter()
        .filter(|o| perms.can_see_org(o.id))
        .collect())
}

/// The user's role, for showing next to an organization or team.
fn role_tag(role: Option<&str>) -> Markup {
    html! { @if let Some(r) = role { span.tag.role title="Your role" { (r) } } }
}

fn org_role_label(perms: &Perms, org_id: i64) -> Option<&str> {
    perms
        .org_role(org_id)
        .or(perms.instance_admin.then_some("instance admin"))
        .or(perms.can_see_org(org_id).then_some("team member"))
}

fn orgs_section(orgs: &[Organization], perms: &Perms, error: Option<&str>) -> Markup {
    html! {
        section.card #orgs {
            @if orgs.is_empty() {
                @if perms.instance_admin {
                    (ui::empty("No organizations yet. Create the first one below."))
                } @else {
                    (ui::empty("You are not a member of any organization yet. Ask an owner or admin of one to add you."))
                }
            } @else {
                table.list {
                    thead { tr { th { "Name" } th { "Slug" } th { "Your role" } th.num { "Teams" } th {} } }
                    tbody {
                        @for o in orgs {
                            tr {
                                td { a href={ "/dash/orgs/" (o.id) } { (o.name) } }
                                td { code { (o.slug) } }
                                td { (role_tag(org_role_label(perms, o.id))) }
                                td.num { (o.child_count) }
                                td.actions {
                                    @if perms.org_level(o.id) >= Some(Level::Owner) {
                                        (delete_button(&format!("/dash/orgs/{}", o.id), &format!("Delete organization “{}” with all its teams, services and data?", o.name)))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if perms.instance_admin {
                (create_form("/dash/orgs", "Organization name", error, false))
            }
        }
    }
}

pub async fn create_org(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(perms): Extension<Perms>,
    Form(form): Form<NameForm>,
) -> WebResult<Markup> {
    let error = match form.validate() {
        Err(e) => Some(e.to_owned()),
        Ok((name, slug)) => match db::create_org(&s.db, &name, &slug).await {
            Ok(id) => {
                // Whoever creates an organization owns it.
                db::set_org_member(&s.db, id, user.id, "owner").await?;
                None
            }
            Err(e) => Some(conflict_message(e, "organization")?),
        },
    };
    let perms = Perms::load(&s.db, perms.user_id).await?;
    Ok(orgs_section(
        &visible_orgs(&s.db, &perms).await?,
        &perms,
        error.as_deref(),
    ))
}

pub async fn delete_org(
    State(s): State<AppState>,
    Extension(perms): Extension<Perms>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    db::delete_org(&s.db, id).await?;
    Ok(orgs_section(
        &visible_orgs(&s.db, &perms).await?,
        &perms,
        None,
    ))
}

// ---------------------------------------------------------------------------
// Teams

pub async fn org_page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(perms): Extension<Perms>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, id).await?.or_404()?;
    let teams: Vec<Team> = db::list_teams(&s.db, id)
        .await?
        .into_iter()
        .filter(|t| perms.can_see_team(org.id, t.id))
        .collect();
    Ok(ui::page(
        &org.name,
        Some(&user.email),
        &[
            Crumb::link("Organizations", "/dash"),
            Crumb::here(&org.name),
        ],
        html! {
            div.page-head {
                div.title-row { h1 { (org.name) } (role_tag(org_role_label(&perms, org.id))) }
                p.muted {
                    @if here >= Level::Admin { "Teams in this organization." }
                    @else { "The teams of this organization you are a member of." }
                }
            }
            (teams_section(&org, &teams, here, None))
            (members::org_members_section(&s, &org, here, user.id, &Default::default()).await?)
            @if here >= Level::Admin {
                (super::tokens::activity_section(&s.db, db::AuditScope::Organization(org.id), "Membership changes", 20).await?)
            }
        },
    ))
}

fn teams_section(org: &Organization, teams: &[Team], here: Level, error: Option<&str>) -> Markup {
    html! {
        section.card #teams {
            h2 { "Teams" }
            @if teams.is_empty() {
                (ui::empty("No teams yet."))
            } @else {
                table.list {
                    thead { tr { th { "Name" } th { "Slug" } th.num { "Services" } th {} } }
                    tbody {
                        @for t in teams {
                            tr {
                                td { a href={ "/dash/teams/" (t.id) } { (t.name) } }
                                td { code { (t.slug) } }
                                td.num { (t.child_count) }
                                td.actions {
                                    @if here >= Level::Admin {
                                        (delete_button(&format!("/dash/orgs/{}/teams/{}", org.id, t.id), &format!("Delete team “{}” with all its services and data?", t.name)))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Admin {
                (create_form(&format!("/dash/orgs/{}/teams", org.id), "Team name", error, false))
            }
        }
    }
}

pub async fn create_team(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<NameForm>,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, id).await?.or_404()?;
    let error = match form.validate() {
        Err(e) => Some(e.to_owned()),
        Ok((name, slug)) => match db::create_team(&s.db, id, &name, &slug).await {
            Ok(_) => None,
            Err(e) => Some(conflict_message(e, "team")?),
        },
    };
    Ok(teams_section(
        &org,
        &db::list_teams(&s.db, id).await?,
        here,
        error.as_deref(),
    ))
}

pub async fn delete_team(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path((id, team_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, id).await?.or_404()?;
    db::delete_team(&s.db, id, team_id).await?;
    Ok(teams_section(
        &org,
        &db::list_teams(&s.db, id).await?,
        here,
        None,
    ))
}

// ---------------------------------------------------------------------------
// Services

async fn team_crumbs(db: &Db, team: &Team) -> WebResult<Vec<Crumb>> {
    let org = db::get_org(db, team.organization_id).await?.or_404()?;
    Ok(vec![
        Crumb::link("Organizations", "/dash"),
        Crumb::link(org.name, format!("/dash/orgs/{}", org.id)),
    ])
}

/// Breadcrumbs down to (and linking) a service.
pub async fn service_crumbs(db: &Db, service: &Service) -> WebResult<Vec<Crumb>> {
    let team = db::get_team(db, service.team_id).await?.or_404()?;
    let mut crumbs = team_crumbs(db, &team).await?;
    crumbs.push(Crumb::link(team.name, format!("/dash/teams/{}", team.id)));
    crumbs.push(Crumb::link(
        &service.name,
        format!("/dash/services/{}", service.id),
    ));
    Ok(crumbs)
}

pub async fn team_page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    let team = db::get_team(&s.db, id).await?.or_404()?;
    let org = db::get_org(&s.db, team.organization_id).await?.or_404()?;
    let services = db::list_services(&s.db, id).await?;
    let mut crumbs = team_crumbs(&s.db, &team).await?;
    crumbs.push(Crumb::here(&team.name));
    Ok(ui::page(
        &team.name,
        Some(&user.email),
        &crumbs,
        html! {
            div.page-head {
                div.title-row { h1 { (team.name) } (role_tag(Some(here.role_name()))) }
                p.muted { "Services are the apps that ask Variant which variant to show. Each has its own API keys." }
            }
            (services_section(&team, &services, here, None))
            (members::team_members_section(&s, &org, &team, here, user.id, &Default::default()).await?)
        },
    ))
}

fn services_section(team: &Team, services: &[Service], here: Level, error: Option<&str>) -> Markup {
    html! {
        section.card #services {
            h2 { "Services" }
            @if services.is_empty() {
                (ui::empty("No services yet."))
            } @else {
                table.list {
                    thead { tr { th { "Name" } th { "Slug" } th { "Description" } th.num { "Variations" } th {} } }
                    tbody {
                        @for svc in services {
                            tr {
                                td { a href={ "/dash/services/" (svc.id) } { (svc.name) } }
                                td { code { (svc.slug) } }
                                td.muted { (svc.description) }
                                td.num { (svc.child_count) }
                                td.actions {
                                    @if here >= Level::Maintain {
                                        (delete_button(&format!("/dash/teams/{}/services/{}", team.id, svc.id), &format!("Delete service “{}” with all variations, keys and data?", svc.name)))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Maintain {
                (create_form(&format!("/dash/teams/{}/services", team.id), "Service name", error, true))
            }
        }
    }
}

pub async fn create_service(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<NameForm>,
) -> WebResult<Markup> {
    let team = db::get_team(&s.db, id).await?.or_404()?;
    let error = match form.validate() {
        Err(e) => Some(e.to_owned()),
        Ok((name, slug)) => {
            match db::create_service(&s.db, id, &name, &slug, form.description.trim()).await {
                Ok(_) => None,
                Err(e) => Some(conflict_message(e, "service")?),
            }
        }
    };
    Ok(services_section(
        &team,
        &db::list_services(&s.db, id).await?,
        here,
        error.as_deref(),
    ))
}

pub async fn delete_service(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path((id, service_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let team = db::get_team(&s.db, id).await?.or_404()?;
    db::delete_service(&s.db, id, service_id).await?;
    Ok(services_section(
        &team,
        &db::list_services(&s.db, id).await?,
        here,
        None,
    ))
}

// ---------------------------------------------------------------------------
// Service page

pub async fn service_page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let mut crumbs = service_crumbs(&s.db, &service).await?;
    crumbs.pop();
    crumbs.push(Crumb::here(&service.name));
    Ok(ui::page(
        &service.name,
        Some(&user.email),
        &crumbs,
        html! {
            div.page-head {
                h1 { (service.name) }
                @if !service.description.is_empty() { p.muted { (service.description) } }
                p { a href={ "/dash/services/" (service.id) "/journeys" } { "User journeys and funnels →" } }
            }
            (variations_section(&s.db, &service, here, None).await?)
            div.grid2 {
                (params_section(&s.db, &service, here, None).await?)
                (keys_section(&s.db, &service, here, None, None).await?)
            }
            (quickstart(&s.public_url))
            (super::tokens::activity_section(&s.db, db::AuditScope::Service(service.id), "Agent activity", 20).await?)
        },
    ))
}

async fn variations_section(
    db: &Db,
    service: &Service,
    here: Level,
    error: Option<&str>,
) -> WebResult<Markup> {
    let variations = db::list_variation_summaries(db, service.id).await?;
    Ok(html! {
        section.card #variations {
            h2 { "Variations" }
            @if variations.is_empty() {
                (ui::empty("No variations yet. A variation is one A/B test: a key your app asks for, and the variants it can get."))
            } @else {
                table.list {
                    thead { tr { th { "Variation" } th { "Key" } th { "Status" } th.num { "Variants" } th.num { "Exposed units" } th.num { "Converted units" } } }
                    tbody {
                        @for v in &variations {
                            tr {
                                td { a href={ "/dash/variations/" (v.id) } { (v.name) } }
                                td { code { (v.key) } }
                                td { (ui::status_badge(&v.status)) }
                                td.num { (v.variant_count) }
                                td.num { (ui::fmt_int(v.exposed_units)) }
                                td.num { (ui::fmt_int(v.converted_units)) }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Edit {
                form.create hx-post={ "/dash/services/" (service.id) "/variations" } hx-target="closest section" hx-swap="outerHTML" {
                    (ui::error_box(error))
                    div.row {
                        input name="name" placeholder="Variation name, e.g. Hero headline" required maxlength="100";
                        input name="slug" placeholder="key (optional)" pattern="[a-z0-9][a-z0-9_\\-]*";
                        input.grow name="description" placeholder="Hypothesis (optional)";
                        button.primary type="submit" { "Create variation" }
                    }
                }
            }
        }
    })
}

pub async fn create_variation(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<NameForm>,
) -> WebResult<Response> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let error = match form.validate() {
        Err(e) => e.to_owned(),
        Ok((name, key)) => {
            match db::create_variation(&s.db, id, &key, &name, form.description.trim()).await {
                Ok(new_id) => {
                    return Ok(
                        [("HX-Redirect", format!("/dash/variations/{new_id}"))].into_response()
                    );
                }
                Err(e) => conflict_message(e, "variation")?,
            }
        }
    };
    Ok(variations_section(&s.db, &service, here, Some(&error))
        .await?
        .into_response())
}

// ---------------------------------------------------------------------------
// Context parameters

async fn params_section(
    db: &Db,
    service: &Service,
    here: Level,
    error: Option<&str>,
) -> WebResult<Markup> {
    let params = db::list_context_params(db, service.id).await?;
    Ok(html! {
        section.card #params {
            h2 { "Context parameters" }
            p.muted.small {
                "Attributes your app sends with each resolve call. They power targeting and overrides; "
                code { "unitId" } " is always available."
            }
            @if params.is_empty() {
                (ui::empty("No parameters declared."))
            } @else {
                table.list {
                    thead { tr { th { "Key" } th { "Type" } th { "Description" } th {} } }
                    tbody {
                        @for p in &params {
                            tr {
                                td { code { (p.key) } }
                                td { (p.kind) }
                                td.muted { (p.description) }
                                td.actions {
                                    @if here >= Level::Maintain {
                                        (delete_button(&format!("/dash/services/{}/params/{}", service.id, p.id), &format!("Remove parameter “{}”?", p.key)))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Maintain {
                form.create hx-post={ "/dash/services/" (service.id) "/params" } hx-target="closest section" hx-swap="outerHTML" {
                    (ui::error_box(error))
                    div.row {
                        input name="key" placeholder="key, e.g. country" required maxlength="64";
                        select name="kind" { option value="string" { "string" } option value="number" { "number" } option value="boolean" { "boolean" } }
                        input.grow name="description" placeholder="Description (optional)";
                        button.primary type="submit" { "Add" }
                    }
                }
            }
        }
    })
}

#[derive(Deserialize)]
pub struct ParamForm {
    key: String,
    kind: String,
    #[serde(default)]
    description: String,
}

pub async fn create_param(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<ParamForm>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let key = form.key.trim();
    let error = if !db::valid_attribute(key) || key == crate::engine::UNIT_ID_ATTRIBUTE {
        Some("Key may contain letters, digits, _ . and -, and cannot be unitId.".to_owned())
    } else if !["string", "number", "boolean"].contains(&form.kind.as_str()) {
        Some("Unknown type.".to_owned())
    } else {
        match db::create_context_param(&s.db, id, key, &form.kind, form.description.trim()).await {
            Ok(()) => None,
            Err(e) => Some(conflict_message(e, "parameter")?),
        }
    };
    params_section(&s.db, &service, here, error.as_deref()).await
}

pub async fn delete_param(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path((id, param_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    db::delete_context_param(&s.db, id, param_id).await?;
    params_section(&s.db, &service, here, None).await
}

// ---------------------------------------------------------------------------
// API keys

async fn keys_section(
    db: &Db,
    service: &Service,
    here: Level,
    error: Option<&str>,
    new_key: Option<&str>,
) -> WebResult<Markup> {
    let keys = db::list_api_keys(db, service.id).await?;
    Ok(html! {
        section.card #keys {
            h2 { "API keys" }
            p.muted.small { "Apps send a key as " code { "Authorization: Bearer …" } " when resolving variants and tracking events." }
            @if let Some(k) = new_key {
                div.new-key {
                    strong { "New key. Copy it now; it is not shown again:" }
                    input readonly value=(k) onclick="this.select()";
                }
            }
            @if keys.is_empty() {
                (ui::empty("No keys yet."))
            } @else {
                table.list {
                    thead { tr { th { "Name" } th { "Key" } th { "Last used" } th {} } }
                    tbody {
                        @for k in &keys {
                            tr class=[k.revoked_at.map(|_| "revoked")] {
                                td { (k.name) div.muted.small { "created " (ui::fmt_time(k.created_at)) } }
                                td { code { (k.prefix) "…" } }
                                td.muted.small { (k.last_used_at.map(ui::fmt_time).unwrap_or_else(|| "never".into())) }
                                td.actions {
                                    @if k.revoked_at.is_some() {
                                        span.muted.small { "revoked" }
                                    } @else if here >= Level::Maintain {
                                        button.link.danger hx-delete={ "/dash/services/" (service.id) "/keys/" (k.id) }
                                            hx-confirm={ "Revoke key “" (k.name) "”? Apps using it stop working immediately." }
                                            hx-target="closest section" hx-swap="outerHTML" { "Revoke" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Maintain {
                form.create hx-post={ "/dash/services/" (service.id) "/keys" } hx-target="closest section" hx-swap="outerHTML" {
                    (ui::error_box(error))
                    div.row {
                        input.grow name="name" placeholder="Key name, e.g. production web" required maxlength="100";
                        button.primary type="submit" { "Create key" }
                    }
                }
            }
        }
    })
}

#[derive(Deserialize)]
pub struct KeyForm {
    name: String,
}

pub async fn create_key(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<KeyForm>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let name = form.name.trim();
    if name.is_empty() {
        return keys_section(&s.db, &service, here, Some("Give the key a name."), None).await;
    }
    let key = db::create_api_key(&s.db, id, name, None).await?;
    keys_section(&s.db, &service, here, None, Some(&key)).await
}

pub async fn revoke_key(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path((id, key_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    db::revoke_api_key(&s.db, id, key_id).await?;
    keys_section(&s.db, &service, here, None, None).await
}

fn quickstart(public_url: &str) -> Markup {
    let code = format!(
        r#"import {{ VariantClient }} from "@vpegado/variant-client";

const variant = new VariantClient({{
  baseUrl: "{public_url}",
  apiKey: process.env.VARIANT_API_KEY!,
}});

// 1. Ask which variant to show (records an impression).
const hero = await variant.getVariant("hero-headline", {{
  unitId: user.id,
  attributes: {{ country: "SE", plan: "free" }},
}});
render(hero.variant === "treatment" ? <NewHero /> : <OldHero />);

// 2. Report a conversion later on.
variant.track({{ unitId: user.id, goal: "signup" }});"#
    );
    html! {
        section.card #quickstart {
            h2 { "Quickstart" }
            p.muted.small { "Install the TypeScript client from " code { "clients/typescript" } " and call the API with one of the keys above." }
            (ui::code_block(&code, Lang::TypeScript))
        }
    }
}
