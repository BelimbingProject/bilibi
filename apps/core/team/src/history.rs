//! The History of the team pages.
use crate::{access, MANAGE, PAGES};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/team",
    PAGES,
    ["record"],
    Shows::Owner {
        owner: &Managers,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/team",
    PAGES,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);

bilibi_authz::history_names!("core/team", ["team"], [("parent_id", "teams")]);

/// Whoever may manage teams and works in the team's company.
struct Managers;
impl HistoryOwner for Managers {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(id) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
                return Ok(None);
            };
            let trail = Trail::record(&["team", "team_member", "team_role"], id.to_string());
            if reader == Reader::Auditor {
                return Ok(Some(trail));
            }
            if !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(None);
            }
            let client = db.get().await?;
            let team = match access::load(&**client, scope, id, false).await {
                Ok(team) => team,
                Err(Error::Forbidden | Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            };
            match access::authorize_team(&**client, scope, team.company_id, false).await {
                Ok(None) => {}
                Ok(Some(_)) | Err(Error::Forbidden | Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            }
            // The page names no parent team the reader does not see.
            let reach = access::reach(&**client, scope).await?;
            let unseen = client
                .query_opt(
                    &format!(
                        "SELECT 1 FROM core_teams p WHERE p.tenant_id=$1 AND NOT {} LIMIT 1",
                        access::seen("p", "$2")
                    ),
                    &[&scope.tenant(), &reach],
                )
                .await?
                .is_some();
            Ok(Some(if unseen {
                trail.hiding(&["parent_id"])
            } else {
                trail
            }))
        })
    }
}
