//! Bulk reads for a Domain that groups many people or teams at once (a
//! forecast by team): one query per chunk instead of one per person or team,
//! on the caller's connection, under the same `teams.view` check and the same
//! visibility as the single reads they stand in for.
use crate::access::{reach, seen};
use crate::facade::{distinct, Membership, Teams, MAX_CHOICES};
use crate::VIEW;
use bilibi_authz::authorize_key;
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use std::collections::BTreeMap;
use tokio_postgres::GenericClient;

/// How many people or teams one lookup query names; a longer list runs as
/// several queries, so no statement carries an unbounded array.
const CHUNK: usize = 500;

impl Teams {
    /// The teams each of `users` belongs to: for every distinct id, exactly
    /// what [`Teams::teams_of`] answers for it (the teams the reader may see,
    /// by name, at most 500), and an empty list for a person in none.
    pub async fn teams_of_many(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        users: &[i64],
    ) -> Result<BTreeMap<i64, Vec<Membership>>> {
        authorize_key(client, scope, VIEW).await?;
        let users = distinct(users);
        let mut found: BTreeMap<i64, Vec<Membership>> =
            users.iter().map(|user| (*user, Vec::new())).collect();
        if users.is_empty() {
            return Ok(found);
        }
        let reach = reach(client, scope).await?;
        let sql = format!(
            "SELECT x.user_id,t.id,t.name,t.kind,t.company_id,t.lead FROM unnest($2::bigint[]) x(user_id) CROSS JOIN LATERAL ( \
               SELECT t.id,t.name,t.kind,t.company_id,m.lead FROM core_team_members m JOIN core_teams t ON t.tenant_id=m.tenant_id AND t.id=m.team_id \
               WHERE m.tenant_id=$1 AND m.user_id=x.user_id AND {} ORDER BY lower(t.name),t.id LIMIT $3) t \
             ORDER BY x.user_id,lower(t.name),t.id",
            seen("t", "$4")
        );
        for chunk in users.chunks(CHUNK) {
            for row in client
                .query(&sql, &[&scope.tenant(), &chunk, &MAX_CHOICES, &reach])
                .await?
            {
                found.entry(row.get(0)).or_default().push(Membership {
                    team_id: row.get(1),
                    name: row.get(2),
                    kind: row.get(3),
                    company_id: row.get(4),
                    lead: row.get(5),
                });
            }
        }
        Ok(found)
    }
    /// The names of the teams among `ids` the reader may see, as
    /// [`Teams::get`] reads them. A hidden or unknown id is left out, never
    /// named, just as `get` answers `NotFound` for it.
    pub async fn named(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, String>> {
        authorize_key(client, scope, VIEW).await?;
        let ids = distinct(ids);
        let mut names = BTreeMap::new();
        if ids.is_empty() {
            return Ok(names);
        }
        let reach = reach(client, scope).await?;
        let sql = format!(
            "SELECT t.id,t.name FROM core_teams t WHERE t.tenant_id=$1 AND t.id=ANY($2) AND {}",
            seen("t", "$3")
        );
        for chunk in ids.chunks(CHUNK) {
            for row in client
                .query(&sql, &[&scope.tenant(), &chunk, &reach])
                .await?
            {
                names.insert(row.get(0), row.get(1));
            }
        }
        Ok(names)
    }
}
