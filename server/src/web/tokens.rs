//! Access tokens for the management API and MCP server, and the activity
//! (audit log) of changes made with them.

use axum::extract::{Path, State};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::WebResult;
use super::auth::CurrentUser;
use super::ui::{self, Crumb, Lang};
use crate::AppState;
use crate::db::{self, Db};

pub async fn page(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(perms): Extension<crate::access::Perms>,
) -> WebResult<Markup> {
    let recent = crate::manage::visible_audit(&s.db, &perms, 30).await?;
    Ok(ui::page(
        "Access tokens",
        Some(&user.email),
        &[Crumb::here("Access tokens")],
        html! {
            div.page-head {
                h1 { "Access tokens" }
                p.muted {
                    "Tokens let agents (over MCP) and scripts (over the REST management API) create services and variations and read results, as you. "
                    "They are not API keys for apps: those belong to a service. "
                    "A token can never do more than you can: it is limited by your roles as well as its scopes."
                }
            }
            (tokens_section(&s, user.id, None, None).await?)
            (activity_list(&recent, false, "Recent activity"))
        },
    ))
}

async fn tokens_section(
    s: &AppState,
    user_id: i64,
    error: Option<&str>,
    new_token: Option<&str>,
) -> WebResult<Markup> {
    let tokens = db::list_access_tokens(&s.db, user_id).await?;
    let mcp_url = format!("{}/mcp", s.public_url.trim_end_matches('/'));
    Ok(html! {
        section.card #tokens {
            h2 { "Your tokens" }
            @if let Some(t) = new_token {
                div.new-key {
                    strong { "New token. Copy it now; it is not shown again:" }
                    input readonly value=(t) onclick="this.select()";
                }
                h3 { "Connect Claude Code" }
                (ui::code_block(&format!("claude mcp add --transport http variant {mcp_url} \\\n  --header \"Authorization: Bearer {t}\""), Lang::Shell))
                p.muted.small {
                    "Or share the server with your team in the project's " code { ".mcp.json" } ", with the token in each person's environment as "
                    code { "VARIANT_ACCESS_TOKEN" } ":"
                }
                (ui::code_block(&format!(
                    "{{\n  \"mcpServers\": {{\n    \"variant\": {{\n      \"type\": \"http\",\n      \"url\": \"{mcp_url}\",\n      \"headers\": {{ \"Authorization\": \"Bearer ${{VARIANT_ACCESS_TOKEN}}\" }}\n    }}\n  }}\n}}"
                ), Lang::TypeScript))
                p.muted.small { "Scripts use the same token with the REST API (" a href="/api/v1/manage/openapi.json" { "OpenAPI spec" } "):" }
                (ui::code_block(&format!(
                    "curl {}/api/v1/manage/services \\\n  -H \"Authorization: Bearer {t}\"",
                    s.public_url.trim_end_matches('/')
                ), Lang::Shell))
            }
            @if tokens.is_empty() {
                (ui::empty("No tokens yet."))
            } @else {
                table.list {
                    thead { tr { th { "Name" } th { "Token" } th { "Scopes" } th { "Last used" } th {} } }
                    tbody {
                        @for t in &tokens {
                            tr class=[t.revoked_at.map(|_| "revoked")] {
                                td { (t.name) div.muted.small { "created " (ui::fmt_time(t.created_at)) } }
                                td { code { (t.prefix) "…" } }
                                td { @for scope in t.scopes.split(',') { span.tag { (scope) } " " } }
                                td.muted.small { (t.last_used_at.map(ui::fmt_time).unwrap_or_else(|| "never".into())) }
                                td.actions {
                                    @if t.revoked_at.is_some() {
                                        span.muted.small { "revoked" }
                                    } @else {
                                        button.link.danger hx-delete={ "/dash/tokens/" (t.id) }
                                            hx-confirm={ "Revoke token “" (t.name) "”? Agents and scripts using it stop working immediately." }
                                            hx-target="#tokens" hx-swap="outerHTML" { "Revoke" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            form.create.stack hx-post="/dash/tokens" hx-target="#tokens" hx-swap="outerHTML" {
                (ui::error_box(error))
                div.row {
                    input.grow name="name" placeholder="Token name, e.g. claude-code on my laptop" required maxlength="100";
                    button.primary type="submit" { "Create token" }
                }
                fieldset.scopes {
                    legend.small { "Scopes" }
                    label { input type="checkbox" checked disabled; " read " span.muted.small { "list services, variations and results (always)" } }
                    label { input type="checkbox" name="write" value="1" checked; " write " span.muted.small { "create and edit organizations, teams, services, API keys and draft variations" } }
                    label { input type="checkbox" name="launch" value="1"; " launch " span.muted.small { "start, pause and complete experiments, which affects real users" } }
                }
            }
        }
    })
}

#[derive(Deserialize)]
pub struct TokenForm {
    name: String,
    write: Option<String>,
    launch: Option<String>,
}

pub async fn create(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Form(form): Form<TokenForm>,
) -> WebResult<Markup> {
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return tokens_section(
            &s,
            user.id,
            Some("Give the token a name (max 100 characters)."),
            None,
        )
        .await;
    }
    let mut scopes = vec!["read"];
    if form.write.is_some() {
        scopes.push("write");
    }
    if form.launch.is_some() {
        scopes.push("launch");
    }
    let token = db::create_access_token(&s.db, user.id, name, &scopes).await?;
    tokens_section(&s, user.id, None, Some(&token)).await
}

pub async fn revoke(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> WebResult<Markup> {
    db::revoke_access_token(&s.db, user.id, id).await?;
    tokens_section(&s, user.id, None, None).await
}

/// Audited changes of one service, variation or organization. Renders
/// nothing when there are none.
pub async fn activity_section(
    db: &Db,
    scope: db::AuditScope<'_>,
    title: &str,
    limit: i64,
) -> WebResult<Markup> {
    let entries = db::list_audit(db, scope, limit).await?;
    Ok(activity_list(&entries, true, title))
}

/// Audited changes: by agents and scripts with access tokens, and membership
/// changes made in the dashboard. A scoped list without entries renders nothing.
pub fn activity_list(entries: &[db::AuditEntry], scoped: bool, title: &str) -> Markup {
    if entries.is_empty() && scoped {
        return html! {};
    }
    html! {
        section.card #activity {
            h2 { (title) }
            p.muted.small { "Changes made by agents and scripts with access tokens, and membership changes." }
            @if entries.is_empty() {
                (ui::empty("Nothing yet."))
            } @else {
                ul.activity {
                    @for e in entries {
                        li {
                            span.muted.small.when { (ui::fmt_time(e.at)) }
                            span.what { (e.summary) }
                            span.muted.small.who {
                                span.tag.agent { (e.token_name) }
                                @if let Some(email) = &e.user_email { " " (email) }
                            }
                        }
                    }
                }
            }
        }
    }
}
