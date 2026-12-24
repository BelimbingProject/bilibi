//! Core identities and personal contacts. No HR or implicit account creation.
mod agent_operations;
mod contact_lookup;
mod contributions;
mod custom;
mod directory;
mod files;
mod identity;
mod identity_directory;
mod model;
mod portal;
mod privacy;
mod records;
mod step_up;
mod web;

use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_tenancy::{Authentication, Scope};
pub use contact_lookup::{ContactAddress, ContactMatches};
pub use contributions::{CAPS, CREATE, LIST, RETIRE, SYSTEM_MANAGE, UPDATE, VIEW};
pub use files::{PersonFiles, ARTIFACT_OWNER, ATTACHMENT_SUBJECT, FILES};
// Other owners' transactions: a person read, searched, previewed, created or
// updated on the caller's connection, and the account binder's locks and standing.
pub use identity::{
    account_standing, check_account_binding, create as create_person,
    create_with_code as create_person_with_code, hold_account_person, hold_account_standing,
    lock_for_account_binding, lock_for_account_binding_on, preview as preview_person,
    preview_update as preview_update_person, preview_with_code as preview_person_with_code,
    read as read_person, read_many as read_persons, search as search_persons,
    update as update_person, BindingIdentity,
};
pub(crate) use model::FieldError;
pub use model::{
    phone_shaped, validate as validate_person, validate_keeping as validate_person_keeping,
    CreatePreview, Custom, CustomFieldError, CustomFilter, DuplicateQuery, Page, Person, PersonId,
    PersonInput, PersonKind, Search, Update, CUSTOM_FILTERS_MAX,
};
pub use portal::{
    PortalChoice, PortalField, PortalPerson, PortalUpdate, PORTAL, PORTAL_EDITABLE_KEY,
    PORTAL_VISIBLE_KEY,
};
pub use privacy::lock_erasure_subject;
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

pub const SERVICE: &str = "core/person.persons";
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error(transparent)]
    Backend(#[from] Error),
    #[error("Invalid contact fields")]
    Validation(Vec<FieldError>),
    /// Custom field values the tenant's definitions refuse, on `cf_<key>`.
    #[error("Invalid custom field values")]
    CustomFields(Vec<CustomFieldError>),
    #[error("This identity is retired")]
    Retired,
    #[error("The platform system identity is protected")]
    SystemIdentity,
}
#[derive(Clone, Debug)]
pub struct PersonChanged {
    pub tenant: i64,
    pub id: PersonId,
}
static CHANGES: OnceLock<broadcast::Sender<PersonChanged>> = OnceLock::new();
pub(crate) fn publish(tx: &mut MutationTransaction<'_>, tenant: i64, id: PersonId) {
    if let Some(changes) = CHANGES.get().cloned() {
        tx.after_commit(move || {
            let _ = changes.send(PersonChanged { tenant, id });
        });
    }
}

pub use agent_operations::{bind_employers, EmployerFuture, Employers};

pub struct PersonService {
    mutations: Arc<MutationBoundary>,
    authentication: Arc<Authentication>,
    settings: Arc<bilibi_settings::Settings>,
    picklists: Arc<bilibi_picklists::PickLists>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
}
impl PersonService {
    pub fn subscribe(&self) -> broadcast::Receiver<PersonChanged> {
        CHANGES
            .get()
            .expect("PersonService installs change sender")
            .subscribe()
    }
    /// Refresh account/tenant eligibility without renewing idle sessions.
    /// HTTP adapters still validate their durable session on every request.
    async fn fresh(
        &self,
        client: &dyn bilibi_tenancy::ProofClient,
        scope: &Scope,
    ) -> Result<Scope> {
        // Keeps the impersonator and agent facet the edge sealed.
        self.authentication.reprove(client, scope).await
    }
    pub async fn read(&self, db: &Db, scope: &Scope, id: PersonId) -> Result<Person> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        identity::read(&**client, &scope, id).await
    }
    pub async fn search(&self, db: &Db, scope: &Scope, query: &Search) -> Result<Page> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        identity::search(&**client, &scope, query).await
    }
    pub async fn duplicates(
        &self,
        db: &Db,
        scope: &Scope,
        query: &DuplicateQuery,
    ) -> Result<Vec<Person>> {
        let client = db.get().await?;
        self.duplicates_on(&**client, scope, query).await
    }
    /// Find duplicate candidates on the caller's connection or transaction.
    /// Re-proves the sealed scope on that client and retains the owner policy.
    /// Sees earlier uncommitted writes; reserves nothing and commits nothing.
    pub async fn duplicates_on(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        query: &DuplicateQuery,
    ) -> Result<Vec<Person>> {
        let scope = self.fresh(client, scope).await?;
        identity::duplicates(client, &scope, query).await
    }
    pub async fn create(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &PersonInput,
    ) -> std::result::Result<Person, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("person.create"))
            .await?;
        let person = identity::create(&mut tx, &scope, input).await?;
        tx.commit().await?;
        Ok(person)
    }
    /// Compose account provisioning in the caller's audited transaction.
    /// The same owner authorization, validation and notifications apply.
    pub async fn create_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        input: &PersonInput,
    ) -> std::result::Result<Person, WriteError> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::create(tx, &scope, input).await
    }
    /// Create a Person for an account a system principal provisions, in the
    /// caller's audited `Context::system` transaction. No capability is checked:
    /// the caller has authorized the creation. A user context is refused.
    pub async fn provision_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        input: &PersonInput,
    ) -> std::result::Result<Person, WriteError> {
        identity::provision(tx, input).await
    }
    /// Create a fresh Person for an unlinked staff account during desk
    /// assignment inside the acting administrator's audited transaction.
    /// Verifies transaction scope plus `admin.user.desk.manage` and
    /// `admin.user.update` without requiring `admin.person.create`.
    pub async fn provision_for_staff_desk_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        input: &PersonInput,
    ) -> std::result::Result<Person, WriteError> {
        let scope = self.fresh(tx.sql(), scope).await?;
        identity::provision_for_staff_desk(tx, &scope, input).await
    }
    pub async fn update(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: PersonId,
        update: &Update,
    ) -> std::result::Result<Person, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("person.update"))
            .await?;
        let person = identity::update(&mut tx, &scope, id, update).await?;
        tx.commit().await?;
        Ok(person)
    }
    pub async fn retire(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: PersonId,
        version: i64,
    ) -> std::result::Result<Person, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        step_up::retire(&scope, id).await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("person.retire"))
            .await?;
        let person = identity::retire(&mut tx, &scope, id, version).await?;
        tx.commit().await?;
        Ok(person)
    }
    pub async fn ensure_platform_orchestrator(
        &self,
        db: &mut Db,
        scope: &Scope,
    ) -> std::result::Result<(Person, bool), WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("person.system.provision"),
            )
            .await?;
        let result = identity::ensure_platform_orchestrator(&mut tx, &scope).await?;
        if result.1 {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "core/person", layer: bilibi_module_registry::Layer::Core,
        dependencies: &["base/table_columns", "base/audit", "base/database", "base/tenancy", "base/authz", "base/grid", "base/search", "base/agent_api", "base/principal_directory", "base/ui", "base/menu", "base/datetime", "base/locale", "base/media", "base/artifacts", "base/step_up", "base/records", "base/bulk_data", "base/personal_data", "base/privacy", "base/settings", "base/system", "base/custom_fields", "base/picklists", "core/party"],
        migrations: &[
            ("001-core-person", include_str!("../migrations/001-person.sql")),
            ("core-person-002-search", include_str!("../migrations/002-search.sql")),
            ("core-person-003-code", include_str!("../migrations/003-code.sql")),
            ("core-person-004-erasure", include_str!("../migrations/004-erasure.sql")),
            ("core-person-005-contact-lookup", include_str!("../migrations/005-contact-lookup.sql")),
            ("core-person-006-custom-fields", include_str!("../migrations/006-custom-fields.sql")),
            ("core-person-007-code-suffix", include_str!("../migrations/007-code-suffix.sql")),
            ("core-person-008-search-trigram", include_str!("../migrations/008-search-trigram.sql")),
            ("core-person-009-custom-search", include_str!("../migrations/009-custom-search.sql")),
            ("core-person-010-search-normalize", include_str!("../migrations/010-search-normalize.sql")),
        ],
        services: &[bilibi_module_registry::Service { id: SERVICE, factory: |services| {
            let parties = services.get::<bilibi_tenancy::PartyProofs>("base/tenancy.parties")?;
            parties.bind_persons(Arc::new(identity::Provider))?;
            parties.bind_person_identities(Arc::new(identity_directory::Provider))?;
            files::bind(parties)?;
            privacy::bind(services.get("base/media.store")?, services.get("base/artifacts.store")?, services.get(bilibi_bulk_data::SERVICE)?)?;
            let directory = services.get::<bilibi_principal_directory::PrincipalDirectory>("base/principal_directory.directory")?;
            directory.bind("core/person", Arc::new(directory::Provider(bilibi_principal_directory::PrincipalKind::Person)))?;
            directory.bind("core/person", Arc::new(directory::Provider(bilibi_principal_directory::PrincipalKind::Agent)))?;
            CHANGES.set(broadcast::channel(128).0).map_err(|_| bilibi_module_registry::RegistryError::Service("duplicate person change sender".into()))?;
            custom::bind(services.get(bilibi_custom_fields::SERVICE)?)?;
            step_up::bind(services.get(bilibi_step_up::SERVICE)?)?;
            let persons = Arc::new(PersonService { mutations: services.get("base/database.mutations")?, authentication: services.get("base/tenancy.authentication")?, settings: services.get("base/settings.store")?, picklists: services.get(bilibi_picklists::SERVICE)?, bulk: services.get(bilibi_bulk_data::SERVICE)? });
            agent_operations::bind(persons.clone())?;
            Ok(persons)
        }}, bilibi_module_registry::Service { id: web::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
                person_panels: web::person_panels()?,
                persons: services.get(SERVICE)?, contracts: services.get(bilibi_agent_api::page::SERVICE)?, views: services.get(bilibi_grid::PAGE_VIEWS)?,
                display: services.get("base/datetime.display")?, locales: services.get("base/locale.locales")?,
                bulk: services.get(bilibi_bulk_data::SERVICE)?,
                records: services.get(bilibi_records::SERVICE)?,
            }))))
        }}],
    }
}
