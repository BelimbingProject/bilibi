//! What the platform operator's tenant-setup scope (`Scope::setup_operator`,
//! ADR 36) reaches in Core Company: the tenant's own companies, its
//! workplaces, and nothing of its trade. Own companies are the primary
//! company, the companies in its hierarchy (its parent chain and its
//! descendants) and the companies where any of the tenant's staff has a desk.
//! Their own fields are setup; addresses stay with the tenant. Customers, vendors, prospects and
//! partners, company relationships, relationship roles and the persons linked
//! to them are the tenant's business data and stay closed.
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, Scope};

const OWN_SQL: &str = "WITH RECURSIVE primary_company AS (\
 SELECT company_id AS id FROM tenant_primary_companies WHERE tenant_id=$1), \
 up(id,parent_id) AS (SELECT c.id,c.parent_id FROM companies c JOIN primary_company p ON p.id=c.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL \
 UNION SELECT c.id,c.parent_id FROM companies c JOIN up ON c.id=up.parent_id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL), \
 down(id) AS (SELECT c.id FROM companies c JOIN primary_company p ON p.id=c.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL \
 UNION SELECT c.id FROM companies c JOIN down ON c.parent_id=down.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL) \
 SELECT ARRAY(SELECT id FROM up UNION SELECT id FROM down \
 UNION SELECT c.id FROM companies c WHERE c.tenant_id=$1 AND c.deleted_at IS NULL AND c.id=ANY($2::bigint[]) ORDER BY 1)";

pub(crate) const HIERARCHY_SQL: &str = "WITH RECURSIVE primary_company AS (\
 SELECT company_id AS id FROM tenant_primary_companies WHERE tenant_id=$1), \
 up(id,parent_id) AS (SELECT c.id,c.parent_id FROM companies c JOIN primary_company p ON p.id=c.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL \
 UNION SELECT c.id,c.parent_id FROM companies c JOIN up ON c.id=up.parent_id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL), \
 down(id) AS (SELECT c.id FROM companies c JOIN primary_company p ON p.id=c.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL \
 UNION SELECT c.id FROM companies c JOIN down ON c.parent_id=down.id WHERE c.tenant_id=$1 AND c.deleted_at IS NULL) \
 SELECT ARRAY(SELECT id FROM up UNION SELECT id FROM down ORDER BY 1)";

/// The primary company and its parent chain and descendants. Empty when the
/// tenant has no primary company. This is the group the tenant trades as.
pub(crate) async fn hierarchy_ids(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let ask = async {
        let row = client
            .query_opt(HIERARCHY_SQL, &[&scope.tenant()])
            .await?
            .ok_or(Error::Internal)?;
        Ok(row.get(0))
    };
    scope.remembered(crate::answers::Hierarchy, ask).await
}

/// The tenant's own company ids for a tenant-setup scope, or `None` for any
/// other scope (no bound beyond its own capabilities and reach).
pub(crate) async fn own_companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Option<Vec<i64>>> {
    if scope.setup_operator().is_none() {
        return Ok(None);
    }
    Ok(Some(tenant_own(client, scope).await?))
}

/// The tenant's own companies, sorted: the primary company, its hierarchy and
/// every company where staff have an explicit desk. Every other company is an
/// outside one: a customer, vendor or contact
/// ([`crate::authorize_record_target`]).
pub(crate) async fn tenant_own(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let ask = async {
        let staffed: Vec<i64> = crate::work_access::staffed(client, scope)
            .await?
            .into_iter()
            .map(|id| id.get())
            .collect();
        let row = client
            .query_opt(OWN_SQL, &[&scope.tenant(), &staffed])
            .await?
            .ok_or(Error::Internal)?;
        Ok(row.get(0))
    };
    scope.remembered(crate::answers::Own, ask).await
}

/// Refuses a tenant-setup scope a company that is not one of the tenant's
/// own (`Forbidden`); admits every other scope unchanged.
pub(crate) async fn admit(client: &dyn ProofClient, scope: &Scope, id: i64) -> Result<()> {
    match own_companies(client, scope).await? {
        Some(own) if !own.contains(&id) => Err(Error::Forbidden),
        _ => Ok(()),
    }
}

/// Refuses a tenant-setup scope outright: company relationships, relationship
/// roles, duplicate matches and hierarchies reach the tenant's trade.
pub(crate) fn refuse(scope: &Scope) -> Result<()> {
    if scope.setup_operator().is_some() {
        Err(Error::Forbidden)
    } else {
        Ok(())
    }
}
