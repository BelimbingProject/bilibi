//! Legal entity types and department types: two global reference catalogs with
//! no tenant column. Reads take any connection; writes take the sealed scope,
//! check `admin.company.create`, `.update` or `.delete` held in the platform
//! operator's tenant at the moment of the call. `authorize_write` also proves
//! the operator may list the catalog, since write previews can disclose values
//! from these installation-wide catalogs without going through a browser route.
use crate::{
    contributions::{CREATE, DELETE, LIST, UPDATE},
    FieldError, WriteError,
};
use bilibi_authz::authorize_operator;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use tokio_postgres::{GenericClient, Row};

pub const CATEGORIES: [&str; 4] = ["administrative", "operational", "revenue", "support"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LegalEntityType {
    pub id: i64,
    pub code: String,
    pub name: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub version: i64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DepartmentType {
    pub id: i64,
    pub code: String,
    pub name: String,
    pub category: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub version: i64,
}
const LEGAL_COLUMNS: &str = "id,code,name,description,is_active,version";
const DEPARTMENT_COLUMNS: &str = "id,code,name,category,description,is_active,version";
impl LegalEntityType {
    fn from_row(row: &Row) -> Self {
        Self {
            id: row.get("id"),
            code: row.get("code"),
            name: row.get("name"),
            description: row.get("description"),
            is_active: row.get("is_active"),
            version: row.get("version"),
        }
    }
    fn to_json(&self) -> serde_json::Value {
        json!({"code":self.code,"name":self.name,"description":self.description,"is_active":self.is_active,"version":self.version})
    }
}
impl DepartmentType {
    fn from_row(row: &Row) -> Self {
        Self {
            id: row.get("id"),
            code: row.get("code"),
            name: row.get("name"),
            category: row.get("category"),
            description: row.get("description"),
            is_active: row.get("is_active"),
            version: row.get("version"),
        }
    }
    fn to_json(&self) -> serde_json::Value {
        json!({"code":self.code,"name":self.name,"category":self.category,"description":self.description,"is_active":self.is_active,"version":self.version})
    }
}

/// Sort keys the screens offer; the SQL identifier comes from this enum only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TypeSort {
    #[default]
    Name,
    Code,
    Category,
    Active,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Asc,
    Desc,
}
impl Direction {
    fn sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}
fn order(sort: TypeSort, direction: Direction) -> String {
    let dir = direction.sql();
    match sort {
        TypeSort::Name => format!("name {dir}, id"),
        TypeSort::Code => format!("code {dir}, id"),
        TypeSort::Category => format!("category {dir}, name ASC, id"),
        TypeSort::Active => format!("is_active {dir}, name ASC, id"),
    }
}

pub async fn list_legal_entity_types(
    client: &impl GenericClient,
    sort: TypeSort,
    direction: Direction,
) -> Result<Vec<LegalEntityType>> {
    let sort = if sort == TypeSort::Category {
        TypeSort::Name
    } else {
        sort
    };
    let sql = format!(
        "SELECT {LEGAL_COLUMNS} FROM company_legal_entity_types ORDER BY {}",
        order(sort, direction)
    );
    Ok(client
        .query(&sql, &[])
        .await?
        .iter()
        .map(LegalEntityType::from_row)
        .collect())
}
pub async fn get_legal_entity_type(
    client: &impl GenericClient,
    id: i64,
) -> Result<Option<LegalEntityType>> {
    if id <= 0 {
        return Ok(None);
    }
    Ok(client
        .query_opt(
            &format!("SELECT {LEGAL_COLUMNS} FROM company_legal_entity_types WHERE id=$1"),
            &[&id],
        )
        .await?
        .as_ref()
        .map(LegalEntityType::from_row))
}
/// Department types, optionally one category and only active ones (the
/// pickers), in the requested order.
pub async fn list_department_types(
    client: &impl GenericClient,
    category: Option<&str>,
    active_only: bool,
    sort: TypeSort,
    direction: Direction,
) -> Result<Vec<DepartmentType>> {
    let category = category.filter(|category| CATEGORIES.contains(category));
    let sql = format!(
        "SELECT {DEPARTMENT_COLUMNS} FROM company_department_types WHERE ($1::text IS NULL OR category=$1) AND (NOT $2 OR is_active) ORDER BY {}",
        order(sort, direction)
    );
    Ok(client
        .query(&sql, &[&category, &active_only])
        .await?
        .iter()
        .map(DepartmentType::from_row)
        .collect())
}
pub async fn get_department_type(
    client: &impl GenericClient,
    id: i64,
) -> Result<Option<DepartmentType>> {
    if id <= 0 {
        return Ok(None);
    }
    Ok(client
        .query_opt(
            &format!("SELECT {DEPARTMENT_COLUMNS} FROM company_department_types WHERE id=$1"),
            &[&id],
        )
        .await?
        .as_ref()
        .map(DepartmentType::from_row))
}

/// `category` is required for department types and rejected for legal entity types.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct NewType {
    pub code: String,
    pub name: String,
    pub category: Option<String>,
    pub description: Option<String>,
    /// Absent is active, the catalog's default.
    pub is_active: Option<bool>,
}
/// What an update submits: the code never changes, `version` is the one the form loaded.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct TypeUpdate {
    pub name: String,
    pub category: Option<String>,
    pub description: Option<String>,
    pub version: i64,
}
#[derive(Clone, Debug)]
pub enum Outcome<T> {
    Saved(T),
    Refused(Vec<FieldError>),
}

fn clean(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}
fn validate_name(errors: &mut Vec<FieldError>, name: &str) -> String {
    let name = name.trim().to_owned();
    if name.is_empty() {
        errors.push(FieldError::new("name", "can't be blank"));
    } else if name.chars().count() > 255 {
        errors.push(FieldError::new(
            "name",
            "should be at most 255 character(s)",
        ));
    }
    name
}
/// A code is letters, digits, `_`, `-` and `.`, as a relationship role's is;
/// its case is kept (`ENG`, `sdn_bhd`).
fn validate_code(errors: &mut Vec<FieldError>, code: &str) -> String {
    let code = code.trim().to_owned();
    if code.is_empty() {
        errors.push(FieldError::new("code", "can't be blank"));
    } else if code.chars().count() > 255 {
        errors.push(FieldError::new(
            "code",
            "should be at most 255 character(s)",
        ));
    } else if !code
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        errors.push(FieldError::new(
            "code",
            "Use only letters, digits, '_', '-' and '.' with no spaces.",
        ));
    }
    code
}
fn validate_category(errors: &mut Vec<FieldError>, category: &Option<String>) -> String {
    match clean(category) {
        None => {
            errors.push(FieldError::new("category", "can't be blank"));
            String::new()
        }
        Some(category) if !CATEGORIES.contains(&category.as_str()) => {
            errors.push(FieldError::new("category", "is invalid"));
            category
        }
        Some(category) => category,
    }
}

pub(crate) async fn authorize_write(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    capability: &str,
) -> Result<()> {
    authorize_operator(client, scope, LIST).await?;
    bilibi_authz::authorize_key(client, scope, capability).await
}

fn checked_description(
    errors: &mut Vec<FieldError>,
    description: &Option<String>,
) -> Option<String> {
    let limit = bilibi_ui::params::FIELD_LIMIT;
    if description
        .as_ref()
        .is_some_and(|value| value.chars().count() > limit)
    {
        errors.push(FieldError::new(
            "description",
            format!("should be at most {limit} character(s)"),
        ));
    }
    clean(description)
}

fn checked_category(
    errors: &mut Vec<FieldError>,
    category: &Option<String>,
    department: bool,
    required: bool,
) -> Option<String> {
    if department {
        (required || category.is_some()).then(|| validate_category(errors, category))
    } else {
        if category.is_some() {
            errors.push(FieldError::new(
                "category",
                "is only available for department types",
            ));
        }
        None
    }
}

pub(crate) struct NewProposal {
    pub code: String,
    pub name: String,
    pub category: Option<String>,
    pub description: Option<String>,
    pub is_active: bool,
}

pub(crate) fn normalize_new(
    new: &NewType,
    department: bool,
) -> std::result::Result<NewProposal, Vec<FieldError>> {
    let mut errors = Vec::new();
    let proposal = NewProposal {
        code: validate_code(&mut errors, &new.code),
        name: validate_name(&mut errors, &new.name),
        category: checked_category(&mut errors, &new.category, department, true),
        description: checked_description(&mut errors, &new.description),
        is_active: new.is_active.unwrap_or(true),
    };
    if errors.is_empty() {
        Ok(proposal)
    } else {
        Err(errors)
    }
}

pub(crate) fn normalize_update(
    update: &TypeUpdate,
    department: bool,
) -> std::result::Result<TypeUpdate, Vec<FieldError>> {
    let mut errors = Vec::new();
    let proposal = TypeUpdate {
        name: validate_name(&mut errors, &update.name),
        category: checked_category(&mut errors, &update.category, department, false),
        description: checked_description(&mut errors, &update.description),
        version: update.version,
    };
    if errors.is_empty() {
        Ok(proposal)
    } else {
        Err(errors)
    }
}

pub fn check_new(new: &NewType, department: bool) -> Vec<FieldError> {
    normalize_new(new, department).err().unwrap_or_default()
}

pub fn check_update(update: &TypeUpdate, department: bool) -> Vec<FieldError> {
    normalize_update(update, department)
        .err()
        .unwrap_or_default()
}

pub(crate) fn check_availability(
    current: bool,
    requested: bool,
) -> std::result::Result<(), WriteError> {
    if current == requested {
        return Err(WriteError::Invalid(vec![FieldError::new(
            "is_active",
            "must change the current availability",
        )]));
    }
    Ok(())
}

/// `code` is unique across the catalog; the check runs after the advisory
/// lock below so two creates of one code cannot both pass.
pub(crate) async fn code_taken(
    client: &impl GenericClient,
    department: bool,
    code: &str,
) -> Result<bool> {
    let table = if department {
        "company_department_types"
    } else {
        "company_legal_entity_types"
    };
    Ok(client
        .query_opt(&format!("SELECT id FROM {table} WHERE code=$1"), &[&code])
        .await?
        .is_some())
}

async fn lock_code(client: &impl GenericClient, table: &str, code: &str) -> Result<()> {
    client
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1 || ':' || $2, 0))",
            &[&table, &code],
        )
        .await?;
    Ok(())
}

pub async fn create_legal_entity_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    new: &NewType,
) -> Result<Outcome<LegalEntityType>> {
    authorize_write(tx.sql(), scope, CREATE).await?;
    let refused = refuse_restricted_new(new, &restrictions(tx.sql(), scope, false).await?);
    if !refused.is_empty() {
        return Ok(Outcome::Refused(refused));
    }
    let new = match normalize_new(new, false) {
        Ok(new) => new,
        Err(errors) => return Ok(Outcome::Refused(errors)),
    };
    let NewProposal {
        code,
        name,
        description,
        is_active,
        ..
    } = new;
    lock_code(tx.sql(), "company_legal_entity_types", &code).await?;
    if code_taken(tx.sql(), false, &code).await? {
        return Ok(Outcome::Refused(vec![FieldError::new(
            "code",
            "has already been taken",
        )]));
    }
    let created = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("INSERT INTO company_legal_entity_types(code,name,description,is_active) VALUES($1,$2,$3,$4) RETURNING {LEGAL_COLUMNS}"), &[&code,&name,&description,&is_active]).await?;
                let created = LegalEntityType::from_row(&row);
                let change = Change { kind: "company.legal_entity_type".into(), id: created.id, old: serde_json::Value::Null, new: created.to_json() };
                Ok((created, vec![change]))
            })
        })
        .await?;
    Ok(Outcome::Saved(created))
}

pub async fn create_department_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    new: &NewType,
) -> Result<Outcome<DepartmentType>> {
    authorize_write(tx.sql(), scope, CREATE).await?;
    let new = match normalize_new(new, true) {
        Ok(new) => new,
        Err(errors) => return Ok(Outcome::Refused(errors)),
    };
    let NewProposal {
        code,
        name,
        category,
        description,
        is_active,
    } = new;
    lock_code(tx.sql(), "company_department_types", &code).await?;
    if code_taken(tx.sql(), true, &code).await? {
        return Ok(Outcome::Refused(vec![FieldError::new(
            "code",
            "has already been taken",
        )]));
    }
    let created = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("INSERT INTO company_department_types(code,name,category,description,is_active) VALUES($1,$2,$3,$4,$5) RETURNING {DEPARTMENT_COLUMNS}"), &[&code,&name,&category,&description,&is_active]).await?;
                let created = DepartmentType::from_row(&row);
                let change = Change { kind: "company.department_type".into(), id: created.id, old: serde_json::Value::Null, new: created.to_json() };
                Ok((created, vec![change]))
            })
        })
        .await?;
    Ok(Outcome::Saved(created))
}

/// The Grid table whose field restrictions apply to legal entity types.
/// Department types are not a Grid table, so none of their fields is
/// restrictable.
pub(crate) const LEGAL_ENTITY_TABLE: &str = "legal_entity_types";

/// The catalog fields the scope is restricted from (a legal entity type's
/// `code` and `is_active`), on the caller's connection or transaction.
pub(crate) async fn restrictions(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    department: bool,
) -> Result<HashSet<String>> {
    if department {
        return Ok(HashSet::new());
    }
    bilibi_authz::restrictions_for(client, scope, LEGAL_ENTITY_TABLE).await
}

/// A new type may not set a field the actor is restricted from: the code is
/// always set, the availability only when supplied (absent is active).
pub(crate) fn refuse_restricted_new(
    new: &NewType,
    restricted: &HashSet<String>,
) -> Vec<FieldError> {
    let mut errors = Vec::new();
    if restricted.contains("code") {
        errors.push(FieldError::new("code", "is restricted"));
    }
    if new.is_active.is_some() && restricted.contains("is_active") {
        errors.push(FieldError::new("is_active", "is restricted"));
    }
    errors
}

/// An availability change writes `is_active`, which a restricted actor may not.
pub(crate) fn refuse_restricted_availability(
    restricted: &HashSet<String>,
) -> std::result::Result<(), WriteError> {
    if restricted.contains("is_active") {
        return Err(WriteError::Invalid(vec![FieldError::new(
            "is_active",
            "is restricted",
        )]));
    }
    Ok(())
}

/// Locks one catalog row for a reviewed plan before any owner commit, so a
/// batch takes its catalog locks in id order.
pub(crate) async fn lock_row(
    client: &(impl GenericClient + Sync),
    department: bool,
    id: i64,
) -> Result<()> {
    let table = if department {
        "company_department_types"
    } else {
        "company_legal_entity_types"
    };
    client
        .execute(
            &format!("SELECT id FROM {table} WHERE id=$1 FOR UPDATE"),
            &[&id],
        )
        .await?;
    Ok(())
}

/// The row as the update will overwrite it, locked; `Stale` when the form's
/// version is not the row's.
async fn lock_version(
    client: &impl GenericClient,
    table: &str,
    columns: &str,
    id: i64,
    version: i64,
) -> std::result::Result<Row, WriteError> {
    if id <= 0 {
        return Err(WriteError::NotFound);
    }
    let row = client
        .query_opt(
            &format!("SELECT {columns} FROM {table} WHERE id=$1 FOR UPDATE"),
            &[&id],
        )
        .await
        .map_err(Error::from)?
        .ok_or(WriteError::NotFound)?;
    if row.get::<_, i64>("version") != version {
        return Err(WriteError::Stale);
    }
    Ok(row)
}

pub async fn update_legal_entity_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    update: &TypeUpdate,
) -> std::result::Result<Outcome<LegalEntityType>, WriteError> {
    authorize_write(tx.sql(), scope, UPDATE).await?;
    let row = lock_version(
        tx.sql(),
        "company_legal_entity_types",
        LEGAL_COLUMNS,
        id,
        update.version,
    )
    .await?;
    let before = LegalEntityType::from_row(&row);
    let update = match normalize_update(update, false) {
        Ok(update) => update,
        Err(errors) => return Ok(Outcome::Refused(errors)),
    };
    let name = update.name;
    let description = update.description;
    let saved = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("UPDATE company_legal_entity_types SET name=$2,description=$3,version=version+1,updated_at=now() WHERE id=$1 RETURNING {LEGAL_COLUMNS}"), &[&id,&name,&description]).await?;
                let saved = LegalEntityType::from_row(&row);
                let change = Change { kind: "company.legal_entity_type".into(), id, old: before.to_json(), new: saved.to_json() };
                Ok((saved, vec![change]))
            })
        })
        .await?;
    Ok(Outcome::Saved(saved))
}

pub async fn update_department_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    update: &TypeUpdate,
) -> std::result::Result<Outcome<DepartmentType>, WriteError> {
    authorize_write(tx.sql(), scope, UPDATE).await?;
    let row = lock_version(
        tx.sql(),
        "company_department_types",
        DEPARTMENT_COLUMNS,
        id,
        update.version,
    )
    .await?;
    let before = DepartmentType::from_row(&row);
    let update = match normalize_update(update, true) {
        Ok(update) => update,
        Err(errors) => return Ok(Outcome::Refused(errors)),
    };
    let name = update.name;
    let description = update.description;
    let category = update.category.unwrap_or_else(|| before.category.clone());
    let saved = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("UPDATE company_department_types SET name=$2,category=$3,description=$4,version=version+1,updated_at=now() WHERE id=$1 RETURNING {DEPARTMENT_COLUMNS}"), &[&id,&name,&category,&description]).await?;
                let saved = DepartmentType::from_row(&row);
                let change = Change { kind: "company.department_type".into(), id, old: before.to_json(), new: saved.to_json() };
                Ok((saved, vec![change]))
            })
        })
        .await?;
    Ok(Outcome::Saved(saved))
}

pub async fn set_legal_entity_type_availability(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
    is_active: bool,
) -> std::result::Result<LegalEntityType, WriteError> {
    authorize_write(tx.sql(), scope, UPDATE).await?;
    refuse_restricted_availability(&restrictions(tx.sql(), scope, false).await?)?;
    let row = lock_version(
        tx.sql(),
        "company_legal_entity_types",
        LEGAL_COLUMNS,
        id,
        version,
    )
    .await?;
    let before = LegalEntityType::from_row(&row);
    check_availability(before.is_active, is_active)?;
    Ok(tx.mutate(move |sql| {
        Box::pin(async move {
            let row = sql.query_one(
                &format!("UPDATE company_legal_entity_types SET is_active=$2,version=version+1,updated_at=now() WHERE id=$1 RETURNING {LEGAL_COLUMNS}"),
                &[&id, &is_active],
            ).await?;
            let saved = LegalEntityType::from_row(&row);
            let change = Change { kind: "company.legal_entity_type".into(), id, old: before.to_json(), new: saved.to_json() };
            Ok((saved, vec![change]))
        })
    }).await?)
}
pub async fn set_department_type_availability(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
    is_active: bool,
) -> std::result::Result<DepartmentType, WriteError> {
    authorize_write(tx.sql(), scope, UPDATE).await?;
    let row = lock_version(
        tx.sql(),
        "company_department_types",
        DEPARTMENT_COLUMNS,
        id,
        version,
    )
    .await?;
    let before = DepartmentType::from_row(&row);
    check_availability(before.is_active, is_active)?;
    Ok(tx.mutate(move |sql| {
        Box::pin(async move {
            let row = sql.query_one(
                &format!("UPDATE company_department_types SET is_active=$2,version=version+1,updated_at=now() WHERE id=$1 RETURNING {DEPARTMENT_COLUMNS}"),
                &[&id, &is_active],
            ).await?;
            let saved = DepartmentType::from_row(&row);
            let change = Change { kind: "company.department_type".into(), id, old: before.to_json(), new: saved.to_json() };
            Ok((saved, vec![change]))
        })
    }).await?)
}

pub async fn delete_legal_entity_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
) -> std::result::Result<(), WriteError> {
    authorize_write(tx.sql(), scope, DELETE).await?;
    let row = lock_version(
        tx.sql(),
        "company_legal_entity_types",
        LEGAL_COLUMNS,
        id,
        version,
    )
    .await?;
    let before = LegalEntityType::from_row(&row);
    require_unused(tx.sql(), id, false).await?;
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute("DELETE FROM company_legal_entity_types WHERE id=$1", &[&id])
                .await?;
            let change = Change {
                kind: "company.legal_entity_type".into(),
                id,
                old: before.to_json(),
                new: serde_json::Value::Null,
            };
            Ok(((), vec![change]))
        })
    })
    .await?;
    Ok(())
}
pub async fn delete_department_type(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
) -> std::result::Result<(), WriteError> {
    authorize_write(tx.sql(), scope, DELETE).await?;
    let row = lock_version(
        tx.sql(),
        "company_department_types",
        DEPARTMENT_COLUMNS,
        id,
        version,
    )
    .await?;
    let before = DepartmentType::from_row(&row);
    require_unused(tx.sql(), id, true).await?;
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute("DELETE FROM company_department_types WHERE id=$1", &[&id])
                .await?;
            let change = Change {
                kind: "company.department_type".into(),
                id,
                old: before.to_json(),
                new: serde_json::Value::Null,
            };
            Ok(((), vec![change]))
        })
    })
    .await?;
    Ok(())
}

/// Reference types are global, so this checks use across all tenants.
pub(crate) async fn require_unused(
    client: &impl GenericClient,
    id: i64,
    department: bool,
) -> std::result::Result<(), WriteError> {
    let sql = if department {
        "SELECT id FROM company_departments WHERE department_type_id=$1 LIMIT 1"
    } else {
        "SELECT id FROM companies WHERE legal_entity_type_id=$1 AND deleted_at IS NULL LIMIT 1"
    };
    if client
        .query_opt(sql, &[&id])
        .await
        .map_err(Error::from)?
        .is_some()
    {
        return Err(WriteError::InUse);
    }
    Ok(())
}
