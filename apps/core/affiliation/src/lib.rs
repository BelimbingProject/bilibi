//! Person ↔ Organisation work affiliations, independent of People employment.
/// SQL: the affiliation whose columns are prefixed `$row` has not ended on its
/// company's day. The open end is tested first, so it never asks for the day.
macro_rules! not_ended {
    ($row:literal) => {
        concat!(
            "(",
            $row,
            "effective_to IS NULL OR ",
            $row,
            "effective_to >= base_company_today(",
            $row,
            "tenant_id, ",
            $row,
            "organisation_id))"
        )
    };
}
/// SQL: that affiliation is in effect on its company's day, by its inclusive
/// dates. Every read of "current" uses this.
macro_rules! in_effect {
    ($row:literal) => {
        concat!(
            "(",
            $row,
            "effective_from IS NULL OR ",
            $row,
            "effective_from <= base_company_today(",
            $row,
            "tenant_id, ",
            $row,
            "organisation_id)) AND ",
            not_ended!($row)
        )
    };
}

mod agent_operations;
mod contact_lookup;
pub mod contributions;
mod employer;
pub mod identity;
pub mod model;
mod privacy;
mod search;
pub mod web;
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_tenancy::{Authentication, Scope};
pub use contact_lookup::WorkContactMatch;
pub use identity::{LockedAffiliation, OwnCompanyAffiliation};
pub use model::{
    Affiliation, AffiliationId, AffiliationInput, CalendarDate, ContactFacts, EffectiveDates,
    OrganisationId, Page, PersonId, Search, Update,
};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

pub const SERVICE: &str = "core/affiliation.affiliations";
#[derive(Clone, Debug)]
pub struct AffiliationChanged {
    pub tenant: i64,
    pub id: AffiliationId,
    pub person: PersonId,
    pub organisation: OrganisationId,
}
static CHANGES: OnceLock<broadcast::Sender<AffiliationChanged>> = OnceLock::new();
fn publish(tx: &mut MutationTransaction<'_>, tenant: i64, affiliation: &Affiliation) {
    if let Some(changes) = CHANGES.get().cloned() {
        let change = AffiliationChanged {
            tenant,
            id: affiliation.id,
            person: affiliation.affiliation.person_id,
            organisation: affiliation.affiliation.organisation_id,
        };
        tx.after_commit(move || {
            let _ = changes.send(change);
        });
    }
}

pub struct AffiliationService {
    mutations: Arc<MutationBoundary>,
    authentication: Arc<Authentication>,
}
impl AffiliationService {
    pub fn subscribe(&self) -> broadcast::Receiver<AffiliationChanged> {
        CHANGES
            .get()
            .expect("AffiliationService installs change sender")
            .subscribe()
    }
    async fn fresh(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        // Keeps the impersonator and agent facet the edge sealed.
        self.authentication.reprove(client, scope).await
    }
    pub async fn read(&self, db: &Db, scope: &Scope, id: AffiliationId) -> Result<Affiliation> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        identity::read(&**client, &scope, id).await
    }
    pub async fn search(&self, db: &Db, scope: &Scope, query: &Search) -> Result<Page> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        identity::search(&**client, &scope, query).await
    }
    pub async fn create(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &AffiliationInput,
    ) -> Result<Affiliation> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("affiliation.create"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = identity::create(&mut tx, &scope, input).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Compose account provisioning in the caller's audited transaction.
    /// The same owner authorization, validation and notifications apply.
    pub async fn create_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        input: &AffiliationInput,
    ) -> std::result::Result<Affiliation, Error> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::create(tx, &scope, input).await
    }
    /// Create the Affiliation of an account a system principal provisions, in the
    /// caller's audited `Context::system` transaction, right after it created the
    /// Person there. No capability is checked: the caller has authorized the
    /// creation. A user context is refused.
    pub async fn provision_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        input: &AffiliationInput,
    ) -> std::result::Result<Affiliation, Error> {
        identity::provision(tx, input).await
    }
    /// The Affiliation of an owner the platform operator seats from the
    /// tenant's setup, in the caller's audited transaction. Needs
    /// `admin.user.desk.manage` and a tenant-setup scope.
    pub async fn provision_for_setup_desk_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        input: &AffiliationInput,
    ) -> std::result::Result<Affiliation, Error> {
        identity::provision_for_setup_desk(tx, scope, input).await
    }
    pub async fn update(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AffiliationId,
        update: &Update,
    ) -> Result<Affiliation> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("affiliation.update"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = identity::update(&mut tx, &scope, id, update).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn end(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AffiliationId,
        version: i64,
        on: CalendarDate,
    ) -> Result<Affiliation> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("affiliation.end"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = identity::end(&mut tx, &scope, id, version, on).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn unlink(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AffiliationId,
        version: i64,
    ) -> Result<Affiliation> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("affiliation.unlink"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = identity::unlink(&mut tx, &scope, id, version).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Refresh actor eligibility and issue a proof within the consumer's outer
    /// mutation. People/Account writes keep all owner locks until commit.
    pub async fn lock_for_employment<'tx>(
        &self,
        tx: &'tx MutationTransaction<'_>,
        scope: &Scope,
        id: AffiliationId,
    ) -> Result<OwnCompanyAffiliation<'tx>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::lock_for_employment(tx, &scope, id).await
    }
    /// The same proof at the company the consumer names: any live company of
    /// the tenant the actor may target (current company, or tenant-wide reach),
    /// locked writable, with the affiliation linked and belonging to it.
    pub async fn lock_for_employment_at<'tx>(
        &self,
        tx: &'tx MutationTransaction<'_>,
        scope: &Scope,
        id: AffiliationId,
        company: OrganisationId,
    ) -> Result<OwnCompanyAffiliation<'tx>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::lock_for_employment_at(tx, &scope, id, company).await
    }
    pub async fn lock_for_account_binding<'tx>(
        &self,
        tx: &'tx MutationTransaction<'_>,
        scope: &Scope,
        id: AffiliationId,
    ) -> Result<LockedAffiliation<'tx>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::lock_for_account_binding(tx, &scope, id).await
    }
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "core/affiliation", layer: bilibi_module_registry::Layer::Core,
        dependencies: &["base/table_columns", "base/audit", "base/database", "base/tenancy", "base/authz", "base/grid", "base/search", "base/agent_api", "base/ui", "base/datetime", "base/locale", "base/principal_directory", "base/bulk_data", "base/personal_data", "core/party", "core/person", "core/company"],
        migrations: &[("001-core-affiliation", include_str!("../migrations/001-affiliation.sql")),
            ("core-affiliation-002-personal-data", include_str!("../migrations/002-personal-data.sql")),
            ("core-affiliation-003-contact-lookup", include_str!("../migrations/003-contact-lookup.sql")),
            ("core-affiliation-004-search-trigram", include_str!("../migrations/004-search-trigram.sql"))],
        services: &[bilibi_module_registry::Service { id: SERVICE, factory: |services| {
            CHANGES.set(broadcast::channel(128).0).map_err(|_| bilibi_module_registry::RegistryError::Service("duplicate affiliation change sender".into()))?;
            agent_operations::bind(services.get("base/tenancy.parties")?, services.get(bilibi_bulk_data::SERVICE)?)?;
            bilibi_person::bind_employers(Arc::new(employer::AffiliationEmployers))?;
            Ok(Arc::new(AffiliationService {
                mutations: services.get("base/database.mutations")?,
                authentication: services.get("base/tenancy.authentication")?,
            }))
        }}, bilibi_module_registry::Service { id: web::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
                affiliations: services.get(SERVICE)?,
                persons: services.get(bilibi_person::SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                proofs: services.get("base/tenancy.parties")?,
                directory: services.get("base/principal_directory.directory")?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            }))))
        }}],
    }
}
