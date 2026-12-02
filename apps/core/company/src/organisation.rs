//! The company's public Organisation identity and the writes that create one.
//! Company is the owner named in
//! `core/party`'s `OWNERSHIP`: the `OrganisationId` of a company is its row id,
//! so every existing id and `/companies/{id}` URL is kept.
use crate::{
    contributions::{CREATE, TENANT_WIDE},
    Company, FieldError, WriteError, MASK,
};
use bilibi_authz::{authorize_key, authorize_proof, decide_proof, holds_proof, restrictions};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{
    NamedOrganisation, OrganisationDirectory, OrganisationProvider, OrganisationSearch,
    ProofClient, ProofFuture, ReadClient, Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use tokio_postgres::{GenericClient, Transaction};

/// The columns of `companies` a read model carries, with restricted ones
/// masked (`Company::from_row`).
pub const COLUMNS: &str = "id,tenant_id,parent_id,name,code,status,legal_name,registration_number,tax_id,legal_entity_type_id,jurisdiction,email,phone,website,revenue::text AS revenue,version";
/// The fields a role may be restricted from; `code` and
/// `status` are protected, `id` and `name` implicitly.
pub const RESTRICTABLE: [&str; 7] = [
    "registration_number",
    "tax_id",
    "jurisdiction",
    "email",
    "phone",
    "website",
    "revenue",
];
/// The statuses a company may be created in; the others are reached only
/// through a lifecycle operation (K2).
pub const INITIAL_STATUSES: [&str; 2] = ["active", "pending"];
pub const STATUSES: [&str; 4] = ["active", "suspended", "pending", "archived"];
const ARCHIVED: &str = "archived";

/// Id, code and the name a header shows: the legal name when there is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub id: OrganisationId,
    pub code: String,
    pub display_name: String,
}

/// One live company's identity in this tenant, or `None` for a missing,
/// soft-deleted or other-tenant id.
pub async fn identity(
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
) -> Result<Option<Identity>> {
    if id <= 0 {
        return Ok(None);
    }
    let row = client
        .query_opt(
            "SELECT id,code,legal_name,name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &id],
        )
        .await?;
    row.map(|row| {
        let legal_name: Option<String> = row.get(2);
        let name: String = row.get(3);
        Ok(Identity {
            id: OrganisationId::new(row.get(0)).map_err(|_| Error::Internal)?,
            code: row.get(1),
            display_name: display_name(legal_name.as_deref(), &name),
        })
    })
    .transpose()
}

pub fn display_name(legal_name: Option<&str>, name: &str) -> String {
    match legal_name {
        Some(legal) if !legal.trim().is_empty() => legal.to_owned(),
        _ => name.to_owned(),
    }
}

/// Confirms one company is live in this tenant, for a caller that only needs
/// it to exist before acting on something attached to it.
pub async fn require_live(client: &impl GenericClient, scope: &Scope, id: i64) -> Result<i64> {
    if id <= 0 {
        return Err(Error::NotFound);
    }
    client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &id],
        )
        .await?
        .map(|_| id)
        .ok_or(Error::NotFound)
}

/// The guard every write to a company or into it begins with: a live row
/// whose status is `archived` is read-only for good (`WriteError::Archived`).
/// `lock` takes the row `FOR NO KEY UPDATE`, so the status judged is the one
/// the caller's transaction will see until it commits. The weaker row lock is
/// compatible with Queue's `FOR KEY SHARE` workplace proof while still
/// excluding company updates, archival and deletion.
pub async fn require_writable(
    client: &dyn ProofClient,
    scope: &Scope,
    id: i64,
    lock: bool,
) -> std::result::Result<i64, WriteError> {
    crate::setup::admit(client, scope, id).await?;
    require_writable_in(client, scope.tenant(), id, lock).await
}
/// [`require_writable`] for a system principal with no account scope.
pub async fn require_writable_in(
    client: &dyn ProofClient,
    tenant: i64,
    id: i64,
    lock: bool,
) -> std::result::Result<i64, WriteError> {
    if id <= 0 {
        return Err(WriteError::NotFound);
    }
    let sql = format!(
        "SELECT status FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL{}",
        if lock { " FOR NO KEY UPDATE" } else { "" }
    );
    let row = client
        .query_opt(&sql, &[&tenant, &id])
        .await
        .map_err(WriteError::Access)?
        .ok_or(WriteError::NotFound)?;
    if row.get::<_, String>(0) == ARCHIVED {
        return Err(WriteError::Archived);
    }
    Ok(id)
}

/// Authorizes one live company as the target of an operation: the capability now, and either the company
/// the actor is currently working in or `admin.company.tenant-wide.manage` for any
/// other company of the tenant. Missing and cross-tenant ids are `NotFound`.
/// A named system principal (`Scope::principal`, SP1) is affiliated with no
/// company: once an administrator granted it the capability in this tenant,
/// its reach is every live company of the tenant, with no second key.
pub async fn authorize_target(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
    capability: &str,
) -> Result<i64> {
    authorize_key(client, scope, capability).await?;
    require_live(client, scope, id).await?;
    crate::setup::admit(client, scope, id).await?;
    if !reaches(client, scope, id).await? {
        return Err(Error::Forbidden);
    }
    Ok(id)
}

/// The Tenancy proof provider bound at boot (`PartyProofs::bind_organisations`):
/// a target is proven only when it is a live, unarchived company of the
/// actor's own tenant. An id alone is never such a proof.
pub struct Provider;
impl OrganisationProvider for Provider {
    fn prove<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: OrganisationId,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let row = client
                .query_opt(
                    "SELECT status FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .ok_or(Error::NotFound)?;
            if row.get::<_, String>(0) == ARCHIVED {
                return Err(Error::Forbidden);
            }
            Ok(())
        })
    }
}

/// Tenancy's naming directory (`PartyProofs::bind_directory`, K15): the
/// companies a Base picker may offer and the target proof a Base binder asks
/// for, on the caller's sealed connection. `selectable` and `target`
/// are `Company.list_selectable_companies/2` and
/// `authorize_company_target/3`: the operation capability now, and the
/// current company unless `admin.company.tenant-wide.manage` widens the
/// reach to the whole tenant. Archived companies are flagged, never hidden
/// from `in_scope`, and never offered by `selectable`: a write into one is
/// refused anyway, and a picker must not offer what submit would reject.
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
             AND ($5::text IS NULL OR name ILIKE $5 OR legal_name ILIKE $5 OR code ILIKE $5) \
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
/// Whether `scope` may work in company `id` right now: a live company of its
/// own tenant with an explicit desk. An archived company stays reachable for
/// the people whose desks it kept, so its records stay readable for audit and
/// retention; every write into it is refused by [`require_writable`]. This is
/// the fact Tenancy asks for a session's chosen company
/// (`Scope::current_company`) and the test the switch applies before storing
/// a choice. It grants nothing: an operational owner still uses
/// `authorize_work_target` with its own capability, while company-record
/// administration uses `authorize_target`. A missing or cross-tenant company
/// is `false`, never an error, so a stale choice selects another valid desk.
pub async fn reachable(
    client: &dyn ProofClient,
    scope: &Scope,
    id: OrganisationId,
) -> Result<bool> {
    let mode = client
        .query_opt("SHOW transaction_read_only", &[])
        .await?
        .ok_or(Error::Internal)?;
    let sql = if mode.get::<_, &str>(0) == "on" {
        "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL"
    } else {
        "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR KEY SHARE"
    };
    let live = client
        .query_opt(sql, &[&scope.tenant(), &id.get()])
        .await?
        .is_some();
    if !live {
        return Ok(false);
    }
    crate::work_access::reaches(client, scope, id).await
}

/// Whether the actor reaches the whole tenant's companies (the tenant-wide
/// reach, or a granted system principal), read without logging a decision.
pub(crate) async fn reaches_tenant(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    Ok(scope.principal().is_some() || holds_proof(client, scope, TENANT_WIDE).await?)
}

/// The current desk, or the whole tenant with the tenant-wide reach; a granted
/// system principal reaches every company of its tenant (`authorize_target`).
/// The tenant-wide decision is logged: this is the proof an operation relies on.
pub(crate) async fn reaches(client: &dyn ProofClient, scope: &Scope, id: i64) -> Result<bool> {
    if reaches_without_tenant_wide(scope, id) {
        return Ok(true);
    }
    Ok(decide_proof(client, scope, TENANT_WIDE).await?.allowed)
}
pub(crate) fn reaches_without_tenant_wide(scope: &Scope, id: i64) -> bool {
    scope.principal().is_some()
        || scope
            .current_company()
            .is_some_and(|company| company.get() == id)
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

use bilibi_party::{default_code, CodeKind};

/// What a create submits: the creation fields, as the
/// create page, the agent operation and the provisioning command send them.
/// Unknown keys (HR, account, grant fields) are refused.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NewCompany {
    pub create_anyway: Option<crate::CreateAnyway>,
    pub name: String,
    pub code: Option<String>,
    pub status: Option<String>,
    pub parent_id: Option<i64>,
    pub legal_name: Option<String>,
    pub registration_number: Option<String>,
    pub tax_id: Option<String>,
    pub legal_entity_type_id: Option<i64>,
    pub jurisdiction: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub website: Option<String>,
}
/// A create that passed its own validation: trimmed, defaulted, with a code.
/// Reference facts (parent, legal entity type, jurisdiction, code uniqueness)
/// are still proven on the write's transaction by `check_references`.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidCompany {
    pub name: String,
    pub code: String,
    pub status: String,
    pub parent_id: Option<i64>,
    pub legal_name: Option<String>,
    pub registration_number: Option<String>,
    pub tax_id: String,
    pub legal_entity_type_id: Option<i64>,
    pub jurisdiction: Option<String>,
    pub email: String,
    pub phone: String,
    pub website: Option<String>,
}
pub(crate) fn trimmed(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
fn bounded(
    errors: &mut Vec<FieldError>,
    field: &'static str,
    value: &Option<String>,
    max: usize,
) -> Option<String> {
    let value = trimmed(value);
    if value.as_ref().is_some_and(|v| v.chars().count() > max) {
        errors.push(FieldError::new(
            field,
            format!("should be at most {max} character(s)"),
        ));
    }
    value
}
/// The restricted-field refusal of the create path: a field the actor may not see is not theirs to set,
/// whatever the value.
pub fn validate(
    new: &NewCompany,
    restricted: &HashSet<String>,
) -> std::result::Result<ValidCompany, Vec<FieldError>> {
    let mut errors = Vec::new();
    let name = new.name.trim().to_owned();
    if name.is_empty() {
        errors.push(FieldError::new("name", "can't be blank"));
    } else if name.chars().count() > 160 {
        errors.push(FieldError::new(
            "name",
            "should be at most 160 character(s)",
        ));
    }
    let code = trimmed(&new.code).unwrap_or_else(|| default_code(&name, CodeKind::Company, 1));
    if code.is_empty() {
        errors.push(FieldError::new("code", "can't be blank"));
    } else if code.chars().count() > 255 {
        errors.push(FieldError::new(
            "code",
            "should be at most 255 character(s)",
        ));
    }
    let status = trimmed(&new.status).unwrap_or_else(|| "active".into());
    if !INITIAL_STATUSES.contains(&status.as_str()) {
        errors.push(FieldError::new("status", "is invalid"));
    }
    let legal_name = bounded(&mut errors, "legal_name", &new.legal_name, 255);
    let registration_number = bounded(
        &mut errors,
        "registration_number",
        &new.registration_number,
        255,
    );
    let tax_id = bounded(&mut errors, "tax_id", &new.tax_id, 64).unwrap_or_default();
    let phone = bounded(&mut errors, "phone", &new.phone, 64).unwrap_or_default();
    let website = bounded(&mut errors, "website", &new.website, 255);
    let email = bounded(&mut errors, "email", &new.email, 254).unwrap_or_default();
    if !email.is_empty() && !email_shaped(&email) {
        errors.push(FieldError::new("email", "must be an email address"));
    }
    let jurisdiction = trimmed(&new.jurisdiction).map(|iso| iso.to_ascii_uppercase());
    if jurisdiction
        .as_ref()
        .is_some_and(|iso| iso.len() != 2 || !iso.bytes().all(|b| b.is_ascii_uppercase()))
    {
        errors.push(FieldError::new(
            "jurisdiction",
            "must be a valid country ISO code",
        ));
    }
    for (field, present) in [
        ("parent_id", new.parent_id.is_some_and(|id| id <= 0)),
        (
            "legal_entity_type_id",
            new.legal_entity_type_id.is_some_and(|id| id <= 0),
        ),
    ] {
        if present {
            errors.push(FieldError::new(field, "is invalid"));
        }
    }
    let attempted = [
        ("registration_number", registration_number.is_some()),
        ("tax_id", !tax_id.is_empty()),
        ("jurisdiction", jurisdiction.is_some()),
        ("email", !email.is_empty()),
        ("phone", !phone.is_empty()),
        ("website", website.is_some()),
    ];
    for (field, present) in attempted {
        if present && restricted.contains(field) {
            errors.push(FieldError::new(field, "is restricted"));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(ValidCompany {
        name,
        code,
        status,
        parent_id: new.parent_id,
        legal_name,
        registration_number,
        tax_id,
        legal_entity_type_id: new.legal_entity_type_id,
        jurisdiction,
        email,
        phone,
        website,
    })
}
/// `~r/^[^\s@]+@[^\s@]+$/`, the source's shape check.
pub fn email_shaped(email: &str) -> bool {
    match email.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && !domain.is_empty()
                && !local.contains(char::is_whitespace)
                && !domain.contains(['@'])
                && !domain.contains(char::is_whitespace)
        }
        None => false,
    }
}

/// Whether a jurisdiction ISO code names a known country. Geonames is the
/// reference; a country it does not hold cannot be recorded as a jurisdiction.
pub async fn known_country(client: &dyn ReadClient, iso: &str) -> Result<bool> {
    Ok(client
        .query_opt("SELECT 1 FROM geonames_countries WHERE iso=$1", &[&iso])
        .await?
        .is_some())
}

/// Proves the reference facts of a validated create on the caller's
/// connection or transaction: a live parent of the same tenant, an existing
/// legal entity type, a known jurisdiction and a code no live or deleted
/// company of the tenant already carries. Returns the field errors found.
pub async fn check_references(
    client: &dyn ReadClient,
    tenant: i64,
    company: &ValidCompany,
    except_id: Option<i64>,
) -> Result<Vec<FieldError>> {
    let mut errors = Vec::new();
    if let Some(parent) = company.parent_id {
        let live = client
            .query_opt(
                "SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&tenant, &parent],
            )
            .await?
            .is_some();
        if !live || except_id == Some(parent) {
            errors.push(FieldError::new(
                "parent_id",
                if except_id == Some(parent) {
                    "cannot be set to itself"
                } else {
                    "does not exist"
                },
            ));
        }
    }
    if let Some(type_id) = company.legal_entity_type_id {
        let exists = client
            .query_opt(
                "SELECT id FROM company_legal_entity_types WHERE id=$1",
                &[&type_id],
            )
            .await?
            .is_some();
        if !exists {
            errors.push(FieldError::new("legal_entity_type_id", "does not exist"));
        }
    }
    if let Some(iso) = &company.jurisdiction {
        if !known_country(client, iso).await? {
            errors.push(FieldError::new(
                "jurisdiction",
                "must be a valid country ISO code",
            ));
        }
    }
    let taken = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2 AND id IS DISTINCT FROM $3",
            &[&tenant, &company.code, &except_id],
        )
        .await?
        .is_some();
    if taken {
        errors.push(FieldError::new("code", "has already been taken"));
    }
    Ok(errors)
}

pub(crate) async fn available_code(
    client: &dyn ReadClient,
    tenant: i64,
    name: &str,
) -> Result<String> {
    available_code_matching(client, tenant, name, |_| true).await
}

pub(crate) async fn available_code_for_preview(
    client: &dyn bilibi_agent_api::OperationClient,
    tenant: i64,
    name: &str,
) -> Result<String> {
    available_code_matching(client, tenant, name, |code| {
        client.reserve_preview_value("core.company.code", code)
    })
    .await
}

async fn available_code_matching<C: ReadClient + ?Sized>(
    client: &C,
    tenant: i64,
    name: &str,
    mut accept: impl FnMut(&str) -> bool,
) -> Result<String> {
    const BATCH: u64 = 128;
    const MAX: u64 = 9_999_999_999;
    let mut start = 1;
    while start <= MAX {
        let end = (start + BATCH - 1).min(MAX);
        let candidates: Vec<_> = (start..=end)
            .map(|suffix| default_code(name, CodeKind::Company, suffix))
            .collect();
        let taken: HashSet<String> = client
            .query(
                "SELECT code FROM companies WHERE tenant_id=$1 AND code=ANY($2::text[])",
                &[&tenant, &candidates],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if let Some(candidate) = candidates
            .into_iter()
            .find(|code| !taken.contains(code) && accept(code))
        {
            return Ok(candidate);
        }
        start = end + 1;
    }
    Err(Error::Internal)
}

/// Serializes concurrent creates of the same code within a tenant for the
/// rest of the transaction, so the uniqueness check above cannot race.
pub async fn lock_code(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    code: &str,
) -> Result<()> {
    client
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('company-code-' || $1::text || ':' || $2, 0))",
            &[&tenant.to_string(), &code],
        )
        .await?;
    Ok(())
}

/// Inserts the company row. Plain SQL on the caller's transaction: the
/// audited paths wrap it in `tx.mutate`, provisioning records its own action.
pub async fn insert(sql: &Transaction<'_>, tenant: i64, company: &ValidCompany) -> Result<Company> {
    let row = sql.query_one(&format!("INSERT INTO companies(tenant_id,parent_id,name,code,status,legal_name,registration_number,tax_id,legal_entity_type_id,jurisdiction,email,phone,website,updated_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,now()) RETURNING {COLUMNS}"), &[
        &tenant, &company.parent_id, &company.name, &company.code, &company.status, &company.legal_name,
        &company.registration_number, &company.tax_id, &company.legal_entity_type_id, &company.jurisdiction,
        &company.email, &company.phone, &company.website,
    ]).await?;
    Ok(Company::from_row(&row, &HashSet::new()))
}

/// The outcome of a create: the company, or why it was refused. A refusal
/// is an outcome a form shows in place, never an `Error`.
#[derive(Clone, Debug)]
pub enum CreateOutcome {
    Created(Box<Company>),
    Refused(Vec<FieldError>),
}

/// Creates a company under the scope's tenant as an audited mutation:`admin.company.create` now, the actor's
/// field restrictions, the reference facts on this transaction, one
/// `company` change. Shares the caller's transaction; never commits it.
pub async fn create(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    new: &NewCompany,
) -> Result<CreateOutcome> {
    create_with_fields(tx, scope, new, &crate::CompanyFieldValues::new()).await
}

/// Creates a company and its statically contributed Extension fields in the
/// same audited transaction.
pub async fn create_with_fields(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    new: &NewCompany,
    fields: &crate::CompanyFieldValues,
) -> Result<CreateOutcome> {
    authorize_key(tx.sql(), scope, CREATE).await?;
    let restricted = crate::field_contributions::effective_restrictions(tx.sql(), scope).await?;
    let mut field_errors = crate::field_contributions::validate_create(fields);
    field_errors.extend(crate::field_contributions::validate_choices(tx, scope, fields).await);
    field_errors.extend(crate::field_contributions::validate_restrictions(
        fields,
        &restricted,
    ));
    let custom = if field_errors.is_empty() {
        match crate::field_contributions::custom_locked(
            tx.sql(),
            scope,
            fields,
            &serde_json::Map::new(),
        )
        .await?
        {
            Ok(stored) => stored,
            Err(errors) => {
                field_errors.extend(errors);
                serde_json::Map::new()
            }
        }
    } else {
        serde_json::Map::new()
    };
    if !field_errors.is_empty() {
        return Ok(CreateOutcome::Refused(field_errors));
    }
    let mut company = match validate(new, &restricted) {
        Ok(company) => company,
        Err(errors) => return Ok(CreateOutcome::Refused(errors)),
    };
    let tenant = scope.tenant();
    crate::hierarchy::lock(tx.sql(), scope).await?;
    if trimmed(&new.code).is_none() {
        company.code = available_code(tx.sql(), tenant, &company.name).await?;
    }
    if let Some(parent) = company.parent_id {
        authorize_target(tx.sql(), scope, parent, CREATE).await?;
        require_writable(tx.sql(), scope, parent, true)
            .await
            .map_err(|e| match e {
                crate::WriteError::Access(e) => e,
                _ => Error::Forbidden,
            })?;
    }
    tx.sql().execute("SELECT pg_advisory_xact_lock(hashtextextended('company-name-' || $1::text || ':' || lower(btrim($2)), 0))", &[&tenant.to_string(), &company.name]).await?;
    lock_code(tx.sql(), tenant, &company.code).await?;
    let mut errors = check_references(tx.sql(), tenant, &company, None).await?;
    errors.extend(crate::hierarchy::check_parent(tx.sql(), scope, None, company.parent_id).await?);
    errors.extend(crate::duplicates::check_create(tx.sql(), scope, new).await?);
    if !errors.is_empty() {
        return Ok(CreateOutcome::Refused(errors));
    }
    let anyway = new.create_anyway.clone().map(|mut a| {
        a.reason = a.reason.trim().to_owned();
        a
    });
    let created = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let created = insert(sql, tenant, &company).await?;
                let mut value = created.to_json();
                if let Some(anyway) = anyway {
                    value["create_anyway"] =
                        serde_json::to_value(anyway).map_err(|_| Error::Internal)?;
                }
                let change = Change {
                    kind: "company".into(),
                    id: created.id,
                    old: serde_json::Value::Null,
                    new: value,
                };
                Ok((created, vec![change]))
            })
        })
        .await?;
    crate::field_contributions::create(tx, scope, created.id, fields).await?;
    crate::field_contributions::custom_create(tx, scope, created.id, &custom).await?;
    Ok(CreateOutcome::Created(Box::new(created)))
}

/// A reviewed create's normalized company and duplicate suggestions. Preview
/// reserves nothing; `create` rechecks authority, references and duplicate policy.
#[derive(Clone, Debug)]
pub struct CreatePreview {
    pub company: ValidCompany,
    pub matches: crate::CreateMatches,
}

/// Validates and matches a create on the caller's read connection or transaction. Never acquires a pooled connection,
/// writes a company or commits the caller's transaction. Invalid fields are an
/// inner refusal; access and database failures are outer errors. Matching is
/// advisory: `create` enforces the configured duplicate-review policy at save.
pub async fn preview_create(
    client: &dyn ReadClient,
    scope: &Scope,
    new: &NewCompany,
) -> Result<std::result::Result<CreatePreview, Vec<FieldError>>> {
    preview_create_with_fields(client, scope, new, &crate::CompanyFieldValues::new()).await
}

/// The same preview including contributed Extension fields, with their current
/// restrictions and active pick-list choices on the caller's connection.
pub async fn preview_create_with_fields(
    client: &dyn ReadClient,
    scope: &Scope,
    new: &NewCompany,
    fields: &crate::CompanyFieldValues,
) -> Result<std::result::Result<CreatePreview, Vec<FieldError>>> {
    authorize_proof(client, scope, CREATE).await?;
    let restricted = crate::field_contributions::effective_restrictions_read(client, scope).await?;
    let mut field_errors = crate::field_contributions::validate_create(fields);
    field_errors.extend(
        crate::field_contributions::validate_choice_snapshot(
            client,
            scope,
            fields,
            &crate::CompanyFieldValues::new(),
        )
        .await,
    );
    field_errors.extend(crate::field_contributions::validate_restrictions(
        fields,
        &restricted,
    ));
    if field_errors.is_empty() {
        if let Err(errors) = crate::field_contributions::custom_preview(
            client,
            scope,
            fields,
            &serde_json::Map::new(),
        )
        .await?
        {
            field_errors.extend(errors);
        }
    }
    if !field_errors.is_empty() {
        return Ok(Err(field_errors));
    }
    let mut company = match validate(new, &restricted) {
        Ok(company) => company,
        Err(errors) => return Ok(Err(errors)),
    };
    if trimmed(&new.code).is_none() {
        company.code = available_code(client, scope.tenant(), &company.name).await?;
    }
    let mut errors = check_references(client, scope.tenant(), &company, None).await?;
    errors.extend(crate::hierarchy::check_parent(client, scope, None, company.parent_id).await?);
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    let matches = crate::duplicates::create_matches(client, scope, new).await?;
    Ok(Ok(CreatePreview { company, matches }))
}

/// One page of companies: search words over name, code and legal name
/// through the indexed `search_vector`, with each row's parent name and
/// whether it is the tenant's primary company. The caller sets the
/// statement bounds of its connection (`core.company.list` reads under
/// Grid's `BOUNDS`).
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchQuery {
    pub search: String,
    pub status: String,
    pub page: i64,
    pub page_size: i64,
}
impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            status: String::new(),
            page: 1,
            page_size: 25,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Entry {
    pub company: Company,
    pub parent_name: Option<String>,
    pub primary: bool,
}
pub struct SearchPage {
    pub entries: Vec<Entry>,
    pub total: i64,
}
pub async fn search(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    query: &SearchQuery,
) -> Result<SearchPage> {
    if !(1..=100_000).contains(&query.page)
        || !(1..=300).contains(&query.page_size)
        || query.search.chars().count() > 200
        || !(query.status.is_empty() || STATUSES.contains(&query.status.as_str()))
    {
        return Err(Error::Invalid);
    }
    authorize_key(client, scope, crate::contributions::LIST).await?;
    // A tenant-setup scope lists only the tenant's own companies (ADR 36).
    let own = crate::setup::own_companies(client, scope).await?;
    let masked = restrictions(client, scope).await?;
    // Words match through the indexed `search_vector` (name, code, legal
    // name; none of them restrictable) as Base Search reads them: each word
    // as a word prefix, all required, and a plain lookup also as PostgreSQL
    // parses the whole text, so `amazon.com` or `po-2024-001` is found.
    let terms = bilibi_search::terms(&query.search);
    let (words, plain) = (terms.query, terms.plain);
    if words.is_none() && !query.search.trim().is_empty() {
        return Ok(SearchPage {
            entries: Vec::new(),
            total: 0,
        });
    }
    let filter = format!(
        "c.tenant_id=$1 AND c.deleted_at IS NULL AND ($2='' OR c.status=$2) AND ($5::bigint[] IS NULL OR c.id=ANY($5)) AND {}",
        match (&words, &plain) {
            (Some(_), Some(_)) => "c.search_vector @@ (to_tsquery('simple', $3::text) || plainto_tsquery('simple', $4::text))",
            (Some(_), None) => "c.search_vector @@ to_tsquery('simple', $3::text) AND $4::text IS NULL",
            (None, _) => "$3::text IS NULL AND $4::text IS NULL",
        }
    );
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM companies c WHERE {filter}"),
            &[&scope.tenant(), &query.status, &words, &plain, &own],
        )
        .await?
        .get(0);
    // Qualify each complete expression: replacing `id,` also rewrites the
    // suffix of `tenant_id`, `parent_id` and `legal_entity_type_id`.
    let columns = COLUMNS
        .split(',')
        .map(|column| format!("c.{column}"))
        .collect::<Vec<_>>()
        .join(",");
    // With words, page from the indexed matches: ordered by name with a
    // limit, PostgreSQL would otherwise walk the tenant's name index and test
    // every company against the words until the page fills.
    let page = if words.is_some() {
        format!("WITH matched AS MATERIALIZED (SELECT c.id, c.name FROM companies c WHERE {filter}), page AS (SELECT id FROM matched ORDER BY name, id LIMIT $6 OFFSET $7) SELECT {columns} FROM page JOIN companies c ON c.tenant_id=$1 AND c.id=page.id")
    } else {
        format!("SELECT {columns} FROM companies c WHERE {filter} ORDER BY c.name, c.id LIMIT $6 OFFSET $7")
    };
    let sql = format!("SELECT {columns},p.name AS parent_name,(t.company_id IS NOT NULL) AS is_primary FROM ({page}) c LEFT JOIN companies p ON p.tenant_id=c.tenant_id AND p.id=c.parent_id AND p.deleted_at IS NULL LEFT JOIN tenant_primary_companies t ON t.tenant_id=c.tenant_id AND t.company_id=c.id ORDER BY c.name, c.id");
    let entries = client
        .query(
            &sql,
            &[
                &scope.tenant(),
                &query.status,
                &words,
                &plain,
                &own,
                &query.page_size,
                &((query.page - 1) * query.page_size),
            ],
        )
        .await?
        .iter()
        .map(|row| Entry {
            company: Company::from_row(row, &masked),
            parent_name: row.get("parent_name"),
            primary: row.get("is_primary"),
        })
        .collect();
    Ok(SearchPage { entries, total })
}
/// LIKE metacharacters are literal: search is a case-insensitive substring.
pub fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

impl Company {
    /// The JSON shape of a company for audit and agent results, masked fields
    /// already replaced by the mask text.
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "id": self.id, "tenant_id": self.tenant_id, "parent_id": self.parent_id, "name": self.name, "code": self.code,
            "status": self.status, "legal_name": self.legal_name, "registration_number": self.registration_number,
            "tax_id": self.tax_id, "legal_entity_type_id": self.legal_entity_type_id, "jurisdiction": self.jurisdiction,
            "email": self.email, "phone": self.phone, "website": self.website, "revenue": self.revenue, "version": self.version,
        })
    }
    /// Which of this read model's fields carry the mask rather than a value.
    pub fn masked_fields(&self) -> HashSet<String> {
        [
            ("registration_number", self.registration_number.as_deref()),
            ("tax_id", Some(self.tax_id.as_str())),
            ("jurisdiction", self.jurisdiction.as_deref()),
            ("email", Some(self.email.as_str())),
            ("phone", Some(self.phone.as_str())),
            ("website", self.website.as_deref()),
            ("revenue", Some(self.revenue.as_str())),
        ]
        .into_iter()
        .filter(|(_, value)| *value == Some(MASK))
        .map(|(field, _)| field.to_owned())
        .collect()
    }
}

/// Tenant-wide User read-model seam.
/// Includes archived and soft-deleted companies so historical accounts remain
/// listable. The caller authorizes its own read; these IDs convey no write or
/// login authority and are never used to decide account eligibility.
pub async fn list_tenant_company_ids(
    client: &impl GenericClient,
    scope: &Scope,
) -> Result<Vec<OrganisationId>> {
    client
        .query(
            "SELECT id FROM companies WHERE tenant_id=$1 ORDER BY id",
            &[&scope.tenant()],
        )
        .await?
        .into_iter()
        .map(|row| OrganisationId::new(row.get(0)).map_err(|_| Error::Internal))
        .collect()
}

pub(crate) async fn preview_import_undo(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
    version: i64,
) -> Result<Company> {
    authorize_key(client, scope, CREATE).await?;
    crate::setup::admit(client, scope, id).await?;
    let row = client
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL"
            ),
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let company = Company::from_row(&row, &HashSet::new());
    if company.version != version {
        return Err(Error::Conflict);
    }
    if crate::primary::is_primary(client, scope, id).await? {
        return Err(Error::refused(
            "The tenant's primary company cannot be removed by undoing an import.",
        ));
    }
    Ok(company)
}

/// Remove one untouched Company whose import undo claim is held in the same
/// transaction. Any company that now has dependents is left in place.
pub(crate) async fn undo_import(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
) -> Result<()> {
    authorize_key(tx.sql(), scope, CREATE).await?;
    crate::setup::admit(tx.sql(), scope, id).await?;
    let row = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR UPDATE"
            ),
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let old = Company::from_row(&row, &HashSet::new());
    if old.version != version {
        return Err(Error::Conflict);
    }
    if crate::primary::is_primary(tx.sql(), scope, id).await? {
        return Err(Error::refused(
            "The tenant's primary company cannot be removed by undoing an import.",
        ));
    }
    let tenant = scope.tenant();
    tx.mutate(move |sql| {
        Box::pin(async move {
            match sql
                .query_opt(
                    "DELETE FROM companies WHERE tenant_id=$1 AND id=$2 AND version=$3 AND deleted_at IS NULL RETURNING id",
                    &[&tenant, &id, &version],
                )
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => return Err(Error::Conflict),
                Err(error)
                    if error.code()
                        == Some(&tokio_postgres::error::SqlState::FOREIGN_KEY_VIOLATION) =>
                {
                    return Err(Error::refused(
                        "Another record now uses this company, so it was left alone.",
                    ));
                }
                Err(error) => return Err(error.into()),
            }
            Ok((
                (),
                vec![Change {
                    kind: "company".into(),
                    id,
                    old: old.to_json(),
                    new: serde_json::Value::Null,
                }],
            ))
        })
    })
    .await
}
