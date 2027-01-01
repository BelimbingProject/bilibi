use super::{invalid, positive, reserve_writable_company, write_error, DEPARTMENT_CREATE, WRITES};
use crate::{
    departments::{self, Department, Outcome as DepartmentOutcome},
    organisation, reference_types, FieldError,
};
use bilibi_agent_api::{
    json::{Data, Output},
    OperationClient, OperationFuture, ReadHandler, WriteHandler,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

fn department_json(department: &Department) -> Value {
    let mut value = json!({
        "id": department.id,
        "company_id": department.company_id,
        "department_type_id": department.department_type_id,
        "type_code": department.type_code,
        "type_name": department.type_name,
        "category": department.type_category,
        "head_affiliation_id": department.head_affiliation_id,
        "status": department.status,
        "version": department.version,
    });
    for field in &department.restricted {
        value[*field] = Data::Restricted.encode();
    }
    value
}

/// Checks the target company without locking it: the plan reserves the
/// company row and then the department row, and takes them in that stable
/// order before any owner commit rechecks them.
async fn preview_department_target(
    client: &dyn OperationClient,
    scope: &Scope,
    company_id: i64,
    department_id: i64,
) -> bilibi_agent_api::Result<()> {
    let sql = client.sql_client().await?;
    organisation::authorize_record_target(sql, scope, company_id, crate::UPDATE).await?;
    organisation::require_writable(sql, scope, company_id, false)
        .await
        .map_err(write_error)?;
    reserve_writable_company(client, company_id, "company_id")?;
    client.reserve_plan_lock(
        "core/company",
        "department".into(),
        department_id,
        Box::new(move |tx, scope, id| {
            Box::pin(async move { Ok(departments::lock_row(tx, scope, company_id, id).await?) })
        }),
    );
    Ok(())
}

pub(super) struct DepartmentChoices;
impl ReadHandler for DepartmentChoices {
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
            let company = bilibi_agent_api::work_company_id(scope, input)?;
            let search = bilibi_agent_api::text_field(input, "search");
            let choices = crate::department_choices(client, scope, company, &search).await?;
            Ok(Value::Array(
                choices
                    .into_iter()
                    .map(|(id, name)| json!({"id": id, "name": name}))
                    .collect(),
            )
            .into())
        })
    }
}

pub(super) struct DepartmentList;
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

pub(super) struct DepartmentAvailableTypes;
impl ReadHandler for DepartmentAvailableTypes {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn describes_write(&self) -> Option<&'static str> {
        Some(DEPARTMENT_CREATE)
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let available =
                departments::available_types(client.sql_client().await?, scope, company_id)
                    .await
                    .map_err(write_error)?;
            Ok(json!(available
                .into_iter()
                .map(|row| json!({
                    "id":row.id,"code":row.code,"name":row.name,"category":row.category
                }))
                .collect::<Vec<_>>())
            .into())
        })
    }
}

pub(super) struct DepartmentCreate;
impl WriteHandler for DepartmentCreate {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "department",
            id_pointer: "/id",
        })
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/companies/{id}/departments",
            "/company_id",
        ))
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
            let status = input["status"].as_str();
            if status.is_some_and(|status| !departments::STATUSES.contains(&status)) {
                return Err(invalid(vec![FieldError::new("status", "is invalid")]));
            }
            let sql = client.sql_client().await?;
            let available = departments::available_types(sql, scope, company_id)
                .await
                .map_err(write_error)?;
            if let Some(error) = departments::refuse_restricted_status(
                &departments::restrictions(sql, scope).await?,
                status,
            ) {
                return Err(invalid(vec![error]));
            }
            let status = status.unwrap_or(departments::DEFAULT_STATUS);
            reserve_writable_company(client, company_id, "company_id")?;
            let reservation = format!("{company_id}:{department_type_id}");
            if client.preview_value_reserved("core.company.department.type", &reservation) {
                return Err(invalid(vec![FieldError::new(
                    "department_type_id",
                    "is already used by an earlier operation",
                )]));
            }
            let department_type = available
                .into_iter()
                .find(|entry| entry.id == department_type_id)
                .ok_or_else(|| {
                    invalid(vec![FieldError::new(
                        "department_type_id",
                        "is not available for this company",
                    )])
                })?;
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
            let status = input["status"]
                .as_str()
                .unwrap_or(departments::DEFAULT_STATUS);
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

pub(super) struct DepartmentStatus;
impl WriteHandler for DepartmentStatus {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/companies/{id}/departments",
            "/company_id",
        ))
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
            preview_department_target(client, scope, company_id, department_id).await?;
            if !departments::STATUSES.contains(&status) {
                return Err(invalid(vec![FieldError::new("status", "is invalid")]));
            }
            let sql = client.sql_client().await?;
            if let Some(error) = departments::refuse_restricted_status(
                &departments::restrictions(sql, scope).await?,
                None,
            ) {
                return Err(invalid(vec![error]));
            }
            let current = departments::get(sql, scope, company_id, department_id)
                .await
                .map_err(write_error)?;
            if current.version != version {
                return Err(bilibi_agent_api::record_changed(current.version));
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

pub(super) struct DepartmentHead;
impl WriteHandler for DepartmentHead {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/companies/{id}/departments",
            "/company_id",
        ))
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
            preview_department_target(client, scope, company_id, department_id).await?;
            let sql = client.sql_client().await?;
            let current = departments::get(sql, scope, company_id, department_id)
                .await
                .map_err(write_error)?;
            if current.version != version {
                return Err(bilibi_agent_api::record_changed(current.version));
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

pub(super) struct DepartmentDelete;
impl WriteHandler for DepartmentDelete {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/companies/{id}/departments",
            "/company_id",
        ))
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            if !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
            Ok(())
        })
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
            preview_department_target(client, scope, company_id, department_id).await?;
            let current =
                departments::get(client.sql_client().await?, scope, company_id, department_id)
                    .await
                    .map_err(write_error)?;
            if current.version != version {
                return Err(bilibi_agent_api::record_changed(current.version));
            }
            if !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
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
            let version = positive(input, "version")?;
            departments::delete(tx, scope, company_id, department_id, version)
                .await
                .map_err(write_error)?;
            Ok(json!({"department_id":department_id,"removed":true,"path":format!("/companies/{company_id}/departments")}).into())
        })
    }
}

pub(super) fn department_list_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}
pub(super) fn department_create_schema() -> Value {
    json!({"type":"object","required":["company_id","department_type_id"],"properties":{"company_id":{"type":"integer","minimum":1},"department_type_id":{"type":"integer","minimum":1},"status":{"type":"string","enum":departments::STATUSES}}})
}
pub(super) fn department_status_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id","version","status"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"status":{"type":"string","enum":departments::STATUSES}}})
}
pub(super) fn department_head_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id","version","head_affiliation_id"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"head_affiliation_id":{"type":"integer","minimum":1,"nullable":true}}})
}
pub(super) fn department_delete_schema() -> Value {
    json!({"type":"object","required":["company_id","department_id","version"],"properties":{"company_id":{"type":"integer","minimum":1},"department_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1}}})
}
