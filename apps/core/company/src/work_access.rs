//! Desk access extends Company's organisation directory without
//! changing its company-record reach. Core User owns staff desk assignments.
//! Archiving a company keeps its desks: the people who worked there can still
//! read its records, and every write into it is refused by `require_writable`.
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use std::sync::{Arc, OnceLock};

pub trait WorkAccess: Send + Sync {
    fn companies<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<OrganisationId>>;
    fn reaches<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, bool>;
    /// Every company of the scope's tenant where any staff account has a
    /// desk: part of the tenant's own companies a tenant-setup scope reaches
    /// (ADR 36). The default knows of none.
    fn staffed<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<OrganisationId>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
static ACCESS: OnceLock<Arc<dyn WorkAccess>> = OnceLock::new();
pub fn bind_work_access(access: Arc<dyn WorkAccess>) -> bilibi_module_registry::Result<()> {
    ACCESS.set(access).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate company work-access binding".into(),
        )
    })
}
pub(crate) async fn companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<OrganisationId>> {
    let mut ids = match ACCESS.get() {
        Some(access) => access.companies(client, scope).await?,
        None => Vec::new(),
    };
    ids.sort_by_key(|id| id.get());
    ids.dedup();
    Ok(ids)
}
pub(crate) async fn staffed(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<OrganisationId>> {
    match ACCESS.get() {
        Some(access) => access.staffed(client, scope).await,
        None => Ok(Vec::new()),
    }
}
pub(crate) async fn reaches(
    client: &dyn ProofClient,
    scope: &Scope,
    company: OrganisationId,
) -> Result<bool> {
    match ACCESS.get() {
        Some(access) => access.reaches(client, scope, company).await,
        None => Ok(false),
    }
}
/// Authorize company-owned operational data, separately from administration
/// of company records (`authorize_target`). A choice itself is never a grant.
/// An archived company passes for the people whose desks it kept, so a read
/// of its records works; a write must also hold [`crate::require_writable`]
/// in its transaction, which refuses an archived company
/// (`WriteError::Archived`).
pub async fn authorize_work_target(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    capability: &str,
) -> Result<i64> {
    bilibi_authz::authorize_company_proof(client, scope, company, capability).await?;
    let id = OrganisationId::new(company).map_err(|_| Error::NotFound)?;
    client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR KEY SHARE",
            &[&scope.tenant(), &company],
        )
        .await?
        .ok_or(Error::NotFound)?;
    if scope.principal().is_none()
        && !bilibi_tenancy::reaches_work_company(client, scope, id).await?
    {
        return Err(Error::Forbidden);
    }
    Ok(company)
}
