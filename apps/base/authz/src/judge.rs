//! What the grants read for one key decide, with no database: deny wins, how
//! far an allow reaches, and what an impersonated session may do.
use crate::{account::Facts, Decision, Reach};

/// One live user decision and the reach it carries.
#[derive(Clone)]
pub(crate) struct Judged {
    pub(crate) decision: Decision,
    /// The group a role came from, for the decision log.
    pub(crate) via: Option<String>,
    /// How far an allow reaches (`All` for a key without reach, or a deny).
    pub(crate) reach: Reach,
}
/// The reason of an allow that only a group's role (a Core team's) carried.
pub(crate) const GROUP_ROLE: &str = "group_role_capability";
/// Deny wins over every allow; an allow names the grant that carried it.
/// Grant-all is a staff role: it never satisfies a portal capability, which
/// needs a direct allow or a role that lists it (ADR 16). When the key
/// supports reach, a direct allow reaches as far as it says, capping every
/// role and team role; otherwise grant-all reaches all and a role grant as
/// far as the widest role that gives the key.
pub(crate) fn judge(facts: &Facts, portal: bool, ranged: bool) -> Judged {
    let ranked = |rank: Option<i32>| {
        if ranged {
            Reach::from_rank(rank.unwrap_or(2))
        } else {
            Reach::All
        }
    };
    let (decision, reach) = if facts.denied {
        (Decision::deny("denied_explicitly"), Reach::All)
    } else if facts.direct.is_some() {
        (Decision::allow("direct_capability"), ranked(facts.direct))
    } else if facts.grant_all && !portal {
        (Decision::allow("grant_all"), Reach::All)
    } else if facts.role {
        (Decision::allow("role_capability"), ranked(facts.rank))
    } else if facts.via.is_some() {
        (Decision::allow(GROUP_ROLE), ranked(facts.rank))
    } else {
        (Decision::deny("denied_missing_capability"), Reach::All)
    };
    let via = (decision.reason == GROUP_ROLE)
        .then(|| facts.via.clone())
        .flatten();
    Judged {
        decision,
        via,
        reach,
    }
}
/// Both identities must allow the capability. Preserve an explicit denial as
/// the reason even when the other identity also lacks the capability.
pub(crate) fn intersection(viewed: Decision, impersonator: Decision) -> Decision {
    if viewed.reason == "denied_explicitly" || impersonator.reason == "denied_explicitly" {
        Decision::deny("denied_explicitly")
    } else if !viewed.allowed {
        viewed
    } else if !impersonator.allowed {
        impersonator
    } else {
        viewed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A live staff account with no grant on the key.
    fn nothing() -> Facts {
        Facts {
            live: true,
            operator: false,
            denied: false,
            direct: None,
            grant_all: false,
            role: false,
            via: None,
            rank: None,
        }
    }

    #[test]
    fn no_grant_is_refused() {
        let judged = judge(&nothing(), false, false);
        assert_eq!(judged.decision, Decision::deny("denied_missing_capability"));
    }

    #[test]
    fn a_direct_deny_wins_over_every_allow() {
        let facts = Facts {
            denied: true,
            direct: Some(2),
            grant_all: true,
            role: true,
            via: Some("team A".to_owned()),
            rank: Some(2),
            ..nothing()
        };
        for portal in [false, true] {
            let judged = judge(&facts, portal, true);
            assert_eq!(judged.decision, Decision::deny("denied_explicitly"));
            assert_eq!(judged.via, None);
        }
    }

    #[test]
    fn a_full_access_role_never_opens_a_portal_capability() {
        let facts = Facts {
            grant_all: true,
            ..nothing()
        };
        assert!(judge(&facts, false, false).decision.allowed);
        assert!(!judge(&facts, true, false).decision.allowed);
    }

    #[test]
    fn a_direct_allow_caps_the_reach_of_every_role() {
        let facts = Facts {
            direct: Some(0),
            grant_all: true,
            role: true,
            rank: Some(2),
            ..nothing()
        };
        assert_eq!(judge(&facts, false, true).reach, Reach::Own);
        // A key without reach has nothing to narrow.
        assert_eq!(judge(&facts, false, false).reach, Reach::All);
    }

    #[test]
    fn a_role_reaches_as_far_as_it_says_and_a_group_role_names_its_group() {
        let role = Facts {
            role: true,
            rank: Some(1),
            ..nothing()
        };
        assert_eq!(judge(&role, false, true).reach, Reach::Team);
        let group = Facts {
            via: Some("team A".to_owned()),
            rank: Some(0),
            ..nothing()
        };
        let judged = judge(&group, false, true);
        assert_eq!(judged.decision, Decision::allow(GROUP_ROLE));
        assert_eq!(judged.via.as_deref(), Some("team A"));
        assert_eq!(judged.reach, Reach::Own);
    }

    #[test]
    fn impersonating_allows_only_what_both_accounts_hold() {
        let allow = Decision::allow("role_capability");
        let missing = Decision::deny("denied_missing_capability");
        let denied = Decision::deny("denied_explicitly");
        assert!(intersection(allow, allow).allowed);
        for (viewed, operator) in [(allow, missing), (missing, allow), (missing, missing)] {
            assert_eq!(intersection(viewed, operator), missing);
        }
        for other in [allow, missing, denied] {
            assert_eq!(intersection(denied, other), denied);
            assert_eq!(intersection(other, denied), denied);
        }
    }
}
