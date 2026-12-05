//! A service's user journeys: the overview, funnels, the catalog and settings.
//!
//! Every number shown comes through `funnels`, which hides counts drawn from
//! fewer sessions than the service's minimum group size.

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::auth::CurrentUser;
use super::authz::Here;
use super::chart::{self, Series};
use super::hierarchy::service_crumbs;
use super::ui::{self, Crumb};
use super::{OrNotFound, WebResult};
use crate::AppState;
use crate::access::Level;
use crate::db::{self, Db, Service};
use crate::funnels::{self, Breakdown, Funnel, FunnelResult, FunnelSpec, Group, Overview, Window};
use crate::journeys::{self, JourneySettings, Kind};

const DAY_CHOICES: [i64; 4] = [7, 14, 30, 90];

#[derive(Deserialize, Default)]
pub struct ViewQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    by: Option<String>,
}

impl ViewQuery {
    fn window(&self) -> Window {
        Window::last_days(self.days.unwrap_or(funnels::DEFAULT_DAYS))
    }
}

fn hidden(k: i64) -> Markup {
    html! { span.hidden-count title={ "Fewer than " (k) " sessions: hidden" } { "<" (k) } }
}

fn count(n: Option<i64>, k: i64) -> Markup {
    html! {
        @match n {
            Some(n) => (ui::fmt_int(n)),
            None => (hidden(k)),
        }
    }
}

fn duration(ms: Option<i64>) -> String {
    match ms {
        None => "–".into(),
        Some(ms) if ms < 60_000 => format!("{} s", ms / 1000),
        Some(ms) if ms < 3_600_000 => format!("{:.1} min", ms as f64 / 60_000.0),
        Some(ms) => format!("{:.1} h", ms as f64 / 3_600_000.0),
    }
}

fn days_select(days: i64) -> Markup {
    html! {
        label {
            "Last "
            select name="days" {
                @for d in DAY_CHOICES { option value=(d) selected[d == days] { (d) " days" } }
            }
        }
    }
}

async fn crumbs(db: &Db, service: &Service) -> WebResult<Vec<Crumb>> {
    let mut crumbs = service_crumbs(db, service).await?;
    crumbs.push(Crumb::link(
        "Journeys",
        format!("/dash/services/{}/journeys", service.id),
    ));
    Ok(crumbs)
}

// ---------------------------------------------------------------------------
// Overview

pub async fn page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Query(q): Query<ViewQuery>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let settings = journeys::load_settings(&s.db, id).await?;
    let window = q.window();
    let overview = funnels::overview(&s.db, id, settings, window).await?;
    let mut crumbs = crumbs(&s.db, &service).await?;
    crumbs.pop();
    crumbs.push(Crumb::here("Journeys"));
    let by = q.by.as_deref().unwrap_or_default();
    Ok(ui::page(
        &format!("Journeys · {}", service.name),
        Some(&user.email),
        &crumbs,
        html! {
            div.page-head {
                h1 { "User journeys" }
                p.muted {
                    "What people do in " (service.name) ", in aggregate. Sessions have no identity; counts from fewer than "
                    (settings.min_group) " sessions are hidden."
                }
            }
            form.inline-filters method="get" {
                (days_select(window.days))
                @if !by.is_empty() { input type="hidden" name="by" value=(by); }
                button type="submit" { "Show" }
            }
            (overview_section(&overview))
            (funnels_section(&s.db, &service, here, by, None).await?)
            div.grid2 {
                (catalog_section(&s.db, &service).await?)
                (settings_section(&s.db, &service, here, None, false).await?)
            }
        },
    ))
}

fn overview_section(o: &Overview) -> Markup {
    let k = o.min_group;
    let outcome_series: Vec<Series> = o
        .outcomes
        .iter()
        .take(8)
        .enumerate()
        .map(|(i, row)| Series {
            label: row.name.clone(),
            slot: i + 1,
            values: row.daily_success_rate.clone(),
            exposed: vec![0; row.daily_success_rate.len()],
        })
        .collect();
    let has_rates = outcome_series
        .iter()
        .any(|s| s.values.iter().any(Option::is_some));
    html! {
        section.card #overview {
            h2 { "Overview" }
            @if o.sessions.is_none() {
                (ui::empty(&format!(
                    "Fewer than {k} sessions in the last {} days. Send journeys from your app (see the README's User journeys section); the overview fills in once there are enough.",
                    o.days
                )))
            } @else {
                div.tiles {
                    div.tile { span.tile-label { "Sessions" } span.tile-value { (count(o.sessions, k)) } }
                    div.tile { span.tile-label { "Outcomes tracked" } span.tile-value { (o.outcomes.len()) } }
                    div.tile { span.tile-label { "Landing routes" } span.tile-value { (o.landing_routes.len()) } }
                }
                (chart::count_chart("Sessions per day", &o.day_labels, &o.sessions_per_day))
                div.grid2 {
                    div {
                        h3 { "Top landing routes" }
                        (ranked_table(&o.landing_routes))
                    }
                    div {
                        h3 { "Top exit routes" }
                        p.muted.small { "The last page sessions saw." }
                        (ranked_table(&o.exit_routes))
                    }
                }
                h3 { "Outcomes" }
                @if o.outcomes.is_empty() {
                    (ui::empty("No outcome has enough events yet."))
                } @else {
                    table.list {
                        thead { tr { th { "Outcome" } th.num { "Success" } th.num { "Error" } th.num { "Abandoned" } th.num { "Success rate" } } }
                        tbody {
                            @for row in &o.outcomes {
                                tr {
                                    td { code { (row.name) } }
                                    td.num { (count(row.success, k)) }
                                    td.num { (count(row.error, k)) }
                                    td.num { (count(row.abandoned, k)) }
                                    td.num { (ui::fmt_pct(row.success_rate, 1)) }
                                }
                            }
                        }
                    }
                    @if has_rates {
                        (chart::rate_chart("Daily success rate", "outcomes", &o.day_labels, &outcome_series))
                    }
                }
                h3 { "Top error codes" }
                @if o.error_codes.is_empty() {
                    (ui::empty("No error code has enough events."))
                } @else {
                    table.list {
                        thead { tr { th { "Outcome" } th { "Code" } th.num { "Events" } } }
                        tbody {
                            @for e in &o.error_codes {
                                tr { td { code { (e.outcome) } } td { code { (e.code) } } td.num { (ui::fmt_int(e.count)) } }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn ranked_table(rows: &[funnels::Ranked]) -> Markup {
    html! {
        @if rows.is_empty() {
            (ui::empty("None with enough sessions."))
        } @else {
            table.list {
                thead { tr { th { "Route" } th.num { "Sessions" } } }
                tbody {
                    @for r in rows { tr { td { code { (r.name) } } td.num { (ui::fmt_int(r.sessions)) } } }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Funnels list and creation

async fn funnels_section(
    db: &Db,
    service: &Service,
    here: Level,
    by: &str,
    error: Option<(&str, &FunnelForm)>,
) -> WebResult<Markup> {
    let list = funnels::list(db, service.id).await?;
    let by_qs = if by.is_empty() {
        String::new()
    } else {
        format!("?by={}", ui::urlencode(by))
    };
    let form = error.map(|(_, f)| f);
    Ok(html! {
        section.card #funnels {
            h2 { "Funnels" }
            @if !by.is_empty() { p.muted.small { "Opening a funnel splits it by " code { (by) } "." } }
            @if list.is_empty() {
                (ui::empty("No funnels yet. A funnel is a few steps people take in order, like landing on a product, clicking buy and a successful purchase."))
            } @else {
                table.list {
                    thead { tr { th { "Funnel" } th { "Key" } th { "Steps" } } }
                    tbody {
                        @for f in &list {
                            tr {
                                td { a href={ "/dash/services/" (service.id) "/funnels/" (f.id) (by_qs) } { (f.spec.name) } }
                                td { code { (f.key) } }
                                td.muted.small { (f.spec.steps.iter().map(funnels::Step::label).collect::<Vec<_>>().join(" → ")) }
                            }
                        }
                    }
                }
            }
            @if here >= Level::Edit {
                details.inline-edit open[error.is_some()] {
                    summary { "New funnel" }
                    form.create.stack hx-post={ "/dash/services/" (service.id) "/funnels" } hx-target="closest section" hx-swap="outerHTML" {
                        (ui::error_box(error.map(|(e, _)| e)))
                        (definition_fields(form.map(|f| f.to_spec_parts())))
                        div.row { button.primary type="submit" { "Create funnel" } }
                    }
                }
            }
        }
    })
}

/// (name, key, description, steps text, ordered, max gap)
type SpecParts = (String, String, String, String, bool, String);

fn definition_fields(parts: Option<SpecParts>) -> Markup {
    let (name, key, description, steps, ordered, gap) = parts.unwrap_or_else(|| {
        (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            true,
            String::new(),
        )
    });
    html! {
        div.row {
            input name="name" placeholder="Funnel name, e.g. Checkout" required maxlength="100" value=(name);
            input name="key" placeholder="key (optional)" pattern="[a-z0-9][a-z0-9_\\-]*" value=(key);
            input.grow name="description" placeholder="Description (optional)" value=(description);
        }
        label {
            "Steps, one per line: a route, " code { "interaction <name>" } " or " code { "outcome <name> [success|error|abandoned]" }
            ", then any " code { "property=value" } " filters"
            textarea.steps name="steps" required placeholder="/\ninteraction buy_click\noutcome purchase success" { (steps) }
        }
        div.row {
            label.inline { input type="checkbox" name="ordered" value="1" checked[ordered]; "Steps in order" }
            label.inline { "Most time between steps " input name="max_gap" type="number" min="1" max="1440" placeholder="minutes" value=(gap) style="width: 7rem"; }
        }
    }
}

#[derive(Deserialize)]
pub struct FunnelForm {
    name: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    description: String,
    steps: String,
    #[serde(default)]
    ordered: Option<String>,
    #[serde(default)]
    max_gap: String,
}

impl FunnelForm {
    fn to_spec_parts(&self) -> SpecParts {
        (
            self.name.clone(),
            self.key.clone(),
            self.description.clone(),
            self.steps.clone(),
            self.ordered.is_some(),
            self.max_gap.clone(),
        )
    }

    /// The key and definition, checked against the catalog.
    async fn validate(
        &self,
        db: &Db,
        service_id: i64,
    ) -> WebResult<Result<(String, FunnelSpec), String>> {
        let key = if self.key.trim().is_empty() {
            db::slugify(&self.name)
        } else {
            self.key.trim().to_owned()
        };
        if !db::valid_key(&key) {
            return Ok(Err(
                "The key may only contain lowercase letters, digits, - and _.".into(),
            ));
        }
        let steps = match funnels::parse_steps(&self.steps) {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        let max_gap_minutes = match self.max_gap.trim() {
            "" => None,
            m => match m.parse::<i64>() {
                Ok(m) => Some(m),
                Err(_) => {
                    return Ok(Err(
                        "The most time between steps is a number of minutes.".into()
                    ));
                }
            },
        };
        let spec = FunnelSpec {
            name: self.name.trim().to_owned(),
            description: self.description.trim().to_owned(),
            steps,
            ordered: self.ordered.is_some(),
            max_gap_minutes,
        };
        let catalog = journeys::list_catalog(db, service_id).await?;
        Ok(funnels::check(&spec, &catalog).map(|()| (key, spec)))
    }
}

pub async fn create_funnel(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<FunnelForm>,
) -> WebResult<Response> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let error = match form.validate(&s.db, id).await? {
        Err(e) => e,
        Ok((key, spec)) => {
            if funnels::find(&s.db, id, &key).await?.is_some() {
                format!("A funnel with the key “{key}” already exists.")
            } else {
                let new_id = funnels::upsert(&s.db, id, &key, &spec).await?;
                return Ok([(
                    "HX-Redirect",
                    format!("/dash/services/{id}/funnels/{new_id}"),
                )]
                .into_response());
            }
        }
    };
    Ok(
        funnels_section(&s.db, &service, here, "", Some((&error, &form)))
            .await?
            .into_response(),
    )
}

// ---------------------------------------------------------------------------
// One funnel

async fn funnel_of(db: &Db, service_id: i64, funnel_id: i64) -> WebResult<Funnel> {
    funnels::get(db, funnel_id)
        .await?
        .filter(|f| f.service_id == service_id)
        .or_404()
}

pub async fn funnel_page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((id, funnel_id)): Path<(i64, i64)>,
    Query(q): Query<ViewQuery>,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let funnel = funnel_of(&s.db, id, funnel_id).await?;
    let settings = journeys::load_settings(&s.db, id).await?;
    let window = q.window();
    let by_param = q.by.clone().unwrap_or_default();
    let (by, by_error) = match Breakdown::parse(&s.db, id, &by_param).await {
        Ok(by) => (by, None),
        Err(e) => (None, Some(e)),
    };
    let result = funnels::compute(&s.db, &funnel, settings, window, by.as_ref()).await?;
    let mut crumbs = crumbs(&s.db, &service).await?;
    crumbs.push(Crumb::here(&funnel.spec.name));
    let options = breakdown_options(&s.db, id).await?;
    Ok(ui::page(
        &funnel.spec.name,
        Some(&user.email),
        &crumbs,
        html! {
            div.page-head {
                h1 { (funnel.spec.name) " " span.muted.small { code { (funnel.key) } } }
                @if !funnel.spec.description.is_empty() { p.muted { (funnel.spec.description) } }
                p.muted.small {
                    (if funnel.spec.ordered { "Steps in order" } else { "Steps in any order" })
                    @if let Some(m) = funnel.spec.max_gap_minutes { ", at most " (m) " min apart" }
                    ", within one session. Sessions started in the last " (window.days) " days."
                }
            }
            section.card #results {
                div.section-head {
                    h2 { "Results" }
                    form.inline-filters method="get" {
                        (days_select(window.days))
                        label {
                            "Split by "
                            select name="by" {
                                option value="" { "Nothing" }
                                @for (group, opts) in &options {
                                    optgroup label=(group) {
                                        @for (value, label) in opts {
                                            option value=(value) selected[*value == by_param] { (label) }
                                        }
                                    }
                                }
                            }
                        }
                        button type="submit" { "Show" }
                    }
                }
                (ui::error_box(by_error.as_deref()))
                (results(&result, by.as_ref()))
            }
            (definition_section(&service, &funnel, here, None, None))
        },
    ))
}

async fn breakdown_options(
    db: &Db,
    service_id: i64,
) -> WebResult<Vec<(&'static str, Vec<(String, String)>)>> {
    let session: Vec<(String, String)> = funnels::FIELDS
        .iter()
        .map(|(k, label, _)| ((*k).to_owned(), (*label).to_owned()))
        .collect();
    let attrs: Vec<(String, String)> = db::list_context_params(db, service_id)
        .await?
        .into_iter()
        .filter(|p| p.journeys)
        .map(|p| (format!("attr:{}", p.key), p.key))
        .collect();
    let variations: Vec<(String, String)> = db::list_variation_summaries(db, service_id)
        .await?
        .into_iter()
        .filter(|v| v.status != "draft")
        .map(|v| (format!("variation:{}", v.key), v.name))
        .collect();
    let mut out = vec![("Session", session)];
    if !attrs.is_empty() {
        out.push(("Context attribute", attrs));
    }
    if !variations.is_empty() {
        out.push(("Variant of", variations));
    }
    Ok(out)
}

fn results(r: &FunnelResult, by: Option<&Breakdown>) -> Markup {
    let k = r.min_group;
    let last = r.total.steps.last();
    html! {
        div.tiles {
            div.tile { span.tile-label { "Sessions" } span.tile-value { (count(r.sessions, k)) } }
            div.tile { span.tile-label { "Started the funnel" } span.tile-value { (count(r.total.steps[0].sessions, k)) } }
            div.tile { span.tile-label { "Finished it" } span.tile-value { (count(last.and_then(|s| s.sessions), k)) } }
            div.tile { span.tile-label { "Conversion" } span.tile-value { (ui::fmt_pct(last.and_then(|s| s.from_start), 1)) } }
        }
        table.list.funnel {
            thead { tr { th { "Step" } th {} th.num { "Sessions" } th.num { "Of start" } th.num { "Of previous" } th.num { "Median to next" } } }
            tbody {
                @for (i, step) in r.total.steps.iter().enumerate() {
                    tr {
                        td { (i + 1) ". " code { (r.steps[i]) } }
                        td.step {
                            div.funnel-bar { span style={ "width: " (format!("{:.1}", step.from_start.unwrap_or(0.0) * 100.0)) "%" } {} }
                        }
                        td.num { (count(step.sessions, k)) }
                        td.num { (ui::fmt_pct(step.from_start, 1)) }
                        td.num { @if i > 0 { (ui::fmt_pct(step.from_previous, 1)) } }
                        td.num { @if i + 1 < r.steps.len() { (duration(step.median_ms_to_next)) } }
                    }
                }
            }
        }
        @if let Some(by) = by {
            h3 { "By " (by.title()) }
            (groups_table(r, by))
        }
    }
}

fn groups_table(r: &FunnelResult, by: &Breakdown) -> Markup {
    let k = r.min_group;
    let variation = matches!(by, Breakdown::Variation { .. });
    html! {
        @if r.groups.is_empty() {
            (ui::empty("No group has enough sessions to show."))
        } @else {
            table.list.stats {
                thead {
                    tr {
                        th { (by.title()) }
                        th.num { "Started" }
                        @for (i, step) in r.steps.iter().enumerate().skip(1) {
                            th.num title=(step) { "Step " (i + 1) }
                        }
                        @if variation { th.num { "Uplift" } th { "Significance" } }
                    }
                }
                tbody {
                    @for g in &r.groups { (group_row(g, k, variation)) }
                }
            }
            p.muted.small {
                "Step columns are the share of the group's sessions that started the funnel."
                @if r.merged_groups > 0 {
                    " " (r.merged_groups) " smaller groups are merged into Other"
                    @if !r.groups.iter().any(|g| g.label == "Other") { " (too small to show)" }
                    "."
                }
                @if variation {
                    " Uplift and significance compare finishing the funnel against control, among sessions that started it; sessions are counted, not units."
                }
            }
        }
    }
}

fn group_row(g: &Group, k: i64, variation: bool) -> Markup {
    html! {
        tr {
            td { @if g.control { (g.label) " " span.tag { "control" } } @else { (g.label) } }
            td.num { (count(g.steps[0].sessions, k)) }
            @for step in g.steps.iter().skip(1) {
                td.num {
                    @match (step.sessions, step.from_start) {
                        (Some(_), rate) => (ui::fmt_pct(rate, 1)),
                        (None, _) => (hidden(k)),
                    }
                }
            }
            @if variation {
                @match &g.versus_control {
                    Some(v) => {
                        td.num { (ui::fmt_signed_pct(v.uplift)) }
                        td {
                            @if v.significant { span.sig.yes { "✓ significant" } } @else { span.sig.no { "○ not yet" } }
                            " " span.muted.small { "p = " (format!("{:.3}", v.p_value)) }
                        }
                    }
                    None => { td.num { "–" } td.muted.small { @if !g.control { "not enough sessions" } } }
                }
            }
        }
    }
}

fn definition_section(
    service: &Service,
    funnel: &Funnel,
    here: Level,
    error: Option<&str>,
    form: Option<&FunnelForm>,
) -> Markup {
    let parts = form.map(FunnelForm::to_spec_parts).unwrap_or_else(|| {
        (
            funnel.spec.name.clone(),
            funnel.key.clone(),
            funnel.spec.description.clone(),
            funnels::format_steps(&funnel.spec.steps),
            funnel.spec.ordered,
            funnel
                .spec
                .max_gap_minutes
                .map(|m| m.to_string())
                .unwrap_or_default(),
        )
    });
    let url = format!("/dash/services/{}/funnels/{}", service.id, funnel.id);
    html! {
        section.card #definition {
            h2 { "Definition" }
            pre { code { (funnels::format_steps(&funnel.spec.steps)) } }
            @if here >= Level::Edit {
                details.inline-edit open[error.is_some()] {
                    summary { "Edit funnel" }
                    form.create.stack hx-post=(url) hx-target="closest section" hx-swap="outerHTML" {
                        (ui::error_box(error))
                        (definition_fields(Some(parts)))
                        div.row { button.primary type="submit" { "Save funnel" } }
                    }
                }
                div.danger-zone {
                    button.link.danger hx-delete=(url) hx-confirm={ "Delete the funnel “" (funnel.spec.name) "”? No journey data is deleted." } { "Delete funnel" }
                }
            }
        }
    }
}

pub async fn update_funnel(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path((id, funnel_id)): Path<(i64, i64)>,
    Form(form): Form<FunnelForm>,
) -> WebResult<Response> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    let funnel = funnel_of(&s.db, id, funnel_id).await?;
    let error = match form.validate(&s.db, id).await? {
        Err(e) => e,
        Ok((key, spec)) => match funnels::find(&s.db, id, &key).await? {
            Some(other) if other.id != funnel.id => {
                format!("Another funnel has the key “{key}”.")
            }
            _ => {
                // A new key renames the funnel in place.
                if key != funnel.key {
                    sqlx::query("UPDATE funnels SET key = ?2 WHERE id = ?1")
                        .bind(funnel.id)
                        .bind(&key)
                        .execute(&s.db)
                        .await?;
                }
                funnels::upsert(&s.db, id, &key, &spec).await?;
                return Ok([(
                    "HX-Redirect",
                    format!("/dash/services/{id}/funnels/{funnel_id}"),
                )]
                .into_response());
            }
        },
    };
    Ok(definition_section(&service, &funnel, here, Some(&error), Some(&form)).into_response())
}

pub async fn delete_funnel(
    State(s): State<AppState>,
    Path((id, funnel_id)): Path<(i64, i64)>,
) -> WebResult<Response> {
    let funnel = funnel_of(&s.db, id, funnel_id).await?;
    funnels::delete(&s.db, funnel.id).await?;
    Ok([("HX-Redirect", format!("/dash/services/{id}/journeys"))].into_response())
}

// ---------------------------------------------------------------------------
// Catalog (read-only here: apps and agents declare it) and settings

async fn catalog_section(db: &Db, service: &Service) -> WebResult<Markup> {
    let catalog = journeys::list_catalog(db, service.id).await?;
    let rejections = journeys::rejection_counts(db, service.id, 7).await?;
    Ok(html! {
        section.card #catalog {
            h2 { "Catalog" }
            p.muted.small {
                "The routes, interactions and outcomes apps send. Declare them with the management API, an agent ("
                code { "declare_journey_events" } ") or "
                code { "variant-types" } "; names apps send without a declaration show as undeclared."
            }
            @if catalog.is_empty() {
                (ui::empty("Nothing yet."))
            } @else {
                table.list {
                    thead { tr { th { "Kind" } th { "Name" } th { "Properties" } th {} } }
                    tbody {
                        @for e in &catalog {
                            tr {
                                td { (e.spec.kind.as_str()) }
                                td {
                                    code { (e.spec.name) }
                                    @if !e.spec.description.is_empty() { br; span.muted.small { (e.spec.description) } }
                                }
                                td.small {
                                    (e.spec.properties.keys().cloned().collect::<Vec<_>>().join(", "))
                                    @if e.spec.kind == Kind::Outcome && !e.spec.codes.is_empty() {
                                        @if !e.spec.properties.is_empty() { br; }
                                        span.muted { "codes: " (e.spec.codes.join(", ")) }
                                    }
                                }
                                td { @if !e.declared { span.tag { "undeclared" } } }
                            }
                        }
                    }
                }
            }
            @if !rejections.is_empty() {
                h3 { "Dropped in the last 7 days" }
                p.muted.small { "Values the server refused to store, mostly because they looked like personal data." }
                table.list {
                    thead { tr { th { "Reason" } th.num { "Values" } } }
                    tbody {
                        @for (reason, n) in &rejections { tr { td { (reason) } td.num { (ui::fmt_int(*n)) } } }
                    }
                }
            }
        }
    })
}

async fn settings_section(
    db: &Db,
    service: &Service,
    here: Level,
    error: Option<&str>,
    saved: bool,
) -> WebResult<Markup> {
    let settings = journeys::load_settings(db, service.id).await?;
    let params = db::list_context_params(db, service.id).await?;
    let can = here >= Level::Maintain;
    Ok(html! {
        section.card #journey-settings {
            h2 { "Settings" }
            form.stack hx-post={ "/dash/services/" (service.id) "/journeys/settings" } hx-target="closest section" hx-swap="outerHTML" {
                (ui::error_box(error))
                @if saved { p.notice role="status" { "Saved. Apps pick the change up within a few seconds." } }
                fieldset disabled[!can] style="border: 0; padding: 0; margin: 0; display: contents" {
                    label {
                        "Minimum group size"
                        input type="number" name="min_group" min=(journeys::LOWEST_MIN_GROUP) max="1000" value=(settings.min_group) style="width: 7rem";
                        span.small { "Counts drawn from fewer sessions are hidden everywhere, here and in the APIs." }
                    }
                    label.inline {
                        input type="checkbox" name="utm_extended" value="1" checked[settings.utm_extended];
                        "Keep " code { "utm_term" } " and " code { "utm_content" }
                    }
                    p.muted.small { "Off by default: they often carry search terms people typed." }
                    @if !params.is_empty() {
                        div {
                            span.small { "Context parameters kept on sessions, for breakdowns. Only pick ones that can't identify anyone, like a plan or tier." }
                            @for p in &params {
                                label.inline {
                                    input type="checkbox" name="attributes" value=(p.key) checked[p.journeys];
                                    code { (p.key) } span.muted.small { (p.kind) }
                                }
                            }
                        }
                    }
                    @if can { div.row { button.primary type="submit" { "Save settings" } } }
                }
            }
        }
    })
}

pub async fn save_settings(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> WebResult<Markup> {
    let service = db::get_service(&s.db, id).await?.or_404()?;
    // Repeated `attributes` fields: parse the form by hand.
    let mut min_group = None;
    let mut utm_extended = false;
    let mut attributes = Vec::new();
    for (k, v) in form_urlencoded::parse(&body) {
        match &*k {
            "min_group" => min_group = v.trim().parse::<i64>().ok(),
            "utm_extended" => utm_extended = true,
            "attributes" => attributes.push(v.into_owned()),
            _ => {}
        }
    }
    let Some(min_group) = min_group.filter(|k| (journeys::LOWEST_MIN_GROUP..=1000).contains(k))
    else {
        let msg = format!(
            "The minimum group size is {}–1000 sessions.",
            journeys::LOWEST_MIN_GROUP
        );
        return settings_section(&s.db, &service, here, Some(&msg), false).await;
    };
    let params = db::list_context_params(&s.db, id).await?;
    attributes.retain(|a| params.iter().any(|p| &p.key == a));
    journeys::save_settings(
        &s.db,
        id,
        JourneySettings {
            min_group,
            utm_extended,
        },
    )
    .await?;
    journeys::set_journey_attributes(&s.db, id, &attributes).await?;
    settings_section(&s.db, &service, here, None, true).await
}
