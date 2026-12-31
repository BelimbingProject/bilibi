//! Tenant-owned postal addresses, their Geonames-normalized location and the
//! links that attach them to Organisations and Persons. See `README.md`.
mod agent_operations;
mod bootstrap;
mod contributions;
mod history;
mod location;
mod model;
mod privacy;
mod records;
mod store;
mod web;
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_geonames::Geonames;
use bilibi_locale::Bootstrap;
use bilibi_tenancy::{Authentication, Scope};
pub use location::{Auto, Location, Options};
pub(crate) use model::FieldError;
pub use model::{
    Address, AddressId, AddressInput, AddressKind, AttachedAddress, Attachment, AttachmentId,
    AttachmentInput, AttachmentUpdate, CalendarDate, Detail, Direction, EffectiveDates,
    LinkedOwner, OrganisationId, Page, PartyId, PersonId, Search, Sort, Update, WriteError,
    WriteResult,
};
use std::sync::{Arc, OnceLock};
pub use store::{billing_address, billing_addresses, ValidAddress};
use tokio::sync::broadcast;

pub const SERVICE: &str = "core/address.addresses";
pub const MIGRATION: (&str, &str) = (
    "core-address-001",
    include_str!("../migrations/001-address.sql"),
);
const PERSONAL_DATA_MIGRATION: (&str, &str) = (
    "core-address-002-personal-data",
    include_str!("../migrations/002-personal-data.sql"),
);
const SUBJECT_LINEAGE_MIGRATION: (&str, &str) = (
    "core-address-003-subject-lineage",
    include_str!("../migrations/003-subject-lineage.sql"),
);
const SEARCH_MIGRATION: (&str, &str) = (
    "core-address-004-search",
    include_str!("../migrations/004-search.sql"),
);

/// Published after commit: the address and the owners whose panels show it.
/// Subscribers filter by tenant and reload through the authorized API.
#[derive(Clone, Debug)]
pub struct AddressChanged {
    pub tenant: i64,
    pub address: AddressId,
    pub owners: Vec<PartyId>,
}
static CHANGES: OnceLock<broadcast::Sender<AddressChanged>> = OnceLock::new();
pub(crate) fn publish(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    address: AddressId,
    owners: &[PartyId],
) {
    if let Some(changes) = CHANGES.get().cloned() {
        let change = AddressChanged {
            tenant,
            address,
            owners: owners.to_vec(),
        };
        tx.after_commit(move || {
            let _ = changes.send(change);
        });
    }
}

pub struct AddressService {
    mutations: Arc<MutationBoundary>,
    authentication: Arc<Authentication>,
    geonames: Arc<Geonames>,
}
impl AddressService {
    pub fn subscribe(&self) -> broadcast::Receiver<AddressChanged> {
        CHANGES
            .get()
            .expect("AddressService installs change sender")
            .subscribe()
    }
    pub fn geonames(&self) -> &Geonames {
        &self.geonames
    }
    async fn fresh(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        // Keeps the impersonator and agent facet the edge sealed.
        self.authentication.reprove(client, scope).await
    }
    /// Normalize and check the location against Geonames: the only way to a
    /// `ValidAddress`, which every store write takes.
    pub async fn validate(&self, db: &Db, input: &AddressInput) -> WriteResult<ValidAddress> {
        let mut input = model::normalize(input).map_err(WriteError::Invalid)?;
        if input.country_iso.is_some() {
            let client = db.get().await.map_err(Error::from)?;
            location::check(&**client, &self.geonames, &mut input).await?;
        }
        Ok(ValidAddress(input))
    }
    async fn validate_keeping_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        input: &AddressInput,
        stored_phone: Option<&str>,
        stored_postcode: Option<&str>,
    ) -> WriteResult<ValidAddress> {
        let mut input = model::normalize_keeping(input, stored_phone, stored_postcode)
            .map_err(WriteError::Invalid)?;
        location::check(client, &self.geonames, &mut input).await?;
        Ok(ValidAddress(input))
    }
    /// The location cascade a form runs as values change (see `location`).
    pub async fn suggest(
        &self,
        db: &Db,
        incoming: &Location,
        previous: &Location,
        previous_auto: Auto,
    ) -> Result<(Location, Auto)> {
        location::suggest(db, &self.geonames, incoming, previous, previous_auto).await
    }
    pub async fn options(&self, db: &Db, location: &Location) -> Result<Options> {
        if bilibi_geonames::normalize_iso(&location.country_iso).is_none() {
            return Ok(Options::default());
        }
        let client = db.get().await?;
        location::options(&**client, &self.geonames, location).await
    }

    pub async fn read(&self, db: &Db, scope: &Scope, id: AddressId) -> Result<Address> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::read(&**client, &scope, id).await
    }
    pub async fn detail(&self, db: &Db, scope: &Scope, id: AddressId) -> Result<Detail> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        let address = store::read(&**client, &scope, id).await?;
        let owners = store::owners(&**client, &scope, id).await?;
        let country_name = match address.address.country_iso.as_deref() {
            Some(iso) => bilibi_geonames::country_summary(&**client, iso)
                .await?
                .map(|c| c.country),
            None => None,
        };
        let admin1_name = match address.address.admin1_code.as_deref() {
            Some(code) => self
                .geonames
                .get_admin1_on(&**client, code)
                .await?
                .map(|a| a.name),
            None => None,
        };
        Ok(Detail {
            address,
            country_name,
            admin1_name,
            owners,
        })
    }
    pub async fn search(&self, db: &Db, scope: &Scope, query: &Search) -> Result<Page> {
        let client = db.get().await?;
        self.search_on(&**client, scope, query).await
    }
    /// `search` on the caller's held connection or transaction.
    pub async fn search_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        query: &Search,
    ) -> Result<Page> {
        let scope = self.fresh(client, scope).await?;
        store::search(client, &scope, query).await
    }
    pub async fn attached(
        &self,
        db: &Db,
        scope: &Scope,
        owner: PartyId,
    ) -> Result<Vec<AttachedAddress>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::attached(&**client, &scope, owner).await
    }
    pub async fn primary(
        &self,
        db: &Db,
        scope: &Scope,
        owner: PartyId,
    ) -> Result<Option<AttachedAddress>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::primary(&**client, &scope, owner).await
    }
    pub async fn available(
        &self,
        db: &Db,
        scope: &Scope,
        owner: PartyId,
        q: &Option<String>,
    ) -> Result<Vec<Address>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::available(&**client, &scope, owner, q).await
    }
    /// Installation-locale facts for `Locales::resolve` (see `bootstrap`).
    pub async fn platform_operator_bootstrap(&self, db: &Db) -> Result<Option<Bootstrap>> {
        let client = db.get().await?;
        bootstrap::platform_operator(&**client).await
    }

    pub async fn create(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &AddressInput,
    ) -> WriteResult<Address> {
        let input = self.validate(db, input).await?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("address.create"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = store::create(&mut tx, &scope, &input).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn update(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AddressId,
        update: &Update,
    ) -> WriteResult<Address> {
        // Refuse pure input errors before taking a pool connection (ADR 38);
        // phone and postcode shape are checked below against the stored row.
        model::normalize_keeping(
            &update.address,
            update.address.phone.as_deref().map(str::trim),
            update.address.postcode.as_deref().map(str::trim),
        )
        .map_err(WriteError::Invalid)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("address.update"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let existing = store::read(tx.sql(), &scope, id).await.ok();
        let input = self
            .validate_keeping_on(
                tx.sql(),
                &update.address,
                existing.as_ref().and_then(|a| a.address.phone.as_deref()),
                existing
                    .as_ref()
                    .and_then(|a| a.address.postcode.as_deref()),
            )
            .await?;
        let result = store::update(&mut tx, &scope, id, update.version, &input, false).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn delete(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AddressId,
        version: i64,
    ) -> WriteResult<()> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("address.delete"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        store::delete(&mut tx, &scope, id, version).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn attach(
        &self,
        db: &mut Db,
        scope: &Scope,
        address: AddressId,
        owner: PartyId,
        input: &AttachmentInput,
    ) -> WriteResult<Attachment> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("address.attach"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = store::attach(&mut tx, &scope, address, owner, input).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn create_and_attach(
        &self,
        db: &mut Db,
        scope: &Scope,
        owner: PartyId,
        input: &AddressInput,
        attachment: &AttachmentInput,
    ) -> WriteResult<AttachedAddress> {
        let input = self.validate(db, input).await?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("address.create_and_attach"),
            )
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = store::create_and_attach(&mut tx, &scope, owner, &input, attachment).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn update_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AttachmentId,
        update: &AttachmentUpdate,
    ) -> WriteResult<Attachment> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("address.update_attachment"),
            )
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let result = store::update_attachment(&mut tx, &scope, id, update).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn detach(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: AttachmentId,
        version: i64,
    ) -> WriteResult<()> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("address.detach"))
            .await?;
        let scope = self.fresh(tx.sql(), scope).await?;
        store::detach(&mut tx, &scope, id, version).await?;
        tx.commit().await?;
        Ok(())
    }
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "core/address", layer: bilibi_module_registry::Layer::Core,
        dependencies: &["base/table_columns", "base/audit", "base/agent_api", "base/bulk_data", "base/database", "base/datetime", "base/tenancy", "base/authz", "base/grid", "base/locale", "base/ui", "base/menu", "base/records", "base/search", "base/personal_data", "core/agent", "core/party", "core/company", "core/person", "core/geonames"],
        migrations: &[MIGRATION, PERSONAL_DATA_MIGRATION, SUBJECT_LINEAGE_MIGRATION, SEARCH_MIGRATION],
        services: &[bilibi_module_registry::Service { id: SERVICE, factory: |services| {
            CHANGES.set(broadcast::channel(128).0).map_err(|_| bilibi_module_registry::RegistryError::Service("duplicate address change sender".into()))?;
            let addresses = Arc::new(AddressService {
                mutations: services.get("base/database.mutations")?,
                authentication: services.get("base/tenancy.authentication")?,
                geonames: services.get(bilibi_geonames::SERVICE)?,
            });
            agent_operations::bind(addresses.clone())?;
            privacy::bind(services.get(bilibi_bulk_data::SERVICE)?, services.get("core/agent.grants")?)?;
            // Address owns the operator's address facts, so it supplies Locale's
            // installation bootstrap (K15) without Base naming Core.
            services.get::<bilibi_locale::Locales>("base/locale.locales")?
                .bind_bootstrap(Arc::new(bootstrap::Source))?;
            Ok(addresses)
        }}, bilibi_module_registry::Service { id: web::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, Error>(Arc::new(web::Pages {
                addresses: services.get(SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                views: services.get(bilibi_grid::PAGE_VIEWS)?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            }))))
        }}],
    }
}

// Address page and panel events share the contracts agent doors use.
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "core/address.pages", bilibi_module_registry::Provenance { module: "core/address", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "core/address.pages",
    contracts: &[("grid","base.grid.view.save"),("grid","base.grid.view.delete"),("create","core.address.create"),("save_field","core.address.update"),("save_location","core.address.update"),("request_delete","core.address.delete"),("delete","core.address.delete"),("attach_address","core.address.company.attach"),("attach_address","core.address.person.attach"),("save_create_address","core.address.company.create_and_attach"),("save_create_address","core.address.person.create_and_attach"),("save_address_kinds","core.address.company.update_attachment"),("save_address_kinds","core.address.person.update_attachment"),("toggle_address_primary","core.address.company.update_attachment"),("toggle_address_primary","core.address.person.update_attachment"),("save_address_priority","core.address.company.update_attachment"),("save_address_priority","core.address.person.update_attachment"),("request_detach","core.address.company.detach"),("request_detach","core.address.person.detach"),("detach_address","core.address.company.detach"),("detach_address","core.address.person.detach")],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_table_columns::owned_table! { "core/address",
    bilibi_table_columns::OwnedTable::new("addresses")
        .labels(&[
            ("admin1_code", "State or province"),
            ("country_iso", "Country"),
            ("line1", "Line 1"),
            ("line2", "Line 2"),
            ("line3", "Line 3"),
            ("raw_input", "As first typed"),
        ])
        .exclude(&[
            ("deleted_at", "Every row listed is kept"),
            ("display_name", "Copied from the other address fields to search them"),
        ])
}
