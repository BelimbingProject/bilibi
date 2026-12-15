//! The `team` record kind and the `teams` Grid table, so other modules can
//! point at a team and lists can pick its columns.
use bilibi_database::Error;
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};
struct TeamRecords;
static RECORDS: TeamRecords = TeamRecords;
impl RecordOwner for TeamRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            match bilibi_authz::authorize_proof(client, scope, crate::VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(Access::Forbidden),
                Err(e) => return Err(e),
            }
            let Ok(id) = id.parse::<i64>() else {
                return Ok(Access::NotFound);
            };
            let reach = crate::access::reach(client, scope).await?;
            Ok(
                if client
                    .query_opt(
                        &format!(
                            "SELECT t.id FROM core_teams t WHERE t.tenant_id=$1 AND t.id=$2 AND {}",
                            crate::access::seen("t", "$3")
                        ),
                        &[&scope.tenant(), &id, &reach],
                    )
                    .await?
                    .is_some()
                {
                    Access::Readable
                } else {
                    Access::NotFound
                },
            )
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Ok(id) = raw.parse::<i64>() {
                    by_id.entry(id).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            match bilibi_authz::authorize_proof(client, scope, crate::VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(BTreeSet::new()),
                Err(e) => return Err(e),
            }
            let reach = crate::access::reach(client, scope).await?;
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let mut readable = BTreeSet::new();
            for row in client
                .query(
                    &format!(
                        "SELECT t.id FROM core_teams t WHERE t.tenant_id=$1 AND t.id=ANY($2) AND {}",
                        crate::access::seen("t", "$3")
                    ),
                    &[&scope.tenant(), &wanted, &reach],
                )
                .await?
            {
                let id: i64 = row.get(0);
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}
bilibi_records::declare!(
    "core/team",
    RecordKind::new("team", "teams", &RECORDS).page("/teams/{id}")
);
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[TableDecl::new(
        "teams",
        "Teams",
        crate::VIEW,
        Source::tenant(
            "SELECT t.id,t.name,t.kind,(SELECT p.id FROM core_teams p WHERE p.tenant_id=t.tenant_id AND p.id=t.parent_id AND (p.company_id IS NULL OR EXISTS(SELECT 1 FROM user_desks d JOIN users u ON u.tenant_id=d.tenant_id AND u.person_id=d.person_id WHERE d.tenant_id=p.tenant_id AND d.company_id=p.company_id AND u.id=$2 AND u.kind='staff'))) AS parent_id,t.company_id,t.version,t.created_at,t.search_vector FROM core_teams t WHERE t.tenant_id=$1 AND (t.company_id IS NULL OR EXISTS(SELECT 1 FROM user_desks d JOIN users u ON u.tenant_id=d.tenant_id AND u.person_id=d.person_id WHERE d.tenant_id=t.tenant_id AND d.company_id=t.company_id AND u.id=$2 AND u.kind='staff'))",
        ),
        "id",
        &[
            Field::new("id", "ID", FieldType::Integer).protected(),
            Field::new("name", "Label", FieldType::String).protected(),
            Field::new("kind", "Kind", FieldType::String)
                .picklist(crate::KINDS)
                .protected(),
            Field::new("parent_id", "Parent team ID", FieldType::Integer).protected(),
            Field::new("company_id", "Company ID", FieldType::Integer).protected(),
            Field::new("version", "Version", FieldType::Integer).protected(),
            Field::new("created_at", "Created", FieldType::DateTime).protected(),
            Field::new("search_vector", "Search terms", FieldType::String).hidden(),
        ],
    )
    .label_field("name")
    .time_field("created_at")
    .record_types(&["team"]).list_address(crate::LIST_PATH)],
    links: &[],
};
bilibi_grid::contribute!("core/team", "team.grid", &GRID);

static SEARCH: bilibi_search::Searchable =
    bilibi_search::Searchable::new("teams", "name", "search_vector", "/teams/{id}")
        .title_trigrams()
        .subtitle(&["kind"])
        .normalized();
bilibi_search::contribute!("core/team", "team.search", &SEARCH);
