//! Who may do what: organization and team roles (issue #7).
//!
//! Every check in the dashboard, the management API and MCP goes through
//! [`Perms`], so the three agree. A user's rights in a team are the higher of
//! their team role and their organization role; instance admins (who run the
//! server) have an owner's rights everywhere.
//!
//! | Action                                               | needs      |
//! |------------------------------------------------------|------------|
//! | See services, variations and results                 | viewer     |
//! | Create and edit draft variations                     | editor     |
//! | Start, pause, complete, reopen; edit non-drafts      | maintainer |
//! | Services, context parameters, API keys               | maintainer |
//! | Teams and team members, organization members         | org admin  |
//! | Owners, deleting the organization                    | org owner  |
//! | Creating organizations                               | instance admin |
//!
//! Something a user cannot see is reported as not found, so its existence
//! does not leak; something they can see but not change names the role needed.

use std::collections::HashMap;

use crate::db::{self, Db};
use crate::engine::Status;

/// What a user may do in a team or organization, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    View,
    Edit,
    Maintain,
    Admin,
    Owner,
}

impl Level {
    /// The role that grants this level, as people know it.
    pub fn role_name(self) -> &'static str {
        match self {
            Level::View => "viewer",
            Level::Edit => "editor",
            Level::Maintain => "maintainer",
            Level::Admin => "organization admin",
            Level::Owner => "organization owner",
        }
    }

    /// Editing a variation: drafts need an editor, anything that has run a maintainer.
    pub fn to_edit(status: &str) -> Level {
        if status == Status::Draft.as_str() {
            Level::Edit
        } else {
            Level::Maintain
        }
    }
}

pub const ORG_ROLES: [&str; 3] = ["owner", "admin", "member"];
pub const TEAM_ROLES: [&str; 3] = ["maintainer", "editor", "viewer"];

fn org_role_level(role: &str) -> Option<Level> {
    match role {
        "owner" => Some(Level::Owner),
        "admin" => Some(Level::Admin),
        _ => None,
    }
}

fn team_role_level(role: &str) -> Level {
    match role {
        "maintainer" => Level::Maintain,
        "editor" => Level::Edit,
        _ => Level::View,
    }
}

/// Why something is not allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    /// The user cannot see it at all: answer as if it did not exist.
    Hidden,
    /// The user can see it but needs this level to do this.
    Needs { need: Level, have: Level },
    /// Only instance admins may do this.
    InstanceAdmin,
}

impl Denied {
    /// A sentence for people and agents; `what` names the organization or team.
    pub fn message(&self, what: &str) -> String {
        match self {
            Denied::Hidden => format!("{what} does not exist or you are not a member of it"),
            Denied::Needs { need, have } => format!(
                "this needs the {} role in {what}, and you are {} {}; ask an owner or admin of the organization",
                need.role_name(),
                article(have.role_name()),
                have.role_name()
            ),
            Denied::InstanceAdmin => {
                "only instance admins (who run this Variant server) can do this".into()
            }
        }
    }
}

fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// A user's rights, loaded once per request.
#[derive(Debug, Clone)]
pub struct Perms {
    pub user_id: i64,
    pub instance_admin: bool,
    orgs: HashMap<i64, String>,
    /// team id -> (organization id, role)
    teams: HashMap<i64, (i64, String)>,
}

impl Perms {
    /// A user with no roles at all (sees nothing).
    pub fn without_roles(user_id: i64) -> Self {
        Self {
            user_id,
            instance_admin: false,
            orgs: HashMap::new(),
            teams: HashMap::new(),
        }
    }

    pub async fn load(db: &Db, user_id: i64) -> db::Result<Self> {
        let m = db::memberships(db, user_id).await?;
        Ok(Self {
            user_id,
            instance_admin: m.is_admin,
            orgs: m.orgs.into_iter().collect(),
            teams: m.teams.into_iter().map(|(t, o, r)| (t, (o, r))).collect(),
        })
    }

    /// The user's role in an organization, as stored ("owner", "admin", "member").
    pub fn org_role(&self, org_id: i64) -> Option<&str> {
        self.orgs.get(&org_id).map(String::as_str)
    }

    /// The user's own role in a team, as stored.
    pub fn team_role(&self, team_id: i64) -> Option<&str> {
        self.teams.get(&team_id).map(|(_, r)| r.as_str())
    }

    /// What the user may do with the organization itself; `None` if they cannot see it.
    /// Members of any of its teams see it (and only those teams).
    pub fn org_level(&self, org_id: i64) -> Option<Level> {
        if self.instance_admin {
            return Some(Level::Owner);
        }
        match self.orgs.get(&org_id) {
            Some(role) => Some(org_role_level(role).unwrap_or(Level::View)),
            None => self
                .teams
                .values()
                .any(|(o, _)| *o == org_id)
                .then_some(Level::View),
        }
    }

    /// What the user may do in a team; `None` if they cannot see it.
    pub fn team_level(&self, org_id: i64, team_id: i64) -> Option<Level> {
        if self.instance_admin {
            return Some(Level::Owner);
        }
        let from_org = self.orgs.get(&org_id).and_then(|r| org_role_level(r));
        let from_team = self.teams.get(&team_id).map(|(_, r)| team_role_level(r));
        from_org.max(from_team)
    }

    pub fn require_org(&self, org_id: i64, need: Level) -> Result<Level, Denied> {
        check(self.org_level(org_id), need)
    }

    pub fn require_team(&self, org_id: i64, team_id: i64, need: Level) -> Result<Level, Denied> {
        check(self.team_level(org_id, team_id), need)
    }

    pub fn require_instance_admin(&self) -> Result<(), Denied> {
        if self.instance_admin {
            Ok(())
        } else {
            Err(Denied::InstanceAdmin)
        }
    }

    pub fn can_see_team(&self, org_id: i64, team_id: i64) -> bool {
        self.team_level(org_id, team_id).is_some()
    }

    pub fn can_see_org(&self, org_id: i64) -> bool {
        self.org_level(org_id).is_some()
    }
}

fn check(have: Option<Level>, need: Level) -> Result<Level, Denied> {
    match have {
        None => Err(Denied::Hidden),
        Some(have) if have >= need => Ok(have),
        Some(have) => Err(Denied::Needs { need, have }),
    }
}

/// Who may give which organization role: only owners make or unmake owners.
pub fn may_assign_org_role(actor: Level, current: Option<&str>, new: Option<&str>) -> bool {
    let touches_owner = current == Some("owner") || new == Some("owner");
    actor >= Level::Admin && (!touches_owner || actor >= Level::Owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(admin: bool, orgs: &[(i64, &str)], teams: &[(i64, i64, &str)]) -> Perms {
        Perms {
            user_id: 1,
            instance_admin: admin,
            orgs: orgs.iter().map(|(o, r)| (*o, r.to_string())).collect(),
            teams: teams
                .iter()
                .map(|(t, o, r)| (*t, (*o, r.to_string())))
                .collect(),
        }
    }

    #[test]
    fn levels_combine_org_and_team_roles() {
        let p = perms(false, &[(1, "member")], &[(10, 1, "editor")]);
        assert_eq!(p.team_level(1, 10), Some(Level::Edit));
        assert_eq!(p.team_level(1, 11), None, "other teams stay hidden");
        assert_eq!(p.org_level(1), Some(Level::View));
        assert_eq!(p.org_level(2), None);

        let p = perms(false, &[(1, "admin")], &[(10, 1, "viewer")]);
        assert_eq!(p.team_level(1, 10), Some(Level::Admin));
        assert_eq!(p.team_level(1, 11), Some(Level::Admin));

        let p = perms(true, &[], &[]);
        assert_eq!(p.team_level(5, 50), Some(Level::Owner));
    }

    #[test]
    fn team_members_see_the_org_without_an_org_role() {
        let p = perms(false, &[], &[(10, 1, "viewer")]);
        assert_eq!(p.org_level(1), Some(Level::View));
        assert_eq!(
            p.require_org(1, Level::Admin),
            Err(Denied::Needs {
                need: Level::Admin,
                have: Level::View
            })
        );
    }

    #[test]
    fn only_owners_touch_owners() {
        assert!(may_assign_org_role(
            Level::Admin,
            Some("member"),
            Some("admin")
        ));
        assert!(!may_assign_org_role(
            Level::Admin,
            Some("member"),
            Some("owner")
        ));
        assert!(!may_assign_org_role(Level::Admin, Some("owner"), None));
        assert!(may_assign_org_role(
            Level::Owner,
            Some("owner"),
            Some("admin")
        ));
        assert!(!may_assign_org_role(Level::Maintain, None, Some("member")));
    }

    #[test]
    fn messages_name_the_role() {
        let d = Denied::Needs {
            need: Level::Maintain,
            have: Level::Edit,
        };
        assert_eq!(
            d.message("team acme/web"),
            "this needs the maintainer role in team acme/web, and you are an editor; ask an owner or admin of the organization"
        );
    }
}
