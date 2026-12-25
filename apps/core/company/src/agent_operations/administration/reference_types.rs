use super::{invalid, positive, write_error, WRITES};
use crate::{
    reference_types::{self, NewType, Outcome as ReferenceOutcome, TypeUpdate},
    FieldError,
};
use bilibi_agent_api::{
    json::{Data, Output},
    OperationClient, OperationFuture, ReadHandler, WriteHandler,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

fn text(input: &Value, field: &str) -> Option<String> {
    input[field].as_str().map(str::to_owned)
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
    fn department(self) -> bool {
        matches!(self, Self::Department)
    }
    fn path(self) -> &'static str {
        match self {
            Self::LegalEntity => "/companies/legal-entity-types",
            Self::Department => "/companies/department-types",
        }
    }
}

fn new_reference(input: &Value) -> NewType {
    NewType {
        code: text(input, "code").unwrap_or_default(),
        name: text(input, "name").unwrap_or_default(),
        category: text(input, "category"),
        description: text(input, "description"),
        is_active: input["is_active"].as_bool(),
    }
}
fn reference_update(input: &Value, kind: ReferenceKind) -> bilibi_agent_api::Result<TypeUpdate> {
    Ok(TypeUpdate {
        name: text(input, "name").unwrap_or_default(),
        category: if matches!(kind, ReferenceKind::Department) {
            Some(text(input, "category").unwrap_or_default())
        } else {
            text(input, "category")
        },
        description: text(input, "description"),
        version: positive(input, "version")?,
    })
}

pub(super) struct ReferenceList;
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
            let restricted = reference_types::restrictions(sql, scope, kind.department()).await?;
            let rows = match kind {
                ReferenceKind::LegalEntity => reference_types::list_legal_entity_types(sql, reference_types::TypeSort::Name, reference_types::Direction::Asc).await?.into_iter().map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"description":row.description,"is_active":row.is_active,"version":row.version})).collect(),
                ReferenceKind::Department => reference_types::list_department_types(sql, None, false, reference_types::TypeSort::Name, reference_types::Direction::Asc).await?.into_iter().map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"category":row.category,"description":row.description,"is_active":row.is_active,"version":row.version})).collect(),
            };
            Ok(Output::Data(Data::restricted(
                Value::Array(rows),
                &restricted,
            )))
        })
    }
}

/// Reserves the catalog row for the plan, which locks every reserved row in
/// id order before any owner commit rechecks its version.
fn reserve_reference_row(client: &dyn OperationClient, kind: ReferenceKind, id: i64) {
    client.reserve_plan_lock(
        "core/company",
        format!("company_reference_type.{}", kind.key()),
        id,
        Box::new(move |tx, _, id| {
            Box::pin(async move { Ok(reference_types::lock_row(tx, kind.department(), id).await?) })
        }),
    );
}

pub(super) struct ReferenceCreate;
impl WriteHandler for ReferenceCreate {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "company_reference_type",
            id_pointer: "/record/id",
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
        Some(bilibi_agent_api::ResultPage::fixed(
            "/companies/legal-entity-types",
        ))
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        ReferenceKind::parse(input)
            .ok()
            .map(|kind| bilibi_agent_api::ResultPage::fixed(kind.path()))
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
            reference_types::authorize_write(sql, scope, crate::CREATE).await?;
            let refused = reference_types::refuse_restricted_new(
                &new_reference(input),
                &reference_types::restrictions(sql, scope, kind.department()).await?,
            );
            if !refused.is_empty() {
                return Err(invalid(refused));
            }
            let new = reference_types::normalize_new(
                &new_reference(input),
                matches!(kind, ReferenceKind::Department),
            )
            .map_err(invalid)?;
            let code = &new.code;
            let key = match kind {
                ReferenceKind::LegalEntity => "core.company.legal_entity_type.code",
                ReferenceKind::Department => "core.company.department_type.code",
            };
            if client.preview_value_reserved(key, code) {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "is already used by an earlier operation",
                )]));
            }
            if reference_types::code_taken(sql, matches!(kind, ReferenceKind::Department), code)
                .await?
            {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "has already been taken",
                )]));
            }
            if !client.reserve_preview_value(key, code) {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "is already used by an earlier operation",
                )]));
            }
            let mut changes = vec![
                json!({"field":"code","from":null,"to":new.code}),
                json!({"field":"name","from":null,"to":new.name}),
                json!({"field":"description","from":null,"to":new.description}),
                json!({"field":"is_active","from":null,"to":new.is_active}),
            ];
            if let Some(category) = new.category {
                changes.push(json!({"field":"category","from":null,"to":category}));
            }
            Ok(json!({"summary":"Create a company reference type","kind":kind.key(),"changes":changes}).into())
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
            let new = new_reference(input);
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

/// The catalog row as a review shows it, with the fields the reader is
/// restricted from replaced by the restricted marker.
async fn reference_snapshot(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    kind: ReferenceKind,
    id: i64,
) -> bilibi_agent_api::Result<Value> {
    let restricted = reference_types::restrictions(client, scope, kind.department()).await?;
    let row = match kind {
        ReferenceKind::LegalEntity => reference_types::get_legal_entity_type(client, id).await?.map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"description":row.description,"is_active":row.is_active,"version":row.version})),
        ReferenceKind::Department => reference_types::get_department_type(client, id).await?.map(|row| json!({"id":row.id,"code":row.code,"name":row.name,"category":row.category,"description":row.description,"is_active":row.is_active,"version":row.version})),
    }.ok_or(bilibi_agent_api::Error::NotFound)?;
    Ok(Data::restricted(row, &restricted).encode())
}

pub(super) struct ReferenceUpdate;
impl WriteHandler for ReferenceUpdate {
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
        Some(bilibi_agent_api::ResultPage::fixed(
            "/companies/legal-entity-types",
        ))
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        ReferenceKind::parse(input)
            .ok()
            .map(|kind| bilibi_agent_api::ResultPage::fixed(kind.path()))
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
            reference_types::authorize_write(sql, scope, crate::UPDATE).await?;
            let before = reference_snapshot(sql, scope, kind, id).await?;
            if before["version"].as_i64() != Some(update.version) {
                return Err(bilibi_agent_api::record_changed(before["version"].clone()));
            }
            let update = reference_types::normalize_update(
                &update,
                matches!(kind, ReferenceKind::Department),
            )
            .map_err(invalid)?;
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            reserve_reference_row(client, kind, id);
            let mut changes = vec![
                json!({"field":"name","from":before["name"],"to":update.name}),
                json!({"field":"description","from":before["description"],"to":update.description}),
            ];
            if let Some(category) = update.category {
                changes.push(json!({"field":"category","from":before["category"],"to":category}));
            }
            Ok(json!({"summary":"Update a company reference type","kind":kind.key(),"id":id,"changes":changes}).into())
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

pub(super) struct ReferenceToggle;
impl WriteHandler for ReferenceToggle {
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
        Some(bilibi_agent_api::ResultPage::fixed(
            "/companies/legal-entity-types",
        ))
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        ReferenceKind::parse(input)
            .ok()
            .map(|kind| bilibi_agent_api::ResultPage::fixed(kind.path()))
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
            let version = positive(input, "version")?;
            let is_active = input["is_active"]
                .as_bool()
                .ok_or_else(|| invalid(vec![FieldError::new("is_active", "must be a boolean")]))?;
            let sql = client.sql_client().await?;
            reference_types::authorize_write(sql, scope, crate::UPDATE).await?;
            reference_types::refuse_restricted_availability(
                &reference_types::restrictions(sql, scope, kind.department()).await?,
            )
            .map_err(write_error)?;
            let before = reference_snapshot(sql, scope, kind, id).await?;
            if before["version"] != version {
                return Err(bilibi_agent_api::record_changed(before["version"].clone()));
            }
            let current = before["is_active"]
                .as_bool()
                .ok_or(bilibi_database::Error::Internal)?;
            reference_types::check_availability(current, is_active).map_err(write_error)?;
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            reserve_reference_row(client, kind, id);
            Ok(json!({"summary":"Change reference type availability","kind":kind.key(),"id":id,"changes":[{"field":"is_active","from":before["is_active"],"to":is_active}]}).into())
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
            let version = positive(input, "version")?;
            let is_active = input["is_active"]
                .as_bool()
                .ok_or_else(|| invalid(vec![FieldError::new("is_active", "must be a boolean")]))?;
            let (active, version) = match kind {
                ReferenceKind::LegalEntity => {
                    let row = reference_types::set_legal_entity_type_availability(
                        tx, scope, id, version, is_active,
                    )
                    .await
                    .map_err(write_error)?;
                    (row.is_active, row.version)
                }
                ReferenceKind::Department => {
                    let row = reference_types::set_department_type_availability(
                        tx, scope, id, version, is_active,
                    )
                    .await
                    .map_err(write_error)?;
                    (row.is_active, row.version)
                }
            };
            Ok(json!({"id":id,"is_active":active,"version":version,"path":kind.path()}).into())
        })
    }
}

pub(super) struct ReferenceDelete;
impl WriteHandler for ReferenceDelete {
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
        Some(bilibi_agent_api::ResultPage::fixed(
            "/companies/legal-entity-types",
        ))
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        ReferenceKind::parse(input)
            .ok()
            .map(|kind| bilibi_agent_api::ResultPage::fixed(kind.path()))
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
            let version = positive(input, "version")?;
            let sql = client.sql_client().await?;
            reference_types::authorize_write(sql, scope, crate::DELETE).await?;
            let before = reference_snapshot(sql, scope, kind, id).await?;
            if before["version"] != version {
                return Err(bilibi_agent_api::record_changed(before["version"].clone()));
            }
            reference_types::require_unused(sql, id, matches!(kind, ReferenceKind::Department))
                .await
                .map_err(write_error)?;
            if !client.reserve_preview_value(
                "core.company.reference_type",
                &format!("{}:{id}", kind.key()),
            ) {
                return Err(bilibi_database::Error::Conflict.into());
            }
            reserve_reference_row(client, kind, id);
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
            let version = positive(input, "version")?;
            match kind {
                ReferenceKind::LegalEntity => {
                    reference_types::delete_legal_entity_type(tx, scope, id, version)
                        .await
                        .map_err(write_error)?
                }
                ReferenceKind::Department => {
                    reference_types::delete_department_type(tx, scope, id, version)
                        .await
                        .map_err(write_error)?
                }
            };
            Ok(json!({"id":id,"removed":true,"path":kind.path()}).into())
        })
    }
}

pub(super) fn reference_list_schema() -> Value {
    json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]}}})
}
pub(super) fn reference_create_schema() -> Value {
    json!({"type":"object","required":["kind","code","name"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"code":{"type":"string","maxLength":255},"name":{"type":"string","maxLength":255},"category":{"type":"string","enum":reference_types::CATEGORIES},"description":{"type":"string","maxLength":bilibi_ui::params::FIELD_LIMIT},"is_active":{"type":"boolean"}}})
}
pub(super) fn reference_update_schema() -> Value {
    json!({"type":"object","required":["kind","id","version","name"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"name":{"type":"string","maxLength":255},"category":{"type":"string","enum":reference_types::CATEGORIES},"description":{"type":"string","maxLength":bilibi_ui::params::FIELD_LIMIT}}})
}
pub(super) fn reference_delete_schema() -> Value {
    json!({"type":"object","required":["kind","id","version"],"properties":{"kind":{"type":"string","enum":["legal_entity_type","department_type"]},"id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1}}})
}

pub(super) fn reference_toggle_schema() -> Value {
    let mut schema = reference_delete_schema();
    schema["properties"]["is_active"] = json!({"type":"boolean"});
    schema["required"] = json!(["kind", "id", "version", "is_active"]);
    schema
}
