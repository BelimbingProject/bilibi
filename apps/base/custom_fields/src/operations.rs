//! The custom-field operations agents may call (`base.custom_fields.*`): thin
//! adapters over the `CustomFields` facade with the sealed scope the registry
//! proved. Reads list the record types and the definitions; every write is a
//! reviewed safe write whose preview shares the facade's checks without
//! locking or writing and whose commit writes through the plan's audited
//! transaction (`base/agent_api` owns review, replay and the outer commit).
//! The administration page calls these same contracts.
use crate::{
    declaration::{LABEL_MAX, RECORD_TYPE_MAX},
    definitions::{Checked, CustomFields, FieldError, FieldUpdate, NewField, HELP_MAX, KEY_MAX},
    Kind, MANAGE, VIEW,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, OnceLock},
};

struct Bound {
    fields: Arc<CustomFields>,
    dependencies: Vec<&'static crate::ReceiptDependency>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();
pub(crate) fn bind(fields: Arc<CustomFields>) -> bilibi_module_registry::Result<()> {
    let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
    let dependencies = catalog
        .entries::<crate::ReceiptDependency>(crate::RECEIPT_DEPENDENCIES)?
        .iter()
        .map(|entry| entry.get::<crate::ReceiptDependency>())
        .collect::<Result<Vec<_>, _>>()?;
    BOUND
        .set(Bound {
            fields,
            dependencies,
        })
        .map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate custom-field agent binding".into(),
            )
        })
}
fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}
fn invalid(errors: Vec<FieldError>) -> bilibi_agent_api::Error {
    let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for error in errors {
        fields.entry(error.field).or_default().push(error.message);
    }
    bilibi_agent_api::Error::InvalidInput(fields)
}
fn checked<T>(checked: Checked<T>) -> bilibi_agent_api::Result<T> {
    checked.map_err(invalid)
}
fn found(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        other => other.into(),
    }
}
fn version(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["version"]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or(Error::Invalid.into())
}
fn new_field(input: &Value) -> NewField {
    NewField {
        record_type: bilibi_agent_api::text_field(input, "record_type"),
        key: bilibi_agent_api::text_field(input, "key"),
        label: bilibi_agent_api::text_field(input, "label"),
        help: input["help"].as_str().map(str::to_owned),
        kind: bilibi_agent_api::text_field(input, "kind"),
        picklist: input["picklist"].as_str().map(str::to_owned),
        parent_field: input["parent_field"].as_str().map(str::to_owned),
        target: input["target"].as_str().map(str::to_owned),
        watcher_condition: input["watcher_condition"].as_bool().unwrap_or(false),
    }
}
fn update(input: &Value) -> bilibi_agent_api::Result<FieldUpdate> {
    Ok(FieldUpdate {
        label: bilibi_agent_api::text_field(input, "label"),
        help: input["help"].as_str().map(str::to_owned),
        watcher_condition: input["watcher_condition"].as_bool(),
        version: version(input)?,
    })
}
fn record(value: Value) -> Data {
    Data::restricted(value, &HashSet::new())
}
fn to_json(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).expect("custom field output serializes")
}

enum Read {
    RecordTypes,
    List,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/custom_fields"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            // The connection the caller handed over, never a second one.
            let client = client.sql_client().await?;
            let value = match self {
                Self::RecordTypes => {
                    bilibi_authz::authorize_key(client, scope, VIEW).await?;
                    let installed = bilibi_grid::installed().map_err(|_| Error::Internal)?;
                    let mut record_types = Vec::new();
                    for record in bound.fields.record_types() {
                        let table = bound
                            .fields
                            .sources
                            .iter()
                            .find(|source| source.record_type == record.id)
                            .and_then(|source| installed.table(source.table));
                        let path = table.and_then(bilibi_grid::Table::list_address);
                        let mut kinds = vec![record.id];
                        if let Some(table) = table {
                            kinds.extend(table.record_kinds().filter(|kind| *kind != record.id));
                        }
                        record_types.push(json!({"id": record.id, "label": record.label, "path": path, "record_kinds": kinds}));
                    }
                    json!({
                        "record_types": record_types,
                        "max_fields": bound.fields.limit(client, scope).await?,
                        "pick_lists": bound.fields.choice_lists(client, scope).await?,
                        "record_kinds": bound.fields.reference_kinds().into_iter().map(|(key, label)| json!({"key": key, "label": label})).collect::<Vec<_>>(),
                    })
                }
                Self::List => to_json(
                    bound
                        .fields
                        .definitions(
                            client,
                            scope,
                            input["record_type"].as_str(),
                            input["include_archived"].as_bool().unwrap_or(false),
                        )
                        .await
                        .map_err(found)?,
                ),
            };
            Ok(Output::Data(record(value)))
        })
    }
}

pub(crate) fn receipt_fields<'a>(
    client: &'a dyn OperationClient,
    scope: &'a Scope,
) -> OperationFuture<'a> {
    Box::pin(async move {
        let sql = client.sql_client().await?;
        let fields = bound()?
            .fields
            .definitions(sql, scope, None, true)
            .await
            .map_err(found)?;
        Ok(Output::Data(record(to_json(fields))))
    })
}

enum Write {
    Define,
    Update,
    Archive,
    Restore,
}
impl Write {
    async fn receipt_dependencies(
        &self,
        sql: &tokio_postgres::Client,
        scope: &Scope,
        input: &Value,
        write: bool,
    ) -> bilibi_agent_api::Result<()> {
        if input["receipt_undo"] != true {
            return Ok(());
        }
        bilibi_authz::authorize_key(sql, scope, bilibi_labels::CUSTOMISATIONS_VIEW).await?;
        bilibi_authz::authorize_key(sql, scope, VIEW).await?;
        bilibi_authz::authorize_key(sql, scope, MANAGE).await?;
        if !(matches!(self, Self::Archive)
            || matches!(self, Self::Update) && input["watcher_condition"] == false)
        {
            return Ok(());
        }
        let bound = bound()?;
        let record_type = input["record_type"].as_str().ok_or(Error::Invalid)?;
        let Some(table) = bound
            .fields
            .sources
            .iter()
            .find(|source| source.record_type == record_type)
        else {
            return Ok(());
        };
        let key = input["key"].as_str().ok_or(Error::Invalid)?;
        if !bound
            .fields
            .defined(sql, scope, record_type)
            .await?
            .iter()
            .any(|field| field.key == key && field.watcher_condition)
        {
            return Ok(());
        }
        let mut affected = Vec::new();
        for dependency in &bound.dependencies {
            affected.extend((dependency.approved)(sql, scope, table.table, key, write).await?);
        }
        if !affected.is_empty() {
            return Err(bilibi_agent_api::invalid(
                "key",
                format!(
                    "Approved watchers depend on this field: {}.",
                    affected.join(", ")
                ),
            ));
        }
        Ok(())
    }

    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let bound = bound()?;
        let fields = &bound.fields;
        let record_type = input["record_type"].as_str().unwrap_or_default();
        let key = input["key"].as_str();
        let value = match self {
            Self::Define => {
                let field = checked(
                    fields
                        .preview_define(client, scope, &new_field(input))
                        .await
                        .map_err(found)?,
                )?;
                json!({"summary":format!("Add the {} field “{}” ({}) to {}", field.kind, field.label, field.key, field.record_type),"field":field})
            }
            Self::Update => {
                let key = key.ok_or(Error::Invalid)?;
                let (before, after) = checked(
                    fields
                        .preview_update(client, scope, record_type, key, &update(input)?)
                        .await
                        .map_err(found)?,
                )?;
                json!({"summary":if input["receipt_undo"] == true && !before.watcher_condition
                    && after.watcher_condition == Some(true)
                {
                    format!("Offer {key} on {record_type} to watchers again. Watchers already marked for review still need reapproval.")
                } else { format!("Change {key} on {record_type}; its key and type stay") },"before":before,"after":after})
            }
            Self::Archive => {
                let key = key.ok_or(Error::Invalid)?;
                let before = checked(
                    fields
                        .preview_archive(client, scope, record_type, key, version(input)?)
                        .await
                        .map_err(found)?,
                )?;
                json!({"summary":format!("Archive {key} on {record_type}; records keep its values"),"before":before})
            }
            Self::Restore => {
                let key = key.ok_or(Error::Invalid)?;
                let before = checked(
                    fields
                        .preview_restore(client, scope, record_type, key, version(input)?)
                        .await
                        .map_err(found)?,
                )?;
                json!({"summary":if input["receipt_undo"] == true && before.watcher_condition {
                    format!("Restore {key} on {record_type}. Watchers already marked for review still need reapproval.")
                } else { format!("Restore {key} on {record_type}") },"before":before})
            }
        };
        Ok(value.into())
    }
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/custom_fields"
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Define).then_some(bilibi_agent_api::CreatedRecord {
            kind: "custom_field",
            id_pointer: "/id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::web::INDEX))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The door's own transaction when it gives one, else its unit's
            // connection (ADR 38).
            match client.transaction() {
                Some(tx) => {
                    self.receipt_dependencies(tx.client(), scope, input, false)
                        .await?;
                    self.preview_on(tx, scope, input).await
                }
                None => {
                    let pooled = client.sql_client().await?;
                    self.receipt_dependencies(pooled, scope, input, false)
                        .await?;
                    self.preview_on(pooled, scope, input).await
                }
            }
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            self.receipt_dependencies(tx.sql().client(), scope, input, true)
                .await?;
            let fields = &bound()?.fields;
            let record_type = input["record_type"].as_str().unwrap_or_default();
            let key = input["key"].as_str();
            let value = match self {
                Self::Define => to_json(checked(
                    fields
                        .define(tx, scope, &new_field(input))
                        .await
                        .map_err(found)?,
                )?),
                Self::Update => to_json(checked(
                    fields
                        .update(
                            tx,
                            scope,
                            record_type,
                            key.ok_or(Error::Invalid)?,
                            &update(input)?,
                        )
                        .await
                        .map_err(found)?,
                )?),
                Self::Archive => to_json(checked(
                    fields
                        .archive(
                            tx,
                            scope,
                            record_type,
                            key.ok_or(Error::Invalid)?,
                            version(input)?,
                        )
                        .await
                        .map_err(found)?,
                )?),
                Self::Restore => to_json(checked(
                    fields
                        .restore(
                            tx,
                            scope,
                            record_type,
                            key.ok_or(Error::Invalid)?,
                            version(input)?,
                        )
                        .await
                        .map_err(found)?,
                )?),
            };
            Ok(Output::Data(record(value)))
        })
    }
}

fn record_type_schema() -> Value {
    json!({"type":"string","maxLength":RECORD_TYPE_MAX,"description":"The kind of record, from base.custom_fields.record_types (for example company)."})
}
fn key_schema() -> Value {
    json!({"type":"string","maxLength":KEY_MAX,"description":"The field's stable key: a lower-case letter, then letters, digits and underscores. It never changes and is never reused."})
}
fn version_schema() -> Value {
    json!({"type":"integer","minimum":1,"description":"The version you read; a changed field is refused."})
}
fn text_properties() -> Value {
    json!({
        "label":{"type":"string","maxLength":LABEL_MAX,"description":"What people see beside the value."},
        "help":{"type":"string","maxLength":HELP_MAX,"description":"Optional help text; blank removes it."},
        "watcher_condition":{"type":"boolean","description":"Offer the field to Base Watchers conditions (text, number, date, choice and boolean fields only). A watcher never reads a field that is not offered; withdrawing it, or archiving the field, stops every watcher that reads it until a new version is approved. Omit on update to keep it."},
    })
}
fn record_types_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{"record_type":record_type_schema(),"include_archived":{"type":"boolean"}}})
}
fn define_schema() -> Value {
    let mut properties = text_properties();
    properties["record_type"] = record_type_schema();
    properties["key"] = key_schema();
    properties["kind"] = json!({"type":"string","enum":Kind::ALL.map(Kind::as_str),"description":"What the field holds; it never changes. A number is kept exactly as written."});
    properties["parent_field"] = json!({"type":"string","maxLength":40,"description":"For a dependent pick-list, the key of the active choice field on the same record type that uses its parent list."});
    properties["picklist"] = json!({"type":"string","maxLength":128,"description":"For a choice or choices field, the pick-list key from base.custom_fields.record_types; omit for any other kind."});
    properties["target"] = json!({"type":"string","maxLength":128,"description":"For a reference field, the kind of record it points at, a record_kinds key from base.custom_fields.record_types; omit for any other kind."});
    json!({"type":"object","required":["record_type","key","label","kind"],"properties":properties})
}
fn update_schema() -> Value {
    let mut properties = text_properties();
    properties["record_type"] = record_type_schema();
    properties["key"] = key_schema();
    properties["version"] = version_schema();
    properties["receipt_undo"] = json!({"type":"boolean"});
    json!({"type":"object","required":["record_type","key","label","version"],"properties":properties})
}
fn status_schema() -> Value {
    json!({"type":"object","required":["record_type","key","version"],"properties":{"record_type":record_type_schema(),"key":key_schema(),"version":version_schema(),"receipt_undo":{"type":"boolean"}}})
}
fn record_types_output() -> Value {
    json!({"type":"object","description":"record_types (id, label, path if registered and record_kinds) that offer custom fields, max_fields (active fields allowed per record type), pick_lists (key, label and optional parent) a choice or choices field may use, and record_kinds (key and label) a reference field may point at."})
}
fn list_output() -> Value {
    json!({"type":"array","description":"The tenant's fields: id, record_type, key, label, help, kind, picklist, parent_field, target, position, archived_on and version."})
}
fn field_output() -> Value {
    json!({"type":"object","description":"A field: id, record_type, key, label, help, kind, picklist, parent_field, target, position, archived_on and version."})
}

const MODULE: &str = "base/custom_fields";
inventory::submit! { Contribution::new(DEFINITIONS, "base/custom_fields.agent", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "base.custom_fields.record_types", title: "List the records that take custom fields", summary: "The kinds of record whose organisation can add its own fields, the pick-lists a choice field may use and the kinds of record a reference field may point at.", keywords: &["custom", "field", "attribute", "extra"], capability: VIEW, input: record_types_schema, output: record_types_output, handler: Handler::Read(&Read::RecordTypes), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.custom_fields.list", title: "List custom fields", summary: "The organisation's own fields on a kind of record, with their key, type, label and status; archived ones on request.", keywords: &["custom", "field", "attribute", "extra"], capability: VIEW, input: list_schema, output: list_output, handler: Handler::Read(&Read::List), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.custom_fields.define", title: "Add a custom field", summary: "Add a typed custom field to a kind of record. Its key and type never change.", keywords: &["custom", "field", "attribute", "add", "create", "add a field to a form", "record something extra"], capability: MANAGE, input: define_schema, output: field_output, handler: Handler::SafeWrite(&Write::Define), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.custom_fields.update", title: "Change a custom field", summary: "Rename a field, rewrite its help text or offer it to watcher conditions using its current version; its key and type never change.", keywords: &["custom", "field", "rename", "help"], capability: MANAGE, input: update_schema, output: field_output, handler: Handler::SafeWrite(&Write::Update), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.custom_fields.archive", title: "Archive a custom field", summary: "Hide a field from forms, columns and agents; records keep the values already stored under it.", keywords: &["custom", "field", "archive", "hide", "retire"], capability: MANAGE, input: status_schema, output: field_output, handler: Handler::SafeWrite(&Write::Archive), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.custom_fields.restore", title: "Restore a custom field", summary: "Bring an archived field back with the values its records kept.", keywords: &["custom", "field", "restore", "unarchive"], capability: MANAGE, input: status_schema, output: field_output, handler: Handler::SafeWrite(&Write::Restore), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "base.custom_fields", title: "Custom fields", summary: "How an organisation adds its own fields to records: types, stable keys, pick-lists and archiving.", keywords: &["custom", "field", "attribute", "extra"], capability: VIEW,
        body: "A custom field is a typed value an organisation adds to a kind of record, such as a Segment on a company, without a software release. Find the kinds of record that take them, and the pick-lists a choice field may use, with base.custom_fields.record_types; read the fields with base.custom_fields.list.\n\nA field has a stable key (a lower-case letter, then letters, digits and underscores), a label, optional help text and a type: text, number, date, pick-list (choice), several choices (choices), yes/no, long text, link, phone, email or record (reference). The key and the type never change and a key is never reused, even after the field is archived, so decide them with care. A number is kept exactly as written. A pick-list field stores the code of a value from one of the organisation's pick-lists; a several-choices field stores a list of such codes. For a dependent pick-list, set parent_field to the key of an active choice field on the same record type using its parent list. When you change both selections, send both fields in one record write. Yes/no stores true or false as text. A record field points at one record of a fixed kind (its target, such as company) and stores that record's id; a record the person cannot see is refused when chosen and shown as unavailable when held. Long text uses a multiline editor. Links must start with http:// or https://. Phone and email fields check their values before saving.\n\nArchive a field with base.custom_fields.archive rather than deleting it: forms, columns and agents stop showing it and records keep their values, and base.custom_fields.restore brings it back. Updates, archives and restorations need the version you read. A record type may have a limited number of active fields, set by the organisation's administrators. Defining and changing fields needs base.custom-fields.manage; reading them needs base.custom-fields.view. For each write, run the dry-run check, show the complete preview, wait for explicit approval, then commit the unchanged operations." }],
}) }
