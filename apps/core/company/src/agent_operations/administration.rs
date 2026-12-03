//! Reviewed Company administration operations shared by the browser pages and AI Connect.
use super::{invalid, reserve_writable_company};
use crate::{
    departments::{self, Department, Outcome as DepartmentOutcome},
    organisation, primary,
    reference_types::{self, NewType, Outcome as ReferenceOutcome, TypeUpdate},
    FieldError, WriteError,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

pub(crate) const DEPARTMENT_LIST: &str = "core.company.department.list";
pub(crate) const DEPARTMENT_CREATE: &str = "core.company.department.create";
pub(crate) const DEPARTMENT_STATUS: &str = "core.company.department.change_status";
pub(crate) const DEPARTMENT_HEAD: &str = "core.company.department.set_head";
pub(crate) const DEPARTMENT_DELETE: &str = "core.company.department.delete";
pub(crate) const REFERENCE_LIST: &str = "core.company.reference_type.list";
pub(crate) const REFERENCE_CREATE: &str = "core.company.reference_type.create";
pub(crate) const REFERENCE_UPDATE: &str = "core.company.reference_type.update";
pub(crate) const REFERENCE_TOGGLE: &str = "core.company.reference_type.toggle";
pub(crate) const REFERENCE_DELETE: &str = "core.company.reference_type.delete";
pub(crate) const PRIMARY_DESIGNATE: &str = "core.company.primary.designate";
pub(crate) const ARCHIVED_INPUT: &str = "is archived and read-only";

fn positive(input: &Value, field: &'static str) -> bilibi_agent_api::Result<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(vec![FieldError::new(field, "must be a positive ID")]))
}

fn text(input: &Value, field: &str) -> Option<String> {
    input[field].as_str().map(str::to_owned)
}

fn write_error(error: WriteError) -> bilibi_agent_api::Error {
    match error {
        WriteError::Invalid(errors) => invalid(errors),
        WriteError::NotFound => bilibi_agent_api::Error::NotFound,
        WriteError::Archived => invalid(vec![FieldError::new("company_id", ARCHIVED_INPUT)]),
        WriteError::Stale | WriteError::InUse => bilibi_database::Error::Conflict.into(),
        WriteError::Access(error) => error.into(),
    }
}

fn department_json(department: &Department) -> Value {
    json!({
        "id": department.id,
        "company_id": department.company_id,
        "department_type_id": department.department_type_id,
        "type_code": department.type_code,
        "type_name": department.type_name,
        "category": department.type_category,
        "head_affiliation_id": department.head_affiliation_id,
        "status": department.status,
        "version": department.version,
    })
}

async fn shown_department(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    department_id: i64,
) -> bilibi_agent_api::Result<Department> {
    departments::list(
        client,
        scope,
        company_id,
        departments::DepartmentSort::Name,
        reference_types::Direction::Asc,
    )
    .await?
    .into_iter()
    .find(|department| department.id == department_id)
    .ok_or(bilibi_agent_api::Error::NotFound)
}

async fn preview_department_target(
    client: &dyn OperationClient,
    scope: &Scope,
    company_id: i64,
) -> bilibi_agent_api::Result<()> {
    let sql = client.sql_client().await?;
    organisation::authorize_target(sql, scope, company_id, crate::UPDATE).await?;
    organisation::require_writable(sql, scope, company_id, true)
        .await
        .map_err(write_error)?;
    reserve_writable_company(client, company_id, "company_id")
}

struct DepartmentList;
impl ReadHandler for DepartmentList {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let sql = client.sql_client().await?;
            let rows = departments::list(
                sql,
                scope,
                company_id,
                departments::DepartmentSort::Name,
                reference_types::Direction::Asc,
            )
            .await?;
            Ok(Output::Data(Data::Json(Value::Array(
                rows.iter().map(department_json).collect(),
            ))))
        })
    }
}

struct DepartmentCreate;
impl WriteHandler for DepartmentCreate {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_type_id = positive(input, "department_type_id")?;
            let status = input["status"].as_str().unwrap_or("active");
            preview_department_target(client, scope, company_id).await?;
            if !departments::STATUSES.contains(&status) {
                return Err(invalid(vec![FieldError::new("status", "is invalid")]));
            }
            let sql = client.sql_client().await?;
            let available = departments::available_types(sql, scope, company_id).await?;
            let department_type = available
                .into_iter()
                .find(|entry| entry.id == department_type_id)
                .ok_or_else(|| {
                    invalid(vec![FieldError::new(
                        "department_type_id",
                        "is not available for this company",
                    )])
                })?;
            let reservation = format!("{company_id}:{department_type_id}");
            if !client.reserve_preview_value("core.company.department.type", &reservation) {
                return Err(invalid(vec![FieldError::new(
                    "department_type_id",
                    "is already used by an earlier operation",
                )]));
            }
            Ok(json!({
                "summary": "Add a department",
                "company_id": company_id,
                "changes": [
                    {"field":"department_type_id","from":null,"to":department_type_id,"label":department_type.name},
                    {"field":"status","from":null,"to":status}
                ]
            })
            .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_type_id = positive(input, "department_type_id")?;
            let status = input["status"].as_str().unwrap_or("active");
            match departments::create(tx, scope, company_id, department_type_id, status)
                .await
                .map_err(write_error)?
            {
                DepartmentOutcome::Saved(saved) => Ok(department_json(&saved).into()),
                DepartmentOutcome::Refused(errors) => Err(invalid(errors)),
            }
        })
    }
}

struct DepartmentStatus;
impl WriteHandler for DepartmentStatus {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            let version = positive(input, "version")?;
            let status = input["status"].as_str().unwrap_or_default();
            preview_department_target(client, scope, company_id).await?;
            if !departments::STATUSES.contains(&status) {
                return Err(invalid(vec![FieldError::new("status", "is invalid")]));
            }
            let current =
                shown_department(client.sql_client().await?, scope, company_id, department_id)
                    .await?;
            if current.version != version {
                return Err(bilibi_database::Error::Conflict.into());
            }
            if !client.reserve_preview_value("core.company.department", &department_id.to_string())
            {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Change department status","department_id":department_id,"changes":[{"field":"status","from":current.status,"to":status}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            let version = positive(input, "version")?;
            let status = input["status"].as_str().unwrap_or_default();
            match departments::update_status(tx, scope, company_id, department_id, status, version)
                .await
                .map_err(write_error)?
            {
                DepartmentOutcome::Saved(saved) => Ok(department_json(&saved).into()),
                DepartmentOutcome::Refused(errors) => Err(invalid(errors)),
            }
        })
    }
}

struct DepartmentHead;
impl WriteHandler for DepartmentHead {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            let version = positive(input, "version")?;
            let head = match input.get("head_affiliation_id") {
                Some(Value::Null) | None => None,
                Some(value) => Some(value.as_i64().filter(|id| *id > 0).ok_or_else(|| {
                    invalid(vec![FieldError::new(
                        "head_affiliation_id",
                        "must be a positive affiliation ID or null",
                    )])
                })?),
            };
            preview_department_target(client, scope, company_id).await?;
            let sql = client.sql_client().await?;
            let current = shown_department(sql, scope, company_id, department_id).await?;
            if current.version != version {
                return Err(bilibi_database::Error::Conflict.into());
            }
            let label = if let Some(head) = head {
                departments::head_candidates(sql, scope, company_id)
                    .await?
                    .into_iter()
                    .find(|candidate| candidate.affiliation_id == head)
                    .map(|candidate| candidate.label)
                    .ok_or_else(|| {
                        invalid(vec![FieldError::new(
                            "head_affiliation_id",
                            "is not eligible to lead this department",
                        )])
                    })?
            } else {
                "No head".into()
            };
            if !client.reserve_preview_value("core.company.department", &department_id.to_string())
            {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Set department head","department_id":department_id,"changes":[{"field":"head_affiliation_id","from":current.head_affiliation_id,"to":head,"label":label}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            let version = positive(input, "version")?;
            let head = match input.get("head_affiliation_id") {
                Some(Value::Null) | None => None,
                Some(value) => Some(value.as_i64().filter(|id| *id > 0).ok_or_else(|| {
                    invalid(vec![FieldError::new(
                        "head_affiliation_id",
                        "must be a positive affiliation ID or null",
                    )])
                })?),
            };
            match departments::update_head(tx, scope, company_id, department_id, head, version)
                .await
                .map_err(write_error)?
            {
                DepartmentOutcome::Saved(saved) => Ok(department_json(&saved).into()),
                DepartmentOutcome::Refused(errors) => Err(invalid(errors)),
            }
        })
    }
}

struct DepartmentDelete;
impl WriteHandler for DepartmentDelete {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            preview_department_target(client, scope, company_id).await?;
            let current =
                shown_department(client.sql_client().await?, scope, company_id, department_id)
                    .await?;
            if !client.reserve_preview_value("core.company.department", &department_id.to_string())
            {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Remove a department","department_id":department_id,"changes":[{"field":"department","from":department_json(&current),"to":null}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let department_id = positive(input, "department_id")?;
            departments::delete(tx, scope, company_id, department_id)
                .await
                .map_err(write_error)?;
            Ok(json!({"department_id":department_id,"removed":true,"path":format!("/companies/{company_id}/departments")}).into())
        })
    }
}

#[derive(Clone, Copy)]
enum ReferenceKind {
    LegalEntity,
    Department,
}
impl ReferenceKind {
    fn parse(input: &Value) -> bilibi_agent_api::Result<Self> {
        match input["kind"].as_str() {
            Some("legal_entity_type") => Ok(Self::LegalEntity),
            Some("department_type") => Ok(Self::Department),
            _ => Err(invalid(vec![FieldError::new(
                "kind",
                "must be legal_entity_type or department_type",
            )])),
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::LegalEntity => "legal_entity_type",
            Self::Department => "department_type",
        }
    }
    fn path(self) -> &'static str {
        match self {
            Self::LegalEntity => "/companies/legal-entity-types",
            Self::Department => "/companies/department-types",
        }
    }
}

fn new_reference(input: &Value, kind: ReferenceKind) -> NewType {
    NewType {
        code: text(input, "code").unwrap_or_default(),
        name: text(input, "name").unwrap_or_default(),
        category: matches!(kind, ReferenceKind::Department)
            .then(|| text(input, "category").unwrap_or_default()),
        description: text(input, "description"),
        is_active: input["is_active"].as_bool(),
    }
}
fn reference_update(input: &Value, kind: ReferenceKind) -> bilibi_agent_api::Result<TypeUpdate> {
    Ok(TypeUpdate {
        name: text(input, "name").unwrap_or_default(),
        category: matches!(kind, ReferenceKind::Department)
            .then(|| text(input, "category").unwrap_or_default()),
        description: text(input, "description"),
        is_active: input.get("is_active").and_then(Value::as_bool),
        version: positive(input, "version")?,
    })
}

struct ReferenceList;
impl ReadHandler for ReferenceList {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_operator(sql, scope, crate::LIST).await?;
            let rows = match kind {
                ReferenceKind::LegalEntity => reference_types::list_legal_entity_types(sql, reference_types::TypeSort::Name, reference_types::Direction::Asc).await?.into_iter().map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"description":row.description,"is_active":row.is_active,"version":row.version})).collect(),
                ReferenceKind::Department => reference_types::list_department_types(sql, input["category"].as_str(), input["active_only"].as_bool().unwrap_or(false), reference_types::TypeSort::Name, reference_types::Direction::Asc).await?.into_iter().map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"category":row.category,"description":row.description,"is_active":row.is_active,"version":row.version})).collect(),
            };
            Ok(Output::Data(Data::Json(Value::Array(rows))))
        })
    }
}

struct ReferenceCreate;
impl WriteHandler for ReferenceCreate {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_operator(sql, scope, crate::CREATE).await?;
            let new = new_reference(input, kind);
            let errors =
                reference_types::check_new(&new, matches!(kind, ReferenceKind::Department));
            if !errors.is_empty() {
                return Err(invalid(errors));
            }
            let code = new.code.trim();
            let taken = match kind {
                ReferenceKind::LegalEntity => reference_types::list_legal_entity_types(
                    sql,
                    reference_types::TypeSort::Code,
                    reference_types::Direction::Asc,
                )
                .await?
                .into_iter()
                .any(|row| row.code == code),
                ReferenceKind::Department => reference_types::list_department_types(
                    sql,
                    None,
                    false,
                    reference_types::TypeSort::Code,
                    reference_types::Direction::Asc,
                )
                .await?
                .into_iter()
                .any(|row| row.code == code),
            };
            if taken {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "has already been taken",
                )]));
            }
            let key = match kind {
                ReferenceKind::LegalEntity => "core.company.legal_entity_type.code",
                ReferenceKind::Department => "core.company.department_type.code",
            };
            if !client.reserve_preview_value(key, code) {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "is already used by an earlier operation",
                )]));
            }
            Ok(json!({"summary":"Create a company reference type","kind":kind.key(),"changes":[{"field":"code","from":null,"to":new.code},{"field":"name","from":null,"to":new.name},{"field":"category","from":null,"to":new.category},{"field":"description","from":null,"to":new.description},{"field":"is_active","from":null,"to":new.is_active.unwrap_or(true)}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let new = new_reference(input, kind);
            let value = match kind {
                ReferenceKind::LegalEntity => {
                    match reference_types::create_legal_entity_type(tx, scope, &new).await? {
                        ReferenceOutcome::Saved(row) => json!({"id":row.id,"version":row.version}),
                        ReferenceOutcome::Refused(errors) => return Err(invalid(errors)),
                    }
                }
                ReferenceKind::Department => {
                    match reference_types::create_department_type(tx, scope, &new).await? {
                        ReferenceOutcome::Saved(row) => json!({"id":row.id,"version":row.version}),
                        ReferenceOutcome::Refused(errors) => return Err(invalid(errors)),
                    }
                }
            };
            Ok(json!({"record":value,"path":kind.path()}).into())
        })
    }
}

async fn reference_snapshot(
    client: &impl tokio_postgres::GenericClient,
    kind: ReferenceKind,
    id: i64,
) -> bilibi_agent_api::Result<Value> {
    match kind {
        ReferenceKind::LegalEntity => reference_types::get_legal_entity_type(client, id).await?.map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"description":row.description,"is_active":row.is_active,"version":row.version})),
        ReferenceKind::Department => reference_types::get_department_type(client, id).await?.map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"category":row.category,"description":row.description,"is_active":row.is_active,"version":row.version})),
    }.ok_or(bilibi_agent_api::Error::NotFound)
}

struct ReferenceUpdate;
impl WriteHandler for ReferenceUpdate {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            let update = reference_update(input, kind)?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_operator(sql, scope, crate::UPDATE).await?;
            let before = reference_snapshot(sql, kind, id).await?;
            if before["version"].as_i64() != Some(update.version) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            let errors =
                reference_types::check_update(&update, matches!(kind, ReferenceKind::Department));
            if !errors.is_empty() {
                return Err(invalid(errors));
            }
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Update a company reference type","kind":kind.key(),"id":id,"changes":[{"field":"name","from":before["name"],"to":update.name},{"field":"category","from":before["category"],"to":update.category},{"field":"description","from":before["description"],"to":update.description}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            let update = reference_update(input, kind)?;
            let version = match kind {
                ReferenceKind::LegalEntity => {
                    match reference_types::update_legal_entity_type(tx, scope, id, &update)
                        .await
                        .map_err(write_error)?
                    {
                        ReferenceOutcome::Saved(row) => row.version,
                        ReferenceOutcome::Refused(errors) => return Err(invalid(errors)),
                    }
                }
                ReferenceKind::Department => {
                    match reference_types::update_department_type(tx, scope, id, &update)
                        .await
                        .map_err(write_error)?
                    {
                        ReferenceOutcome::Saved(row) => row.version,
                        ReferenceOutcome::Refused(errors) => return Err(invalid(errors)),
                    }
                }
            };
            Ok(json!({"id":id,"version":version,"path":kind.path()}).into())
        })
    }
}

struct ReferenceToggle;
impl WriteHandler for ReferenceToggle {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_operator(sql, scope, crate::UPDATE).await?;
            let before = reference_snapshot(sql, kind, id).await?;
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Change reference type availability","kind":kind.key(),"id":id,"changes":[{"field":"is_active","from":before["is_active"],"to":!before["is_active"].as_bool().unwrap_or(false)}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            let (active, version) = match kind {
                ReferenceKind::LegalEntity => {
                    let row = reference_types::toggle_legal_entity_type(tx, scope, id)
                        .await
                        .map_err(write_error)?;
                    (row.is_active, row.version)
                }
                ReferenceKind::Department => {
                    let row = reference_types::toggle_department_type(tx, scope, id)
                        .await
                        .map_err(write_error)?;
                    (row.is_active, row.version)
                }
            };
            Ok(json!({"id":id,"is_active":active,"version":version,"path":kind.path()}).into())
        })
    }
}

struct ReferenceDelete;
impl WriteHandler for ReferenceDelete {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_operator(sql, scope, crate::DELETE).await?;
            let before = reference_snapshot(sql, kind, id).await?;
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            Ok(json!({"summary":"Delete a company reference type","kind":kind.key(),"id":id,"changes":[{"field":"reference_type","from":before,"to":null}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let kind = ReferenceKind::parse(input)?;
            let id = positive(input, "id")?;
            match kind {
                ReferenceKind::LegalEntity => {
                    reference_types::delete_legal_entity_type(tx, scope, id)
                        .await
                        .map_err(write_error)?
                }
                ReferenceKind::Department => reference_types::delete_department_type(tx, scope, id)
                    .await
                    .map_err(write_error)?,
            };
            Ok(json!({"id":id,"removed":true,"path":kind.path()}).into())
        })
    }
}

struct PrimaryDesignate;
impl WriteHandler for PrimaryDesignate {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let sql = client.sql_client().await?;
            bilibi_tenancy::prove_operator(sql, scope).await?;
            organisation::authorize_target(sql, scope, company_id, crate::UPDATE).await?;
            organisation::require_writable(sql, scope, company_id, false)
                .await
                .map_err(write_error)?;
            if primary::primary_company(sql, scope.tenant())
                .await?
                .is_some()
            {
                return Err(invalid(vec![FieldError::new(
                    "company_id",
                    "this tenant already has a primary company",
                )]));
            }
            reserve_writable_company(client, company_id, "company_id")?;
            Ok(json!({"summary":"Designate the primary company","company_id":company_id,"changes":[{"field":"primary_company_id","from":null,"to":company_id}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            bilibi_tenancy::prove_operator(tx.sql(), scope).await?;
            organisation::authorize_target(tx.sql(), scope, company_id, crate::UPDATE).await?;
            let status = primary::assign(tx, scope.tenant(), company_id, false)
                .await
                .map_err(WriteError::from)
                .map_err(write_error)?;
            Ok(json!({"company_id":company_id,"status":format!("{status:?}"),"path":format!("/companies/{company_id}")}).into())
        })
    }
}

fn department_list_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}
fn department_create_schema() -> Value {
    json!({"type":"object","required":["company_id","department_type_id"],"properties":{"company_id":{"type":"integer","minimum":1},"department_type_id":{"type":"integer","minimum":1},"status":{"type":"string","enum":departments::STATUSES}}})
}
fn department_status_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id","version","status"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"status":{"type":"string","enum":departments::STATUSES}}})
}
fn department_head_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id","version","head_affiliation_id"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"head_affiliation_id":{"type":"integer","minimum":1,"nullable":true}}})
}
fn department_delete_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1}}})
}
fn reference_list_schema() -> Value {
    json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"category":{"type":"string","enum":reference_types::CATEGORIES},"active_only":{"type":"boolean"}}})
}
fn reference_create_schema() -> Value {
    json!({"type":"object","required":["kind","code","name"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"code":{"type":"string","maxLength":255},"name":{"type":"string","maxLength":255},"category":{"type":"string","enum":reference_types::CATEGORIES},"description":{"type":"string","maxLength":10000},"is_active":{"type":"boolean"}}})
}
fn reference_update_schema() -> Value {
    json!({"type":"object","required":["kind","id","version","name"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"name":{"type":"string","maxLength":255},"category":{"type":"string","enum":reference_types::CATEGORIES},"description":{"type":"string","maxLength":10000},"is_active":{"type":"boolean"}}})
}
fn reference_id_schema() -> Value {
    json!({"type":"object","required":["kind","id"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"id":{"type":"integer","minimum":1}}})
}
fn primary_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}
fn data_output() -> Value {
    json!({"type":"object"})
}
fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"}})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/company.administration-agent", Provenance { module: "core/company", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: DEPARTMENT_LIST, title: "List a company's departments", summary: "Read departments with their type, status, head and version.", keywords: &["department", "division", "head"], capability: crate::VIEW, input: department_list_schema, output: list_output, handler: Handler::Read(&DepartmentList), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_CREATE, title: "Add a department", summary: "Add one available department type to a writable company.", keywords: &["department", "division", "add"], capability: crate::UPDATE, input: department_create_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentCreate), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_STATUS, title: "Change a department's status", summary: "Activate, suspend or deactivate a department using its current version.", keywords: &["department", "status"], capability: crate::UPDATE, input: department_status_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentStatus), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_HEAD, title: "Set a department head", summary: "Appoint an eligible affiliation or clear the current head.", keywords: &["department", "head", "lead"], capability: crate::UPDATE, input: department_head_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentHead), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_DELETE, title: "Remove a department", summary: "Permanently remove a department from its company.", keywords: &["department", "remove", "delete"], capability: crate::UPDATE, input: department_delete_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentDelete), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_LIST, title: "List company reference types", summary: "Read legal entity types or department types with their versions.", keywords: &["legal entity", "department type", "catalog"], capability: crate::LIST, input: reference_list_schema, output: list_output, handler: Handler::Read(&ReferenceList), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_CREATE, title: "Create a company reference type", summary: "Create a legal entity type or department type.", keywords: &["legal entity", "department type", "catalog"], capability: crate::CREATE, input: reference_create_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceCreate), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_UPDATE, title: "Update a company reference type", summary: "Update a legal entity type or department type using its current version.", keywords: &["legal entity", "department type", "catalog"], capability: crate::UPDATE, input: reference_update_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceUpdate), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_TOGGLE, title: "Change reference type availability", summary: "Activate or deactivate a legal entity type or department type.", keywords: &["legal entity", "department type", "active"], capability: crate::UPDATE, input: reference_id_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceToggle), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_DELETE, title: "Delete a company reference type", summary: "Delete an unused legal entity type or department type.", keywords: &["legal entity", "department type", "delete"], capability: crate::DELETE, input: reference_id_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceDelete), channels: Channels::Every, step_up: &[] },
        Operation { key: PRIMARY_DESIGNATE, title: "Designate the primary company", summary: "Choose the platform operator tenant's primary company when none is set.", keywords: &["primary", "operator", "setup"], capability: crate::UPDATE, input: primary_schema, output: data_output, handler: Handler::SafeWrite(&PrimaryDesignate), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.company.administration", title: "Company administration", summary: "Departments, reference types and the primary company.", keywords: &["department", "legal entity", "primary", "operator"], capability: crate::LIST, body: "Use core.company.department.list before changing a department, and send its current version for status or head changes. Department heads are affiliation IDs offered for that company. Use core.company.reference_type.list before updating, toggling or deleting a legal entity type or department type. Reference types are installation-wide and require platform-operator standing as well as the action's live capability. Use core.company.primary.designate only while the platform operator tenant has no primary company." }],
}) }
