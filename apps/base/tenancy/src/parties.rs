//! Party proof and organisation directory bindings.
//! Core owners supply their own facts; Base never queries Core tables.
use crate::{PartyIdentityProvider, ProofClient, ProofFuture, ReadClient, Scope};
use bilibi_database::{Error, Result};
use bilibi_party_ids::{OrganisationId, PersonId};
use std::sync::{Arc, OnceLock};

/// Core providers prove live, eligible targets in this exact actor scope. They
/// must reject deleted, archived, cross-tenant and inaccessible identities.
pub trait OrganisationProvider: Send + Sync {
    fn prove<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
    ) -> ProofFuture<'a, ()>;
}
pub trait PersonProvider: Send + Sync {
    fn prove<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: PersonId,
    ) -> ProofFuture<'a, ()>;
}
/// One organisation of the actor's tenant, named as the actor may see it.
/// `status` carries the full company lifecycle state; `archived` is retained
/// for callers that only need the read-only flag. An id here is still a
/// request: every write reproves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedOrganisation {
    pub id: OrganisationId,
    pub name: String,
    /// Core Company's stored status: active, pending, suspended or archived.
    pub status: String,
    /// Equivalent to `status == "archived"` for summaries from Core Company.
    pub archived: bool,
}
/// What a company picker asks the directory for, so it never reads every
/// company of the tenant: part of a name, legal name or code (case-insensitive,
/// `%` and `_` taken literally; empty matches every company), optionally only
/// among `among`, and at most `limit` companies, sorted by the displayed name.
#[derive(Clone, Copy, Debug)]
pub struct OrganisationSearch<'a> {
    pub text: &'a str,
    pub among: Option<&'a [OrganisationId]>,
    pub limit: usize,
}
impl<'a> OrganisationSearch<'a> {
    /// The hits a picker shows for typed text.
    pub const HITS: usize = 20;
    /// At most `HITS` companies matching `text`.
    pub fn text(text: &'a str) -> Self {
        Self {
            text,
            among: None,
            limit: Self::HITS,
        }
    }
    /// At most `limit` instead of `HITS`.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }
    /// Which of `ids` qualify, whatever their names.
    pub fn among(ids: &'a [OrganisationId]) -> Self {
        Self {
            text: "",
            among: Some(ids),
            limit: ids.len(),
        }
    }
}
/// Core Company's naming half of the organisation seam, bound beside `OrganisationProvider` so Base
/// pickers and binders never query the `companies` table. Every method keeps
/// to the actor's own tenant; a missing or cross-tenant id is `NotFound` and
/// never confirms that a company exists elsewhere.
pub trait OrganisationDirectory: Send + Sync {
    /// Every live company of the tenant, sorted case-insensitively by the
    /// displayed name, archived ones flagged.
    fn in_scope<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>>;
    /// The live companies among `ids`, named and sorted like `in_scope`,
    /// archived ones flagged; a missing or cross-tenant id is left out. For a
    /// caller that holds company ids (a role's owner) and needs to know which
    /// are live, without reading every company of the tenant.
    fn named<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        ids: &'a [OrganisationId],
    ) -> ProofFuture<'a, Vec<NamedOrganisation>>;
    /// The unarchived companies this actor may target with `capability` that
    /// `search` matches: none without the capability, the current company, or
    /// any company of the tenant with Company's tenant-wide management reach.
    fn selectable<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        capability: &'a str,
        search: OrganisationSearch<'a>,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>>;
    /// The live, unarchived companies of the tenant that `search` matches,
    /// whatever the actor's reach: for a caller whose write proves the chosen
    /// company itself (a role's owner company).
    fn find<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        search: OrganisationSearch<'a>,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>>;
    /// One company as the target of `capability`: `Forbidden` without the
    /// capability or the reach, `NotFound` when missing or in another tenant.
    /// An archived company is returned flagged; the caller decides whether
    /// the operation is a read.
    fn target<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
        capability: &'a str,
    ) -> ProofFuture<'a, NamedOrganisation>;
    /// One company as an operational work target of `capability` (Core Company's
    /// `authorize_work_target`): `Forbidden` without the capability in that
    /// company, or when the company is a trading partner, `NotFound` when
    /// missing or in another tenant. A desk is not required. An archived
    /// company is returned flagged so reads succeed while writes refuse it
    /// separately.
    fn work_target<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _id: OrganisationId,
        _capability: &'a str,
    ) -> ProofFuture<'a, NamedOrganisation> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    /// A live company's name for display, `None` when missing or elsewhere.
    fn lookup<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
    ) -> ProofFuture<'a, Option<NamedOrganisation>>;
    /// The tenant's live primary company, `None` when none is assigned: the
    /// company whose settings govern records that belong to no one company.
    fn primary<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
    ) -> ProofFuture<'a, Option<OrganisationId>> {
        Box::pin(async { Ok(None) })
    }
    /// Operating companies where the actor holds any of `keys`. A desk is not
    /// a grant. The default is none, until Core Company binds the directory.
    fn work_organisations<'a>(
        &'a self,
        _client: &'a dyn ReadClient,
        _scope: &'a Scope,
        _keys: &'a [&'a str],
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The companies whose records this actor may see at all, before any
    /// capability: where it works and meets the company's sign-in policy, or
    /// every operating company for a system principal. The default is none,
    /// until Core Company binds the directory.
    fn workplaces<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The companies this staff actor may work in: its explicit desks, an
    /// archived one flagged (`NamedOrganisation::archived`) because it stays
    /// readable while every write into it is refused. No capability is asked,
    /// because the list is work access alone; each operation still proves its
    /// target with its own capability.
    fn reachable<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<NamedOrganisation>>;
}
#[derive(Clone, Debug)]
pub struct OrganisationProof {
    scope: Scope,
    id: OrganisationId,
}
impl OrganisationProof {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn id(&self) -> OrganisationId {
        self.id
    }
}
#[derive(Clone, Debug)]
pub struct PersonProof {
    scope: Scope,
    id: PersonId,
}
impl PersonProof {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn id(&self) -> PersonId {
        self.id
    }
}
pub async fn prove_organisation(
    provider: &dyn OrganisationProvider,
    client: &dyn ProofClient,
    scope: &Scope,
    id: OrganisationId,
) -> Result<OrganisationProof> {
    provider.prove(client, scope, id).await?;
    Ok(OrganisationProof {
        scope: scope.clone(),
        id,
    })
}
pub async fn prove_person(
    provider: &dyn PersonProvider,
    client: &dyn ProofClient,
    scope: &Scope,
    id: PersonId,
) -> Result<PersonProof> {
    provider.prove(client, scope, id).await?;
    Ok(PersonProof {
        scope: scope.clone(),
        id,
    })
}

/// Optional owner bindings. Missing Company/Person adapters always refuse proof
/// and name nothing; installing unrelated Core modules never implicitly makes
/// targets trusted.
#[derive(Default)]
pub struct PartyProofs {
    pub(crate) company_identities: OnceLock<Arc<dyn PartyIdentityProvider>>,
    pub(crate) person_identities: OnceLock<Arc<dyn PartyIdentityProvider>>,
    organisations: OnceLock<Arc<dyn OrganisationProvider>>,
    persons: OnceLock<Arc<dyn PersonProvider>>,
    directory: OnceLock<Arc<dyn OrganisationDirectory>>,
}
impl PartyProofs {
    pub fn bind_directory(
        &self,
        directory: Arc<dyn OrganisationDirectory>,
    ) -> bilibi_module_registry::Result<()> {
        self.directory.set(directory).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate organisation directory".into(),
            )
        })
    }
    /// Listings are empty, not refused, when no Company owner is installed:
    /// a picker then says no company is available, and nothing is trusted.
    pub async fn organisations_in_scope(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.in_scope(client, scope).await,
            None => Ok(Vec::new()),
        }
    }
    /// The live companies among `ids` (`OrganisationDirectory::named`); none
    /// when no Company owner is installed.
    pub async fn organisations_named(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        ids: &[OrganisationId],
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.named(client, scope, ids).await,
            None => Ok(Vec::new()),
        }
    }
    pub async fn selectable_organisations(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        capability: &str,
        search: OrganisationSearch<'_>,
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => {
                directory
                    .selectable(client, scope, capability, search)
                    .await
            }
            None => Ok(Vec::new()),
        }
    }
    /// The live, unarchived companies `search` matches
    /// (`OrganisationDirectory::find`); none when no Company owner is installed.
    pub async fn find_organisations(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        search: OrganisationSearch<'_>,
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.find(client, scope, search).await,
            None => Ok(Vec::new()),
        }
    }
    /// Eligible workplaces where the actor holds any of `keys`, as proved by
    /// `OrganisationDirectory::work_organisations` under ADR 19.
    pub async fn work_organisations(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        keys: &[&str],
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.work_organisations(client, scope, keys).await,
            None => Ok(Vec::new()),
        }
    }
    /// The companies whose records the actor may see
    /// (`OrganisationDirectory::workplaces`); none when no Company owner is
    /// installed.
    pub async fn workplaces(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.workplaces(client, scope).await,
            None => Ok(Vec::new()),
        }
    }
    /// The companies the actor may work in (`OrganisationDirectory::reachable`);
    /// none when no Company owner is installed.
    pub async fn reachable_organisations(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
    ) -> Result<Vec<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.reachable(client, scope).await,
            None => Ok(Vec::new()),
        }
    }
    /// A target with no directory bound is refused, like a missing provider.
    pub async fn organisation_target(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: OrganisationId,
        capability: &str,
    ) -> Result<NamedOrganisation> {
        self.directory
            .get()
            .ok_or(Error::Forbidden)?
            .target(client, scope, id, capability)
            .await
    }
    /// Proves one company as an operational work target (`OrganisationDirectory::work_target`).
    pub async fn work_target(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: OrganisationId,
        capability: &str,
    ) -> Result<NamedOrganisation> {
        self.directory
            .get()
            .ok_or(Error::Forbidden)?
            .work_target(client, scope, id, capability)
            .await
    }
    pub async fn organisation_name(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: OrganisationId,
    ) -> Result<Option<NamedOrganisation>> {
        match self.directory.get() {
            Some(directory) => directory.lookup(client, scope, id).await,
            None => Ok(None),
        }
    }
    /// The tenant's primary company; `None` with no directory bound.
    pub async fn primary_organisation(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
    ) -> Result<Option<OrganisationId>> {
        match self.directory.get() {
            Some(directory) => directory.primary(client, scope).await,
            None => Ok(None),
        }
    }
    pub fn bind_organisations(
        &self,
        provider: Arc<dyn OrganisationProvider>,
    ) -> bilibi_module_registry::Result<()> {
        self.organisations.set(provider).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate organisation proof provider".into(),
            )
        })
    }
    pub fn bind_persons(
        &self,
        provider: Arc<dyn PersonProvider>,
    ) -> bilibi_module_registry::Result<()> {
        self.persons.set(provider).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate person proof provider".into())
        })
    }
    pub async fn organisation(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: OrganisationId,
    ) -> Result<OrganisationProof> {
        prove_organisation(
            self.organisations.get().ok_or(Error::Forbidden)?.as_ref(),
            client,
            scope,
            id,
        )
        .await
    }
    pub async fn person(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: PersonId,
    ) -> Result<PersonProof> {
        prove_person(
            self.persons.get().ok_or(Error::Forbidden)?.as_ref(),
            client,
            scope,
            id,
        )
        .await
    }
}
