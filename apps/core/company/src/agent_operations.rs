//! The Company operations agents may call, each a thin adapter over this
//! module's facade with the sealed scope the registry proved: `core.company.list`
//! and `core.company.get` are reads under the list and view capabilities,
//! `core.company.reachable` lists the operating companies the caller's role
//! may work in (under the view capability);
//! `core.company.create` is a reviewed safe write (`admin.company.create`)
//! whose preview shares create's defaults, validation and restricted-field
//! refusal and whose commit writes through the plan's audited transaction.
//! `core.company.update` is a reviewed write of the Company's own facts
//! (through the page's inline edit), legal entity type, structured details,
//! contributed and custom fields. It checks company reach, current field
//! restrictions, version and values again at commit, then reports the new
//! version for a `core.company.get` readback.
//! `core.company.company.change_parent` is the reviewed parent picker write:
//! the Company page and AI Connect share its version-fenced owner mutation.
//! The facade masks every field the reader may not see, so such a field
//! arrives as `{"restricted": true}`.
pub(crate) mod administration;
mod details;
use crate::{
    contributions::{CREATE, LIST, UPDATE, VIEW},
    hierarchy::ParentChanges,
    lifecycle,
    organisation::{self, NewCompany, SearchQuery, INITIAL_STATUSES, STATUSES},
    FieldError,
};
use bilibi_agent_api::invalid_fields as invalid;
use bilibi_agent_api::{
    json::{Data, Output, Page},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{Channel, Scope};
use details::take_details;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

struct ImportUndoServices {
    bulk: Arc<bilibi_bulk_data::BulkData>,
    records: Arc<bilibi_records::Records>,
}
static IMPORT_UNDO_SERVICES: OnceLock<ImportUndoServices> = OnceLock::new();
pub(crate) fn bind_import_undo(
    bulk: Arc<bilibi_bulk_data::BulkData>,
    records: Arc<bilibi_records::Records>,
) -> bilibi_module_registry::Result<()> {
    IMPORT_UNDO_SERVICES
        .set(ImportUndoServices { bulk, records })
        .map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate company import undo binding".into(),
            )
        })
}
fn import_undo_services() -> bilibi_agent_api::Result<&'static ImportUndoServices> {
    IMPORT_UNDO_SERVICES
        .get()
        .ok_or_else(|| bilibi_database::Error::Internal.into())
}

fn parse(
    input: &Value,
) -> bilibi_agent_api::Result<(
    NewCompany,
    crate::CompanyFieldValues,
    Option<Value>,
    Option<Value>,
)> {
    let mut company = input.clone();
    let object = company
        .as_object_mut()
        .ok_or(bilibi_agent_api::Error::Backend(
            bilibi_database::Error::Invalid,
        ))?;
    let mut fields = crate::CompanyFieldValues::new();
    let activities = object.remove("scope_activities");
    let metadata = object.remove("metadata");
    let errors = crate::page_data::validate_create_context(activities.as_ref(), metadata.as_ref());
    if !errors.is_empty() {
        return Err(invalid(errors));
    }
    for (_, field) in crate::field_contributions::definitions()? {
        if let Some(value) = object.remove(field.id) {
            fields.insert(field.id.into(), value);
        }
    }
    if let Some(custom) = object.remove(crate::field_contributions::CUSTOM) {
        fields.insert(
            crate::field_contributions::CUSTOM.into(),
            custom_object(&custom)?,
        );
    }
    let new = serde_json::from_value(company)
        .map_err(|_| bilibi_agent_api::Error::Backend(bilibi_database::Error::Invalid))?;
    Ok((new, fields, activities, metadata))
}

/// The agent's `custom` input: a list of `{key, value, values}` pairs (the
/// input dialect has no free-form object, gives each property one type, and
/// each tenant's keys differ), folded into the key-to-value object the rest of
/// Company works with. A pair carries exactly one of `value` (a string, or
/// null to clear) and `values` (a several-choices field's codes, empty to
/// clear); the definitions' check decides whether that shape suits the field.
fn custom_object(value: &Value) -> bilibi_agent_api::Result<Value> {
    let pairs = value.as_array().ok_or_else(|| {
        invalid(vec![FieldError::new(
            "custom",
            "must be a list of {key, value} or {key, values} pairs",
        )])
    })?;
    let mut object = serde_json::Map::new();
    for pair in pairs {
        let key = pair["key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| invalid(vec![FieldError::new("custom", "each pair needs a key")]))?;
        let refuse = |message: &'static str| {
            invalid(vec![FieldError::new_owned(
                crate::field_contributions::custom_name(key),
                message,
            )])
        };
        let held = match (pair.get("value"), pair.get("values")) {
            (Some(value), None) => value.clone(),
            (None, Some(Value::Array(codes))) if codes.iter().all(Value::is_string) => {
                Value::Array(codes.clone())
            }
            (None, Some(_)) => return Err(refuse("takes its values as a list of codes")),
            (Some(_), Some(_)) => return Err(refuse("takes value or values, not both")),
            (None, None) => return Err(refuse("needs value or values")),
        };
        if object.insert(key.to_owned(), held).is_some() {
            return Err(invalid(vec![FieldError::new_owned(
                crate::field_contributions::custom_name(key),
                "is given twice",
            )]));
        }
    }
    Ok(Value::Object(object))
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    /// The search opens its own bounded, repeatable-read transaction.
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let query = SearchQuery {
                search: bilibi_agent_api::text_field(input, "search"),
                status: bilibi_agent_api::text_field(input, "status"),
                primary: input["primary"].as_bool(),
                own: input["own"].as_bool(),
                relationship: bilibi_agent_api::text_field(input, "relationship"),
                page: input["page"].as_i64().unwrap_or(1),
                page_size: input["page_size"].as_i64().unwrap_or(25),
            };
            // Grid's bounds, as the page list reads under: a search the
            // server cannot finish in time ends as unavailable, never as a
            // pooled connection held for as long as it takes. Not read-only:
            // the capability check logs its decision, kept unless the
            // database itself failed.
            let client: &mut tokio_postgres::Client =
                db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .start()
                .await
                .map_err(bilibi_database::Error::from)?;
            tx.batch_execute(bilibi_grid::BOUNDS)
                .await
                .map_err(bilibi_database::Error::from)?;
            let read = async {
                let page = organisation::search(&tx, scope, &query).await?;
                let ids = page
                    .entries
                    .iter()
                    .map(|entry| entry.company.id)
                    .collect::<Vec<_>>();
                let extension_values = crate::field_contributions::read(&tx, scope, &ids).await?;
                let restricted =
                    crate::field_contributions::effective_restrictions(&tx, scope).await?;
                Ok::<_, bilibi_database::Error>((page, extension_values, restricted))
            }
            .await;
            if !matches!(read, Err(bilibi_database::Error::Database(_))) {
                tx.commit().await.map_err(bilibi_database::Error::from)?;
            }
            let (page, extension_values, restricted) = read?;
            let entries = page
                .entries
                .into_iter()
                .map(|entry| {
                    let company = &entry.company;
                    let mut masked = company.masked_fields();
                    masked.extend(restricted.iter().cloned());
                    let mut company_value = json!({
                            "id": company.id, "name": company.name, "code": company.code, "legal_name": company.legal_name,
                            "status": company.status, "jurisdiction": company.jurisdiction, "parent_id": company.parent_id,
                            "parent_name": entry.parent_name, "primary": entry.primary,
                        });
                    if let Some(standing) = &entry.standing {
                        company_value["own"] = json!(standing.own);
                        if crate::standing::reads_roles(scope) {
                            company_value["relationships"] = json!(standing.roles.iter().map(|role| json!({"code": role.code, "name": role.name})).collect::<Vec<_>>());
                        }
                    }
                    if let Some(fields) = extension_values.get(&company.id) {
                        for (field, field_value) in fields { value_map_insert(&mut company_value, field, field_value.clone()); }
                    }
                    Data::restricted(company_value, &masked)
                })
                .collect();
            Ok(Output::Page(Page {
                entries: Data::Array(entries),
                page: query.page.unsigned_abs(),
                page_size: query.page_size.unsigned_abs(),
                total: page.total.unsigned_abs(),
            }))
        })
    }
}

/// The operating companies the caller can work in under ADR 19. Work access
/// and Company-record administration are separate facts; an operation proves
/// its own target rule again.
struct Reachable;
impl ReadHandler for Reachable {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let client = client.sql_client().await?;
            bilibi_authz::authorize_key(client, scope, VIEW).await?;
            let companies = crate::work_companies(client, scope, &[VIEW])
                .await?
                .into_iter()
                .map(|company| {
                    Data::Json(json!({
                        "id": company.id.get(), "name": company.name, "status": company.status,
                    }))
                })
                .collect();
            Ok(Output::Data(Data::Array(companies)))
        })
    }
}

struct Get;
impl ReadHandler for Get {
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
            let id = input["company_id"]
                .as_i64()
                .ok_or(bilibi_database::Error::Invalid)?;
            let client = client.sql_client().await?;
            bilibi_authz::authorize_key(client, scope, VIEW).await?;
            let (company, masked) =
                crate::detail(client, scope, id)
                    .await
                    .map_err(|error| match error {
                        bilibi_database::Error::NotFound => bilibi_agent_api::Error::NotFound,
                        other => other.into(),
                    })?;
            let primary = crate::primary::is_primary(client, scope, id).await?;
            let extension_values = crate::field_contributions::read(client, scope, &[id]).await?;
            let mut value = company.to_json();
            details::read(client, scope, id, &mut value).await?;
            if let Some(fields) = extension_values.get(&id) {
                for (field, field_value) in fields {
                    value_map_insert(&mut value, field, field_value.clone());
                }
            }
            let held = crate::field_contributions::custom_read(client, scope, &[id]).await?;
            let held = held.get(&id);
            value["custom"] = Value::Array(
                crate::field_contributions::custom_fields()?
                    .active(client, scope, crate::field_contributions::CUSTOM_RECORD_TYPE)
                    .await?
                    .into_iter()
                    .map(|field| {
                        // The stored JSON as it is (a several-choices field's
                        // codes as an array, a record field's id); agents name
                        // a record with base.records.resolve.
                        let mut listed = json!({
                            "key": field.key,
                            "label": field.label,
                            "type": field.kind.as_str(),
                            "value": held.and_then(|held| held.get(&field.key)).cloned().unwrap_or(Value::Null),
                        });
                        if let Some(target) = &field.target {
                            listed["target"] = json!(target);
                        }
                        listed
                    })
                    .collect(),
            );
            value["primary"] = json!(primary);
            value["path"] = json!(format!("/companies/{id}"));
            Ok(Output::Data(Data::restricted(value, &masked)))
        })
    }
}

enum Lookup {
    Duplicates,
    Hierarchy,
}
impl ReadHandler for Lookup {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    /// Matching runs in a transaction of its own, under its timeout.
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let client: &mut tokio_postgres::Client =
                db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let value = match self {
                Self::Duplicates => {
                    let query = serde_json::from_value(input.clone())
                        .map_err(|_| bilibi_database::Error::Invalid)?;
                    // In a transaction, so matching runs under its timeout.
                    let tx = client
                        .transaction()
                        .await
                        .map_err(bilibi_database::Error::from)?;
                    let found = crate::duplicates::duplicates(&tx, scope, &query).await;
                    serde_json::to_value(crate::duplicates::settle(tx, found).await?)
                }
                Self::Hierarchy => serde_json::to_value(
                    crate::hierarchy::hierarchy(
                        &*client,
                        scope,
                        input["company_id"]
                            .as_i64()
                            .ok_or(bilibi_database::Error::Invalid)?,
                    )
                    .await?,
                ),
            }
            .map_err(|_| bilibi_database::Error::Internal)?;
            Ok(value.into())
        })
    }
}
/// A plain read, so an import can gather it.
struct Exact;
impl ReadHandler for Exact {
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
            let client = client.sql_client().await?;
            let given = |field: &str| input[field].as_str();
            let found = crate::duplicates::exact(
                client,
                scope,
                given("name").unwrap_or_default(),
                given("registration_number").unwrap_or_default(),
            )
            .await?;
            Ok(serde_json::to_value(found)
                .map_err(|_| bilibi_database::Error::Internal)?
                .into())
        })
    }
}
fn duplicates_schema() -> Value {
    json!({"type":"object","properties":{
        "name":crate::web::fields::NAME.input(json!({"maxLength":160})), "website":crate::web::fields::WEBSITE.input(json!({"maxLength":255})), "email":crate::web::fields::EMAIL.input(json!({"maxLength":254})),
        "phone":{"type":"string","maxLength":64},"registration_number":crate::web::fields::REGISTRATION_NUMBER.input(json!({"maxLength":255})),
        "except_id":{"type":"integer","minimum":1}, "limit":{"type":"integer","minimum":1,"maximum":100}
    }})
}
fn exact_schema() -> Value {
    json!({"type":"object","properties":{
        "name":crate::web::fields::NAME.input(json!({"maxLength":160})),
        "registration_number":crate::web::fields::REGISTRATION_NUMBER.input(json!({"maxLength":255}))
    }})
}
fn exact_output() -> Value {
    json!({"type":"array","description":"At most two matching companies as id, name, status and version."})
}
fn duplicates_output() -> Value {
    json!({"type":"array","description":"Candidate id, name, status, score and matched_facts. Archived companies are included. Never chooses or merges."})
}
fn hierarchy_output() -> Value {
    json!({"type":"object","description":"Ancestors root first and descendants as id, name, status, level and parent_id, with truncated when the tenant depth or 1000-node limit is reached."})
}

struct Create;
impl WriteHandler for Create {
    fn validate_supplied_fields<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            let (mut new, fields, ..) = parse(input)?;
            new.code = None;
            organisation::preview_create_with_hierarchy(
                client,
                scope,
                &new,
                &fields,
                &ParentChanges::default(),
            )
            .await?
            .map_err(invalid)?;
            Ok(())
        })
    }
    fn record_name(&self) -> Option<&'static str> {
        Some("Company")
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "company",
            id_pointer: "/record/id",
        })
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/record/id",
        ))
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            let mut errors: Vec<_> = ["scope_activities", "metadata"]
                .into_iter()
                .filter(|field| crate::page_data::contains_nul(&input[*field]))
                .map(|field| FieldError::new(field, "must not contain a NUL character"))
                .collect();
            errors.extend(
                input["create_anyway"]["reason"]
                    .as_str()
                    .and_then(crate::duplicates::reason_storage_error),
            );
            if errors.is_empty() {
                Ok(())
            } else {
                Err(invalid(errors))
            }
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Self::review(client, scope, input, true)
    }
    fn preview_for_commit<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        _prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Self::review(client, scope, input, false)
    }
    fn lock_before_plan<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a, ()> {
        Box::pin(async move { Ok(crate::hierarchy::lock(tx, scope).await?) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (new, fields, activities, metadata) = parse(input)?;
            match crate::page_data::create_with_context_in(
                tx,
                scope,
                &new,
                &fields,
                activities.clone(),
                metadata.clone(),
            )
            .await?
            {
                organisation::CreateOutcome::Created(company) => {
                    let mut masked = company.masked_fields();
                    masked.extend(
                        crate::field_contributions::effective_restrictions(tx.sql(), scope).await?,
                    );
                    let mut record = company.to_json();
                    value_map_insert(
                        &mut record,
                        "scope_activities",
                        activities.unwrap_or(Value::Null),
                    );
                    value_map_insert(&mut record, "metadata", metadata.unwrap_or(Value::Null));
                    for (field, value) in &fields {
                        value_map_insert(&mut record, field, value.clone());
                    }
                    let mut data = BTreeMap::new();
                    data.insert("record".into(), Data::restricted(record, &masked));
                    data.insert(
                        "path".into(),
                        Data::from(json!(format!("/companies/{}", company.id))),
                    );
                    Ok(Output::Data(Data::Object(data)))
                }
                organisation::CreateOutcome::Refused(errors) => Err(invalid(errors)),
            }
        })
    }
}

impl Create {
    fn review<'a>(
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        discover_duplicates: bool,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (mut new, custom_values, activities, metadata) = parse(input)?;
            let generated = organisation::trimmed(&new.code).is_none();
            if generated {
                new.code = Some(
                    organisation::available_code_for_preview(client, scope.tenant(), &new.name)
                        .await?,
                );
            }
            let hierarchy = ParentChanges::preview(client);
            let company = organisation::preview_create_with_hierarchy(
                client,
                scope,
                &new,
                &custom_values,
                &hierarchy,
            )
            .await?
            .map_err(invalid)?;
            if let Some(parent) = company.parent_id {
                reserve_writable_company(client, parent, "parent_id")?;
            }
            let matches = if discover_duplicates {
                let matches = crate::duplicates::create_matches(client, scope, &new).await?;
                if let Some(override_input) = new.create_anyway.as_mut() {
                    override_input.reason = override_input.reason.trim().to_owned();
                }
                if new.create_anyway.is_some() || scope.channel() == Channel::Job {
                    let errors =
                        crate::duplicates::check_create(client, scope, &new, Some(&matches))
                            .await?;
                    if !errors.is_empty() {
                        return Err(invalid(errors));
                    }
                }
                Some(matches)
            } else {
                None
            };
            let confirmation_required = new.create_anyway.is_none()
                && matches.as_ref().is_some_and(|matches| matches.likely)
                && crate::duplicates::requires_reason(client, scope).await?;
            if !generated
                && !client.reserve_explicit_preview_code("core.company.code", &company.code)
            {
                return Err(invalid(vec![FieldError::new(
                    "code",
                    "has already been taken",
                )]));
            }
            let fields = [
                ("name", json!(company.name)),
                ("code", json!(company.code)),
                ("status", json!(company.status)),
                ("parent_id", json!(company.parent_id)),
                ("legal_name", json!(company.legal_name)),
                ("registration_number", json!(company.registration_number)),
                ("tax_id", json!(company.tax_id)),
                ("legal_entity_type_id", json!(company.legal_entity_type_id)),
                ("jurisdiction", json!(company.jurisdiction)),
                ("email", json!(company.email)),
                ("phone", json!(company.phone)),
                ("website", json!(company.website)),
            ];
            let changes: Vec<Value> = fields
                .into_iter()
                .filter(|(_, to)| !to.is_null() && to.as_str() != Some(""))
                .map(|(field, to)| json!({"field":field,"from":null,"to":to}))
                .collect();
            let mut changes = changes;
            changes.extend(
                custom_values
                    .iter()
                    .filter(|(field, _)| *field != crate::field_contributions::CUSTOM)
                    .filter(|(_, value)| !value.is_null() && value.as_str() != Some(""))
                    .map(|(field, value)| json!({"field":field,"from":null,"to":value})),
            );
            for (field, value) in [("scope_activities", activities), ("metadata", metadata)] {
                if let Some(value) = value {
                    changes.push(json!({"field":field,"from":null,"to":value}));
                }
            }
            changes.extend(
                crate::field_contributions::custom_patch(&custom_values)
                    .iter()
                    .filter(|(_, value)| {
                        !value.is_null()
                            && value.as_str() != Some("")
                            && value.as_array().is_none_or(|codes| !codes.is_empty())
                    })
                    .map(|(key, value)| json!({"field":crate::field_contributions::custom_name(key),"from":null,"to":value})),
            );
            if let Some(parent) = company.parent_id {
                ParentChanges::record_create(client, parent);
            }
            Ok(json!({"summary":"Create company","changes":changes,"duplicate_candidates":matches.as_ref().and_then(|matches| matches.candidates.as_ref()),"duplicates_likely":matches.as_ref().is_some_and(|matches| matches.likely),"create_anyway":new.create_anyway.filter(|_| discover_duplicates),"duplicate_confirmation_required":confirmation_required}).into())
        })
    }
}

const EDITED: &str = "core.company.edited";
const EXCLUSIVE_VERSION_CHANGE: &str = "core.company.exclusive-version-change";
const ARCHIVED: &str = "core.company.archived";

fn revision_conflict() -> bilibi_agent_api::Error {
    bilibi_agent_api::invalid(
        "version",
        "an earlier operation changes this company's version",
    )
}

pub(super) fn reserve_company_row(client: &dyn OperationClient, id: i64) {
    client.reserve_plan_row("core/company", id, |tx, scope, id| {
        Box::pin(async move { Ok(crate::eligibility::lock_company_rows(tx, scope, &[id]).await?) })
    });
}

pub(super) fn preview_company_archived(client: &dyn OperationClient, id: i64) -> bool {
    client.preview_value_reserved(ARCHIVED, &id.to_string())
}

pub fn preview_writable_company(
    client: &dyn OperationClient,
    id: i64,
    field: &str,
) -> bilibi_agent_api::Result<()> {
    if preview_company_archived(client, id) {
        return Err(bilibi_agent_api::invalid(
            field,
            "an earlier operation archives this company",
        ));
    }
    Ok(())
}

pub(super) fn reserve_writable_company(
    client: &dyn OperationClient,
    id: i64,
    field: &str,
) -> bilibi_agent_api::Result<()> {
    preview_writable_company(client, id, field)?;
    reserve_company_row(client, id);
    Ok(())
}

struct Update;
impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/company_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (company_id, version, mut fields) = parse_update(input)?;
            let facts = take_facts(company_id, version, &mut fields)?;
            let details = take_details(&mut fields)?;
            let current_version = authorize_update_target(client, scope, company_id).await?;
            if current_version != version {
                if client.preview_value_reserved(EXCLUSIVE_VERSION_CHANGE, &company_id.to_string())
                {
                    return Err(revision_conflict());
                }
                return Err(bilibi_agent_api::record_changed(current_version));
            }
            validate_update_fields(&fields)?;
            let restricted =
                crate::field_contributions::effective_restrictions_read(client, scope).await?;
            let mut errors =
                crate::field_contributions::validate_restrictions(&fields, &restricted);
            errors.extend(restricted_facts(&facts, &restricted));
            for edit in facts.iter().filter(|edit| edit.field == "jurisdiction") {
                let iso = edit.value.trim().to_ascii_uppercase();
                if !iso.is_empty() && !organisation::known_country(client, &iso).await? {
                    errors.push(FieldError::new("jurisdiction", fact_rule("jurisdiction")));
                }
            }
            for edit in facts.iter().filter(|edit| edit.field == "code") {
                let code = edit.value.trim();
                let taken = client
                    .query_opt(
                        "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2 AND id<>$3",
                        &[&scope.tenant(), &code, &company_id],
                    )
                    .await?
                    .is_some();
                if taken || !client.reserve_preview_value("core.company.code", code) {
                    errors.push(FieldError::new("code", "has already been taken"));
                }
            }
            if !errors.is_empty() {
                return Err(invalid(errors));
            }
            let held_facts = client
                .query_opt(
                    &format!(
                        "SELECT {} FROM companies WHERE tenant_id=$1 AND id=$2",
                        crate::FACTS.map(|fact| format!("{fact}::text")).join(",")
                    ),
                    &[&scope.tenant(), &company_id],
                )
                .await?
                .ok_or(bilibi_database::Error::NotFound)?;
            let fact_changes = facts
                .iter()
                .map(|edit| {
                    let at = crate::FACTS
                        .iter()
                        .position(|fact| *fact == edit.field)
                        .unwrap_or_default();
                    json!({
                        "field": edit.field,
                        "from": held_facts.get::<_, Option<String>>(at),
                        "to": Some(edit.value.trim()).filter(|value| !value.is_empty()),
                    })
                })
                .collect::<Vec<_>>();
            // The plan service gives preview a read adapter backed by its own
            // transaction. Keep contributor reads on that connection rather
            // than checking out another pool connection while holding it.
            let before = crate::field_contributions::read(client, scope, &[company_id])
                .await?
                .remove(&company_id)
                .unwrap_or_default();
            let choice_errors = crate::field_contributions::validate_choice_snapshot(
                client, scope, &fields, &before,
            )
            .await;
            if !choice_errors.is_empty() {
                return Err(invalid(choice_errors));
            }
            let held = crate::field_contributions::custom_read(client, scope, &[company_id])
                .await?
                .remove(&company_id)
                .unwrap_or_default();
            let stored = crate::field_contributions::custom_preview(client, scope, &fields, &held)
                .await?
                .map_err(invalid)?;
            let mut changes = fact_changes;
            changes.extend(details::preview_changes(client, scope, company_id, &details).await?);
            changes.extend(
                fields
                    .iter()
                    .filter(|(field, _)| *field != crate::field_contributions::CUSTOM)
                    .map(|(field, to)| {
                        json!({
                            "field": field,
                            "from": before.get(field).cloned().unwrap_or(Value::Null),
                            "to": to,
                        })
                    }),
            );
            changes.extend(stored.iter().map(|(key, to)| {
                json!({
                    "field": crate::field_contributions::custom_name(key),
                    "from": held.get(key).cloned().unwrap_or(Value::Null),
                    "to": to,
                })
            }));
            let advances_version = !facts.is_empty()
                || !details.is_empty()
                || fields
                    .keys()
                    .any(|field| field != crate::field_contributions::CUSTOM)
                || !crate::field_contributions::custom_patch(&fields).is_empty();
            let id = company_id.to_string();
            if client.preview_value_reserved(EXCLUSIVE_VERSION_CHANGE, &id) {
                return Err(revision_conflict());
            }
            if advances_version {
                client.reserve_preview_value(EDITED, &id);
            }
            reserve_writable_company(client, company_id, "company_id")?;
            Ok(json!({
                "summary": "Update Company fields",
                "company_id": company_id,
                "version": version,
                "changes": changes,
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
            let (company_id, version, mut fields) = parse_update(input)?;
            let facts = take_facts(company_id, version, &mut fields)?;
            let details = take_details(&mut fields)?;
            validate_update_fields(&fields)?;
            crate::organisation::authorize_record_target(tx.sql(), scope, company_id, UPDATE)
                .await?;
            crate::organisation::require_writable(tx.sql(), scope, company_id, true)
                .await
                .map_err(|error| match error {
                    crate::WriteError::Access(error) => error,
                    crate::WriteError::NotFound => bilibi_database::Error::NotFound,
                    _ => bilibi_database::Error::Forbidden,
                })?;
            let restricted =
                crate::field_contributions::effective_restrictions(tx.sql(), scope).await?;
            let mut errors =
                crate::field_contributions::validate_restrictions(&fields, &restricted);
            errors.extend(restricted_facts(&facts, &restricted));
            if !errors.is_empty() {
                return Err(invalid(errors));
            }
            // The page's own fact edit, one field at a time, each moving the
            // version on; the contributed fields then follow at the last one.
            let mut version = version;
            for edit in &facts {
                let edit = crate::Edit {
                    version,
                    ..edit.clone()
                };
                crate::edit_in(tx, scope, &edit)
                    .await
                    .map_err(|error| match error {
                        bilibi_database::Error::Invalid => invalid(vec![FieldError::new(
                            fact_key(&edit.field),
                            fact_rule(&edit.field),
                        )]),
                        other => other.into(),
                    })?;
                version += 1;
            }
            let version = details::commit(tx, scope, company_id, version, details).await?;
            let held = crate::field_contributions::custom_read(tx.sql(), scope, &[company_id])
                .await?
                .remove(&company_id)
                .unwrap_or_default();
            crate::field_contributions::custom_locked(tx.sql(), scope, &fields, &held)
                .await?
                .map_err(invalid)?;
            let version =
                crate::field_contributions::update(tx, scope, company_id, version, &fields).await?;
            Ok(json!({
                "company_id": company_id,
                "version": version,
                "path": format!("/companies/{company_id}"),
            })
            .into())
        })
    }
}

struct Parent;
impl WriteHandler for Parent {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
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
            crate::setup::refuse(scope)?;
            let (company_id, version, parent) = parse_parent(input)?;
            let current_version = authorize_update_target(client, scope, company_id).await?;
            let revision_key = company_id.to_string();
            if current_version != version {
                if client.preview_value_reserved(EDITED, &revision_key)
                    || client.preview_value_reserved(EXCLUSIVE_VERSION_CHANGE, &revision_key)
                {
                    return Err(revision_conflict());
                }
                return Err(bilibi_agent_api::record_changed(current_version));
            }
            if client.preview_value_reserved(EDITED, &revision_key)
                || client.preview_value_reserved(EXCLUSIVE_VERSION_CHANGE, &revision_key)
            {
                return Err(revision_conflict());
            }
            let sql = client.sql_client().await?;
            let row = sql
                .query_one(
                    "SELECT name,parent_id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                    &[&scope.tenant(), &company_id],
                )
                .await
                .map_err(bilibi_database::Error::from)?;
            let before: Option<i64> = row.get(1);
            let parent_name = if let Some(parent) = parent {
                organisation::authorize_record_target(sql, scope, parent, UPDATE).await?;
                crate::page_data::authorize_parent_change(
                    sql,
                    scope,
                    company_id,
                    before,
                    Some(parent),
                )
                .await
                .map_err(parent_error)?;
                organisation::require_writable(sql, scope, parent, false)
                    .await
                    .map_err(parent_error)?;
                let errors = crate::hierarchy::check_parent(
                    sql,
                    scope,
                    Some(company_id),
                    Some(parent),
                    &ParentChanges::preview(client),
                )
                .await?;
                if !errors.is_empty() {
                    return Err(invalid(errors));
                }
                reserve_writable_company(client, parent, "parent_id")?;
                Some(
                    sql.query_one(
                        "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2",
                        &[&scope.tenant(), &parent],
                    )
                    .await
                    .map_err(bilibi_database::Error::from)?
                    .get::<_, String>(0),
                )
            } else {
                crate::page_data::authorize_parent_change(sql, scope, company_id, before, None)
                    .await
                    .map_err(parent_error)?;
                None
            };
            reserve_writable_company(client, company_id, "company_id")?;
            client.reserve_preview_value(EXCLUSIVE_VERSION_CHANGE, &revision_key);
            ParentChanges::record_move(client, company_id, parent);
            Ok(json!({
                "summary": "Change parent company",
                "company_id": company_id,
                "company": row.get::<_, String>(0),
                "changes": [{"field":"parent_id","from":before,"to":parent}],
                "parent": parent_name,
            })
            .into())
        })
    }
    fn lock_before_plan<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a, ()> {
        Box::pin(async move { Ok(crate::hierarchy::lock(tx, scope).await?) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (company_id, version, parent) = parse_parent(input)?;
            let version = crate::page_data::save_parent_in(tx, scope, company_id, version, parent)
                .await
                .map_err(parent_error)?;
            Ok(json!({
                "company_id": company_id,
                "parent_id": parent,
                "version": version,
                "path": format!("/companies/{company_id}"),
            })
            .into())
        })
    }
}

fn parse_parent(input: &Value) -> bilibi_agent_api::Result<(i64, i64, Option<i64>)> {
    let id = input["company_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("company_id", "must be a positive ID")]))?;
    let version = input["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("version", "must be positive")]))?;
    let parent = match input.get("parent_id") {
        Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().filter(|id| *id > 0).ok_or_else(|| {
            invalid(vec![FieldError::new(
                "parent_id",
                "must be a positive Company ID or null",
            )])
        })?),
        None => {
            return Err(invalid(vec![FieldError::new(
                "parent_id",
                "is required; use null to remove the parent",
            )]))
        }
    };
    Ok((id, version, parent))
}

fn parent_error(error: crate::WriteError) -> bilibi_agent_api::Error {
    match error {
        crate::WriteError::Invalid(errors) => invalid(errors),
        crate::WriteError::NotFound => bilibi_agent_api::Error::NotFound,
        crate::WriteError::Archived | crate::WriteError::InUse => {
            bilibi_agent_api::Error::Forbidden
        }
        crate::WriteError::Stale => bilibi_database::Error::Conflict.into(),
        crate::WriteError::Access(error) => error.into(),
    }
}

struct Lifecycle;
impl WriteHandler for Lifecycle {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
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
            let (company_id, version, operation, reason) = parse_lifecycle(input)?;
            let reason = lifecycle::normalize_reason(reason).map_err(lifecycle_error)?;
            let id = company_id.to_string();
            let before = match lifecycle::preview(
                client.sql_client().await?,
                scope,
                company_id,
                operation,
                Some(version),
            )
            .await
            {
                Ok(before) => before,
                Err(lifecycle::LifecycleError::Write(crate::WriteError::Stale))
                    if client.preview_value_reserved(EDITED, &id)
                        || client.preview_value_reserved(EXCLUSIVE_VERSION_CHANGE, &id) =>
                {
                    return Err(revision_conflict());
                }
                Err(error) => return Err(lifecycle_error(error)),
            };
            if client.preview_value_reserved(EDITED, &id)
                || !client.reserve_preview_value(EXCLUSIVE_VERSION_CHANGE, &id)
            {
                return Err(revision_conflict());
            }
            if operation == lifecycle::Operation::Archive {
                client.reserve_preview_value(ARCHIVED, &id);
            }
            reserve_company_row(client, company_id);
            Ok(json!({
                "summary": "Change company status",
                "company_id": company_id,
                "company": before.name,
                "changes": [{"field":"status","from":before.status,"to":operation.destination()}],
                "reason": reason,
            })
            .into())
        })
    }
    fn lock_before_plan<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a, ()> {
        Box::pin(async move {
            let (id, _, operation, _) = parse_lifecycle(input)?;
            lifecycle::lock_transition(tx, scope, id, operation).await?;
            Ok(())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (company_id, version, operation, reason) = parse_lifecycle(input)?;
            let company = lifecycle::apply(tx, scope, company_id, operation, reason, Some(version))
                .await
                .map_err(lifecycle_error)?;
            Ok(json!({
                "company_id": company.id,
                "status": company.status,
                "version": company.version,
                "path": format!("/companies/{}", company.id),
            })
            .into())
        })
    }
}

fn parse_lifecycle(
    input: &Value,
) -> bilibi_agent_api::Result<(i64, i64, lifecycle::Operation, Option<&str>)> {
    let company_id = input["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("id", "must be a positive ID")]))?;
    let version = input["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("version", "must be positive")]))?;
    let operation = serde_json::from_value(input["operation"].clone()).map_err(|_| {
        invalid(vec![FieldError::new(
            "operation",
            "must be activate, reactivate, suspend or archive",
        )])
    })?;
    let reason = input["reason"].as_str();
    Ok((company_id, version, operation, reason))
}

fn lifecycle_error(error: lifecycle::LifecycleError) -> bilibi_agent_api::Error {
    match error {
        lifecycle::LifecycleError::InvalidTransition(_)
        | lifecycle::LifecycleError::PrimaryCompany
        | lifecycle::LifecycleError::OwnCompany => invalid(vec![FieldError::new_owned(
            "operation".into(),
            error.to_string(),
        )]),
        lifecycle::LifecycleError::Write(crate::WriteError::Invalid(errors)) => invalid(errors),
        lifecycle::LifecycleError::Write(crate::WriteError::NotFound) => {
            bilibi_agent_api::Error::NotFound
        }
        lifecycle::LifecycleError::Write(crate::WriteError::Archived) => {
            bilibi_agent_api::Error::Forbidden
        }
        lifecycle::LifecycleError::Write(crate::WriteError::Stale) => {
            bilibi_database::Error::Conflict.into()
        }
        lifecycle::LifecycleError::Write(crate::WriteError::InUse) => {
            bilibi_database::Error::Conflict.into()
        }
        lifecycle::LifecycleError::Write(crate::WriteError::Access(error)) => error.into(),
    }
}

fn parse_update(input: &Value) -> bilibi_agent_api::Result<(i64, i64, crate::CompanyFieldValues)> {
    let company_id = input["company_id"]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("company_id", "must be a positive ID")]))?;
    let version = input["version"]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(vec![FieldError::new("version", "must be positive")]))?;
    let Some(values) = input["fields"].as_object() else {
        return Err(invalid(vec![FieldError::new(
            "fields",
            "must be an object",
        )]));
    };
    if values.is_empty() {
        return Err(invalid(vec![FieldError::new(
            "fields",
            "must contain at least one field",
        )]));
    }
    Ok((
        company_id,
        version,
        values
            .iter()
            // The shared inline editor posts an empty string to clear a
            // nullable field. Give agent callers the same semantics; explicit
            // null remains the clearer schema form.
            .map(|(field, value)| {
                let value = if value.as_str().is_some_and(str::is_empty) {
                    Value::Null
                } else if field == crate::field_contributions::CUSTOM {
                    custom_object(value)?
                } else {
                    value.clone()
                };
                Ok((field.clone(), value))
            })
            .collect::<bilibi_agent_api::Result<_>>()?,
    ))
}

/// Takes the Company's own facts out of an update's `fields`, each as the
/// inline edit the page sends (null or empty clears an optional fact).
fn take_facts(
    company_id: i64,
    version: i64,
    fields: &mut crate::CompanyFieldValues,
) -> bilibi_agent_api::Result<Vec<crate::Edit>> {
    let mut edits = Vec::new();
    for fact in crate::FACTS {
        let Some(value) = fields.remove(fact) else {
            continue;
        };
        let value = match value {
            Value::Null => String::new(),
            Value::String(text) => text,
            Value::Number(number) if fact == "revenue" => number.to_string(),
            _ => {
                return Err(invalid(vec![FieldError::new(fact, fact_rule(fact))]));
            }
        };
        let edit = crate::Edit {
            id: company_id,
            field: fact.into(),
            value,
            version,
        };
        if edit.validate().is_err() {
            return Err(invalid(vec![FieldError::new(fact, fact_rule(fact))]));
        }
        edits.push(edit);
    }
    Ok(edits)
}

fn restricted_facts(
    facts: &[crate::Edit],
    restricted: &std::collections::HashSet<String>,
) -> Vec<FieldError> {
    facts
        .iter()
        .filter(|edit| restricted.contains(&edit.field))
        .map(|edit| FieldError::new(fact_key(&edit.field), "is restricted"))
        .collect()
}

fn fact_key(field: &str) -> &'static str {
    crate::FACTS
        .into_iter()
        .find(|fact| *fact == field)
        .unwrap_or("fields")
}

/// What a fact's value must be, for a refused edit.
fn fact_rule(fact: &str) -> &'static str {
    match fact {
        "name" => "must be 1 to 160 characters",
        "code" => "must be 1 to 255 characters and not used by another company",
        "email" => "must be an email address of at most 254 characters, or empty",
        "phone" => {
            "must be a phone number, like +60 3 1234 5678, of at most 64 characters, or empty"
        }
        "website" => "must be a web address, like example.com, of at most 255 characters, or empty",
        "tax_id" => "must be at most 64 characters",
        "jurisdiction" => "must be a known two-letter country code, or empty",
        "revenue" => "must be a whole number of at least 0",
        _ => "must be at most 255 characters",
    }
}

fn validate_update_fields(fields: &crate::CompanyFieldValues) -> bilibi_agent_api::Result<()> {
    let errors = crate::field_contributions::validate_update(fields);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(invalid(errors))
    }
}

pub(crate) async fn authorize_update_target(
    client: &dyn OperationClient,
    scope: &Scope,
    company_id: i64,
) -> bilibi_agent_api::Result<i64> {
    bilibi_authz::authorize_proof(client, scope, UPDATE).await?;
    // The review includes the current field values. Require Company view before
    // placing those values in the plan response.
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    crate::setup::admit(client, scope, company_id).await?;
    let row = client
        .query_opt(
            "SELECT version,status FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &company_id],
        )
        .await?
        .ok_or(bilibi_database::Error::NotFound)?;
    if !organisation::reaches_record(client, scope, company_id).await? {
        return Err(bilibi_database::Error::Forbidden.into());
    }
    if row.get::<_, String>(1) == "archived" {
        preview_writable_company(client, company_id, "company_id")?;
        return Err(bilibi_database::Error::Forbidden.into());
    }
    Ok(row.get(0))
}

fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "search":{"type":"string","maxLength":200,"description":"Words, each matched as the start of a word in the name, code or legal name; all must match. A full name or code with dots, dashes or slashes (amazon.com, PO-2024-001) also matches as typed; \"a phrase\" matches in order and -word excludes."},
        "status":crate::web::fields::STATUS.input(json!({"enum":STATUSES})),
        "primary":{"type":"boolean","description":"Filter by whether the company is the tenant's primary company (true returns only the primary company)."},
        "own":{"type":"boolean","description":"true returns only the organisation's own companies: the primary company, its group and every company where staff hold a desk. false returns only the other companies, the ones it trades with. Needs permission to view companies."},
        "relationship":{"type":"string","maxLength":64,"description":"A relationship role code such as customer or vendor (core.company.relationship_role.list): only companies that an own company now links with that role. Needs permission to view companies."},
        "page":{"type":"integer","minimum":1},
        "page_size":{"type":"integer","minimum":1,"maximum":100}
    }})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}
fn create_schema() -> Value {
    let mut schema = json!({"type":"object","required":["name"],"properties":{
        "name":crate::web::fields::NAME.input(json!({"maxLength":160,"x-bilibi-headers":["company name","customer","organisation name","organization name"]})),
        "code":crate::web::fields::CODE.input(json!({"maxLength":255,"description":"Propose a code of at most 12 characters from whole name words, except truncate the first word to fit the limit. Omit company-only (M) markers and trailing legal forms such as Sdn Bhd, Berhad, Pte, Ltd, PLT, Inc, LLC and Corp; append _2, _3 and so on for collisions within 12 characters. The person may choose another code, including a longer one."})),"legal_name":crate::web::fields::LEGAL_NAME.input(json!({"maxLength":255})),"registration_number":crate::web::fields::REGISTRATION_NUMBER.input(json!({"maxLength":255,"x-bilibi-headers":["reg no","registration","registration no","ssm no","company no"]})),
        "tax_id":crate::web::fields::TAX_ID.input(json!({"maxLength":64})),
        "jurisdiction":crate::web::fields::JURISDICTION.input(json!({"maxLength":2})),
        "email":crate::web::fields::EMAIL.input(json!({"maxLength":254,"x-bilibi-headers":["e-mail","email address"]})),
        "phone":crate::web::fields::PHONE.input(json!({"maxLength":64,"x-bilibi-headers":["mobile","hp","tel","telephone","phone number"]})),
        "website":crate::web::fields::WEBSITE.input(json!({"maxLength":255})),
        "status":crate::web::fields::STATUS.input(json!({"enum":INITIAL_STATUSES})),
        "parent_id":crate::web::fields::PARENT_ID.input(json!({"minimum":1,"x-bilibi-reference":"company"})),
        "legal_entity_type_id":crate::web::fields::LEGAL_ENTITY_TYPE_ID.input(json!({"minimum":1})),
        "scope_activities":{"type":"object","additionalProperties":true,"x-bilibi-literal-json":true,"description":"Structured business-activity data. Integers in reviews must fit within -9007199254740991..9007199254740991; use strings for larger IDs."},
        "metadata":{"type":"object","additionalProperties":true,"x-bilibi-literal-json":true,"description":"Structured Company metadata. Integers in reviews must fit within -9007199254740991..9007199254740991; use strings for larger IDs."},
        "create_anyway":{"type":"object","x-bilibi-import-exclude":true,"required":["candidate_ids","reason"],"properties":{
            "candidate_ids":{"type":"array","items":{"type":"integer","minimum":1}},
            "reason":{"type":"string","maxLength":500}
        }}
    }});
    schema["properties"]["custom"] = custom_schema();
    if let Ok(fields) = crate::field_contributions::definitions() {
        for (_, field) in fields {
            schema["properties"][field.id] = match field.kind {
                crate::CompanyFieldKind::Text { max_length } => {
                    json!({"type":"string","title":field.label,"maxLength":max_length,"description":field.label})
                }
                crate::CompanyFieldKind::Date => {
                    json!({"type":"string","format":"date","title":field.label,"description":field.label})
                }
                crate::CompanyFieldKind::Choice { picklist } => {
                    json!({"type":"string","title":field.label,"x-bilibi-picklist":picklist})
                }
            };
        }
    }
    schema
}

/// The organisation's own fields vary by tenant, so the schema names no key:
/// read them with `base.custom_fields.list` (record type `company`). Each
/// value is checked against the tenant's active definitions at preview and
/// commit.
fn custom_schema() -> Value {
    json!({"type":"array","description":"The organisation's own custom fields as {key, value} or {key, values} pairs: value is text, a number as written (12.5), a date as YYYY-MM-DD, true or false, a pick-list code, or a record field's record ID; values holds a several-choices field's pick-list codes. Find the keys, types, pick-lists and record kinds with base.custom_fields.list (record_type company). An empty or null value, or an empty values list, clears it.",
    "items":{"type":"object","required":["key"],"properties":{
        "key":{"type":"string","maxLength":40},
        "value":{"type":"string","maxLength":10000,"nullable":true,"description":"Every field but several choices: the text, number, date, true or false, pick-list code, or record ID. Null clears it."},
        "values":{"type":"array","items":{"type":"string","maxLength":64},"description":"For a several-choices field, the pick-list codes; an empty list clears it."}
    }}})
}

fn contributed_field_schema(field: crate::CompanyField, nullable: bool) -> Value {
    match field.kind {
        crate::CompanyFieldKind::Text { max_length } => {
            json!({"type":"string","maxLength":max_length,"nullable":nullable,"description":field.label})
        }
        crate::CompanyFieldKind::Date => {
            json!({"type":"string","format":"date","nullable":nullable,"description":field.label})
        }
        crate::CompanyFieldKind::Choice { picklist } => {
            json!({"type":"string","title":field.label,"nullable":nullable,"x-bilibi-picklist":picklist,"description":format!("Stable code from pick-list {} (active codes are checked at preview and commit)", picklist)})
        }
    }
}

fn update_schema() -> Value {
    let mut fields = serde_json::Map::new();
    if let Ok(definitions) = crate::field_contributions::definitions() {
        for (_, field) in definitions {
            fields.insert(field.id.into(), contributed_field_schema(field, true));
        }
    }
    fields.insert("custom".into(), custom_schema());
    for (fact, schema) in [
        (
            "name",
            crate::web::fields::NAME.input(json!({"maxLength":160})),
        ),
        (
            "code",
            crate::web::fields::CODE.input(json!({"maxLength":255})),
        ),
        (
            "legal_name",
            crate::web::fields::LEGAL_NAME.input(json!({"maxLength":255,"nullable":true})),
        ),
        (
            "registration_number",
            crate::web::fields::REGISTRATION_NUMBER.input(json!({"maxLength":255,"nullable":true})),
        ),
        (
            "tax_id",
            crate::web::fields::TAX_ID.input(json!({"maxLength":64,"nullable":true})),
        ),
        (
            "jurisdiction",
            crate::web::fields::JURISDICTION.input(json!({"maxLength":2,"nullable":true})),
        ),
        (
            "email",
            crate::web::fields::EMAIL.input(json!({"maxLength":254,"nullable":true})),
        ),
        (
            "phone",
            crate::web::fields::PHONE.input(json!({"maxLength":64,"nullable":true})),
        ),
        (
            "website",
            crate::web::fields::WEBSITE.input(json!({"maxLength":255,"nullable":true})),
        ),
        ("revenue", json!({"type":"integer","minimum":0})),
    ] {
        fields.insert(fact.into(), schema);
    }
    for (field, schema) in details::schema_fields() {
        fields.insert(field.into(), schema);
    }
    json!({"type":"object","required":["company_id","version","fields"],"properties":{
        "company_id":{"type":"integer","minimum":1,"description":"The current Company; a customer with admin.company.customer.manage; a vendor with admin.company.vendor.manage; a Company linked as neither with either; or any Company with admin.company.tenant-wide.manage."},
        "version":{"type":"integer","minimum":1,"description":"The current Company version from core.company.get."},
        "fields":{"type":"object","description":"A nonempty patch: the Company's own facts, legal entity type, structured metadata, business activities, contributed fields, and custom (the organisation's own fields). Null clears an optional field.","properties":fields}
    }})
}

fn lifecycle_schema() -> Value {
    json!({"type":"object","required":["id","version","operation"],"properties":{
        "id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1,"description":"The current Company version from core.company.get."},
        "operation":{"type":"string","enum":["activate","reactivate","suspend","archive"]},
        "reason":{"type":"string","description":"Optional. Up to 500 characters after trimming whitespace."}
    }})
}

fn parent_schema() -> Value {
    json!({"type":"object","required":["company_id","version","parent_id"],"properties":{
        "company_id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1,"description":"The current Company version from core.company.get."},
        "parent_id":{"type":"integer","nullable":true,"minimum":1,"description":"The new parent Company ID, or null to remove the parent.","x-bilibi-reference":"company"}
    }})
}

fn parent_output() -> Value {
    json!({"type":"object","description":"The Company ID, its new parent ID and version, and its record URL."})
}

fn lifecycle_output() -> Value {
    json!({"type":"object","description":"The company ID, its new status and version, and its record URL."})
}

fn update_output() -> Value {
    json!({"type":"object","description":"The updated Company ID, new version and Company URL. Use core.company.get to read back fields the actor may see."})
}

fn value_map_insert(target: &mut Value, key: &str, value: Value) {
    if let Some(object) = target.as_object_mut() {
        object.insert(key.into(), value);
    }
}
fn list_output() -> Value {
    json!({"type":"array","description":"Companies with id, name, code, legal_name, status, jurisdiction, parent_id, parent_name and primary. With permission to view companies, also own (true for an own company) and relationships (the roles, each with code and name, that own companies give it)."})
}
fn get_output() -> Value {
    json!({"type":"object","description":"The company's identity, legal and contact facts. A field you may not see reads {\"restricted\": true}."})
}
fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn reachable_output() -> Value {
    json!({"type":"array","description":"Operating companies your role may work in, each with id, name and status. An archived one stays listed: its records read, and every write into it is refused. Trading partners are excluded, and this list does not grant Company-record administration."})
}
fn create_output() -> Value {
    json!({"type":"object","description":"Created company and its Bilibi URL."})
}
fn positive_id(input: &Value, key: &str) -> bilibi_agent_api::Result<i64> {
    input[key].as_i64().filter(|v| *v > 0).ok_or_else(|| {
        invalid(vec![FieldError::new(
            match key {
                "run_id" => "run_id",
                "company_id" => "company_id",
                _ => "version",
            },
            "must be a positive whole number",
        )])
    })
}
struct ImportUndo;
impl WriteHandler for ImportUndo {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/imports/{id}",
            "/run_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let run = positive_id(input, "run_id")?;
            let company_id = positive_id(input, "company_id")?;
            let version = positive_id(input, "version")?;
            let ImportUndoServices { bulk, records } = import_undo_services()?;
            let old = if let Some(tx) = client.transaction() {
                bulk.preview_undo(
                    tx,
                    scope,
                    "core.company.create",
                    run,
                    &company_id.to_string(),
                    version,
                )
                .await?;
                organisation::preview_import_undo(records, tx, scope, company_id, version).await?
            } else {
                let pooled = client.sql_client().await?;
                bulk.preview_undo(
                    pooled,
                    scope,
                    "core.company.create",
                    run,
                    &company_id.to_string(),
                    version,
                )
                .await?;
                organisation::preview_import_undo(records, pooled, scope, company_id, version)
                    .await?
            };
            Ok(json!({
                "summary": format!("Remove the unchanged company {} created by this import", old.name),
                "company_id": old.id,
                "version": old.version,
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
            let run = positive_id(input, "run_id")?;
            let company_id = positive_id(input, "company_id")?;
            let version = positive_id(input, "version")?;
            let ImportUndoServices { bulk, records } = import_undo_services()?;
            bulk.claim_undo(
                tx,
                scope,
                "core.company.create",
                run,
                &company_id.to_string(),
                version,
            )
            .await?;
            organisation::undo_import(records, tx, scope, company_id, version).await?;
            Ok(Output::Data(
                json!({"company_id": company_id, "removed": true}).into(),
            ))
        })
    }
}
fn import_undo_schema() -> Value {
    json!({"type":"object","required":["run_id","company_id","version"],"properties":{
        "run_id":bilibi_bulk_data::import_run_id_schema(),
        "company_id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1}
    }})
}
fn import_undo_output() -> Value {
    json!({"type":"object","description":"The removed company id and removed=true."})
}

inventory::submit! { Contribution::new(bilibi_bulk_data::CUSTOM_IMPORTS, "core.company.create", Provenance { module: "core/company", source: file!(), line: line!() }, &bilibi_bulk_data::CustomImport {
    record_type: "company", create_field: "custom", update_field: "fields.custom",
}) }

inventory::submit! { Contribution::new(bilibi_bulk_data::IMPORT_MATCHING, "core.company.create", Provenance { module: "core/company", source: file!(), line: line!() }, &bilibi_bulk_data::ImportMatching {
    duplicates: bilibi_bulk_data::Duplicates { read: "core.company.lookup", fields: &["name", "registration_number"], update: "core.company.update", update_id: "company_id", update_version: "version", update_fields: "fields" },
    keys: crate::duplicates::match_keys,
}) }

inventory::submit! { Contribution::new(bilibi_bulk_data::IMPORT_UNDO, "core.company.create", Provenance { module: "core/company", source: file!(), line: line!() }, &bilibi_bulk_data::ImportUndo {
    delete: "core.company.import.undo", delete_id: "company_id", delete_version: "version", created_version: "/record/version",
}) }

inventory::submit! { Contribution::new(DEFINITIONS, "core/company.agent", Provenance { module: "core/company", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "core.company.duplicates", title: "Find duplicate companies", summary: "Find scored candidates from company names, registration numbers, websites, email domains and phone numbers.", keywords: &["reuse", "match", "organisation"], capability: LIST, input: duplicates_schema, output: duplicates_output, handler: Handler::Read(&Lookup::Duplicates), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.hierarchy", title: "Read a company hierarchy", summary: "Read a bounded parent chain and subsidiary tree.", keywords: &["parent", "subsidiary", "tree"], capability: VIEW, input: get_schema, output: hierarchy_output, handler: Handler::Read(&Lookup::Hierarchy), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.lookup", title: "Find a company by name or registration number", summary: "Find companies with this registration number or name, ignoring case, punctuation, spacing and how Sdn Bhd is spelled.", keywords: &["find", "match", "organisation", "import"], capability: LIST, input: exact_schema, output: exact_output, handler: Handler::Read(&Exact), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.create", title: "Create a company", summary: "Create an organisation in your tenant after searching for an existing company.", keywords: &["add", "organisation", "business", "add a customer", "add a supplier", "new client or vendor"], capability: CREATE, input: create_schema, output: create_output, handler: Handler::SafeWrite(&Create), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.import.undo", title: "Remove an imported company", summary: "Remove an unchanged company created by an import that is currently being undone. Referenced or primary companies are left in place.", keywords: &["organisation", "import", "undo"], capability: CREATE, input: import_undo_schema, output: import_undo_output, handler: Handler::SafeWrite(&ImportUndo), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.update", title: "Update a Company's fields", summary: "Review and update the current Company's own facts, legal entity type, structured metadata, business activities, contributed fields and custom fields, a customer's with admin.company.customer.manage, a vendor's with admin.company.vendor.manage, or any Company's with tenant-wide administration reach.", keywords: &["edit", "update", "legal name", "registration", "tax", "legal entity", "metadata", "business activity", "email", "phone", "website", "segment", "choice"], capability: UPDATE, input: update_schema, output: update_output, handler: Handler::SafeWrite(&Update), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.company.change_parent", title: "Change a company's parent", summary: "Set or remove a company's parent after checking reach, hierarchy depth and cycles.", keywords: &["parent", "subsidiary", "hierarchy", "remove"], capability: UPDATE, input: parent_schema, output: parent_output, handler: Handler::SafeWrite(&Parent), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.company.change_status", title: "Change a company's status", summary: "Activate, reactivate, suspend or permanently archive a company using an allowed move from its current status.", keywords: &["status", "activate", "reactivate", "suspend", "archive"], capability: UPDATE, input: lifecycle_schema, output: lifecycle_output, handler: Handler::SafeWrite(&Lifecycle), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.list", title: "List companies", summary: "Find companies of your tenant by words of their name, code or legal name, filter to the tenant's primary company (primary: true), to its own companies (own: true) or to a relationship role such as customer or vendor (relationship), one page at a time, with the fields you may see.", keywords: &["find", "search", "browse", "organisation", "business", "firm", "primary", "own companies", "customers", "vendors", "look up a customer", "find a supplier"], capability: LIST, input: list_schema, output: list_output, handler: Handler::Read(&List), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.get", title: "Read a company", summary: "One company of your tenant by id, with the fields you may see.", keywords: &["show", "detail", "organisation", "business", "firm"], capability: VIEW, input: get_schema, output: get_output, handler: Handler::Read(&Get), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.company.reachable", title: "List the companies you may work in", summary: "Operating companies your role may work in; an archived one is read-only. Work access does not grant Company-record administration.", keywords: &["current", "switch", "context", "my company", "organisation"], capability: VIEW, input: empty_schema, output: reachable_output, handler: Handler::Read(&Reachable), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.company", title: "Companies", summary: "What a company is in this tenant, and how to find, read and create one.", keywords: &["organisation", "business", "firm", "status"], capability: LIST, body:"Postal addresses are saved and linked through core.address, not a scalar field here. Search address or read guide core.address. Use core.address.company.list or core.address.person.list to find existing addresses; create_and_attach or attach links an office, billing or other address to its company or contact. Use one ordered plan for new companies, contacts, affiliations and addresses, with {\"$ref\":\"1.id\"} for the record created by step 1; review_entries accepts operations for linked steps.\n\nA company is an organisation recorded in your tenant. A company may have a parent company, and one company is the tenant's primary company.\n\nBefore creating, call core.company.duplicates with the known name, website, email, phone or registration_number. It returns scored candidates and matched facts, including archived companies. Use an existing company or supply create_anyway with candidate_ids and a reason of 1–500 characters. The create transaction rechecks these facts. core.company.hierarchy returns the parent chain and descendants up to the configured depth and 1,000 nodes; truncated means more relatives exist. Reuse the existing company rather than making a duplicate. Changing a customer, with its addresses, contacts and links, needs admin.company.customer.manage (the built-in Sales role); a vendor needs admin.company.vendor.manage (Supply chain); a company linked as neither opens with either. The organisation's other own companies need admin.company.tenant-wide.manage. Company roles are relationships, never legal entity types or access grants: a related company assigned vendor supplies the source company, and a company may hold customer and vendor roles at once as separate links. Discover core.company.relationship.* and core.company.relationship_role.* for list, read and reviewed writes (guide core.company.relationship). Contacts use core.affiliation.contact.create, never an HR employee record. Reuse an existing employer, or create it in an earlier step of the same plan and refer to its new ID. Use core.company.create through a dry run and explicit review before the write. Propose a code of at most 12 characters from whole name words, except truncate the first word to fit the limit. Omit company-only (M) markers and trailing legal forms such as Sdn Bhd, Berhad, Pte, Ltd, PLT, Inc, LLC and Corp; append _2, _3 and so on for collisions within 12 characters. The person may choose another, longer code. A missing code is generated and shown in the preview. Do not invent legal identifiers or a jurisdiction from a phone number; ask when the source is unclear.\n\nA company's status is one of pending, active, suspended or archived. Read the current version, then use core.company.company.change_status through a dry run and explicit review to make an allowed lifecycle move. The company page calls that same operation; never change status through an edit of the company's fields.\n\nTo find companies, call core.company.list with search words, or pass primary: true to get the tenant's primary company in one call. Pass own: true for the organisation's own companies, or own: false for the companies it trades with; pass relationship with a role code such as customer or vendor for the companies an own company links with that role. Each company then carries own and relationships. To read one, call core.company.get with its id. To update a company's own facts (name, code, legal name, registration number, tax id, jurisdiction, email, phone, website, revenue), legal entity type, structured metadata, business activities, contributed fields or custom fields, first read the current version with core.company.get, then use core.company.update through a dry run and explicit review before the write. Send a list of names as business_activities, or structured business-activity data as scope_activities. The operation changes only the supplied fields; null clears an optional field. At commit it rechecks restrictions, version, values and edit reach. That covers the current company, any company with the tenant-wide permission, or a customer, vendor or not yet linked outside company with the matching right. Use core.company.get for readback. core.company.reachable lists the operating companies your role may work in; work access does not widen Company-record administration. A field an administrator restricted reads as {\"restricted\": true}: the company has a value there, and you may not see it." }],
}) }
