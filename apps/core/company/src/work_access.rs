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
/// of company records (`authorize_target`).
///
/// The tenant and the role decide the company. A desk is not a grant: the
/// current desk is only a default for a new record or a filter. The company
/// must be one the tenant operates. A trading partner (customer, vendor,
/// prospect) is refused. The decision is the audited
/// [`bilibi_authz::authorize_company_proof`]. A browser session must also
/// satisfy that company's sign-in policy (`enforce_sso`). Company 0 is never
/// read. An archived operating company passes, so a read of its records
/// works; a write must also hold [`crate::require_writable`].
pub async fn authorize_work_target(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    capability: &str,
) -> Result<i64> {
    if company <= 0 {
        return Err(Error::Invalid);
    }
    bilibi_authz::authorize_company_proof(client, scope, company, capability).await?;
    crate::operating::require_operating(crate::operating::standing(client, scope, company).await?)?;
    enforce_sign_in(client, scope, company).await?;
    fence(client, scope, company).await?;
    Ok(company)
}

/// Operating companies where `scope` holds any of `keys`, named once.
/// `companies_holding_any` answers the company-scoped and tenant-wide grants.
/// A role bound to one company answers the rest, in one further query.
pub async fn work_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let operating = crate::operating::named(client, scope).await?;
    if operating.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    let mut held = bilibi_authz::companies_holding_any(client, scope, &ids, keys).await?;
    held.extend(bilibi_authz::companies_bound_granting(client, scope, &ids, keys).await?);
    Ok(operating
        .into_iter()
        .filter(|company| held.contains(&company.id.get()))
        .collect())
}

/// Whether `scope` holds any of `keys` in at least one operating company.
pub async fn reaches_work(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<bool> {
    if keys.is_empty() {
        return Ok(false);
    }
    let operating = crate::operating::named(client, scope).await?;
    if operating.is_empty() {
        return Ok(false);
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    if bilibi_authz::holds_any_in_companies(client, scope, &ids, keys).await? {
        return Ok(true);
    }
    Ok(
        !bilibi_authz::companies_bound_granting(client, scope, &ids, keys)
            .await?
            .is_empty(),
    )
}

/// The subset of `keys` held in at least one operating company.
pub async fn work_keys(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<std::collections::BTreeSet<String>> {
    let operating = crate::operating::named(client, scope).await?;
    if operating.is_empty() || keys.is_empty() {
        return Ok(std::collections::BTreeSet::new());
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    let mut held = bilibi_authz::keys_held_in_companies(client, scope, &ids, keys).await?;
    held.extend(bilibi_authz::keys_bound_in_companies(client, scope, &ids, keys).await?);
    Ok(held)
}

async fn enforce_sign_in(client: &dyn ProofClient, scope: &Scope, company: i64) -> Result<()> {
    if scope.principal().is_some()
        || scope.channel() == bilibi_tenancy::Channel::Job
        || scope.impersonator().is_some()
    {
        return Ok(());
    }
    let Some(session) = scope.browser_session_fingerprint() else {
        return Ok(());
    };
    let id = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
    if !bilibi_tenancy::enforce_sso(client, scope, id, session).await? {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Holds the company row so an archive waits for this proof. The directory
/// already decided the company; this is the fence, and a read-only snapshot
/// cannot take it.
async fn fence(client: &dyn ProofClient, scope: &Scope, company: i64) -> Result<()> {
    let mode = client
        .query_opt("SHOW transaction_read_only", &[])
        .await?
        .ok_or(Error::Internal)?;
    if mode.get::<_, &str>(0) == "on" {
        return Ok(());
    }
    client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR KEY SHARE",
            &[&scope.tenant(), &company],
        )
        .await?
        .ok_or(Error::NotFound)?;
    Ok(())
}
