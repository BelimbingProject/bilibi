//! Desk access extends Company's organisation directory without
//! changing its company-record reach. Core User owns staff desk assignments.
//! Archiving a company keeps its desks: the people who worked there can still
//! read its records, and every write into it is refused by `require_writable`.
//! All desks covers live companies only, so the archive tells the desk owner.
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use std::sync::{Arc, OnceLock};

/// Company supplies the tenant for a workplace check, including during
/// invitation acceptance before the account has a signed-in scope.
pub struct WorkTenant(i64);

impl WorkTenant {
    pub fn id(&self) -> i64 {
        self.0
    }
}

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
    /// Runs in the transaction that archives `company`. Roles its sign-in
    /// provider gave stay only with people who hold a desk there.
    fn archived<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, ()>;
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
    /// Only explicit desks of non-deleted staff can keep a linked workplace
    /// open. A retained desk row alone is enough to protect a company record
    /// from partner edits (`staffed`), but cannot grant operational access.
    fn staffed_for_work<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: WorkTenant,
        company: Option<OrganisationId>,
    ) -> ProofFuture<'a, Vec<OrganisationId>>;
    /// Whether `scope`'s staff account holds an explicit all-desks grant
    /// (every live operating company of the tenant). The default is `false`.
    fn has_all_desks<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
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
pub(crate) async fn archived(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: OrganisationId,
) -> Result<()> {
    match ACCESS.get() {
        Some(access) => access.archived(tx, scope, company).await,
        None => Ok(()),
    }
}
pub(crate) async fn companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<OrganisationId>> {
    let ask = async {
        let mut ids = match ACCESS.get() {
            Some(access) => access.companies(client, scope).await?,
            None => Vec::new(),
        };
        ids.sort_by_key(|id| id.get());
        ids.dedup();
        Ok(ids)
    };
    scope.remembered(crate::answers::Desks, ask).await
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
pub(crate) async fn staffed_for_work(
    client: &dyn ProofClient,
    tenant: i64,
    company: Option<OrganisationId>,
) -> Result<Vec<OrganisationId>> {
    match ACCESS.get() {
        Some(access) => {
            access
                .staffed_for_work(client, WorkTenant(tenant), company)
                .await
        }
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
pub(crate) async fn has_all_desks(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    let ask = async {
        match ACCESS.get() {
            Some(access) => access.has_all_desks(client, scope).await,
            None => Ok(false),
        }
    };
    scope.remembered(crate::answers::AllDesks, ask).await
}

/// System principals (unattended tenant workers bounded by `authz_system_grants`)
/// and tenant-setup operators (ADR 36, bounded by `.setup()` and own companies)
/// have no staff desks.
fn desk_bypasses(scope: &Scope) -> bool {
    scope.principal().is_some() || scope.setup_operator().is_some()
}

/// The single desk gate: whether `scope` holds a desk at `company` or an
/// explicit all-desks grant on a live (non-archived) operating company (or is
/// a system/setup scope). A provider-pinned AI connection reaches only its
/// pinned company.
async fn desk_admits(client: &dyn ProofClient, scope: &Scope, company: i64) -> Result<bool> {
    if desk_bypasses(scope) {
        return Ok(true);
    }
    let id = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
    if scope.pinned_company().is_some_and(|bound| bound != id) {
        return Ok(false);
    }
    let ask = async {
        if reaches(client, scope, id).await? {
            return Ok(true);
        }
        if !has_all_desks(client, scope).await? {
            return Ok(false);
        }
        Ok(bilibi_tenancy::held_row(
            client,
            "SELECT 1 FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL AND status<>'archived'",
            "FOR KEY SHARE",
            &[&scope.tenant(), &company],
        )
        .await?
        .is_some())
    };
    scope
        .remembered(crate::answers::Desk { company }, ask)
        .await
}

/// Live operating companies `scope` may work in: every non-archived operating
/// company (plus any archived operating company where an explicit desk already
/// exists) when `all_desks` is on; otherwise only the operating companies where
/// `scope` holds an explicit desk. Provider-pinned AI connections are bounded
/// to their pinned company.
pub(crate) async fn desk_companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let mut operating = crate::operating_companies(client, scope).await?;
    if let Some(bound) = scope.pinned_company() {
        operating.retain(|company| company.id == bound);
    }
    if operating.is_empty() {
        return Ok(Vec::new());
    }
    let all = has_all_desks(client, scope).await?;
    let desks = companies(client, scope).await?;
    if !all && desks.is_empty() {
        return Ok(Vec::new());
    }
    Ok(operating
        .into_iter()
        .filter(|company| {
            (all && !company.archived)
                || desks
                    .binary_search_by_key(&company.id.get(), |id| id.get())
                    .is_ok()
        })
        .collect())
}

/// Authorize company-owned operational data, separately from administration
/// of company records (`authorize_target`).
///
/// The person's desks, the tenant and the role decide the company (ADR 19):
/// a staff account reaches only the operating companies where it holds an
/// explicit desk or an explicit all-desks grant, and holds `capability` there
/// (by a tenant-wide role or an ADR 20 company-bound role). An outside trading
/// partner is always refused. The decision is the audited
/// [`bilibi_authz::authorize_company_proof`]. A browser session or AI
/// connection must also satisfy that company's sign-in policy (`enforce_sso`).
/// Company 0 is never read. An archived operating company passes, so a read of
/// its records works; a write must also hold [`crate::require_writable`].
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
    crate::operating::require_operating(
        crate::operating::operating_standing(client, scope, company).await?,
    )?;
    // The company row before the desk and account rows, as `reachable` and
    // desk changes lock them.
    fence(client, scope, company).await?;
    if !desk_admits(client, scope, company).await? {
        return Err(Error::Forbidden);
    }
    enforce_sign_in(client, scope, company).await?;
    Ok(company)
}

/// Operating companies where `scope` holds a desk (or all-desks) and any of
/// `keys`, named once. `companies_reaching` answers the tenant-wide and
/// ADR 20 company-bound role grants in one query.
pub async fn work_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let operating = signed_in_desk_companies(client, scope).await?;
    if operating.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    let held = bilibi_authz::companies_reaching(client, scope, &ids, keys).await?;
    Ok(operating
        .into_iter()
        .filter(|company| held.contains(&company.id.get()))
        .collect())
}

/// Whether `scope` holds a desk (or all-desks) and any of `keys` in at least
/// one operating company.
pub async fn reaches_work(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<bool> {
    if keys.is_empty() {
        return Ok(false);
    }
    let operating = signed_in_desk_companies(client, scope).await?;
    if operating.is_empty() {
        return Ok(false);
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    bilibi_authz::reaches_any_in_companies(client, scope, &ids, keys).await
}

/// The subset of `keys` held in at least one operating company `scope` has a
/// desk (or all-desks) in.
pub async fn work_keys(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<std::collections::BTreeSet<String>> {
    let operating = signed_in_desk_companies(client, scope).await?;
    if operating.is_empty() || keys.is_empty() {
        return Ok(std::collections::BTreeSet::new());
    }
    let ids: Vec<i64> = operating.iter().map(|company| company.id.get()).collect();
    bilibi_authz::keys_reaching(client, scope, &ids, keys).await
}

/// Where `scope` works and meets the sign-in policy; every operating company
/// for a system principal or a tenant-setup operator.
pub(crate) async fn signed_in_desk_companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let mut signed_in = Vec::new();
    let candidates = if desk_bypasses(scope) {
        crate::operating_companies(client, scope).await?
    } else {
        desk_companies(client, scope).await?
    };
    for company in candidates {
        if bilibi_tenancy::satisfies_sign_in(client, scope, company.id).await? {
            signed_in.push(company);
        }
    }
    Ok(signed_in)
}

async fn enforce_sign_in(client: &dyn ProofClient, scope: &Scope, company: i64) -> Result<()> {
    let id = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
    if !bilibi_tenancy::satisfies_sign_in(client, scope, id).await? {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Holds the company row so an archive waits for the transaction this proof
/// runs in. The directory already decided the company; this is the fence.
async fn fence(client: &dyn ProofClient, scope: &Scope, company: i64) -> Result<()> {
    let live = async {
        Ok(bilibi_tenancy::held_row(
            client,
            "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            "FOR KEY SHARE",
            &[&scope.tenant(), &company],
        )
        .await?
        .is_some())
    };
    scope
        .remembered(crate::answers::Live { company }, live)
        .await?
        .then_some(())
        .ok_or(Error::NotFound)
}
