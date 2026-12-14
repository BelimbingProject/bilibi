//! The tree of teams: one parent each, no loops, at most [`MAX_DEPTH`]
//! levels, and distinct names among siblings.
use crate::access::{load_visible, reach, seen};
use crate::facade::{invalid, FieldErrors, MAX_CHOICES, MAX_DEPTH};
use bilibi_database::{MutationTransaction, Result};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// Serializes changes to the tree of one tenant's teams.
pub(crate) async fn tree_lock(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
    tx.sql()
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended('core/team.tree', $1))",
            &[&scope.tenant()],
        )
        .await?;
    Ok(())
}
/// Why `parent` cannot hold `team` (a new team when `None`): missing, the
/// team itself or one below it, or too deep.
pub(crate) async fn parent_refusal(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    team: Option<i64>,
    parent: i64,
) -> Result<Option<FieldErrors>> {
    let reach = reach(client, scope).await?;
    if load_visible(client, scope, parent, &reach).await.is_err() {
        return Ok(Some(invalid("parent_id", "Choose a team from the list.")));
    }
    // How many levels the parent sits at (1 for a top team), and whether the
    // moving team is among its ancestors.
    let row = client
        .query_opt(
            "WITH RECURSIVE up(id,parent_id,depth) AS (SELECT id,parent_id,1 FROM core_teams WHERE tenant_id=$1 AND id=$2 \
               UNION ALL SELECT t.id,t.parent_id,up.depth+1 FROM up JOIN core_teams t ON t.tenant_id=$1 AND t.id=up.parent_id WHERE up.depth<=$4) \
             SELECT max(depth), bool_or(id=$3) FROM up HAVING count(*)>0",
            &[&scope.tenant(), &parent, &team.unwrap_or(0), &(MAX_DEPTH + 1)],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Some(invalid("parent_id", "Choose a team from the list.")));
    };
    let depth: i32 = row.get(0);
    let cycle: bool = row.get::<_, Option<bool>>(1).unwrap_or(false);
    if cycle {
        return Ok(Some(invalid(
            "parent_id",
            "A team cannot sit under itself or one of its own sub-teams.",
        )));
    }
    // The moving team's own levels below it count too.
    let height: i32 = match team {
        None => 1,
        Some(team) => client
            .query_one(
                "WITH RECURSIVE down(id,depth) AS (SELECT id,1 FROM core_teams WHERE tenant_id=$1 AND id=$2 \
                   UNION ALL SELECT t.id,down.depth+1 FROM down JOIN core_teams t ON t.tenant_id=$1 AND t.parent_id=down.id WHERE down.depth<=$3) \
                 SELECT max(depth) FROM down",
                &[&scope.tenant(), &team, &(MAX_DEPTH + 1)],
            )
            .await?
            .get::<_, Option<i32>>(0)
            .unwrap_or(1),
    };
    Ok((depth + height > MAX_DEPTH).then(|| {
        invalid(
            "parent_id",
            &format!("Teams nest at most {MAX_DEPTH} levels deep."),
        )
    }))
}
pub(crate) async fn sibling_taken(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    team: Option<i64>,
    parent: Option<i64>,
    name: &str,
) -> Result<bool> {
    let reach = reach(client, scope).await?;
    Ok(client
        .query_opt(
            &format!(
                "SELECT 1 FROM core_teams t WHERE t.tenant_id=$1 AND coalesce(t.parent_id,0)=coalesce($2::bigint,0) AND lower(t.name)=lower($3) AND t.id<>$4 AND {}",
                seen("t", "$5")
            ),
            &[&scope.tenant(), &parent, &name, &team.unwrap_or(0), &reach],
        )
        .await?
        .is_some())
}
/// Visible teams that may sit above `team` (or a new team when `None`):
/// leaves out `team` itself, its own sub-teams at any depth, and any team
/// already deep enough that nesting under it would pass [`MAX_DEPTH`].
pub(crate) async fn parent_choices(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    team: Option<i64>,
) -> Result<Vec<(i64, String)>> {
    let reach = reach(client, scope).await?;
    let team_id = team.unwrap_or(0);
    let rows = client
        .query(
            &format!(
                "WITH RECURSIVE \
                   tree(id,depth) AS ( \
                     SELECT t.id,1 FROM core_teams t WHERE t.tenant_id=$1 AND t.parent_id IS NULL \
                     UNION ALL \
                     SELECT c.id,tree.depth+1 FROM tree JOIN core_teams c ON c.tenant_id=$1 AND c.parent_id=tree.id WHERE tree.depth<=$4 \
                   ), \
                   down(id,depth) AS ( \
                     SELECT id,1 FROM core_teams WHERE tenant_id=$1 AND id=$2 \
                     UNION ALL \
                     SELECT t.id,down.depth+1 FROM down JOIN core_teams t ON t.tenant_id=$1 AND t.parent_id=down.id WHERE down.depth<=$4 \
                   ), \
                   height AS (SELECT COALESCE((SELECT max(depth) FROM down),1) AS h) \
                 SELECT t.id,t.name \
                 FROM core_teams t \
                 LEFT JOIN tree ON tree.id=t.id \
                 CROSS JOIN height \
                 WHERE t.tenant_id=$1 AND {} \
                   AND t.id NOT IN (SELECT id FROM down) \
                   AND COALESCE(tree.depth,1)+height.h<=$5 \
                 ORDER BY lower(t.name),t.id LIMIT $6",
                seen("t", "$3")
            ),
            &[
                &scope.tenant(),
                &team_id,
                &reach,
                &(MAX_DEPTH + 1),
                &MAX_DEPTH,
                &MAX_CHOICES,
            ],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}
