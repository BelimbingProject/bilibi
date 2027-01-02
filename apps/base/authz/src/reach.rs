//! Record reach (#683): how far a grant of a capability reaches into the
//! records it guards. A role gives a capability with reach `own` (records
//! the account owns), `team` (also records owned by someone in one of its
//! Core teams, or filed under one of its teams) or `all`. Only a capability
//! whose owner opted in with `CapabilityDefinition::with_reach` carries less
//! than `all`. The owner names the field that holds a record's owner (and
//! optionally its team) and applies [`Reach::predicate`] in every read; Grid
//! does it for every declared table, so lists, reports and search share it.
//!
//! Reach only narrows: it is applied on top of the owner's own tenant and
//! company filters (ADR 19), never instead of them. It is read live with the
//! decision.
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, Scope};

/// The group source whose members share "my team's" records: Core teams,
/// whose members Authz keeps in `authz_group_members` (Group roles).
pub const TEAM_SOURCE: &str = "team";

/// How far a grant reaches. Ordered: `Own < Team < All`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Reach {
    /// Records the account owns.
    Own,
    /// Records the account owns, records owned by a member of one of its
    /// teams, and records filed under one of its teams.
    Team,
    /// Every record the capability opens.
    All,
}
impl Reach {
    pub const EVERY: [Reach; 3] = [Reach::Own, Reach::Team, Reach::All];
    /// The stored and agent-facing code: `own`, `team`, `all`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::Team => "team",
            Self::All => "all",
        }
    }
    pub fn parse(code: &str) -> Option<Self> {
        Self::EVERY.into_iter().find(|reach| reach.code() == code)
    }
    /// How a person reads it beside a permission.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Own => "Mine",
            Self::Team => "My team's",
            Self::All => "All",
        }
    }
    pub(crate) fn from_rank(rank: i32) -> Self {
        match rank {
            2.. => Self::All,
            1 => Self::Team,
            _ => Self::Own,
        }
    }
    /// The records this reach admits, as a SQL condition for the owner's
    /// own statement. `owner` (and `team`) are column expressions from the
    /// owner's static declaration, never request input. The statement binds
    /// the tenant as `$1` and the reader's account as `$2`, as Grid sources
    /// and every owner read do. `All` is `true`. It is never NULL: a row
    /// with no owner or no team is simply not admitted by that part.
    pub fn predicate(self, owner: &str, team: Option<&str>) -> String {
        match self {
            Self::All => "true".to_owned(),
            Self::Own => format!("COALESCE({owner} = $2, false)"),
            Self::Team => {
                let mut sql = format!(
                    "COALESCE({owner} = $2 OR {owner} IN (SELECT o.user_id FROM authz_group_members m JOIN authz_group_members o ON o.tenant_id = m.tenant_id AND o.source = m.source AND o.group_id = m.group_id WHERE m.tenant_id = $1 AND m.user_id = $2 AND m.source = '{TEAM_SOURCE}')"
                );
                if let Some(team) = team {
                    sql.push_str(&format!(
                        " OR {team} IN (SELECT m.group_id FROM authz_group_members m WHERE m.tenant_id = $1 AND m.user_id = $2 AND m.source = '{TEAM_SOURCE}')"
                    ));
                }
                sql.push_str(", false)");
                sql
            }
        }
    }
}
impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// How far the reader holds `key` now, unlogged: `None` when the key is not
/// held (as [`crate::holds_proof`] answers it), the widest reach of the
/// grants that give it otherwise. A direct allow's reach caps the roles;
/// grant-all reaches all; a key that does not support reach is `All` when
/// held. A named principal's
/// scope holds nothing here, as for `holds_proof`. Read it in the same
/// transaction as the records it filters.
pub async fn reach_proof(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
) -> Result<Option<Reach>> {
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    if scope.principal().is_some() {
        return Ok(None);
    }
    let judged = crate::user_judgement(
        client,
        scope,
        key,
        scope.current_company().map(|id| id.get()),
        false,
    )
    .await?;
    Ok(judged.decision.allowed.then_some(judged.reach))
}

/// What `reach` says about a record before any team is read: `All` admits
/// it, and a record with nothing the reach could match is refused. `None`
/// means [`Reach::predicate`] decides. A record with no owner can only be
/// matched by the team it is filed under, which "my team's" reads.
fn settled(reach: Reach, owner: Option<i64>, team: Option<i64>) -> Option<bool> {
    match reach {
        Reach::All => Some(true),
        Reach::Own if owner.is_none() => Some(false),
        Reach::Team if owner.is_none() && team.is_none() => Some(false),
        Reach::Own | Reach::Team => None,
    }
}

/// Whether the reader's reach on `key` admits a record owned by `owner`
/// and filed under `team`, for an owner's write recheck inside its
/// transaction. It admits what [`Reach::predicate`] admits in a read: a
/// record with no owner is admitted by `All` reach, and by "my team's" when
/// it is filed under one of the reader's teams.
pub async fn reach_admits(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    owner: Option<i64>,
    team: Option<i64>,
) -> Result<bool> {
    let Some(reach) = reach_proof(client, scope, key).await? else {
        return Ok(false);
    };
    if let Some(admitted) = settled(reach, owner, team) {
        return Ok(admitted);
    }
    let sql = format!(
        "SELECT {} FROM (SELECT $1::bigint AS tenant, $2::bigint AS usr, $3::bigint AS owner, $4::bigint AS team) r",
        reach.predicate("r.owner", Some("r.team"))
    );
    Ok(client
        .query_opt(&sql, &[&scope.tenant(), &scope.user(), &owner, &team])
        .await?
        .is_some_and(|row| row.get::<_, bool>(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Effective;

    #[test]
    fn nobody_gives_a_permission_further_than_they_hold_it() {
        let held = Effective {
            allowed: ["sales.order.view", "sales.order.edit"].into(),
            reach: [("sales.order.view", Reach::Team)].into(),
            ..Effective::default()
        };
        assert!(held.reaches("sales.order.view", Reach::Own));
        assert!(held.reaches("sales.order.view", Reach::Team));
        assert!(!held.reaches("sales.order.view", Reach::All));
        // Held without a stated reach: every record.
        assert!(held.reaches("sales.order.edit", Reach::All));
        assert_eq!(held.reach_of("sales.order.delete"), None);
        assert!(!held.reaches("sales.order.delete", Reach::Own));
    }

    #[test]
    fn an_unowned_record_filed_under_a_team_is_left_to_the_team_check() {
        // "My team's" reads the team a record is filed under, so a record
        // nobody owns yet is not refused before that read.
        assert_eq!(settled(Reach::Team, None, Some(7)), None);
        assert_eq!(settled(Reach::Team, Some(3), None), None);
        // Nothing to match: refused without a read.
        assert_eq!(settled(Reach::Team, None, None), Some(false));
        assert_eq!(settled(Reach::Own, None, Some(7)), Some(false));
        assert_eq!(settled(Reach::Own, Some(3), Some(7)), None);
        // All admits every record, owned or not.
        assert_eq!(settled(Reach::All, None, None), Some(true));
    }

    #[test]
    fn a_stored_reach_reads_back_and_an_unknown_one_is_refused() {
        for (rank, reach) in (0..).zip(Reach::EVERY) {
            assert_eq!(Reach::parse(reach.code()), Some(reach));
            assert_eq!(Reach::from_rank(rank), reach);
        }
        assert_eq!(Reach::parse("everything"), None);
        // An unexpected low rank narrows.
        assert_eq!(Reach::from_rank(-1), Reach::Own);
    }
}
