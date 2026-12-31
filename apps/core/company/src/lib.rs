//! Companies: the Organisation of the approved party model, its reference
//! catalogs (legal entity types, department types), departments, the tenant's
//! primary company and provisioning, plus shared-UI list/create/detail pages
//! and audited inline facts.
//! See `README.md` for the contracts.
mod agent_operations;
mod answers;
pub use agent_operations::preview_writable_company;
pub use hierarchy::lock as lock_company_writes;
mod contributions;
mod departments;
mod duplicates;
mod eligibility;
mod facts;
mod field_contributions;
mod history;
mod identity_directory;
mod list_fields;
pub use list_fields::FieldFilter;
mod files;
mod hierarchy;
mod lifecycle;
mod organisation;
mod page_data;
mod policy;
mod privacy;
mod tenant_provisioning;
mod time_zone;
pub use tenant_provisioning::TenantCompanyErrors;
mod operating;
mod primary;
mod records;
mod reference_types;
mod relationship_operations;
mod relationship_roles;
mod relationships;
mod setup;
mod standing;
mod web;
pub use standing::{Standing, StandingRole};
mod work_access;
pub use operating::{
    is_operating_in, operating_companies, operating_standing, sole_writable_operating_company,
    writable_operating_companies, OperatingCompany, OperatingStanding,
};
pub use setup::tenant_own;
pub use work_access::{
    authorize_work_target, bind_work_access, reaches_work, work_companies, work_keys, WorkAccess,
    WorkTenant,
};

pub use contributions::{
    CAPABILITIES, CREATE, CUSTOMERS, DELETE, LIST, SALES_ROLE, SUPPLY_CHAIN_ROLE, TENANT_WIDE,
    UPDATE, VENDORS, VIEW,
};
pub use duplicates::{
    create_matches, duplicates, CreateAnyway, CreateMatches, DuplicateCandidate, DuplicateQuery,
};
pub use duplicates::{exact as find_exact, ExactMatch};
pub use hierarchy::{Hierarchy, HierarchyNode};
// Departments, and the head directory another owner binds (K3).
pub use departments::{
    available_types as available_department_types, bind_head_directory,
    create as create_department, department_choices, list as list_departments, Department,
    DepartmentSort, HeadCandidate, HeadClient, HeadDirectory, HeadFuture,
    Outcome as DepartmentOutcome, DEPARTMENT_PICKER,
};
// The company facts and locks other owners' transactions need (K9).
pub use eligibility::{
    account_eligibility, hold_company_for_dispatch, lock_account_company, lock_account_company_in,
    lock_work_context_and_target, lock_writable_companies, AccountEligibility,
};
pub use field_contributions::{
    CompanyField, CompanyFieldContribution, CompanyFieldKind, CompanyFieldReadFuture,
    CompanyFieldValues, CompanyFieldWrite, CompanyFieldWriteFuture, COMPANY_FIELDS,
};
pub use files::{CompanyFiles, ARTIFACT_OWNER, ATTACHMENT_SUBJECT, FILES};
// A transition on another owner's transaction, and what it offers or refuses.
pub use lifecycle::{
    apply as apply_lifecycle, operations_from as lifecycle_operations, LifecycleError,
    Operation as LifecycleOperation,
};
// A company as another owner reads, authorizes or writes into it.
pub use organisation::{
    authorize_new_record, authorize_record_target, authorize_target, create, identity,
    list_tenant_company_ids, may_change_record, preview_create, preview_create_with_fields,
    reachable, record_refusal, require_live, require_writable, require_writable_in, search,
    CreateOutcome, CreatePreview, Directory, Entry as SearchEntry, Identity, NewCompany,
    SearchPage, SearchQuery, ValidCompany, RESTRICTABLE,
};
pub use primary::{
    assign, is_primary, lock_primary_company, platform_operator_company, primary_company,
    provision_platform_operator, provision_platform_operator_in, provision_tenant,
    provision_tenant_in, AssignmentError, AssignmentStatus, ProvisionOutcome, Provisioned,
};
pub use reference_types::{
    list_legal_entity_types, DepartmentType, Direction as SortDirection, LegalEntityType, NewType,
    Outcome as TypeOutcome, TypeSort, TypeUpdate,
};
pub use relationship_roles::{
    by_code as relationship_role_by_code, RelationshipRole, RoleUpdate as RelationshipRoleUpdate,
};
pub use relationships::{
    assign as assign_relationship, current as current_relationship,
    current_among as current_relationships, Direction as RelationshipDirection,
    Entry as RelationshipEntry, Links as RelationshipLinks, Relationship, RelationshipUpdate,
    Window as RelationshipWindow,
};

/// Company-scoped Media image shown by the authenticated shell.
pub const IDENTITY_IMAGE_KEY: &str = "company.identity_image_asset_id";
pub const IDENTITY_IMAGE_MAX_BYTES: u64 = 1024 * 1024;

use bilibi_database::{Change, Db, Error, MutationBoundary, Result};
use bilibi_security::{guard, restrictions, Scope, Sessions};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashSet, sync::Arc};
use tokio_postgres::Row;

/// Frozen original migration; `004` is K1's additive organisation schema.
pub const MIGRATION: (&str, &str) = ("003-company", include_str!("../migrations/003.sql"));
pub const MIGRATION_ORGANISATION: (&str, &str) = (
    "core-company-004-organisation",
    include_str!("../migrations/004-organisation.sql"),
);
/// K5: the relationship-role catalog and directed company → party links.
pub const MIGRATION_RELATIONSHIPS: (&str, &str) = (
    "core-company-005-relationships",
    include_str!("../migrations/005-relationships.sql"),
);
/// K15: the scoped foreign key behind Authz's company-owned custom roles.
pub const MIGRATION_ROLE_OWNER: (&str, &str) = (
    "core-company-006-authz-role-owner",
    include_str!("../migrations/006-authz-role-owner.sql"),
);
/// Global search: the stored text-search vector Base Search matches on.
pub const MIGRATION_SEARCH: (&str, &str) = (
    "core-company-007-search",
    include_str!("../migrations/007-search.sql"),
);
/// The scoped foreign key behind Base Session's `sessions.company_id`, the
/// company a session chose to work in (`Scope::current_company`).
pub const MIGRATION_SESSION_COMPANY: (&str, &str) = (
    "core-company-009-session-company",
    include_str!("../migrations/009-session-company.sql"),
);
pub const MASK: &str = "••••";
/// The registry service id of the Companies facade.
pub const SERVICE: &str = "core/company.companies";

/// One refusal of a submitted value, in the words a form shows beside the field.
pub(crate) type FieldError = bilibi_agent_api::FieldError<std::borrow::Cow<'static, str>>;
/// Why a write did not happen. `NotFound`, `Archived`, `InUse` and `Stale`
/// are outcomes a page names; `Access` is denial or a database fault.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("Not found")]
    NotFound,
    #[error("This company is archived and read-only")]
    Archived,
    #[error("In use")]
    InUse,
    #[error("Someone else changed this. Reload and try again.")]
    Stale,
    #[error("Invalid input")]
    Invalid(Vec<FieldError>),
    #[error(transparent)]
    Access(#[from] Error),
}

impl From<tokio_postgres::Error> for WriteError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Access(error.into())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Params {
    pub page: i64,
    pub size: i64,
    pub sort: String,
    pub dir: String,
    pub q: String,
    pub status: String,
    /// `Some(true)` lists only the tenant's own companies, `Some(false)` only
    /// the others. Needs company view.
    pub own: Option<bool>,
    /// The code of a relationship role: only companies a current link from an
    /// own company gives that role. Empty for any. Needs company view.
    pub relationship: String,
    pub field_filters: Vec<FieldFilter>,
}
impl Default for Params {
    fn default() -> Self {
        Self {
            page: 1,
            size: 25,
            sort: "name".into(),
            dir: "asc".into(),
            q: String::new(),
            status: String::new(),
            own: None,
            relationship: String::new(),
            field_filters: Vec::new(),
        }
    }
}
impl Params {
    pub fn validate(&self) -> Result<()> {
        if !(1..=1_000_000).contains(&self.page)
            || ![25, 50, 100, 300].contains(&self.size)
            || self.sort.len() > 160
            || self.field_filters.len() > list_fields::MAX_FILTERS
            || self.field_filters.iter().any(|filter| {
                filter.field.len() > 160
                    || filter.operator.len() > 20
                    || filter.value.len() > list_fields::MAX_FILTER_DRAFT_BYTES
            })
            || !["asc", "desc"].contains(&self.dir.as_str())
            || self.q.chars().count() > 255
            || self.relationship.chars().count() > 64
            || !["", "active", "suspended", "pending", "archived"].contains(&self.status.as_str())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

/// The read model of one company as the reader may see it: a restricted
/// field carries `MASK` instead of its value (`RESTRICTABLE`).
#[derive(Clone, Debug)]
pub struct Company {
    pub id: i64,
    pub tenant_id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub code: String,
    pub status: String,
    pub legal_name: Option<String>,
    pub registration_number: Option<String>,
    pub tax_id: String,
    pub legal_entity_type_id: Option<i64>,
    pub jurisdiction: Option<String>,
    pub email: String,
    pub phone: String,
    pub website: Option<String>,
    pub revenue: String,
    pub version: i64,
}
impl Company {
    /// Organisation identity of this company, preserving existing record IDs.
    /// The ID alone does not prove tenant ownership or authorization.
    pub fn organisation_id(&self) -> Result<bilibi_party_ids::OrganisationId> {
        bilibi_party_ids::OrganisationId::new(self.id).map_err(|_| Error::Invalid)
    }
    /// The registered name for legal documents: the legal name when there is one.
    pub fn display_name(&self) -> String {
        organisation::display_name(self.legal_name.as_deref(), &self.name)
    }
    /// The trading name shown in UI headings and tab titles, falling back to the legal name if blank.
    pub fn trading_name(&self) -> String {
        organisation::trading_name(&self.name, self.legal_name.as_deref())
    }
    pub fn archived(&self) -> bool {
        self.status == "archived"
    }
    pub(crate) fn from_row(row: &Row, masked: &HashSet<String>) -> Self {
        let read = |field: &str| {
            if masked.contains(field) {
                MASK.to_owned()
            } else {
                row.get(field)
            }
        };
        let read_opt = |field: &str| {
            if masked.contains(field) {
                Some(MASK.to_owned())
            } else {
                row.get(field)
            }
        };
        Self {
            id: row.get("id"),
            tenant_id: row.get("tenant_id"),
            parent_id: row.get("parent_id"),
            name: row.get("name"),
            code: row.get("code"),
            status: row.get("status"),
            legal_name: row.get("legal_name"),
            registration_number: read_opt("registration_number"),
            tax_id: read("tax_id"),
            legal_entity_type_id: row.get("legal_entity_type_id"),
            jurisdiction: read_opt("jurisdiction"),
            email: read("email"),
            phone: read("phone"),
            website: read_opt("website"),
            revenue: read("revenue"),
            version: row.get("version"),
        }
    }
}
pub struct Page {
    pub rows: Vec<Company>,
    pub total: i64,
    pub filter_errors: Vec<Option<String>>,
    pub notice: String,
    pub sort: String,
    pub limited: bool,
    /// How each listed company stands to the tenant; `None` without company view.
    pub standing: Option<std::collections::HashMap<i64, Standing>>,
}
impl Page {
    fn limited() -> Self {
        Self {
            rows: Vec::new(),
            total: 0,
            filter_errors: Vec::new(),
            notice: "This query hit the limit, so use a simpler sort or filter.".into(),
            sort: String::new(),
            limited: true,
            standing: None,
        }
    }
}
use organisation::COLUMNS;

pub async fn list(
    client: &mut tokio_postgres::Client,
    scope: &Scope,
    params: &Params,
) -> Result<Page> {
    Ok(
        list_fields::list(client, scope, params, list_fields::SearchFields::All)
            .await?
            .page,
    )
}

pub async fn list_by_name(
    client: &mut tokio_postgres::Client,
    scope: &Scope,
    params: &Params,
) -> Result<Page> {
    Ok(
        list_fields::list(client, scope, params, list_fields::SearchFields::Name)
            .await?
            .page,
    )
}

pub async fn detail(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    id: i64,
) -> Result<(Company, HashSet<String>)> {
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    setup::admit(client, scope, id).await?;
    let masked = field_contributions::effective_restrictions_read(client, scope).await?;
    let row = client.query_opt(&format!("SELECT {COLUMNS} FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL"), &[&scope.tenant(),&id]).await?.ok_or(Error::NotFound)?;
    Ok((Company::from_row(&row, &masked), masked))
}

/// [`detail`] for a list, with one permission check and one read, in no
/// particular order. A company `detail` would refuse or not find is left out.
pub async fn details(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    ids: &[i64],
) -> Result<(Vec<Company>, HashSet<String>)> {
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    let own = setup::own_companies(client, scope).await?;
    let masked = field_contributions::effective_restrictions_read(client, scope).await?;
    let rows = client.query(&format!("SELECT {COLUMNS} FROM companies WHERE tenant_id=$1 AND id=ANY($2) AND ($3::bigint[] IS NULL OR id=ANY($3)) AND deleted_at IS NULL"), &[&scope.tenant(),&ids,&own]).await?;
    let companies = rows
        .iter()
        .map(|row| Company::from_row(row, &masked))
        .collect();
    Ok((companies, masked))
}

/// The columns whose empty value is stored as NULL.
const OPTIONAL: [&str; 4] = [
    "legal_name",
    "registration_number",
    "jurisdiction",
    "website",
];
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub id: i64,
    pub field: String,
    pub value: String,
    pub version: i64,
}
impl Edit {
    pub fn validate(&self) -> Result<()> {
        let value = self.value.trim();
        let valid = match self.field.as_str() {
            "name" => !value.is_empty() && value.chars().count() <= 160,
            "code" => !value.is_empty() && value.chars().count() <= 255,
            "email" => {
                self.value.len() <= 254 && (value.is_empty() || organisation::email_shaped(value))
            }
            "phone" => {
                self.value.chars().count() <= 64
                    && (value.is_empty() || bilibi_person::phone_shaped(value))
            }
            "tax_id" => self.value.chars().count() <= 64,
            "website" => {
                value.chars().count() <= 255
                    && (value.is_empty() || organisation::website_shaped(value))
            }
            "legal_name" | "registration_number" => value.chars().count() <= 255,
            "jurisdiction" => {
                value.is_empty()
                    || (value.len() == 2 && value.bytes().all(|b| b.is_ascii_alphabetic()))
            }
            "revenue" => self.value.parse::<i64>().is_ok_and(|v| v >= 0),
            _ => false,
        };
        if valid && self.id > 0 && self.version > 0 {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }
}

pub async fn save(
    db: &mut Db,
    token: &str,
    edit: &Edit,
    mutations: &MutationBoundary,
    sessions: &Sessions,
) -> Result<()> {
    edit.validate()?;
    let client = db.get_mut().await?;
    let scope = guard(&**client, token, sessions).await?;
    let tx = mutations
        .begin(&mut *client, scope.mutation_context("company.update"))
        .await?;
    let scope = guard(tx.sql(), token, sessions).await?;
    save_in(tx, &scope, edit).await
}

pub async fn save_as(
    db: &mut Db,
    scope: &Scope,
    edit: &Edit,
    mutations: &MutationBoundary,
) -> Result<()> {
    edit.validate()?;
    let client = db.get_mut().await?;
    let tx = mutations
        .begin(&mut *client, scope.mutation_context("company.update"))
        .await?;
    save_in(tx, scope, edit).await
}

/// The Company's own facts, as an inline edit and `core.company.update`
/// name them.
pub(crate) const FACTS: [&str; 10] = [
    "name",
    "code",
    "legal_name",
    "registration_number",
    "tax_id",
    "jurisdiction",
    "email",
    "phone",
    "website",
    "revenue",
];

async fn save_in(
    mut tx: bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    edit: &Edit,
) -> Result<()> {
    edit_in(&mut tx, scope, edit).await?;
    tx.commit().await
}

/// One inline edit of a Company fact inside the caller's audited transaction
/// (the page's own, or an agent plan's for `core.company.update`): the same
/// reach, restriction, value, version and archive checks; the caller commits.
pub(crate) async fn edit_in(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    edit: &Edit,
) -> Result<()> {
    edit.validate()?;
    let scope = scope.clone();
    organisation::authorize_record_target(tx.sql(), &scope, edit.id, UPDATE).await?;
    if restrictions(tx.sql(), &scope).await?.contains(&edit.field) {
        return Err(Error::Forbidden);
    }
    let id = edit.id;
    let version = edit.version;
    let field = edit.field.clone();
    let tenant = scope.tenant();
    let value = match field.as_str() {
        "jurisdiction" => {
            let iso = edit.value.trim().to_ascii_uppercase();
            if !iso.is_empty() && !bilibi_geonames::country_known(tx.sql(), &iso).await? {
                return Err(Error::Invalid);
            }
            iso
        }
        "code" => {
            let code = edit.value.trim().to_owned();
            if scope.channel() == bilibi_tenancy::Channel::Job
                && scope.current_company().is_some_and(|c| c.get() == id)
            {
                let unchanged = tx
                    .sql()
                    .query_opt(
                        "SELECT 1 FROM companies WHERE tenant_id=$1 AND id=$2 AND code=$3",
                        &[&tenant, &id, &code],
                    )
                    .await?
                    .is_some();
                if !unchanged {
                    return Err(Error::Refused("A company code cannot be changed by a background job working on that company; change it on the company page.".into()));
                }
            }
            organisation::lock_code(tx.sql(), tenant, &code).await?;
            let taken = tx
                .sql()
                .query_opt(
                    "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2 AND id<>$3",
                    &[&tenant, &code, &id],
                )
                .await?
                .is_some();
            if taken {
                return Err(Error::Invalid);
            }
            code
        }
        "name" | "legal_name" | "registration_number" | "phone" | "website" => {
            edit.value.trim().to_owned()
        }
        "email" => edit.value.trim().to_lowercase(),
        _ => edit.value.clone(),
    };
    tx.mutate(move |sql| Box::pin(async move {
        let row = sql.query_opt(&format!("SELECT {}::text,version,status FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR NO KEY UPDATE",field), &[&tenant,&id]).await?.ok_or(Error::NotFound)?;
        if row.get::<_, i64>(1) != version { return Err(Error::Conflict); }
        if row.get::<_, String>(2) == "archived" { return Err(Error::Forbidden); }
        let old: Option<String> = row.get(0);
        let (old, new) = if field == "revenue" {
            let value = value.parse::<i64>().map_err(|_| Error::Invalid)?;
            sql.execute("UPDATE companies SET revenue=$1,version=version+1,updated_at=now() WHERE tenant_id=$2 AND id=$3", &[&value,&tenant,&id]).await?;
            (json!(old.and_then(|old| old.parse::<i64>().ok())), json!(value))
        } else if OPTIONAL.contains(&field.as_str()) {
            sql.execute(&format!("UPDATE companies SET {}=NULLIF($1,''),version=version+1,updated_at=now() WHERE tenant_id=$2 AND id=$3",field), &[&value,&tenant,&id]).await?;
            (json!(old), json!(Some(value.as_str()).filter(|v| !v.is_empty())))
        } else {
            sql.execute(&format!("UPDATE companies SET {}=$1,version=version+1,updated_at=now() WHERE tenant_id=$2 AND id=$3",field), &[&value,&tenant,&id]).await?;
            (json!(old), json!(value))
        };
        Ok(((), vec![Change { kind: "company".into(), id, old: json!({&field:old}), new: json!({&field:new}) }]))
    })).await
}

/// The Companies facade service (`core/company.companies`): every write
/// opens one audited mutation transaction, calls the owning module and
/// commits only a saved outcome.
pub struct CompanyService {
    sessions: Arc<Sessions>,
    mutations: Arc<MutationBoundary>,
    pub(crate) proofs: Arc<bilibi_tenancy::PartyProofs>,
    directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub(crate) settings: Arc<bilibi_settings::Settings>,
    media: Arc<bilibi_media::Media>,
}
impl CompanyService {
    /// Signed Media links for the named companies' uploaded identity images.
    /// A missing, unreadable or quarantined image falls back to the shell's
    /// building glyph without making the rest of the page unavailable.
    pub async fn identity_image_urls(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_ids: &[i64],
    ) -> std::collections::HashMap<i64, String> {
        let wanted: HashSet<i64> = company_ids.iter().copied().collect();
        let Ok(values) = self
            .settings
            .company_values(client, scope, IDENTITY_IMAGE_KEY)
            .await
        else {
            return std::collections::HashMap::new();
        };
        let mut result = std::collections::HashMap::new();
        for (company, value) in values {
            let Some(asset) = value.as_i64().filter(|_| wanted.contains(&company)) else {
                continue;
            };
            if let Ok(url) = self.media.stream_url(client, scope, asset).await {
                result.insert(company, url);
            }
        }
        result
    }
    /// The company's time zone as its page shows it: its own, or the inherited
    /// one with where it comes from.
    pub(crate) async fn time_zone(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        company_id: i64,
    ) -> Result<time_zone::TimeZone> {
        time_zone::read(&self.settings, client, scope, company_id).await
    }
    /// Sets the company's own time zone, or clears it (`None`) so it follows the
    /// tenant again: the `localization.timezone` setting at Company scope, in
    /// one audited `settings.company.save` transaction.
    pub async fn set_time_zone(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        zone: Option<&str>,
    ) -> std::result::Result<(), WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("settings.company.save"),
            )
            .await?;
        time_zone::write(&self.settings, &mut tx, scope, company_id, zone).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn save_as(&self, db: &mut Db, scope: &Scope, edit: &Edit) -> Result<()> {
        save_as(db, scope, edit, &self.mutations).await
    }
    /// [`CompanyService::save_as`] in the caller's transaction, which it
    /// commits: a queued job's fenced transaction (`Execution::begin`), so the
    /// edit commits only while the job still holds its lease (ADR 38).
    pub async fn save_in(
        &self,
        tx: bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        edit: &Edit,
    ) -> Result<()> {
        edit.validate()?;
        save_in(tx, scope, edit).await
    }
    pub async fn save(&self, db: &mut Db, token: &str, edit: &Edit) -> Result<()> {
        save(db, token, edit, &self.mutations, &self.sessions).await
    }
    /// `create_company/3`: a refused create rolls back and reports its fields.
    pub async fn create_company(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &NewCompany,
    ) -> Result<CreateOutcome> {
        self.create_company_with_fields(db, scope, new, &CompanyFieldValues::new())
            .await
    }
    /// Creates a Company with Extension-owned fields in the same audited transaction.
    pub async fn create_company_with_fields(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &NewCompany,
        fields: &CompanyFieldValues,
    ) -> Result<CreateOutcome> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("company.create"))
            .await?;
        let outcome = organisation::create_with_fields(&mut tx, scope, new, fields).await?;
        match &outcome {
            CreateOutcome::Created(_) => tx.commit().await?,
            CreateOutcome::Refused(_) => tx.rollback().await?,
        }
        Ok(outcome)
    }
    pub async fn create_legal_entity_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &reference_types::NewType,
    ) -> Result<reference_types::Outcome<reference_types::LegalEntityType>> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.legal_entity_type.create"),
            )
            .await?;
        let outcome = reference_types::create_legal_entity_type(&mut tx, scope, new).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn update_legal_entity_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        update: &reference_types::TypeUpdate,
    ) -> std::result::Result<reference_types::Outcome<reference_types::LegalEntityType>, WriteError>
    {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.legal_entity_type.update"),
            )
            .await?;
        let outcome = reference_types::update_legal_entity_type(&mut tx, scope, id, update).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn set_legal_entity_type_availability(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        version: i64,
        is_active: bool,
    ) -> std::result::Result<reference_types::LegalEntityType, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.legal_entity_type.update"),
            )
            .await?;
        let saved = reference_types::set_legal_entity_type_availability(
            &mut tx, scope, id, version, is_active,
        )
        .await?;
        tx.commit().await?;
        Ok(saved)
    }
    pub async fn delete_legal_entity_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<(), WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.legal_entity_type.delete"),
            )
            .await?;
        reference_types::delete_legal_entity_type(&mut tx, scope, id, version).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn create_department_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &reference_types::NewType,
    ) -> Result<reference_types::Outcome<reference_types::DepartmentType>> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department_type.create"),
            )
            .await?;
        let outcome = reference_types::create_department_type(&mut tx, scope, new).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn update_department_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        update: &reference_types::TypeUpdate,
    ) -> std::result::Result<reference_types::Outcome<reference_types::DepartmentType>, WriteError>
    {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department_type.update"),
            )
            .await?;
        let outcome = reference_types::update_department_type(&mut tx, scope, id, update).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn set_department_type_availability(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        version: i64,
        is_active: bool,
    ) -> std::result::Result<reference_types::DepartmentType, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department_type.update"),
            )
            .await?;
        let saved = reference_types::set_department_type_availability(
            &mut tx, scope, id, version, is_active,
        )
        .await?;
        tx.commit().await?;
        Ok(saved)
    }
    pub async fn delete_department_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<(), WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department_type.delete"),
            )
            .await?;
        reference_types::delete_department_type(&mut tx, scope, id, version).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn create_department(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        department_type_id: i64,
        status: &str,
    ) -> std::result::Result<departments::Outcome, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department.create"),
            )
            .await?;
        let outcome =
            departments::create(&mut tx, scope, company_id, department_type_id, status).await?;
        finish(tx, matches!(outcome, departments::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn update_department_status(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        department_id: i64,
        status: &str,
        version: i64,
    ) -> std::result::Result<departments::Outcome, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department.update"),
            )
            .await?;
        let outcome =
            departments::update_status(&mut tx, scope, company_id, department_id, status, version)
                .await?;
        finish(tx, matches!(outcome, departments::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    /// Appoints or clears a department's head from the bound
    /// `departments::HeadDirectory`, with the version the dialog loaded.
    pub async fn update_department_head(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        department_id: i64,
        head_affiliation_id: Option<i64>,
        version: i64,
    ) -> std::result::Result<departments::Outcome, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department.update"),
            )
            .await?;
        let outcome = departments::update_head(
            &mut tx,
            scope,
            company_id,
            department_id,
            head_affiliation_id,
            version,
        )
        .await?;
        finish(tx, matches!(outcome, departments::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn delete_department(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        department_id: i64,
        version: i64,
    ) -> std::result::Result<(), WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.department.delete"),
            )
            .await?;
        departments::delete(&mut tx, scope, company_id, department_id, version).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Assigns the tenant's primary company (`transfer` moves it). Requires
    /// `admin.company.update` on the target as `authorize_target` decides.
    pub async fn assign_primary_company(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        transfer: bool,
    ) -> std::result::Result<AssignmentStatus, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.primary.assign"),
            )
            .await?;
        organisation::authorize_target(tx.sql(), scope, company_id, UPDATE).await?;
        let status = primary::assign(&mut tx, scope.tenant(), company_id, transfer).await?;
        tx.commit().await?;
        Ok(status)
    }
}
async fn finish(tx: bilibi_database::MutationTransaction<'_>, saved: bool) -> Result<()> {
    if saved {
        tx.commit().await
    } else {
        tx.rollback().await
    }
}

inventory::submit! {
    bilibi_module_registry::Module {
        id:"core/company",layer:bilibi_module_registry::Layer::Core,
        dependencies:&["base/table_columns", "base/database","base/security","base/ui","base/party_ids","base/session","base/menu","base/grid","base/search","base/dashboard","base/reports","base/authz","base/tenancy","base/audit","base/agent_api","base/datetime","base/locale","base/principal_directory","base/media","base/artifacts","base/picklists","base/custom_fields","base/settings","base/settings_editor","base/records","base/ports","base/personal_data","base/bulk_data","base/watchers","core/party","core/geonames","core/person"],
        migrations:&[MIGRATION, MIGRATION_ORGANISATION, MIGRATION_RELATIONSHIPS, MIGRATION_ROLE_OWNER, MIGRATION_SEARCH, ("core-company-008-match-keys", include_str!("../migrations/008-match-keys.sql")), MIGRATION_SESSION_COMPANY, ("core-company-010-assignment-scope",include_str!("../migrations/010-assignment-scope.sql")), ("core-company-011-custom-fields",include_str!("../migrations/011-custom-fields.sql")), ("core-company-012-personal-data",include_str!("../migrations/012-personal-data.sql")), ("core-company-013-search-trigram",include_str!("../migrations/013-search-trigram.sql")), ("core-company-014-custom-search",include_str!("../migrations/014-custom-search.sql")), ("core-company-015-search-normalize",include_str!("../migrations/015-search-normalize.sql")), ("core-company-016-name-match-key",include_str!("../migrations/016-name-match-key.sql")), ("core-company-017-list-search-trigram",include_str!("../migrations/017-list-search-trigram.sql"))],
        services: &[
            bilibi_module_registry::Service { id: SERVICE, factory: |services| {
                field_contributions::bind_picklists(services.get(bilibi_picklists::SERVICE)?)?;
                field_contributions::bind_custom_fields(services.get(bilibi_custom_fields::SERVICE)?)?;
                // Company is the Organisation owner: it proves targets for
                // Tenancy and reads for the agent operations.
                let proofs = services.get::<bilibi_tenancy::PartyProofs>("base/tenancy.parties")?;
                proofs.bind_organisations(Arc::new(organisation::Provider))?;
                proofs.bind_directory(Arc::new(organisation::Directory))?;
                proofs.bind_company_identities(Arc::new(identity_directory::Provider))?;
                let directory = services.get::<bilibi_principal_directory::PrincipalDirectory>("base/principal_directory.directory")?;
                let settings: Arc<bilibi_settings::Settings> = services.get("base/settings.store")?;
                privacy::bind(
                    services.get(bilibi_bulk_data::SERVICE)?,
                    services.get("base/agent_api.reviews")?,
                )?;
                policy::bind(settings.clone())?;
                time_zone::bind(settings.clone())?;
                agent_operations::bind_import_undo(services.get(bilibi_bulk_data::SERVICE)?, services.get(bilibi_records::SERVICE)?)?;
                relationship_operations::bind(proofs.clone(), directory.clone())?;
                Ok(Arc::new(CompanyService {
                    sessions: services.get("base/session.sessions")?, mutations: services.get("base/database.mutations")?,
                    proofs, directory,
                    settings, media: services.get(bilibi_media::SERVICE)?,
                }))
            } },
            bilibi_module_registry::Service { id: "core/company.pages", factory: |services| Ok(Arc::new(bilibi_ui::page::PageService(Arc::new(web::Pages {
                company: services.get(SERVICE)?, views: services.get(bilibi_grid::PAGE_VIEWS)?, datetime: services.get("base/datetime.display")?, locales: services.get("base/locale.locales")?, picklists: services.get(bilibi_picklists::SERVICE)?, records: services.get(bilibi_records::SERVICE)?, contracts: services.get(bilibi_agent_api::page::SERVICE)?, facts: services.get(bilibi_ports::SERVICE)?, record_panels: web::record_panels()?,
            })))) },
            bilibi_module_registry::Service { id: web::relationships::SERVICE, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService(Arc::new(web::relationships::RelationshipPages {
                views: services.get(bilibi_grid::PAGE_VIEWS)?,
                company: services.get(SERVICE)?, records: services.get(bilibi_records::SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
            })))) },
        ],
    }
}

/// K5: the relationship-role catalog and the directed links of the party
/// model (`relationship_roles`, `relationships`). Each write is one audited
/// mutation transaction; a refusal is an outcome, never an `Error`.
impl CompanyService {
    /// The tenant's roles, as administered; a read writes nothing.
    pub async fn relationship_roles(
        &self,
        db: &Db,
        scope: &Scope,
        include_retired: bool,
    ) -> Result<Vec<relationship_roles::RelationshipRole>> {
        let client = db.get().await?;
        relationship_roles::list(&**client, scope, include_retired).await
    }
    pub async fn relationship_role(
        &self,
        db: &Db,
        scope: &Scope,
        id: bilibi_party::RelationshipRoleId,
    ) -> Result<relationship_roles::RelationshipRole> {
        let client = db.get().await?;
        relationship_roles::get(&**client, scope, id).await
    }
    pub async fn create_relationship_role(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &bilibi_party::RelationshipRoleInput,
    ) -> Result<reference_types::Outcome<relationship_roles::RelationshipRole>> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship_role.create"),
            )
            .await?;
        let outcome = relationship_roles::create(&mut tx, scope, input).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn update_relationship_role(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: bilibi_party::RelationshipRoleId,
        update: &relationship_roles::RoleUpdate,
    ) -> std::result::Result<
        reference_types::Outcome<relationship_roles::RelationshipRole>,
        WriteError,
    > {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship_role.update"),
            )
            .await?;
        let outcome = relationship_roles::update(&mut tx, scope, id, update).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn retire_relationship_role(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: bilibi_party::RelationshipRoleId,
        version: i64,
        retired_on: Option<&bilibi_party::CalendarDate>,
    ) -> std::result::Result<relationship_roles::RelationshipRole, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship_role.retire"),
            )
            .await?;
        let saved = relationship_roles::retire(&mut tx, scope, id, version, retired_on).await?;
        tx.commit().await?;
        Ok(saved)
    }
    pub async fn company_relationships(
        &self,
        db: &Db,
        scope: &Scope,
        company: bilibi_party::OrganisationId,
        history: bool,
        search: &str,
        window: relationships::Window,
    ) -> Result<relationships::Links> {
        let client = db.get().await?;
        relationships::list_for_company(
            &**client,
            scope,
            &self.directory,
            company,
            history,
            search,
            window,
        )
        .await
    }
    pub async fn person_relationships(
        &self,
        db: &Db,
        scope: &Scope,
        person: bilibi_party::PersonId,
        history: bool,
        search: &str,
        window: relationships::Window,
    ) -> Result<relationships::Links> {
        let client = db.get().await?;
        relationships::list_for_person(
            &**client,
            scope,
            &self.directory,
            person,
            history,
            search,
            window,
        )
        .await
    }
    /// One link on `company`'s page, from its perspective.
    pub async fn company_relationship(
        &self,
        db: &Db,
        scope: &Scope,
        company: bilibi_party::OrganisationId,
        id: bilibi_party::RelationshipId,
    ) -> Result<relationships::Entry> {
        let client = db.get().await?;
        relationships::read_for_company(&**client, scope, &self.directory, company, id).await
    }
    pub async fn relationship(
        &self,
        db: &Db,
        scope: &Scope,
        id: bilibi_party::RelationshipId,
    ) -> Result<relationships::Entry> {
        let client = db.get().await?;
        relationships::read(&**client, scope, &self.directory, id).await
    }
    pub async fn assign_relationship(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &bilibi_party::RelationshipInput,
    ) -> std::result::Result<reference_types::Outcome<relationships::Relationship>, WriteError>
    {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship.assign"),
            )
            .await?;
        let outcome = relationships::assign(&mut tx, scope, &self.proofs, input).await?;
        finish(tx, matches!(outcome, reference_types::Outcome::Saved(_))).await?;
        Ok(outcome)
    }
    pub async fn update_relationship(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: bilibi_party::RelationshipId,
        update: &relationships::RelationshipUpdate,
    ) -> std::result::Result<relationships::Relationship, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship.update"),
            )
            .await?;
        let saved = relationships::update(&mut tx, scope, id, update).await?;
        tx.commit().await?;
        Ok(saved)
    }
    pub async fn end_relationship(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: bilibi_party::RelationshipId,
        version: i64,
        effective_to: &bilibi_party::CalendarDate,
    ) -> std::result::Result<relationships::Relationship, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship.end"),
            )
            .await?;
        let saved = relationships::end(&mut tx, scope, id, version, effective_to).await?;
        tx.commit().await?;
        Ok(saved)
    }
    pub async fn unlink_relationship(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: bilibi_party::RelationshipId,
        version: i64,
    ) -> std::result::Result<relationships::Relationship, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("company.relationship.unlink"),
            )
            .await?;
        let saved = relationships::unlink(&mut tx, scope, id, version).await?;
        tx.commit().await?;
        Ok(saved)
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "core/company.pages", bilibi_module_registry::Provenance { module: "core/company", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "core/company.pages",
    contracts: &[("grid", "base.grid.view.save"), ("grid", "base.grid.view.delete"), ("create_company", "core.company.create"), ("confirm_create_anyway", "core.company.create"), ("save_field", "core.company.update"), ("save_legal_entity_type", "core.company.update"), ("save_structured_field", "core.company.update"), ("add_activity", "core.company.update"), ("remove_activity", "core.company.update"), ("pick_time_zone", time_zone::SET), ("clear_time_zone", time_zone::SET), ("save_contributed_field", "core.company.update"), ("save_custom_field", "core.company.update"), ("pick_custom_reference", "core.company.update"), ("clear_custom_reference", "core.company.update"), ("apply_lifecycle", "core.company.company.change_status"), ("pick_parent", "core.company.company.change_parent"), ("remove_parent", "core.company.company.change_parent"), ("create_department", "core.company.department.create"), ("activate", "core.company.department.change_status"), ("suspend", "core.company.department.change_status"), ("deactivate", "core.company.department.change_status"), ("save_head", "core.company.department.set_head"), ("delete", "core.company.department.delete"), ("create_reference_type", "core.company.reference_type.create"), ("update_reference_type", "core.company.reference_type.update"), ("toggle_active", "core.company.reference_type.toggle"), ("request_delete", "core.company.reference_type.delete"), ("delete", "core.company.reference_type.delete"), ("designate", "core.company.primary.designate"), ("create", "core.company.primary.create")],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_table_columns::owned_table! { "core/company",
    bilibi_table_columns::OwnedTable::new("companies")
        .labels(&[
            ("parent_id", "Parent company"),
            ("scope_activities", "Business activities"),
        ])
        .exclude(&[
            ("deleted_at", "Every row listed is kept"),
            ("email_domain", "Copied from the email to find duplicates"),
            ("name_key", "Copied from the name to find duplicates"),
            ("name_tokens", "Copied from the name to find duplicates"),
            ("phone_digits", "Copied from the phone to find duplicates"),
            ("registration_key", "Copied from the registration number to find duplicates"),
            ("website_host", "Copied from the website to find duplicates"),
        ])
}

bilibi_table_columns::owned_table! { "core/company",
    bilibi_table_columns::OwnedTable::new("company_department_types")
        .named(bilibi_table_columns::NameSource::Column("name"))
}

bilibi_table_columns::owned_table! { "core/company",
    bilibi_table_columns::OwnedTable::new("company_legal_entity_types")
        .named(bilibi_table_columns::NameSource::Column("name"))
}

bilibi_table_columns::owned_table! { "core/company",
    bilibi_table_columns::OwnedTable::new("company_relationship_roles")
        .named(bilibi_table_columns::NameSource::Column("name"))
}
