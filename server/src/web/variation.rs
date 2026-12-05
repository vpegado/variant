//! The variation page: status, variants, targeting, overrides and results.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use maud::{Markup, PreEscaped, html};
use serde::Deserialize;
use serde_json::Value;

use super::auth::CurrentUser;
use super::authz::Here;
use super::chart::{self, Series};
use super::hierarchy::service_crumbs;
use super::ui::{self, Crumb, Lang};
use super::{OrNotFound, WebError, WebResult, conflict_message};
use crate::AppState;
use crate::access::Level;
use crate::db::{self, Db, Variation};
use crate::engine::{self, Condition, Op, Status};
use crate::schema::{self, Field, FieldType};
use crate::stats::{self, Counts};

const ALPHA: f64 = 0.05;
const MAX_SLOTS: usize = 8;

async fn load(db: &Db, id: i64) -> WebResult<Variation> {
    db::get_variation(db, id).await?.or_404()
}

/// What the signed-in user may do with this variation.
#[derive(Clone, Copy)]
struct Can {
    /// Edit it: editor for drafts, maintainer once it has run.
    edit: bool,
    /// Start, pause, complete, reopen and reset it: maintainer.
    launch: bool,
}

impl Can {
    fn new(here: Level, v: &Variation) -> Self {
        Self {
            edit: here >= Level::to_edit(&v.status),
            launch: here >= Level::Maintain,
        }
    }
}

pub async fn page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let can = Can::new(here, &v);
    let service = db::get_service(&s.db, v.service_id).await?.or_404()?;
    let mut crumbs = service_crumbs(&s.db, &service).await?;
    crumbs.push(Crumb::here(&v.name));
    Ok(ui::page(
        &v.name,
        Some(&user.email),
        &crumbs,
        html! {
            (head_section(&s.db, &v, can, None).await?)
            (stats_section(&s.db, &v, can, None).await?)
            @if !can.edit {
                p.notice.small {
                    @if v.status == "draft" { "You can view this variation. Editing it needs the editor role in its team." }
                    @else { "You can view this variation. Once an experiment has run, changing it needs the maintainer role in its team." }
                }
            }
            // Disabled for those who may not edit: values stay readable, nothing can be changed.
            fieldset.plain disabled[!can.edit] {
                (variants_section(&s.db, &v, None).await?)
                div.grid2 {
                    (targeting_section(&s.db, &v, None).await?)
                    (overrides_section(&s.db, &v, None).await?)
                }
            }
            (integration(&v, &s.public_url))
            (super::tokens::activity_section(&s.db, db::AuditScope::Variation(v.id), "Agent activity", 20).await?)
        },
    ))
}

// ---------------------------------------------------------------------------
// Header: details and status

async fn head_section(db: &Db, v: &Variation, can: Can, error: Option<&str>) -> WebResult<Markup> {
    let variants = db::list_variants(db, v.id).await?;
    let status = v.status();
    let winner = v
        .winner_variant_id
        .and_then(|w| variants.iter().find(|x| x.id == w));
    Ok(html! {
        section.page-head #variation-head {
            div.title-row {
                h1 { (v.name) }
                (ui::status_badge(status.as_str()))
                code.key title="Variation key used by apps" { (v.key) }
            }
            @if !v.description.is_empty() { p.muted { (v.description) } }
            p.muted.small {
                "Created " (ui::fmt_time(v.created_at))
                @if let Some(t) = v.started_at { " · started " (ui::fmt_time(t)) }
                @if let Some(t) = v.ended_at { " · ended " (ui::fmt_time(t)) }
                @if let Some(w) = winner { " · winner " strong { (w.key) } " is served to everyone" }
                @if !v.primary_goal.is_empty() { " · primary goal " code { (v.primary_goal) } }
                @if let Some(token) = &v.created_by {
                    " " span.tag.agent title="Created through the management API or MCP with this access token" { "created by " (token) }
                }
            }
            (ui::error_box(error))
            @if can.edit || can.launch {
            form.status-controls hx-post={ "/dash/variations/" (v.id) "/status" } hx-target="#variation-head" hx-swap="outerHTML" {
                @if can.launch { @match status {
                    Status::Draft => { button.primary name="status" value="running" { "Start experiment" } }
                    Status::Running => {
                        button name="status" value="paused" { "Pause" }
                        (complete_controls(&variants))
                    }
                    Status::Paused => {
                        button.primary name="status" value="running" { "Resume" }
                        (complete_controls(&variants))
                    }
                    Status::Completed => { button name="status" value="running" { "Reopen" } }
                } }
                @if can.edit {
                details.inline-edit {
                    summary { "Edit details" }
                    div.stack {
                        label { "Name" input name="name" value=(v.name) maxlength="100"; }
                        label { "Description" textarea name="description" rows="2" { (v.description) } }
                        label { "Primary goal" input name="primary_goal" value=(v.primary_goal) maxlength="100" placeholder="e.g. purchase"; }
                        button name="status" value="details" { "Save details" }
                    }
                }
                button.link.danger type="button" hx-delete={ "/dash/variations/" (v.id) }
                    hx-confirm={ "Delete variation “" (v.name) "” and all its data? Apps asking for “" (v.key) "” will get no variant." } { "Delete" }
                }
            }
            }
        }
    })
}

fn complete_controls(variants: &[db::Variant]) -> Markup {
    html! {
        span.complete {
            select name="winner" aria-label="Winner" {
                @for x in variants { option value=(x.id) selected[x.is_control] { (x.key) } }
            }
            button name="status" value="completed" { "Complete with winner" }
        }
    }
}

#[derive(Deserialize)]
pub struct StatusForm {
    status: String,
    winner: Option<i64>,
    name: Option<String>,
    description: Option<String>,
    primary_goal: Option<String>,
}

pub async fn set_status(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Form(form): Form<StatusForm>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    // The route needs the right to edit; changing the status needs a maintainer.
    if form.status != "details" && here < Level::Maintain {
        return Err(WebError::Forbidden(format!(
            "Starting, pausing, completing and reopening experiments needs the maintainer role in the team, and you are {} {}.",
            if here == Level::Edit { "an" } else { "a" },
            here.role_name()
        )));
    }
    let variants = db::list_variants(&s.db, id).await?;
    let start_problem = crate::manage::start_problem(&v.schema(), &variants);
    let error: Option<String> = if form.status == "details" {
        let name = form.name.as_deref().unwrap_or_default().trim();
        if name.is_empty() {
            Some("Name is required.".into())
        } else {
            db::update_variation_details(
                &s.db,
                id,
                name,
                form.description.as_deref().unwrap_or_default().trim(),
                form.primary_goal.as_deref().unwrap_or_default().trim(),
            )
            .await?;
            None
        }
    } else {
        match Status::parse(&form.status) {
            None => Some("Unknown status.".into()),
            Some(Status::Running) if start_problem.is_some() => {
                start_problem.map(|p| format!("Cannot start yet: {p}."))
            }
            Some(Status::Completed)
                if !form
                    .winner
                    .is_some_and(|w| variants.iter().any(|x| x.id == w)) =>
            {
                Some("Pick the winning variant.".into())
            }
            Some(status) => {
                let winner = if status == Status::Completed {
                    form.winner
                } else {
                    None
                };
                db::set_variation_status(&s.db, id, status, winner).await?;
                None
            }
        }
    };
    if error.is_some() {
        return head_section(&s.db, &v, Can::new(here, &v), error.as_deref()).await;
    }
    // The status decides whether payloads are locked: refresh those sections too.
    let v = load(&s.db, id).await?;
    Ok(html! {
        (head_section(&s.db, &v, Can::new(here, &v), None).await?)
        (oob(variants_section(&s.db, &v, None).await?))
    })
}

pub async fn delete(State(s): State<AppState>, Path(id): Path<i64>) -> WebResult<Response> {
    let v = load(&s.db, id).await?;
    db::delete_variation(&s.db, v.service_id, id).await?;
    Ok([("HX-Redirect", format!("/dash/services/{}", v.service_id))].into_response())
}

// ---------------------------------------------------------------------------
// Results

#[derive(Deserialize)]
pub struct StatsQuery {
    goal: Option<String>,
}

pub async fn stats(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
    Query(q): Query<StatsQuery>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let goal = q.goal.as_deref().filter(|g| !g.is_empty());
    stats_section(&s.db, &v, Can::new(here, &v), goal).await
}

pub async fn reset(
    State(s): State<AppState>,
    Extension(Here(here)): Extension<Here>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    db::reset_variation_data(&s.db, id).await?;
    stats_section(&s.db, &v, Can::new(here, &v), None).await
}

fn slot(position: usize) -> usize {
    position % MAX_SLOTS + 1
}

async fn stats_section(db: &Db, v: &Variation, can: Can, goal: Option<&str>) -> WebResult<Markup> {
    let variants = db::list_variants(db, v.id).await?;
    let counts: BTreeMap<i64, Counts> = db::variant_counts(db, v.id, goal)
        .await?
        .into_iter()
        .collect();
    let goals = db::goals(db, v.id).await?;
    let get = |id: i64| counts.get(&id).cloned().unwrap_or_default();
    let control = variants.iter().find(|x| x.is_control).map(|x| get(x.id));

    let total = counts.values().fold(Counts::default(), |mut acc, c| {
        acc.impressions += c.impressions;
        acc.exposed_units += c.exposed_units;
        acc.conversions += c.conversions;
        acc.converted_units += c.converted_units;
        acc.value_sum += c.value_sum;
        acc
    });
    let total_weight: i64 = variants.iter().map(|x| x.weight).sum();
    let show_value = counts.values().any(|c| c.value_sum != 0.0);

    // Chart: cumulative rate per variant per day.
    let daily = db::daily_counts(db, v.id, goal).await?;
    let days: Vec<String> = {
        let mut d: Vec<String> = daily.iter().map(|r| r.day.clone()).collect();
        d.dedup();
        d
    };
    let series: Vec<Series> = variants
        .iter()
        .enumerate()
        .map(|(pos, x)| {
            let (mut exposed, mut converted) = (0i64, 0i64);
            let mut values = Vec::with_capacity(days.len());
            let mut exposed_by_day = Vec::with_capacity(days.len());
            for day in &days {
                if let Some(r) = daily.iter().find(|r| &r.day == day && r.variant_id == x.id) {
                    exposed += r.new_exposed;
                    converted += r.new_converted;
                }
                values.push((exposed > 0).then(|| converted as f64 / exposed as f64));
                exposed_by_day.push(exposed);
            }
            Series {
                label: x.key.clone(),
                slot: slot(pos),
                values,
                exposed: exposed_by_day,
            }
        })
        .collect();

    let goal_qs = goal
        .map(|g| format!("?goal={}", ui::urlencode(g)))
        .unwrap_or_default();
    Ok(html! {
        section.card #stats hx-get={ "/dash/variations/" (v.id) "/stats" (goal_qs) } hx-trigger="every 10s" hx-swap="outerHTML" {
            div.section-head {
                h2 { "Results" }
                form.goal hx-get={ "/dash/variations/" (v.id) "/stats" } hx-trigger="change" hx-target="#stats" hx-swap="outerHTML" {
                    label {
                        "Goal "
                        select name="goal" {
                            option value="" { "All goals" }
                            @for g in &goals { option value=(g) selected[Some(g.as_str()) == goal] { (g) } }
                        }
                    }
                }
                span.muted.small.live { "Live · refreshes every 10 s" }
            }
            @if v.status() != Status::Running {
                p.notice {
                    @match v.status() {
                        Status::Draft => "This variation is a draft. Apps get the control variant and nothing is counted until you start it.",
                        Status::Paused => "Paused. Apps get the control variant; no new impressions are counted, conversions of already exposed units still are.",
                        _ => "Completed. The winner is served to everyone and no new data is collected.",
                    }
                }
            }
            div.tiles {
                div.tile { span.tile-label { "Impressions" } span.tile-value { (ui::fmt_int(total.impressions)) } }
                div.tile { span.tile-label { "Exposed units" } span.tile-value { (ui::fmt_int(total.exposed_units)) } }
                div.tile { span.tile-label { "Converted units" } span.tile-value { (ui::fmt_int(total.converted_units)) } }
                div.tile { span.tile-label { "Conversion rate" } span.tile-value { (ui::fmt_pct(total.conversion_rate(), 2)) } }
            }
            @if !days.is_empty() {
                (chart::conversion_chart(&days, &series))
            }
            table.list.stats {
                thead {
                    tr {
                        th { "Variant" }
                        th.num { "Split" }
                        th.num { "Impressions" }
                        th.num { "Exposed" }
                        th.num { "Conversions" }
                        th.num { "Converted" }
                        th.num { "Conv. rate" }
                        th.num { "vs control" }
                        th { "Significance" }
                        @if show_value { th.num { "Value / unit" } }
                    }
                }
                tbody {
                    @for (pos, x) in variants.iter().enumerate() {
                        @let c = get(x.id);
                        @let cmp = control.as_ref().filter(|_| !x.is_control).and_then(|ctl| stats::compare(ctl, &c));
                        tr {
                            td {
                                span class={ "key s" (slot(pos)) } {}
                                code { (x.key) }
                                @if x.is_control { " " span.tag { "control" } }
                            }
                            td.num { (ui::fmt_pct((total_weight > 0).then(|| x.weight as f64 / total_weight as f64), 0)) }
                            td.num { (ui::fmt_int(c.impressions)) }
                            td.num { (ui::fmt_int(c.exposed_units)) }
                            td.num { (ui::fmt_int(c.conversions)) }
                            td.num { (ui::fmt_int(c.converted_units)) }
                            td.num { strong { (ui::fmt_pct(c.conversion_rate(), 2)) } }
                            td.num {
                                @if x.is_control { span.muted { "baseline" } }
                                @else if let Some(cmp) = cmp { (ui::fmt_signed_pct(cmp.uplift)) }
                                @else { span.muted { "–" } }
                            }
                            td {
                                @if let Some(cmp) = cmp {
                                    @if cmp.significant(ALPHA) {
                                        span.sig.yes { "✓ significant" } " " span.muted.small { "p = " (format!("{:.3}", cmp.p_value)) }
                                    } @else {
                                        span.sig.no { "○ not yet" } " " span.muted.small { "p = " (format!("{:.3}", cmp.p_value)) }
                                    }
                                }
                            }
                            @if show_value { td.num { (c.value_per_unit().map(|v| format!("{v:.2}")).unwrap_or("–".into())) } }
                        }
                    }
                }
            }
            p.muted.small {
                "Conversion rate = converted units ÷ exposed units. Significance: two-sided two-proportion z-test against control at α = 0.05. "
                "Decide on a sample size up front; stopping as soon as a result turns significant inflates false positives."
            }
            @if v.status() != Status::Draft {
                p.small {
                    a href={ "/dash/services/" (v.service_id) "/journeys?by=" (ui::urlencode(&format!("variation:{}", v.key))) "#funnels" } {
                        "Compare funnels by variant →"
                    }
                }
            }
            @if can.launch {
                div.danger-zone {
                    button.link.danger hx-post={ "/dash/variations/" (v.id) "/reset" } hx-target="#stats" hx-swap="outerHTML"
                        hx-confirm="Delete all impressions, conversions and sticky assignments for this variation?" { "Reset collected data" }
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Variants table
//
// One table edits everything about the variants: rows are variants, columns
// are name, weight and one column per payload field. A field's name, type,
// required flag and default are edited in its column heading; the last
// heading adds a field and the last row adds a variant. A row saves when one
// of its cells changes, a heading when one of its inputs changes. Responses
// re-render the whole table with a morph swap, which keeps focus and any
// value being typed.

const LOCK_NOTE: &str = "Payloads and payload fields are locked while the experiment runs, so results never mix two versions of a variant. Pause the experiment to edit them; names and weights stay editable.";

fn locked(v: &Variation) -> bool {
    v.status() == Status::Running
}

/// Mark a rendered section for an out-of-band swap (replaces the element with the same id).
fn oob(section: Markup) -> Markup {
    PreEscaped(
        section
            .into_string()
            .replacen("<section ", "<section hx-swap-oob=\"true\" ", 1),
    )
}

/// A problem to highlight in the table: which variant, which column (None = whole row).
struct CellError {
    variant_id: i64,
    field: Option<String>,
}

async fn variants_section(db: &Db, v: &Variation, error: Option<&str>) -> WebResult<Markup> {
    variants_table(db, v, error, &[]).await
}

async fn variants_table(
    db: &Db,
    v: &Variation,
    error: Option<&str>,
    cell_errors: &[CellError],
) -> WebResult<Markup> {
    let variants = db::list_variants(db, v.id).await?;
    let schema = v.schema();
    let locked = locked(v);
    let total: i64 = variants.iter().map(|x| x.weight).sum();
    let base = format!("/dash/variations/{}", v.id);
    let has_payloads = variants
        .iter()
        .any(|x| serde_json::from_str::<Value>(&x.payload).is_ok_and(|p| p.is_object()));
    Ok(html! {
        section.card #variants {
            div.section-head {
                h2 { "Variants" }
                span.muted.small {
                    "Rows are variants, columns are payload fields. A cell saves when you leave it."
                }
            }
            (ui::error_box(error))
            @if locked { p.notice.small { (LOCK_NOTE) } }
            div.table-scroll {
                table.variants-table {
                    thead {
                        tr {
                            th.col-variant { "Variant" }
                            th.col-name { "Name" }
                            th.col-weight { "Weight" }
                            @if schema.is_empty() {
                                th.col-field { "Payload (free-form JSON)" }
                            }
                            @for (i, f) in schema.iter().enumerate() {
                                th.col-field title=(f.description) {
                                    div.field-head {
                                        div.field-head-row {
                                            code.field-name { (f.key) }
                                            @if !locked {
                                                span.field-icons {
                                                    button.link.icon type="button" title={ "Edit field " (f.key) } aria-label={ "Edit field " (f.key) }
                                                        onclick={ "document.getElementById('edit-field-" (i) "').showModal()" } { "✎" }
                                                    button.link.danger.icon type="button" title={ "Remove field " (f.key) } aria-label={ "Remove field " (f.key) }
                                                        hx-delete={ (base) "/schema/fields/" (i) } hx-target="#variants" hx-swap="outerMorph"
                                                        hx-confirm={ "Remove field “" (f.key) "” and its values from every variant?" } { "×" }
                                                }
                                            }
                                        }
                                        @if f.required || f.has_default() {
                                            span.field-meta {
                                                @if f.required { "required" }
                                                @if f.required && f.has_default() { " · " }
                                                @if f.has_default() { "default " (schema::format_input(&f.default)) }
                                            }
                                        }
                                    }
                                }
                            }
                            @if !locked {
                                th.col-add {
                                    button.primary.add-col type="button" title="Add field" aria-label="Add field"
                                        onclick="document.getElementById('add-field-dialog').showModal()" { "+" }
                                }
                            }
                            th.col-status title="Payload matches the fields" { "Check" }
                            th.col-delete { span.visually-hidden { "Delete" } }
                        }
                    }
                    tbody {
                        @for (pos, x) in variants.iter().enumerate() {
                            @let payload: Value = serde_json::from_str(&x.payload).unwrap_or(Value::Null);
                            @let problems = schema::validate(&schema, &payload);
                            @let row_has_error = cell_errors.iter().any(|e| e.variant_id == x.id);
                            tr #{ "variant-" (x.id) } class=[row_has_error.then_some("row-error")]
                                hx-post={ (base) "/variants/" (x.id) } hx-trigger="change" hx-target="#variants" hx-swap="outerMorph" {
                                td.col-variant {
                                    div.variant-key {
                                        span class={ "key s" (slot(pos)) } {}
                                        code { (x.key) }
                                        @if x.is_control { span.tag { "control" } }
                                    }
                                    div.variant-actions {
                                        @if !x.is_control {
                                            button.link type="button" title="Use as the control variant"
                                                hx-post={ (base) "/variants/" (x.id) "/control" } hx-target="#variants" hx-swap="outerMorph" { "make control" }
                                        }
                                    }
                                }
                                td.col-name { input #{ "v" (x.id) "-name" } name="name" value=(x.name) maxlength="100" aria-label={ "Name of " (x.key) }; }
                                td.col-weight {
                                    input #{ "v" (x.id) "-weight" } type="number" name="weight" min="0" max="10000" value=(x.weight) aria-label={ "Weight of " (x.key) };
                                    span.muted.small.share { (ui::fmt_pct((total > 0).then(|| x.weight as f64 / total as f64), 0)) }
                                }
                                @if schema.is_empty() {
                                    td.col-field {
                                        textarea #{ "v" (x.id) "-payload" } name="payload" rows="1" spellcheck="false" disabled[locked] aria-label={ "Payload of " (x.key) } { (pretty_json(&x.payload)) }
                                    }
                                }
                                @for f in &schema {
                                    @let value = payload.get(&f.key).filter(|v| !v.is_null());
                                    @let bad = cell_errors.iter().any(|e| e.variant_id == x.id && e.field.as_deref() == Some(f.key.as_str()))
                                        || (value.is_none() && f.required && !f.has_default())
                                        || value.is_some_and(|v| !f.kind.accepts(v));
                                    td.col-field.invalid[bad] { (cell_input(x.id, f, value, locked)) }
                                }
                                @if !locked { td.col-add {} }
                                td.col-status {
                                    @if schema.is_empty() {
                                        span.muted { "–" }
                                    } @else if problems.is_empty() {
                                        span.valid title="Matches the payload fields" { "✓" }
                                    } @else {
                                        span.invalid title=(problems.join("\n")) { "⚠ " (problems.len()) }
                                    }
                                }
                                td.col-delete {
                                    button.link.danger.icon type="button" title={ "Delete variant " (x.key) } aria-label={ "Delete variant " (x.key) }
                                        hx-delete={ (base) "/variants/" (x.id) } hx-target="#variants" hx-swap="outerMorph"
                                        hx-confirm={ "Delete variant “" (x.key) "” and its data?" } { "×" }
                                }
                            }
                        }
                    }
                    tfoot {
                        tr.add-row {
                            td colspan=(4 + schema.len().max(1) + usize::from(!locked) + 1) {
                                div.add-row-actions {
                                    button.primary type="button" onclick="document.getElementById('add-variant-dialog').showModal()" { "+ Variant" }
                                }
                            }
                        }
                    }
                }
            }
            (add_variant_dialog(&base, schema.is_empty()))
            @if !locked {
                (field_dialog("add-field-dialog", &format!("{base}/schema/fields"), None, schema.is_empty()))
                @for (i, f) in schema.iter().enumerate() {
                    (field_dialog(&format!("edit-field-{i}"), &format!("{base}/schema/fields/{i}"), Some(f), false))
                }
            }
            @if schema.is_empty() && !locked {
                p.muted.small.schema-hint {
                    "No payload fields yet: payloads are free-form JSON and not checked. Add a field with + in the headings"
                    @if has_payloads {
                        ", or "
                        button.link hx-post={ (base) "/schema/infer" } hx-target="#variants" hx-swap="outerMorph" { "turn the current payloads into fields" }
                    }
                    "."
                }
            }
        }
    })
}

/// Close the dialog a form sits in once its request is done, and clear the form.
/// Errors (such as a duplicate key) are shown in the table's error box.
const CLOSE_DIALOG: &str = "this.closest('dialog').close(); this.reset()";

/// The dialog that adds a field (`field` = None) or edits one, prefilled.
fn field_dialog(id: &str, action: &str, field: Option<&Field>, first: bool) -> Markup {
    let title_id = format!("{id}-title");
    let kind = field.map_or(FieldType::String, |f| f.kind);
    html! {
        dialog.modal id=(id) aria-labelledby=(title_id) {
            form.stack hx-post=(action) hx-target="#variants" hx-swap="outerMorph" "hx-on:htmx:after:request"=(CLOSE_DIALOG) {
                h3 id=(title_id) {
                    @if let Some(f) = field { "Edit field " code { (f.key) } } @else { "Add field" }
                }
                @if first {
                    p.muted.small { "Once a variation has fields, every variant's payload is checked against them." }
                }
                @if field.is_some() {
                    p.muted.small { "Renaming moves the values in every variant; changing the type converts the values that can be converted." }
                }
                label { "Name" input name="key" value=[field.map(|f| &f.key)] required autofocus maxlength="64" pattern="[A-Za-z_][A-Za-z0-9_]*" placeholder="e.g. headline" title="Letters, digits and _; starts with a letter or _"; }
                label { "Type"
                    select name="type" { @for t in FieldType::ALL { option value=(t.as_str()) selected[t == kind] { (t.as_str()) } } }
                }
                label.inline { input type="checkbox" name="required" value="true" checked[field.is_some_and(|f| f.required)]; "Required: every variant must set it" }
                label { "Default" input name="default" value=[field.map(|f| schema::format_input(&f.default))] placeholder="optional, used when a variant leaves it empty"; }
                label { "Description" input name="description" value=[field.map(|f| &f.description)] maxlength="200" placeholder="optional, shown in generated types"; }
                div.dialog-actions {
                    button type="button" onclick="this.closest('dialog').close(); this.closest('form').reset()" { "Cancel" }
                    button.primary type="submit" { @if field.is_some() { "Save" } @else { "Add field" } }
                }
            }
        }
    }
}

fn add_variant_dialog(base: &str, free_form: bool) -> Markup {
    html! {
        dialog.modal #add-variant-dialog aria-labelledby="add-variant-title" {
            form.stack hx-post={ (base) "/variants" } hx-target="#variants" hx-swap="outerMorph" "hx-on:htmx:after:request"=(CLOSE_DIALOG) {
                h3 #add-variant-title { "Add variant" }
                p.muted.small {
                    @if free_form { "Add its payload in the table afterwards." } @else { "It starts with a copy of the control's values." }
                }
                label { "Key" input name="key" required autofocus maxlength="64" pattern="[a-z0-9][a-z0-9_\\-]*" placeholder="e.g. urgency" title="Lowercase letters, digits, - and _"; }
                label { "Name" input name="name" maxlength="100" placeholder="optional, defaults to the key"; }
                label { "Weight" input type="number" name="weight" min="0" max="10000" value="1" required; }
                div.dialog-actions {
                    button type="button" onclick="this.closest('dialog').close()" { "Cancel" }
                    button.primary type="submit" { "Add variant" }
                }
            }
        }
    }
}

/// The input for one payload field of one variant. Named `field.<key>`; empty = unset.
fn cell_input(variant_id: i64, f: &Field, value: Option<&Value>, locked: bool) -> Markup {
    let name = format!("field.{}", f.key);
    let id = format!("v{variant_id}-f-{}", f.key);
    let current = value.map(schema::format_input).unwrap_or_default();
    let placeholder = if f.has_default() {
        format!("default: {}", schema::format_input(&f.default))
    } else if f.required {
        "required".to_owned()
    } else {
        "–".to_owned()
    };
    let label = format!("{} of variant {variant_id}", f.key);
    html! {
        @match f.kind {
            FieldType::Boolean => {
                select id=(id) name=(name) disabled[locked] aria-label=(label) {
                    option value="" selected[current.is_empty()] { (placeholder) }
                    option value="true" selected[current == "true"] { "true" }
                    option value="false" selected[current == "false"] { "false" }
                }
            }
            FieldType::Number => { input id=(id) type="number" step="any" name=(name) value=(current) placeholder=(placeholder) disabled[locked] aria-label=(label); }
            FieldType::Json => { textarea id=(id) name=(name) rows="1" spellcheck="false" placeholder=(placeholder) disabled[locked] aria-label=(label) { (current) } }
            FieldType::String => { input id=(id) name=(name) value=(current) placeholder=(placeholder) disabled[locked] aria-label=(label); }
            FieldType::Color => {
                // A color input always has a value, so the stored value lives in a
                // hidden input (empty = unset) that the picker writes into.
                @let shown = [current.as_str(), &schema::format_input(&f.default)]
                    .into_iter()
                    .find(|c| schema::is_color(c))
                    .unwrap_or("#000000")
                    .to_owned();
                div.color-cell.unset[current.is_empty()] {
                    input.swatch type="color" id=(id) value=(shown) disabled[locked] aria-label=(label) oninput=(COLOR_PICKED);
                    input type="hidden" name=(name) value=(current) disabled[locked];
                    code.hex { @if current.is_empty() { (placeholder) } @else { (current) } }
                    @if !current.is_empty() && !locked {
                        button.link.clear type="button" title="Clear" aria-label={ "Clear " (label) } onclick=(COLOR_CLEARED) { "×" }
                    }
                }
            }
        }
    }
}

/// Copy the picked color into the cell's hidden input; the picker's `change`
/// event then bubbles to the row, which saves.
const COLOR_PICKED: &str = "const c = this.closest('.color-cell'); \
    c.querySelector('input[type=hidden]').value = this.value; \
    c.querySelector('.hex').textContent = this.value; c.classList.remove('unset')";

/// Unset the color and save the row.
const COLOR_CLEARED: &str = "const h = this.closest('.color-cell').querySelector('input[type=hidden]'); \
    h.value = ''; h.dispatchEvent(new Event('change', { bubbles: true }))";

fn pretty_json(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Null) => String::new(),
        Ok(v) => serde_json::to_string(&v).unwrap_or_default(),
        Err(_) => raw.to_owned(),
    }
}

fn parse_payload(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Ok("null".into());
    }
    serde_json::from_str::<Value>(raw)
        .map(|v| v.to_string())
        .map_err(|e| format!("Payload is not valid JSON: {e}"))
}

/// Problems per variant key, for every variant whose payload does not fit the schema.
/// Submitted form fields, in order (names repeat across the table's inputs).
struct FormFields(Vec<(String, String)>);

impl FormFields {
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn weight(&self) -> Result<i64, String> {
        match self.get("weight").unwrap_or_default().trim().parse::<i64>() {
            Ok(w) if (0..=10_000).contains(&w) => Ok(w),
            _ => Err("Weight must be a whole number between 0 and 10000.".into()),
        }
    }

    fn has_payload(&self) -> bool {
        self.0
            .iter()
            .any(|(k, _)| k == "payload" || k.starts_with("field."))
    }

    /// Build the payload to store from a row. Values that cannot be parsed are
    /// errors (per field); a payload that is merely incomplete is stored and
    /// shown as invalid, so a row can be filled in one cell at a time.
    fn payload(&self, schema: &[Field]) -> Result<String, Vec<(Option<String>, String)>> {
        if schema.is_empty() {
            return parse_payload(self.get("payload").unwrap_or_default())
                .map_err(|e| vec![(None, e)]);
        }
        let mut obj = serde_json::Map::new();
        let mut errors = Vec::new();
        for f in schema {
            match schema::parse_input(
                f.kind,
                self.get(&format!("field.{}", f.key)).unwrap_or_default(),
            ) {
                Ok(Some(v)) => {
                    obj.insert(f.key.clone(), v);
                }
                Ok(None) => {}
                Err(e) => errors.push((Some(f.key.clone()), format!("{}: {e}", f.key))),
            }
        }
        if errors.is_empty() {
            Ok(Value::Object(obj).to_string())
        } else {
            Err(errors)
        }
    }

    /// A field definition from a column heading.
    fn field(&self, previous: Option<&Field>) -> Result<Field, String> {
        let key = self.get("key").unwrap_or_default().trim();
        if !schema::valid_field_key(key) {
            return Err(
                "Field names start with a letter or _ and contain only letters, digits and _."
                    .into(),
            );
        }
        let kind = FieldType::parse(self.get("type").unwrap_or_default()).ok_or("Unknown type.")?;
        let default = schema::parse_input(kind, self.get("default").unwrap_or_default())
            .map_err(|e| format!("Default of “{key}”: {e}"))?;
        Ok(Field {
            key: key.to_owned(),
            kind,
            required: self.get("required").is_some(),
            default: default.unwrap_or(Value::Null),
            description: match self.get("description") {
                Some(d) => d.trim().to_owned(),
                None => previous.map(|p| p.description.clone()).unwrap_or_default(),
            },
        })
    }
}

pub async fn add_field(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let mut fields = v.schema();
    let error = match FormFields(form).field(None) {
        _ if locked(&v) => Some(LOCK_NOTE.to_owned()),
        Err(e) => Some(e),
        Ok(f) if fields.iter().any(|x| x.key == f.key) => {
            Some(format!("There is already a field “{}”.", f.key))
        }
        Ok(f) => {
            fields.push(f);
            db::set_payload_schema(&s.db, id, &fields).await?;
            None
        }
    };
    variants_section(&s.db, &load(&s.db, id).await?, error.as_deref()).await
}

/// Edit a column heading: rename, retype, toggle required, change the default.
/// A rename moves the values in every payload; a type change converts the
/// values that can be converted.
pub async fn update_field(
    State(s): State<AppState>,
    Path((id, index)): Path<(i64, usize)>,
    Form(form): Form<Vec<(String, String)>>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let mut fields = v.schema();
    let Some(old) = fields.get(index).cloned() else {
        return variants_section(&s.db, &v, None).await;
    };
    let error = match FormFields(form).field(Some(&old)) {
        _ if locked(&v) => Some(LOCK_NOTE.to_owned()),
        Err(e) => Some(e),
        Ok(f) if f.key != old.key && fields.iter().any(|x| x.key == f.key) => {
            Some(format!("There is already a field “{}”.", f.key))
        }
        Ok(f) => {
            if f.key != old.key || f.kind != old.kind {
                for x in db::list_variants(&s.db, id).await? {
                    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&x.payload)
                    else {
                        continue;
                    };
                    let Some(value) = obj.remove(&old.key) else {
                        continue;
                    };
                    let value = if f.kind.accepts(&value) {
                        value
                    } else {
                        schema::parse_input(f.kind, &schema::format_input(&value))
                            .ok()
                            .flatten()
                            .unwrap_or(value)
                    };
                    obj.insert(f.key.clone(), value);
                    db::update_variant(
                        &s.db,
                        id,
                        x.id,
                        &x.name,
                        x.weight,
                        &Value::Object(obj).to_string(),
                    )
                    .await?;
                }
            }
            fields[index] = f;
            db::set_payload_schema(&s.db, id, &fields).await?;
            None
        }
    };
    variants_section(&s.db, &load(&s.db, id).await?, error.as_deref()).await
}

pub async fn remove_field(
    State(s): State<AppState>,
    Path((id, index)): Path<(i64, usize)>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    if locked(&v) {
        return variants_section(&s.db, &v, Some(LOCK_NOTE)).await;
    }
    let mut fields = v.schema();
    if index < fields.len() {
        let removed = fields.remove(index);
        db::set_payload_schema(&s.db, id, &fields).await?;
        db::remove_payload_key(&s.db, id, &removed.key).await?;
    }
    variants_section(&s.db, &load(&s.db, id).await?, None).await
}

pub async fn infer_schema(State(s): State<AppState>, Path(id): Path<i64>) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let error = if locked(&v) {
        Some(LOCK_NOTE)
    } else if !v.schema().is_empty() {
        Some("This variation already has payload fields.")
    } else {
        let payloads: Vec<Value> = db::list_variants(&s.db, id)
            .await?
            .iter()
            .map(|x| serde_json::from_str(&x.payload).unwrap_or(Value::Null))
            .collect();
        let inferred = schema::infer(&payloads);
        if inferred.is_empty() {
            Some("The variants have no object payloads to turn into fields.")
        } else {
            db::set_payload_schema(&s.db, id, &inferred).await?;
            None
        }
    };
    variants_section(&s.db, &load(&s.db, id).await?, error).await
}

pub async fn create_variant(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> WebResult<Markup> {
    let form = FormFields(form);
    let v = load(&s.db, id).await?;
    let key = form.get("key").unwrap_or_default().trim().to_owned();
    // Start from the control's payload so the new row already fits the fields.
    let variants = db::list_variants(&s.db, id).await?;
    let payload = if v.schema().is_empty() {
        "null".to_owned()
    } else {
        variants
            .iter()
            .find(|x| x.is_control)
            .map(|x| x.payload.clone())
            .unwrap_or_else(|| "{}".into())
    };
    let result = (|| {
        if !db::valid_key(&key) {
            return Err(
                "Variant keys may only contain lowercase letters, digits, - and _.".to_owned(),
            );
        }
        let name = form
            .get("name")
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&key)
            .to_owned();
        Ok((name, form.weight()?))
    })();
    let error = match result {
        Err(e) => Some(e),
        Ok((name, weight)) => {
            match db::create_variant(&s.db, id, &key, &name, weight, &payload).await {
                Ok(()) => None,
                Err(e) => Some(conflict_message(e, "variant")?),
            }
        }
    };
    variants_section(&s.db, &v, error.as_deref()).await
}

pub async fn update_variant(
    State(s): State<AppState>,
    Path((id, variant_id)): Path<(i64, i64)>,
    Form(form): Form<Vec<(String, String)>>,
) -> WebResult<Markup> {
    let form = FormFields(form);
    let v = load(&s.db, id).await?;
    let variants = db::list_variants(&s.db, id).await?;
    let current = variants.iter().find(|x| x.id == variant_id).or_404()?;
    let name = form.get("name").unwrap_or_default().trim();
    let payload = if locked(&v) {
        // Disabled inputs are not submitted; anything else is a stale or forged form.
        if form.has_payload() {
            Err(vec![(None, LOCK_NOTE.to_owned())])
        } else {
            Ok(current.payload.clone())
        }
    } else {
        form.payload(&v.schema())
    };
    let (error, cells) = match (form.weight(), payload) {
        (Err(e), _) => (
            Some(e),
            vec![CellError {
                variant_id,
                field: None,
            }],
        ),
        (_, Err(errors)) => (
            Some(format!(
                "{} not saved: {}.",
                current.key,
                errors
                    .iter()
                    .map(|(_, m)| m.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            errors
                .into_iter()
                .map(|(field, _)| CellError { variant_id, field })
                .collect(),
        ),
        _ if name.is_empty() => (
            Some("Name is required.".to_owned()),
            vec![CellError {
                variant_id,
                field: None,
            }],
        ),
        (Ok(weight), Ok(payload)) => {
            db::update_variant(&s.db, id, variant_id, name, weight, &payload).await?;
            (None, vec![])
        }
    };
    variants_table(&s.db, &v, error.as_deref(), &cells).await
}

pub async fn make_control(
    State(s): State<AppState>,
    Path((id, variant_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    db::set_control_variant(&s.db, id, variant_id).await?;
    variants_section(&s.db, &v, None).await
}

pub async fn delete_variant(
    State(s): State<AppState>,
    Path((id, variant_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    db::delete_variant(&s.db, id, variant_id).await?;
    variants_section(&s.db, &v, None).await
}

// ---------------------------------------------------------------------------
// Targeting

async fn attribute_options(db: &Db, service_id: i64) -> WebResult<Markup> {
    let params = db::list_context_params(db, service_id).await?;
    Ok(html! {
        datalist #attributes {
            option value=(engine::UNIT_ID_ATTRIBUTE) { "unit id" }
            @for p in &params { option value=(p.key) { (p.kind) @if !p.description.is_empty() { " – " (p.description) } } }
        }
    })
}

async fn targeting_section(db: &Db, v: &Variation, error: Option<&str>) -> WebResult<Markup> {
    let conditions = v.conditions();
    Ok(html! {
        section.card #targeting {
            h2 { "Targeting" }
            p.muted.small { "Who takes part. Everyone else gets the control variant and is not counted." }
            (ui::error_box(error))
            form.row hx-post={ "/dash/variations/" (v.id) "/targeting" } hx-target="#targeting" hx-swap="outerHTML" {
                label.inline {
                    "Traffic in experiment "
                    input type="number" name="traffic_percent" min="0" max="100" value=(v.traffic_percent) style="width:5rem";
                    " %"
                }
                button type="submit" { "Save" }
            }
            h3 { "Conditions" span.muted.small { " (all must match)" } }
            @if conditions.is_empty() {
                (ui::empty("No conditions: every unit is eligible."))
            } @else {
                ul.conditions {
                    @for (i, c) in conditions.iter().enumerate() {
                        li {
                            code { (c.attribute) } " " span.op { (c.op.symbol()) } " "
                            @if c.op.takes_value() { code { (condition_value(&c.value)) } }
                            button.link.danger hx-delete={ "/dash/variations/" (v.id) "/conditions/" (i) } hx-target="#targeting" hx-swap="outerHTML" { "Remove" }
                        }
                    }
                }
            }
            form.create hx-post={ "/dash/variations/" (v.id) "/conditions" } hx-target="#targeting" hx-swap="outerHTML" {
                (attribute_options(db, v.service_id).await?)
                div.row {
                    input name="attribute" list="attributes" placeholder="attribute" required maxlength="64" style="width:7.5rem";
                    select name="op" { @for op in Op::ALL { option value=(op.as_str()) { (op.symbol()) } } }
                    input.grow name="value" placeholder="value (lists: SE, NO, DK)";
                    button.primary type="submit" { "Add" }
                }
            }
        }
    })
}

fn condition_value(v: &Value) -> String {
    match v {
        Value::Array(items) => items
            .iter()
            .map(engine::value_to_string)
            .collect::<Vec<_>>()
            .join(", "),
        other => engine::value_to_string(other),
    }
}

#[derive(Deserialize)]
pub struct TrafficForm {
    traffic_percent: String,
}

pub async fn update_traffic(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<TrafficForm>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let error = match form.traffic_percent.trim().parse::<i64>() {
        Ok(p) if (0..=100).contains(&p) => {
            db::set_targeting(&s.db, id, p, &v.conditions()).await?;
            None
        }
        _ => Some("Traffic must be between 0 and 100."),
    };
    targeting_section(&s.db, &load(&s.db, id).await?, error).await
}

#[derive(Deserialize)]
pub struct ConditionForm {
    attribute: String,
    op: String,
    #[serde(default)]
    value: String,
}

pub async fn add_condition(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<ConditionForm>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let attribute = form.attribute.trim();
    let error = match Op::parse(&form.op) {
        _ if !db::valid_attribute(attribute) => {
            Some("Attribute may contain letters, digits, _ . and -.")
        }
        None => Some("Unknown operator."),
        Some(op) if op.takes_value() && form.value.trim().is_empty() => Some("Enter a value."),
        Some(op) => {
            let mut conditions = v.conditions();
            conditions.push(Condition {
                attribute: attribute.to_owned(),
                op,
                value: engine::parse_condition_value(op, &form.value),
            });
            db::set_targeting(&s.db, id, v.traffic_percent, &conditions).await?;
            None
        }
    };
    targeting_section(&s.db, &load(&s.db, id).await?, error).await
}

pub async fn remove_condition(
    State(s): State<AppState>,
    Path((id, index)): Path<(i64, usize)>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let mut conditions = v.conditions();
    if index < conditions.len() {
        conditions.remove(index);
        db::set_targeting(&s.db, id, v.traffic_percent, &conditions).await?;
    }
    targeting_section(&s.db, &load(&s.db, id).await?, None).await
}

// ---------------------------------------------------------------------------
// Overrides

async fn overrides_section(db: &Db, v: &Variation, error: Option<&str>) -> WebResult<Markup> {
    let overrides = db::list_overrides(db, v.id).await?;
    let variants = db::list_variants(db, v.id).await?;
    Ok(html! {
        section.card #overrides {
            h2 { "Overrides" }
            p.muted.small { "Force a variant for matching units, e.g. for QA. Overridden units are never counted in the results." }
            (ui::error_box(error))
            @if overrides.is_empty() {
                (ui::empty("No overrides."))
            } @else {
                ul.conditions {
                    @for o in &overrides {
                        li {
                            code { (o.attribute) } " = " code { (o.value) } " → " strong { (o.variant_key) }
                            button.link.danger hx-delete={ "/dash/variations/" (v.id) "/overrides/" (o.id) } hx-target="#overrides" hx-swap="outerHTML" { "Remove" }
                        }
                    }
                }
            }
            form.create hx-post={ "/dash/variations/" (v.id) "/overrides" } hx-target="#overrides" hx-swap="outerHTML" {
                div.row {
                    input name="attribute" list="attributes" value=(engine::UNIT_ID_ATTRIBUTE) required maxlength="64" style="width:6.5rem";
                    input.grow name="value" placeholder="value, e.g. qa-anna" required;
                    select name="variant_id" { @for x in &variants { option value=(x.id) { (x.key) } } }
                    button.primary type="submit" { "Add" }
                }
            }
        }
    })
}

#[derive(Deserialize)]
pub struct OverrideForm {
    attribute: String,
    value: String,
    variant_id: i64,
}

pub async fn add_override(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<OverrideForm>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    let attribute = form.attribute.trim();
    let value = form.value.trim();
    let error = if !db::valid_attribute(attribute) || value.is_empty() {
        Some("Enter an attribute and a value.".to_owned())
    } else {
        match db::create_override(&s.db, id, attribute, value, form.variant_id).await {
            Ok(()) => None,
            Err(e) => Some(
                conflict_message(e, "override")
                    .map(|_| "That attribute value already has an override.".to_owned())?,
            ),
        }
    };
    overrides_section(&s.db, &v, error.as_deref()).await
}

pub async fn remove_override(
    State(s): State<AppState>,
    Path((id, override_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let v = load(&s.db, id).await?;
    db::delete_override(&s.db, id, override_id).await?;
    overrides_section(&s.db, &v, None).await
}

fn integration(v: &Variation, public_url: &str) -> Markup {
    let ts = format!(
        r#"const {{ variant, payload }} = await variant.getVariant("{key}", {{
  unitId: user.id,
  attributes: {{ /* context parameters */ }},
}});

// later, when the user converts:
variant.track({{ unitId: user.id, goal: "signup", value: 0 }});"#,
        key = v.key
    );
    let curl = format!(
        r#"curl -X POST {public_url}/api/v1/resolve \
  -H "Authorization: Bearer $VARIANT_API_KEY" \
  -d '{{"unitId":"user-1","attributes":{{}},"variations":["{key}"]}}'

curl -X POST {public_url}/api/v1/events \
  -H "Authorization: Bearer $VARIANT_API_KEY" \
  -d '{{"events":[{{"type":"conversion","unitId":"user-1","goal":"signup"}}]}}'"#,
        key = v.key
    );
    html! {
        section.card #integration {
            h2 { "Integration" }
            div.grid2 {
                div { h3 { "TypeScript" } (ui::code_block(&ts, Lang::TypeScript)) }
                div { h3 { "HTTP" } (ui::code_block(&curl, Lang::Shell)) }
            }
        }
    }
}
