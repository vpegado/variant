//! Members of organizations and teams, and invites.
//!
//! Adding someone by email gives an existing user the role straight away.
//! For an email without a user, it creates an invite: it is applied when
//! someone with that email signs in (password or Cloudflare Access), and with
//! password sign-in on, its link lets them choose a password.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use axum_extra::extract::CookieJar;
use maud::{Markup, html};
use serde::Deserialize;

use super::auth::{self, CurrentUser};
use super::authz::Here;
use super::ui::{self, Crumb};
use super::{OrNotFound, WebError, WebResult};
use crate::AppState;
use crate::access::{self, Level, may_assign_org_role};
use crate::db::{self, Organization, Team, User};

#[derive(Deserialize)]
pub struct AddForm {
    email: String,
    role: String,
}

#[derive(Deserialize)]
pub struct RoleForm {
    role: String,
}

/// What a section shows once, after an action.
#[derive(Default)]
pub(super) struct Outcome {
    error: Option<String>,
    /// A new invite's link and the email it is for.
    invite: Option<(String, String)>,
}

impl Outcome {
    fn error(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            invite: None,
        }
    }
}

const ORG_ROLE_HELP: &str = "Owners can do everything, including managing owners and deleting the organization. Admins manage teams, services, API keys and members. Members get access per team.";
const TEAM_ROLE_HELP: &str = "Maintainers manage services and API keys and launch experiments. Editors create and edit draft variations. Viewers read results.";

fn valid_email(email: &str) -> bool {
    let email = email.trim();
    email.len() <= 254
        && email
            .split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && b.contains('.') && !b.starts_with('.'))
        && !email.contains(char::is_whitespace)
}

async fn audit(
    s: &AppState,
    user: &User,
    action: &str,
    summary: &str,
    org_id: i64,
) -> WebResult<()> {
    db::audit(
        &s.db,
        db::NewAudit {
            user_id: user.id,
            token_name: db::DASHBOARD,
            action,
            summary,
            organization_id: Some(org_id),
            service_id: None,
            variation_id: None,
        },
    )
    .await?;
    Ok(())
}

fn role_select(
    name: &str,
    roles: &[&str],
    selected: &str,
    allowed: impl Fn(&str) -> bool,
) -> Markup {
    html! {
        select name=(name) aria-label="Role" {
            @for r in roles {
                @if allowed(r) || *r == selected {
                    option value=(*r) selected[*r == selected] disabled[!allowed(r)] { (*r) }
                }
            }
        }
    }
}

fn invite_box(s: &AppState, outcome: &Outcome) -> Markup {
    html! {
        @if let Some((link, email)) = &outcome.invite {
            div.notice.stack {
                p { "There is no user with " strong { (email) } " yet, so they are invited. The invite is applied when they first sign in with that email, and expires in 7 days." }
                @if s.password_login {
                    p.small { "Send them this link to choose a password. It is shown only once:" }
                    code.secret { (link) }
                }
                @if s.cf_access.is_some() {
                    p.small.muted { "With Cloudflare Access they just open the dashboard. Your Access policy must also let " (email) " in." }
                }
            }
        }
    }
}

fn invites_list(invites: &[db::Invite], here: Level, revoke_base: &str) -> Markup {
    html! {
        @if !invites.is_empty() {
            h3 { "Pending invites" }
            table.list {
                thead { tr { th { "Email" } th { "Role" } th { "Expires" } th {} } }
                tbody {
                    @for i in invites {
                        tr {
                            td { (i.email) }
                            td {
                                (i.role)
                                @if let Some(team) = &i.team_name { span.muted.small { " in " (team) } }
                            }
                            td.muted.small { (ui::fmt_time(i.expires_at)) }
                            td.actions {
                                @if may_assign_org_role(here, Some(i.role.as_str()), None) || i.team_id.is_some() && here >= Level::Admin {
                                    button.link.danger hx-delete={ (revoke_base) (i.id) } hx-target="closest section" hx-swap="outerHTML"
                                        hx-confirm={ "Revoke the invite for " (i.email) "?" } { "Revoke" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Organization members

pub(super) async fn org_members_section(
    s: &AppState,
    org: &Organization,
    here: Level,
    me: i64,
    outcome: &Outcome,
) -> WebResult<Markup> {
    let members = db::org_members(&s.db, org.id).await?;
    let manage = here >= Level::Admin;
    let invites = if manage {
        db::list_invites(&s.db, org.id, None).await?
    } else {
        vec![]
    };
    let base = format!("/dash/orgs/{}", org.id);
    Ok(html! {
        section.card #members {
            h2 { "Members" }
            p.muted.small { (ORG_ROLE_HELP) }
            (ui::error_box(outcome.error.as_deref()))
            (invite_box(s, outcome))
            table.list {
                thead { tr { th { "Email" } th { "Role" } th {} } }
                tbody {
                    @for m in &members {
                        tr {
                            td { (m.email) @if m.user_id == me { span.muted.small { " (you)" } } }
                            td {
                                @if manage && may_assign_org_role(here, Some(&m.role), None) {
                                    form hx-post={ (base) "/members/" (m.user_id) } hx-trigger="change" hx-target="closest section" hx-swap="outerHTML" {
                                        (role_select("role", &access::ORG_ROLES, &m.role, |r| may_assign_org_role(here, Some(&m.role), Some(r))))
                                    }
                                } @else {
                                    span.tag { (m.role) }
                                }
                            }
                            td.actions {
                                @if manage && may_assign_org_role(here, Some(&m.role), None) {
                                    button.link.danger hx-delete={ (base) "/members/" (m.user_id) } hx-target="closest section" hx-swap="outerHTML"
                                        hx-confirm={ "Remove " (m.email) " from " (org.name) " and all its teams?" } { "Remove" }
                                }
                            }
                        }
                    }
                }
            }
            @if manage {
                (invites_list(&invites, here, &format!("{base}/invites/")))
                form.create hx-post={ (base) "/members" } hx-target="closest section" hx-swap="outerHTML" {
                    div.row {
                        input.grow type="email" name="email" placeholder="Email address" required maxlength="254";
                        (role_select("role", &access::ORG_ROLES, "member", |r| may_assign_org_role(here, None, Some(r))))
                        button.primary type="submit" { "Add member" }
                    }
                }
            }
        }
    })
}

async fn org_and_section(
    s: &AppState,
    org_id: i64,
    here: Level,
    me: i64,
    outcome: Outcome,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, org_id).await?.or_404()?;
    org_members_section(s, &org, here, me, &outcome).await
}

pub async fn add_org_member(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(org_id): Path<i64>,
    Form(form): Form<AddForm>,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, org_id).await?.or_404()?;
    let email = form.email.trim();
    let role = form.role.as_str();
    let outcome = if !valid_email(email) {
        Outcome::error("Enter an email address.")
    } else if !access::ORG_ROLES.contains(&role) {
        Outcome::error("Pick a role.")
    } else if let Some(target) = db::find_user_by_email(&s.db, email).await? {
        let current = db::org_role(&s.db, org_id, target.id).await?;
        if !may_assign_org_role(here, current.as_deref(), Some(role)) {
            Outcome::error("Only owners can make or change owners.")
        } else if let Some(e) =
            last_owner_problem(&s, org_id, current.as_deref(), Some(role)).await?
        {
            Outcome::error(e)
        } else {
            db::set_org_member(&s.db, org_id, target.id, role).await?;
            let summary = match current {
                Some(old) => format!(
                    "{} changed {} in {} from {old} to {role}",
                    user.email, target.email, org.name
                ),
                None => format!(
                    "{} added {} to {} as {role}",
                    user.email, target.email, org.name
                ),
            };
            audit(&s, &user, "member.add", &summary, org_id).await?;
            Outcome::default()
        }
    } else if !may_assign_org_role(here, None, Some(role)) {
        Outcome::error("Only owners can invite owners.")
    } else {
        let (_, token) = db::create_invite(&s.db, org_id, None, email, role, user.id).await?;
        audit(
            &s,
            &user,
            "invite.create",
            &format!("{} invited {email} to {} as {role}", user.email, org.name),
            org_id,
        )
        .await?;
        Outcome {
            error: None,
            invite: Some((invite_link(&s, &token), email.to_owned())),
        }
    };
    org_members_section(&s, &org, here, user.id, &outcome).await
}

/// Refuse to leave an organization without an owner.
async fn last_owner_problem(
    s: &AppState,
    org_id: i64,
    current: Option<&str>,
    new: Option<&str>,
) -> WebResult<Option<&'static str>> {
    if current == Some("owner")
        && new != Some("owner")
        && db::count_org_owners(&s.db, org_id).await? <= 1
    {
        return Ok(Some(
            "An organization always has an owner: make someone else owner first.",
        ));
    }
    Ok(None)
}

pub async fn set_org_role(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((org_id, target_id)): Path<(i64, i64)>,
    Form(form): Form<RoleForm>,
) -> WebResult<Markup> {
    let org = db::get_org(&s.db, org_id).await?.or_404()?;
    let current = db::org_role(&s.db, org_id, target_id).await?.or_404()?;
    let role = form.role.as_str();
    let outcome = if !access::ORG_ROLES.contains(&role) {
        Outcome::error("Pick a role.")
    } else if !may_assign_org_role(here, Some(&current), Some(role)) {
        Outcome::error("Only owners can make or change owners.")
    } else if let Some(e) = last_owner_problem(&s, org_id, Some(&current), Some(role)).await? {
        Outcome::error(e)
    } else {
        if role != current {
            db::set_org_member(&s.db, org_id, target_id, role).await?;
            let email = member_email(&s, org_id, target_id).await?;
            audit(
                &s,
                &user,
                "member.role",
                &format!(
                    "{} changed {email} in {} from {current} to {role}",
                    user.email, org.name
                ),
                org_id,
            )
            .await?;
        }
        Outcome::default()
    };
    org_members_section(&s, &org, here, user.id, &outcome).await
}

async fn member_email(s: &AppState, org_id: i64, user_id: i64) -> WebResult<String> {
    Ok(db::org_members(&s.db, org_id)
        .await?
        .into_iter()
        .find(|m| m.user_id == user_id)
        .map(|m| m.email)
        .unwrap_or_else(|| format!("user {user_id}")))
}

pub async fn remove_org_member(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((org_id, target_id)): Path<(i64, i64)>,
) -> WebResult<Response> {
    let org = db::get_org(&s.db, org_id).await?.or_404()?;
    let current = db::org_role(&s.db, org_id, target_id).await?.or_404()?;
    let outcome = if !may_assign_org_role(here, Some(&current), None) {
        Outcome::error("Only owners can remove owners.")
    } else if let Some(e) = last_owner_problem(&s, org_id, Some(&current), None).await? {
        Outcome::error(e)
    } else {
        let email = member_email(&s, org_id, target_id).await?;
        db::remove_org_member(&s.db, org_id, target_id).await?;
        audit(
            &s,
            &user,
            "member.remove",
            &format!(
                "{} removed {email} ({current}) from {}",
                user.email, org.name
            ),
            org_id,
        )
        .await?;
        if target_id == user.id {
            // They left: nothing here is theirs to see any more.
            return Ok(([("HX-Redirect", "/dash")], html! {}).into_response());
        }
        Outcome::default()
    };
    Ok(org_members_section(&s, &org, here, user.id, &outcome)
        .await?
        .into_response())
}

pub async fn revoke_invite(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((org_id, invite_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let pending = db::list_invites(&s.db, org_id, None).await?;
    let invite = pending.iter().find(|i| i.id == invite_id).or_404()?;
    let outcome =
        if invite.team_id.is_none() && !may_assign_org_role(here, Some(&invite.role), None) {
            Outcome::error("Only owners can revoke an invite to become owner.")
        } else {
            if let Some(i) = db::revoke_invite(&s.db, org_id, invite_id).await? {
                audit(
                    &s,
                    &user,
                    "invite.revoke",
                    &format!(
                        "{} revoked the invite for {} ({})",
                        user.email, i.email, i.role
                    ),
                    org_id,
                )
                .await?;
            }
            Outcome::default()
        };
    org_and_section(&s, org_id, here, user.id, outcome).await
}

// ---------------------------------------------------------------------------
// Team members

pub(super) async fn team_members_section(
    s: &AppState,
    org: &Organization,
    team: &Team,
    here: Level,
    me: i64,
    outcome: &Outcome,
) -> WebResult<Markup> {
    let members = db::team_members(&s.db, team.id).await?;
    let manage = here >= Level::Admin;
    let invites = if manage {
        db::list_invites(&s.db, org.id, Some(team.id)).await?
    } else {
        vec![]
    };
    let base = format!("/dash/teams/{}", team.id);
    Ok(html! {
        section.card #team-members {
            h2 { "Members" }
            p.muted.small {
                (TEAM_ROLE_HELP) " Owners and admins of " (org.name) " can do everything in every team."
            }
            (ui::error_box(outcome.error.as_deref()))
            (invite_box(s, outcome))
            @if members.is_empty() {
                (ui::empty("No team members yet."))
            } @else {
                table.list {
                    thead { tr { th { "Email" } th { "Role" } th {} } }
                    tbody {
                        @for m in &members {
                            tr {
                                td { (m.email) @if m.user_id == me { span.muted.small { " (you)" } } }
                                td {
                                    @if manage {
                                        form hx-post={ (base) "/members/" (m.user_id) } hx-trigger="change" hx-target="closest section" hx-swap="outerHTML" {
                                            (role_select("role", &access::TEAM_ROLES, &m.role, |_| true))
                                        }
                                    } @else {
                                        span.tag { (m.role) }
                                    }
                                }
                                td.actions {
                                    @if manage {
                                        button.link.danger hx-delete={ (base) "/members/" (m.user_id) } hx-target="closest section" hx-swap="outerHTML"
                                            hx-confirm={ "Remove " (m.email) " from " (team.name) "?" } { "Remove" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if manage {
                (invites_list(&invites, here, &format!("/dash/orgs/{}/invites/", org.id)))
                form.create hx-post={ (base) "/members" } hx-target="closest section" hx-swap="outerHTML" {
                    div.row {
                        input.grow type="email" name="email" placeholder="Email address" required maxlength="254";
                        (role_select("role", &access::TEAM_ROLES, "editor", |_| true))
                        button.primary type="submit" { "Add to team" }
                    }
                }
            }
        }
    })
}

async fn team_and_org(s: &AppState, team_id: i64) -> WebResult<(Organization, Team)> {
    let team = db::get_team(&s.db, team_id).await?.or_404()?;
    let org = db::get_org(&s.db, team.organization_id).await?.or_404()?;
    Ok((org, team))
}

pub async fn add_team_member(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path(team_id): Path<i64>,
    Form(form): Form<AddForm>,
) -> WebResult<Markup> {
    let (org, team) = team_and_org(&s, team_id).await?;
    let email = form.email.trim();
    let role = form.role.as_str();
    let place = format!("team {} of {}", team.name, org.name);
    let outcome = if !valid_email(email) {
        Outcome::error("Enter an email address.")
    } else if !access::TEAM_ROLES.contains(&role) {
        Outcome::error("Pick a role.")
    } else if let Some(target) = db::find_user_by_email(&s.db, email).await? {
        db::set_team_member(&s.db, org.id, team.id, target.id, role).await?;
        audit(
            &s,
            &user,
            "member.add",
            &format!("{} added {} to {place} as {role}", user.email, target.email),
            org.id,
        )
        .await?;
        Outcome::default()
    } else {
        let (_, token) =
            db::create_invite(&s.db, org.id, Some(team.id), email, role, user.id).await?;
        audit(
            &s,
            &user,
            "invite.create",
            &format!("{} invited {email} to {place} as {role}", user.email),
            org.id,
        )
        .await?;
        Outcome {
            error: None,
            invite: Some((invite_link(&s, &token), email.to_owned())),
        }
    };
    team_members_section(&s, &org, &team, here, user.id, &outcome).await
}

pub async fn set_team_role(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((team_id, target_id)): Path<(i64, i64)>,
    Form(form): Form<RoleForm>,
) -> WebResult<Markup> {
    let (org, team) = team_and_org(&s, team_id).await?;
    let member = db::team_members(&s.db, team_id)
        .await?
        .into_iter()
        .find(|m| m.user_id == target_id)
        .or_404()?;
    let role = form.role.as_str();
    let outcome = if !access::TEAM_ROLES.contains(&role) {
        Outcome::error("Pick a role.")
    } else {
        if role != member.role {
            db::set_team_member(&s.db, org.id, team.id, target_id, role).await?;
            audit(
                &s,
                &user,
                "member.role",
                &format!(
                    "{} changed {} in team {} of {} from {} to {role}",
                    user.email, member.email, team.name, org.name, member.role
                ),
                org.id,
            )
            .await?;
        }
        Outcome::default()
    };
    team_members_section(&s, &org, &team, here, user.id, &outcome).await
}

pub async fn remove_team_member(
    State(s): State<AppState>,
    Extension(CurrentUser(user)): Extension<CurrentUser>,
    Extension(Here(here)): Extension<Here>,
    Path((team_id, target_id)): Path<(i64, i64)>,
) -> WebResult<Markup> {
    let (org, team) = team_and_org(&s, team_id).await?;
    if let Some(member) = db::team_members(&s.db, team_id)
        .await?
        .into_iter()
        .find(|m| m.user_id == target_id)
    {
        db::remove_team_member(&s.db, team_id, target_id).await?;
        audit(
            &s,
            &user,
            "member.remove",
            &format!(
                "{} removed {} ({}) from team {} of {}",
                user.email, member.email, member.role, team.name, org.name
            ),
            org.id,
        )
        .await?;
    }
    team_members_section(&s, &org, &team, here, user.id, &Outcome::default()).await
}

// ---------------------------------------------------------------------------
// Opening an invite link (no sign-in needed)

fn invite_link(s: &AppState, token: &str) -> String {
    format!(
        "{}{}/invite/{token}",
        s.public_url.trim_end_matches('/'),
        super::BASE
    )
}

fn invite_place(i: &db::Invite) -> String {
    match &i.team_name {
        Some(team) => format!("team {team} of {}", i.org_name),
        None => i.org_name.clone(),
    }
}

fn invite_shell(body: Markup) -> Markup {
    ui::page(
        "Invitation",
        None,
        &[Crumb::here("Invitation")],
        html! { section.card.login { (body) } },
    )
}

pub async fn invite_page(
    State(s): State<AppState>,
    Path(token): Path<String>,
) -> WebResult<Markup> {
    let Some(invite) = db::invite_by_token(&s.db, &token).await? else {
        return Ok(invite_shell(html! {
            h1 { "Invitation not valid" }
            p { "This invitation was already used, revoked, or has expired. Ask whoever invited you for a new one." }
        }));
    };
    let existing = db::find_user_by_email(&s.db, &invite.email).await?;
    Ok(invite_shell(html! {
        h1 { "Join " (invite_place(&invite)) }
        p { "You are invited as " strong { (invite.role) } ", with the email " strong { (invite.email) } "." }
        @if existing.is_some() || !s.password_login {
            p { "Sign in with that email to join; the invitation is applied when you do." }
            p { a.button.primary href="/dash" { "Sign in" } }
        } @else {
            (choose_password_form(&token, None))
        }
    }))
}

fn choose_password_form(token: &str, error: Option<&str>) -> Markup {
    html! {
        (ui::error_box(error))
        form method="post" action={ "/dash/invite/" (token) } {
            label { "Choose a password" input type="password" name="password" required minlength="8" autocomplete="new-password" autofocus; }
            label { "Repeat it" input type="password" name="confirm" required minlength="8" autocomplete="new-password"; }
            button.primary type="submit" { "Join" }
        }
    }
}

#[derive(Deserialize)]
pub struct PasswordForm {
    password: String,
    confirm: String,
}

pub async fn accept_invite(
    State(s): State<AppState>,
    jar: CookieJar,
    Path(token): Path<String>,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let Some(invite) = db::invite_by_token(&s.db, &token).await? else {
        return Ok(Redirect::to(&format!("/dash/invite/{token}")).into_response());
    };
    if !s.password_login
        || db::find_user_by_email(&s.db, &invite.email)
            .await?
            .is_some()
    {
        // Nothing to set up here: they sign in, which applies the invite.
        return Ok(Redirect::to(&format!("/dash/invite/{token}")).into_response());
    }
    let error = if form.password.len() < 8 {
        Some("Use at least 8 characters.")
    } else if form.password != form.confirm {
        Some("The two passwords differ.")
    } else {
        None
    };
    if let Some(error) = error {
        return Ok(invite_shell(html! {
            h1 { "Join " (invite_place(&invite)) }
            (choose_password_form(&token, Some(error)))
        })
        .into_response());
    }
    db::upsert_user(&s.db, &invite.email, &auth::hash_password(&form.password)?).await?;
    let user = db::find_user_by_email(&s.db, &invite.email)
        .await?
        .ok_or(WebError::NotFound)?;
    auth::accept_invites(&s, &user).await?;
    let cookie = auth::session_cookie(&s, user.id).await?;
    Ok((jar.add(cookie), Redirect::to("/dash")).into_response())
}

#[cfg(test)]
mod tests {
    use super::valid_email;

    #[test]
    fn emails() {
        assert!(valid_email("a@b.se"));
        assert!(valid_email(" patrik.q@outlook.com "));
        assert!(!valid_email("a@b"));
        assert!(!valid_email("ab.se"));
        assert!(!valid_email("a b@c.se"));
        assert!(!valid_email("a@.se"));
    }
}
