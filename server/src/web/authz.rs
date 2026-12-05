//! The dashboard's role check: one table of what each route needs, applied
//! before any handler runs. A route missing from the table is refused, so a
//! new route cannot be reachable by accident.

use axum::Extension;
use axum::extract::{MatchedPath, RawPathParams, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;

use super::{BASE, WebError};
use crate::AppState;
use crate::access::{Denied, Level, Perms};
use crate::db;

/// The signed-in user's level at what the URL points to (its organization or
/// team). Handlers use it to show only the actions the user may take.
#[derive(Debug, Clone, Copy)]
pub struct Here(pub Level);

/// What a route needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    /// Any signed-in user (their own pages: the start page, tokens, signing out).
    SignedIn,
    InstanceAdmin,
    /// A level in the organization of `/orgs/{id}`.
    Org(Level),
    /// A level in the team of `/teams/{id}`, `/services/{id}` or `/variations/{id}`.
    Team(Level),
    /// Editing the variation of `/variations/{id}`: editor for drafts, maintainer otherwise.
    EditVariation,
}

/// The table. Paths are relative to [`BASE`].
fn need(method: &Method, path: &str) -> Option<Need> {
    use Level::*;
    use Need::*;
    let m = method.as_str();
    Some(match (m, path) {
        ("GET", "/") | ("POST", "/logout") => SignedIn,
        ("GET" | "POST", "/tokens") | ("DELETE", "/tokens/{id}") => SignedIn,

        ("POST", "/orgs") => InstanceAdmin,
        ("GET", "/orgs/{id}") => Org(View),
        ("DELETE", "/orgs/{id}") => Org(Owner),
        ("POST", "/orgs/{id}/teams") | ("DELETE", "/orgs/{id}/teams/{team_id}") => Org(Admin),
        ("POST", "/orgs/{id}/members")
        | ("POST" | "DELETE", "/orgs/{id}/members/{user_id}")
        | ("DELETE", "/orgs/{id}/invites/{invite_id}") => Org(Admin),

        ("GET", "/teams/{id}") => Team(View),
        ("POST", "/teams/{id}/members") | ("POST" | "DELETE", "/teams/{id}/members/{user_id}") => {
            Team(Admin)
        }
        ("POST", "/teams/{id}/services") | ("DELETE", "/teams/{id}/services/{service_id}") => {
            Team(Maintain)
        }

        ("GET", "/services/{id}") => Team(View),
        ("POST", "/services/{id}/variations") => Team(Edit),
        (
            "GET",
            "/services/{id}/journeys"
            | "/services/{id}/journeys/paths"
            | "/services/{id}/funnels/{funnel_id}",
        ) => Team(View),
        ("POST", "/services/{id}/funnels")
        | ("POST" | "DELETE", "/services/{id}/funnels/{funnel_id}") => Team(Edit),
        ("POST", "/services/{id}/journeys/settings") => Team(Maintain),
        ("POST", "/services/{id}/params")
        | ("DELETE", "/services/{id}/params/{param_id}")
        | ("POST", "/services/{id}/keys")
        | ("DELETE", "/services/{id}/keys/{key_id}") => Team(Maintain),

        ("GET", "/variations/{id}" | "/variations/{id}/stats") => Team(View),
        // Changing status needs a maintainer; the handler checks that, since
        // the same form also saves a draft's details.
        ("POST", "/variations/{id}/status") => EditVariation,
        ("POST", "/variations/{id}/reset") => Team(Maintain),
        ("DELETE", "/variations/{id}")
        | ("POST", "/variations/{id}/variants")
        | ("POST" | "DELETE", "/variations/{id}/variants/{variant_id}")
        | ("POST", "/variations/{id}/variants/{variant_id}/control")
        | ("POST", "/variations/{id}/schema/fields")
        | ("POST" | "DELETE", "/variations/{id}/schema/fields/{index}")
        | ("POST", "/variations/{id}/schema/infer")
        | ("POST", "/variations/{id}/targeting")
        | ("POST", "/variations/{id}/conditions")
        | ("DELETE", "/variations/{id}/conditions/{index}")
        | ("POST", "/variations/{id}/overrides")
        | ("DELETE", "/variations/{id}/overrides/{override_id}") => EditVariation,
        _ => return None,
    })
}

/// Runs after `auth::require_user`, which provides the user's [`Perms`].
pub async fn authorize(
    State(state): State<AppState>,
    Extension(perms): Extension<Perms>,
    matched: MatchedPath,
    params: RawPathParams,
    mut req: Request,
    next: Next,
) -> Result<Response, WebError> {
    let path = matched
        .as_str()
        .strip_prefix(BASE)
        .unwrap_or(matched.as_str());
    let path = if path.is_empty() { "/" } else { path };
    let Some(need) = need(req.method(), path) else {
        tracing::warn!(method = %req.method(), path, "dashboard route has no role rule; refusing");
        return Err(WebError::Forbidden(
            "This page has no access rule yet, so it is closed.".into(),
        ));
    };
    let id = params
        .iter()
        .find(|(k, _)| *k == "id")
        .and_then(|(_, v)| v.parse::<i64>().ok());
    let section = path.split('/').nth(1).unwrap_or_default();

    let level = match need {
        Need::SignedIn => None,
        Need::InstanceAdmin => {
            perms.require_instance_admin().map_err(deny)?;
            Some(Level::Owner)
        }
        Need::Org(level) => {
            let org = id.ok_or(WebError::NotFound)?;
            Some(perms.require_org(org, level).map_err(deny)?)
        }
        Need::Team(_) | Need::EditVariation => {
            let id = id.ok_or(WebError::NotFound)?;
            let (org, team, status) = match section {
                "teams" => db::team_place(&state.db, id)
                    .await?
                    .map(|(o, t)| (o, t, None)),
                "services" => db::service_place(&state.db, id)
                    .await?
                    .map(|(o, t)| (o, t, None)),
                "variations" => db::variation_place(&state.db, id)
                    .await?
                    .map(|(o, t, s)| (o, t, Some(s))),
                _ => None,
            }
            .ok_or(WebError::NotFound)?;
            let level = match (need, status) {
                (Need::EditVariation, Some(status)) => Level::to_edit(&status),
                _ => level_of(need),
            };
            Some(perms.require_team(org, team, level).map_err(deny)?)
        }
    };
    if let Some(level) = level {
        req.extensions_mut().insert(Here(level));
    }
    Ok(next.run(req).await)
}

fn level_of(need: Need) -> Level {
    match need {
        Need::Org(l) | Need::Team(l) => l,
        _ => Level::View,
    }
}

fn deny(d: Denied) -> WebError {
    match d {
        Denied::Hidden => WebError::NotFound,
        Denied::Needs { need, have } => WebError::Forbidden(format!(
            "This needs the {} role, and you are {} {}. Ask an owner or admin of the organization.",
            need.role_name(),
            if have.role_name().starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            },
            have.role_name()
        )),
        Denied::InstanceAdmin => WebError::Forbidden(
            "Only instance admins (who run this Variant server) can do this.".into(),
        ),
    }
}
