//! Tenancy's naming directory (`PartyProofs::bind_directory`, K15): the
//! companies a Base picker may offer and the target proof a Base binder asks
//! for, on the caller's sealed connection.
use crate::{
    contributions::TENANT_WIDE,
    organisation::{display_name, escape_like, reaches, ARCHIVED},
};
use bilibi_authz::{authorize_proof, decide_proof};
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{
    NamedOrganisation, OrganisationDirectory, OrganisationSearch, ProofClient, ProofFuture,
    ReadClient, Scope,
};

/// `selectable` and `target` are `Company.list_selectable_companies/2` and
/// `authorize_company_target/3`: the operation capability now, and the
/// current company unless `admin.company.tenant-wide.manage` widens the
/// reach to the whole tenant. `work_target` proves operational work access
/// through [`crate::authorize_work_target`]. Archived companies are flagged,
/// never hidden from `in_scope`, and never offered by `selectable`.
pub struct Directory;

const NAMED_SQL: &str =
    "SELECT id,name,legal_name,status FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL";

fn named(row: &tokio_postgres::Row) -> Result<NamedOrganisation> {
    let legal_name: Option<String> = row.get(2);
    let name: String = row.get(1);
    let status: String = row.get(3);
    let archived = status == ARCHIVED;
    Ok(NamedOrganisation {
        id: OrganisationId::new(row.get(0)).map_err(|_| Error::Internal)?,
        name: display_name(legal_name.as_deref(), &name),
        status,
        archived,
    })
}

/// The live companies of the tenant, or only those among `ids`, without the
/// archived ones when `unarchived`; the filter runs in SQL.
async fn named_in_scope(
    client: &dyn ProofClient,
    scope: &Scope,
    ids: Option<Vec<i64>>,
    unarchived: bool,
) -> Result<Vec<NamedOrganisation>> {
    named_matching(client, scope, ids, unarchived, None).await
}

/// `named_in_scope` narrowed by a picker's search: the text and the limit
/// apply in SQL, so the answer never holds more than `limit` companies.
async fn named_matching(
    client: &dyn ProofClient,
    scope: &Scope,
    ids: Option<Vec<i64>>,
    unarchived: bool,
    search: Option<OrganisationSearch<'_>>,
) -> Result<Vec<NamedOrganisation>> {
    // A tenant-setup scope names only the tenant's own companies (ADR 36).
    let ids = match crate::setup::own_companies(client, scope).await? {
        Some(own) => Some(match ids {
            Some(ids) => ids.into_iter().filter(|id| own.contains(id)).collect(),
            None => own,
        }),
        None => ids,
    };
    let ids = match search.and_then(|search| search.among) {
        Some(among) => {
            let among: Vec<i64> = among.iter().map(|id| id.get()).collect();
            Some(match ids {
                Some(ids) => among.into_iter().filter(|id| ids.contains(id)).collect(),
                None => among,
            })
        }
        None => ids,
    };
    let pattern = search
        .map(|search| search.text.trim())
        .filter(|text| !text.is_empty())
        .map(|text| format!("%{}%", escape_like(text)));
    let limit = search.map(|search| i64::try_from(search.limit).unwrap_or(i64::MAX));
    // The proof connection answers one row; a tenant's companies arrive as
    // one JSON array of tenant-scoped rows, never as client input.
    let rows: serde_json::Value = client
        .query_opt(
            "SELECT COALESCE(json_agg(json_build_object('id',id,'name',name,'legal_name',legal_name,'status',status) ORDER BY id),'[]'::json) FROM (\
             SELECT id,name,legal_name,status FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND ($2::bigint[] IS NULL OR id=ANY($2)) AND NOT ($3 AND status=$4) \
             AND ($5::text IS NULL OR lower(name) LIKE lower($5) OR lower(legal_name) LIKE lower($5) OR lower(code) LIKE lower($5)) \
             ORDER BY lower(CASE WHEN btrim(coalesce(legal_name,''))<>'' THEN legal_name ELSE name END),id LIMIT $6) c",
            &[&scope.tenant(), &ids, &unarchived, &ARCHIVED, &pattern, &limit],
        )
        .await?
        .map(|row| row.get(0))
        .unwrap_or(serde_json::Value::Array(Vec::new()));
    let mut companies = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let id = row
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .ok_or(Error::Internal)?;
        let name = row
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or(Error::Internal)?;
        let legal_name = row.get("legal_name").and_then(serde_json::Value::as_str);
        let status = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .ok_or(Error::Internal)?;
        companies.push(NamedOrganisation {
            id: OrganisationId::new(id).map_err(|_| Error::Internal)?,
            name: display_name(legal_name, name),
            status: status.to_owned(),
            archived: status == ARCHIVED,
        });
    }
    companies.sort_by_cached_key(|company| (company.name.to_lowercase(), company.id.get()));
    Ok(companies)
}

impl OrganisationDirectory for Directory {
    fn in_scope<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(named_in_scope(client, scope, None, false))
    }
    fn named<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        ids: &'a [OrganisationId],
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let ids = ids.iter().map(|id| id.get()).collect();
            named_in_scope(client, scope, Some(ids), false).await
        })
    }
    fn selectable<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        capability: &'a str,
        search: OrganisationSearch<'a>,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(async move {
            if !decide_proof(client, scope, capability).await?.allowed {
                return Ok(Vec::new());
            }
            let tenant_wide = scope.principal().is_some()
                || decide_proof(client, scope, TENANT_WIDE).await?.allowed;
            // Without the tenant-wide reach only the current company is
            // selectable, so only it is read.
            let ids = if tenant_wide {
                None
            } else {
                match scope.current_company() {
                    Some(company) => Some(vec![company.get()]),
                    None => return Ok(Vec::new()),
                }
            };
            named_matching(client, scope, ids, true, Some(search)).await
        })
    }
    fn find<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        search: OrganisationSearch<'a>,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(named_matching(client, scope, None, true, Some(search)))
    }
    fn target<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
        capability: &'a str,
    ) -> ProofFuture<'a, NamedOrganisation> {
        Box::pin(async move {
            authorize_proof(client, scope, capability).await?;
            let row = client
                .query_opt(
                    &format!("{NAMED_SQL} AND id=$2"),
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .ok_or(Error::NotFound)?;
            if !reaches(client, scope, id.get()).await? {
                return Err(Error::Forbidden);
            }
            named(&row)
        })
    }
    fn work_target<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
        capability: &'a str,
    ) -> ProofFuture<'a, NamedOrganisation> {
        Box::pin(async move {
            crate::authorize_work_target(client, scope, id.get(), capability).await?;
            let row = client
                .query_opt(
                    &format!("{NAMED_SQL} AND id=$2"),
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .ok_or(Error::NotFound)?;
            named(&row)
        })
    }
    fn lookup<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
    ) -> ProofFuture<'a, Option<NamedOrganisation>> {
        Box::pin(async move {
            client
                .query_opt(
                    &format!("{NAMED_SQL} AND id=$2"),
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .map(|row| named(&row))
                .transpose()
        })
    }
    fn primary<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Option<OrganisationId>> {
        Box::pin(async move {
            client
                .query_opt(
                    "SELECT a.company_id FROM tenant_primary_companies a JOIN companies c ON c.tenant_id=a.tenant_id AND c.id=a.company_id \
                     WHERE a.tenant_id=$1 AND c.deleted_at IS NULL",
                    &[&scope.tenant()],
                )
                .await?
                .map(|row| OrganisationId::new(row.get(0)).map_err(|_| Error::Internal))
                .transpose()
        })
    }
    fn work_organisations<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        keys: &'a [&'a str],
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(crate::work_companies(client, scope, keys))
    }
    fn reachable<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(async move {
            let ids: Vec<i64> = crate::work_access::companies(client, scope)
                .await?
                .into_iter()
                .map(OrganisationId::get)
                .collect();
            // Archived desks stay listed, flagged, so their records can be read.
            named_in_scope(client, scope, Some(ids), false).await
        })
    }
}
