//! Import, export and bulk-update contracts (ADR 01): the pages and agents
//! call the same ones. Reads cover the record types a person may import,
//! visible runs and row results, their own exports, visible bulk
//! updates, the fields they may set in bulk, and the saved mappings; reviewed writes map a run and start
//! its dry run or real run, cancel it, save or delete mappings, start an
//! export of a list, and start or stop a bulk update.
//! An agent supplies rows through `import.load` or the raw upload endpoint;
//! only a run's uploader maps and checks it.
use crate::{
    export::ExportFileError,
    mapping::{MAX_FIELDS, MAX_FIXED_VALUE_CHARS},
    Action, BulkData, LoadRequest, LoadSource, Mapping, Outcome, Pass, Policy, WriteError, CREATE,
    EXPORT_VIEW, UPDATE_VIEW, VIEW,
};
use bilibi_agent_api::{
    inline_file, inline_file_output,
    json::{Data, Output, Page},
    Channels, Definitions, Guide, Handler, InlineFile, Operation, OperationClient, OperationFuture,
    PrepareFuture, ReadHandler, WriteHandler, DEFINITIONS, INLINE_READ_BYTES,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::Contribution;
use bilibi_tenancy::{Channel, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static BULK: OnceLock<Arc<BulkData>> = OnceLock::new();
pub(crate) fn bind(bulk: Arc<BulkData>) -> bilibi_module_registry::Result<()> {
    BULK.set(bulk).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate import agent binding".into())
    })
}
fn bulk() -> bilibi_agent_api::Result<&'static Arc<BulkData>> {
    BULK.get().ok_or(Error::Internal.into())
}

fn error(error: WriteError) -> bilibi_agent_api::Error {
    match error {
        WriteError::NotFound => bilibi_agent_api::Error::NotFound,
        WriteError::Stale => Error::Conflict.into(),
        WriteError::Invalid(fields) => bilibi_agent_api::Error::InvalidInput(fields),
        WriteError::Access => Error::Forbidden.into(),
        WriteError::Backend(Error::NotFound) => bilibi_agent_api::Error::NotFound,
        WriteError::Backend(error) => error.into(),
    }
}
fn id(input: &Value, key: &str) -> bilibi_agent_api::Result<i64> {
    input[key]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid.into())
}
fn positive_id(input: &Value, key: &str) -> bilibi_agent_api::Result<Option<i64>> {
    let Some(value) = input.get(key) else {
        return Ok(None);
    };
    value
        .as_i64()
        .filter(|id| *id > 0)
        .map(Some)
        .ok_or_else(|| bilibi_agent_api::invalid(key, "must be a positive id"))
}
/// Reads `primary` (`run_id`, `export_id`, `update_id`) or its `"id"` alias.
fn entity_id(input: &Value, primary: &str) -> bilibi_agent_api::Result<i64> {
    optional_entity_id(input, primary)?
        .ok_or_else(|| bilibi_agent_api::invalid(primary, "is required"))
}
fn optional_entity_id(input: &Value, primary: &str) -> bilibi_agent_api::Result<Option<i64>> {
    match (positive_id(input, primary)?, positive_id(input, "id")?) {
        (Some(a), Some(b)) if a != b => Err(bilibi_agent_api::invalid(
            "id",
            format!("conflicts with {primary}"),
        )),
        (Some(a), _) | (None, Some(a)) => Ok(Some(a)),
        (None, None) => Ok(None),
    }
}
fn mapping(input: &Value) -> bilibi_agent_api::Result<Mapping> {
    let mapping: Mapping =
        serde_json::from_value(input["mapping"].clone()).map_err(|_| Error::Invalid)?;
    if mapping.fields.len() > MAX_FIELDS {
        return Err(Error::Invalid.into());
    }
    Ok(mapping)
}
/// A JSON object's filters given as text, or `{}` when left out.
fn filter(input: &Value) -> bilibi_agent_api::Result<Value> {
    Ok(match input.get("filter").and_then(Value::as_str) {
        Some(text) => serde_json::from_str(text).map_err(|_| {
            bilibi_agent_api::Error::InvalidInput(
                [(
                    "filter".to_owned(),
                    vec!["is not JSON object text".to_owned()],
                )]
                .into(),
            )
        })?,
        None => json!({}),
    })
}
/// Ticked records' ids, as text.
fn ids(input: &Value) -> bilibi_agent_api::Result<Option<Vec<String>>> {
    let Some(ids) = input.get("ids") else {
        return Ok(None);
    };
    ids.as_array()
        .ok_or(Error::Invalid)?
        .iter()
        .map(|id| crate::import::text_id(id).ok_or(Error::Invalid.into()))
        .collect::<bilibi_agent_api::Result<Vec<_>>>()
        .map(Some)
}
/// With the filters, records left out (unticked after "Select all").
fn except(input: &Value) -> bilibi_agent_api::Result<Vec<String>> {
    let Some(ids) = input.get("except_ids") else {
        return Ok(Vec::new());
    };
    ids.as_array()
        .ok_or(Error::Invalid)?
        .iter()
        .map(|id| crate::import::text_id(id).ok_or(Error::Invalid.into()))
        .collect()
}
fn page(input: &Value) -> (i64, i64) {
    let page = input["page"].as_i64().unwrap_or(1).max(1);
    let size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
    (page, size)
}

enum Read {
    Types,
    Schema,
    List,
    Get,
    Rows,
    Mappings,
    Export,
    Exports,
    UpdateFields,
    Update,
    UpdateRows,
    Updates,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/bulk_data"
    }
    /// An export reads its run and the person's current access in one
    /// snapshot, on the door's transaction.
    fn requires_transaction(&self) -> bool {
        matches!(self, Self::Export | Self::Exports)
    }
    fn isolation(&self) -> tokio_postgres::IsolationLevel {
        tokio_postgres::IsolationLevel::RepeatableRead
    }
    fn call<'a>(
        &'a self,
        operation_client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bulk = bulk()?;
            // The door's own client (#925): the read never takes a connection.
            let client: &tokio_postgres::Client = operation_client.sql_client().await?;
            Ok(match self {
                Self::Types => {
                    let types = bulk.types(client, scope).await?;
                    let (max_bytes, max_rows) = bulk.limits(client).await?;
                    Output::Data(Data::Json(Value::Array(types.iter().map(|info| json!({
                        "key": info.key,
                        "label": info.label,
                        "operation": info.operation,
                        "company_scoped": info.company_scoped,
                        "formats": info.formats,
                        "limits": {"max_bytes":max_bytes,"max_rows":max_rows},
                        "supports_csv": info.supports_csv,
                        "fields": info.fields.iter().map(crate::schema::field_json).collect::<Vec<_>>(),
                        "matches": info.matches,
                        "undo": info.undo,
                    })).collect())))
                }
                Self::Schema => {
                    let record_type = input["record_type"].as_str().ok_or(Error::Invalid)?;
                    Output::Data(Data::Json(bulk.schema(client, scope, record_type).await?))
                }
                Self::List => {
                    let (page, size) = page(input);
                    let offset = (page - 1) * size;
                    let (runs, total) = bulk.runs(client, scope, offset, size).await?;
                    let companies = bulk.run_companies(client, scope, &runs).await?;
                    let entries = runs
                        .iter()
                        .map(|run| {
                            let mut entry = run.json(bulk.label(&run.record_type));
                            entry["company"] = json!(companies.get(&run.id));
                            entry
                        })
                        .collect();
                    Output::Page(Page {
                        entries: Data::Json(Value::Array(entries)),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    })
                }
                Self::Get => {
                    let run = bulk.run(client, scope, entity_id(input, "run_id")?).await?;
                    let mut answer = run.json(bulk.label(&run.record_type));
                    let companies = bulk
                        .run_companies(client, scope, std::slice::from_ref(&run))
                        .await?;
                    answer["company"] = json!(companies.get(&run.id));
                    let at = bulk.run_scope(client, scope, &run).await?;
                    let viewer = at.as_ref().unwrap_or(scope);
                    let (fitting, parents) = match bulk
                        .mappings(client, viewer, &run.record_type, Some(&run.header))
                        .await
                    {
                        Ok(mappings) => (
                            mappings,
                            bulk.parents(client, viewer, &run.record_type).await?,
                        ),
                        Err(Error::Forbidden | Error::NotFound) => Default::default(),
                        Err(error) => return Err(error.into()),
                    };
                    answer["saved_mappings"] = json!(fitting
                        .iter()
                        .map(|saved| json!({"mapping_id": saved.id, "name": saved.name}))
                        .collect::<Vec<_>>());
                    answer["parent_imports"] = json!(parents.iter().map(|(field, runs)| json!({"field": field, "runs": runs.iter().map(|run| json!({"run_id": run.id, "file_name": run.file_name, "finished_at": run.finished_at.map(|at| at.to_string())})).collect::<Vec<_>>()})).collect::<Vec<_>>());
                    Output::Data(Data::Json(answer))
                }
                Self::Rows => {
                    let (page, size) = page(input);
                    let pass = input["pass"]
                        .as_str()
                        .and_then(Pass::parse)
                        .unwrap_or(Pass::Run);
                    let outcome = input["outcome"].as_str().and_then(Outcome::parse);
                    let undo = input["undo"].as_str();
                    let (rows, total) = bulk
                        .rows(
                            client,
                            scope,
                            entity_id(input, "run_id")?,
                            pass,
                            outcome,
                            undo,
                            (page - 1) * size,
                            size,
                        )
                        .await?;
                    Output::Page(Page {
                        entries: Data::Json(json!(rows)),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    })
                }
                Self::Mappings => {
                    let record_type = input["record_type"].as_str().ok_or(Error::Invalid)?;
                    Output::Data(Data::Json(json!(
                        bulk.mappings(client, scope, record_type, None).await?
                    )))
                }
                Self::Export => {
                    let tx = operation_client.transaction().ok_or(Error::Internal)?;
                    let run = bulk
                        .export_in(tx, scope, entity_id(input, "export_id")?)
                        .await?;
                    let mut answer = json!(run);
                    answer["label"] = json!(bulk.label(&run.record_type));
                    if run.downloadable {
                        answer["download"] = json!(format!("/exports/{}/file", run.id));
                    }
                    Output::Data(Data::Json(answer))
                }
                Self::Exports => {
                    let tx = operation_client.transaction().ok_or(Error::Internal)?;
                    Output::Data(Data::Json(json!(bulk.exports_in(tx, scope, 50).await?)))
                }
                Self::UpdateFields => {
                    let record_type = input["record_type"].as_str().ok_or(Error::Invalid)?;
                    let fields = bulk.update_fields(client, scope, record_type).await?;
                    if fields.is_empty() {
                        return Err(Error::Forbidden.into());
                    }
                    Output::Data(Data::Json(json!(fields
                        .iter()
                        .map(|field| json!({"field": field.name, "label": field.label, "kind": field.kind.as_str(), "choices": field.choices}))
                        .collect::<Vec<_>>())))
                }
                Self::Update => {
                    let run = bulk
                        .update(client, scope, entity_id(input, "update_id")?)
                        .await?;
                    let mut answer = json!(run);
                    answer["label"] = json!(bulk.label(&run.record_type));
                    Output::Data(Data::Json(answer))
                }
                Self::UpdateRows => {
                    let (page, size) = page(input);
                    let outcome = input["outcome"].as_str().and_then(Outcome::parse);
                    let (rows, total) = bulk
                        .update_rows(
                            client,
                            scope,
                            entity_id(input, "update_id")?,
                            outcome,
                            (page - 1) * size,
                            size,
                        )
                        .await?;
                    Output::Page(Page {
                        entries: Data::Json(json!(rows)),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    })
                }
                Self::Updates => {
                    Output::Data(Data::Json(json!(bulk.updates(client, scope, 50).await?)))
                }
            })
        })
    }
}

struct ReadExportFile;
impl ReadHandler for ReadExportFile {
    fn owner(&self) -> &'static str {
        "base/bulk_data"
    }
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
            let export_id = entity_id(input, "export_id")?;
            let (file_name, bytes, sha256) = bulk()?
                .export_file_within(db, scope, export_id, INLINE_READ_BYTES)
                .await
                .map_err(|error| match error {
                    ExportFileError::TooLarge {
                        max_bytes,
                        byte_size,
                    } => bilibi_agent_api::file_too_large(max_bytes, byte_size),
                    ExportFileError::Backend(error) => error.into(),
                })?;
            let mut value = inline_file(
                InlineFile {
                    file_name: &file_name,
                    content_type: "text/csv",
                    bytes: &bytes,
                    sha256: Some(&sha256),
                },
                INLINE_READ_BYTES,
            )?;
            value["export_id"] = json!(export_id);
            Ok(value.into())
        })
    }
}

enum Write {
    Preview,
    Start,
    Pause,
    Resume,
    Cancel,
    Undo,
    SaveMapping,
    DeleteMapping,
    Export,
    Update,
    CancelUpdate,
}
impl Write {
    fn action(&self, input: &Value) -> bilibi_agent_api::Result<Action> {
        Ok(match self {
            Self::Preview => Action::Preview {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
                mapping: mapping(input)?,
            },
            Self::Start => Action::Start {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
                mapping: mapping(input)?,
            },
            Self::Pause => Action::Pause {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
            },
            Self::Resume => Action::Resume {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
            },
            Self::Cancel => Action::Cancel {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
            },
            Self::Undo => Action::Undo {
                run: entity_id(input, "run_id")?,
                version: id(input, "version")?,
            },
            Self::SaveMapping => Action::SaveMapping {
                run: positive_id(input, "run_id")?,
                record_type: input["record_type"]
                    .as_str()
                    .ok_or(Error::Invalid)?
                    .to_owned(),
                name: input["name"].as_str().ok_or(Error::Invalid)?.to_owned(),
                mapping: mapping(input)?,
            },
            Self::DeleteMapping => Action::DeleteMapping {
                mapping: id(input, "mapping_id")?,
                version: id(input, "version")?,
            },
            Self::Export => Action::Export {
                record_type: input["record_type"]
                    .as_str()
                    .ok_or(Error::Invalid)?
                    .to_owned(),
                company: match input.get("company_id") {
                    Some(value) if !value.is_null() => {
                        Some(value.as_i64().filter(|id| *id > 0).ok_or(Error::Invalid)?)
                    }
                    _ => None,
                },
                filter: filter(input)?,
                ids: ids(input)?.unwrap_or_default(),
                except: except(input)?,
                columns: serde_json::from_value(input["columns"].clone())
                    .map_err(|_| Error::Invalid)?,
            },
            Self::Update => {
                // Which records is said, never assumed: ticked ids, or the
                // list's filters ({} for every record), not both and not
                // neither, so a forgotten selection does not update every
                // record of the type.
                let (ids, except) = (ids(input)?, except(input)?);
                let given = |key: &str| input.get(key).is_some_and(|value| !value.is_null());
                let refusal = match (&ids, given("filter")) {
                    (Some(_), true) => Some("give ticked ids or the list's filters, not both"),
                    (Some(_), false) if !except.is_empty() => {
                        Some("leave records out of the list's filters, not out of ticked ids")
                    }
                    (None, false) => {
                        Some("give the list's filters ({} for every record) or ticked ids")
                    }
                    _ => None,
                };
                if let Some(message) = refusal {
                    return Err(bilibi_agent_api::Error::InvalidInput(
                        [("filter".to_owned(), vec![message.to_owned()])].into(),
                    ));
                }
                Action::Update {
                    record_type: input["record_type"]
                        .as_str()
                        .ok_or(Error::Invalid)?
                        .to_owned(),
                    field: input["field"].as_str().ok_or(Error::Invalid)?.to_owned(),
                    value: input["value"].as_str().ok_or(Error::Invalid)?.to_owned(),
                    ids,
                    filter: filter(input)?,
                    except,
                }
            }
            Self::CancelUpdate => Action::CancelUpdate {
                update: entity_id(input, "update_id")?,
                version: id(input, "version")?,
            },
        })
    }
}
impl Write {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let action = self.action(input)?;
        let bulk = bulk()?;
        Ok(bulk
            .review(client, scope, &action)
            .await
            .map_err(error)?
            .into())
    }
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/bulk_data"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(match self {
            Self::Preview
            | Self::Start
            | Self::Pause
            | Self::Resume
            | Self::Cancel
            | Self::Undo
            | Self::SaveMapping => {
                bilibi_agent_api::ResultPage::record_input("/imports/{id}", "/run_id")
            }
            Self::DeleteMapping => bilibi_agent_api::ResultPage::fixed("/imports"),
            Self::Export => bilibi_agent_api::ResultPage::record("/exports/{id}", "/id"),
            Self::Update | Self::CancelUpdate => {
                bilibi_agent_api::ResultPage::record("/updates/{id}", "/id")
            }
        })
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
                Some(tx) => self.preview_on(tx, scope, input).await,
                None => {
                    let pooled = client.sql_client().await?;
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
            let action = self.action(input)?;
            Ok(bulk()?
                .apply(tx, scope, &action)
                .await
                .map_err(error)?
                .into())
        })
    }
}

/// Single-call AI fast load (`base.bulk_data.import.load`): stages the private
/// artifact outside the commit transaction via `WriteHandler::prepare` (ADR 38)
/// and starts the background import immediately on commit.
struct LoadWrite;

fn load_request(input: &Value) -> bilibi_agent_api::Result<LoadRequest> {
    let record_type = input["record_type"]
        .as_str()
        .ok_or(Error::Invalid)?
        .to_owned();
    let file_name = input
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dry_run = input
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let duplicates = match input.get("duplicates").and_then(Value::as_str) {
        Some("update") => Policy::Update,
        Some("create") => Policy::Create,
        Some("skip") | None => Policy::Skip,
        Some(_) => return Err(Error::Invalid.into()),
    };
    let source_key = input
        .get("source_key")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let has_tabular = input.get("columns").is_some() || input.get("rows").is_some();
    let has_jsonl = input.get("jsonl").is_some();
    let has_csv = input.get("csv").is_some();
    let count = usize::from(has_tabular) + usize::from(has_jsonl) + usize::from(has_csv);
    if count != 1 {
        return Err(bilibi_agent_api::invalid(
            "rows",
            "provide exactly one payload: columns+rows (Tabular JSON), jsonl, or csv",
        ));
    }
    if !has_csv && input.get("mapping").is_some() {
        return Err(bilibi_agent_api::invalid(
            "mapping",
            "is only supported for CSV",
        ));
    }
    let source = if has_tabular {
        let Some(columns_val) = input.get("columns").and_then(Value::as_array) else {
            return Err(bilibi_agent_api::invalid(
                "columns",
                "is required alongside rows",
            ));
        };
        let Some(rows_val) = input.get("rows").and_then(Value::as_array) else {
            return Err(bilibi_agent_api::invalid(
                "rows",
                "is required alongside columns",
            ));
        };
        let columns: Vec<String> = columns_val
            .iter()
            .map(|c| c.as_str().map(str::to_owned).ok_or(Error::Invalid.into()))
            .collect::<bilibi_agent_api::Result<_>>()?;
        let rows: Vec<Vec<Value>> = rows_val
            .iter()
            .map(|r| r.as_array().cloned().ok_or(Error::Invalid.into()))
            .collect::<bilibi_agent_api::Result<_>>()?;
        LoadSource::Tabular { columns, rows }
    } else if has_jsonl {
        let text = input["jsonl"].as_str().ok_or(Error::Invalid)?.to_owned();
        LoadSource::Jsonl(text)
    } else {
        let text = input["csv"].as_str().ok_or(Error::Invalid)?.to_owned();
        let map = if input.get("mapping").is_some() {
            if input.get("duplicates").is_some() || input.get("source_key").is_some() {
                return Err(bilibi_agent_api::invalid(
                    "mapping",
                    "put duplicates and source_key inside the CSV mapping",
                ));
            }
            Some(mapping(input)?)
        } else {
            None
        };
        LoadSource::Csv { text, mapping: map }
    };
    let company = match input.get("company_id") {
        Some(value) => Some(value.as_i64().ok_or(Error::Invalid)?),
        None => None,
    };
    Ok(LoadRequest {
        company,
        record_type,
        file_name,
        source,
        duplicates,
        source_key,
        dry_run,
    })
}

impl WriteHandler for LoadWrite {
    fn owner(&self) -> &'static str {
        "base/bulk_data"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record("/imports/{id}", "/id"))
    }
    fn prepares(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let request = load_request(input)?;
            let bulk = bulk()?;
            let result = match client.transaction() {
                Some(tx) => bulk.review_load(tx, scope, &request).await,
                None => {
                    let pooled = client.sql_client().await?;
                    bulk.review_load(pooled, scope, &request).await
                }
            };
            Ok(result.map_err(error)?.into())
        })
    }
    fn prepare<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        authority: &'a dyn bilibi_agent_api::plans::PlanAuthority,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let request = load_request(input)?;
            let staged = bulk()?
                .prepare_load(db, scope, &request, authority)
                .await
                .map_err(error)?;
            Ok(Some(staged))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.commit_prepared(tx, scope, input, None)
    }
    fn commit_prepared<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let request = load_request(input)?;
            Ok(bulk()?
                .commit_load(tx, scope, &request, prepared)
                .await
                .map_err(error)?
                .into())
        })
    }
}

fn schema_input() -> Value {
    json!({"type": "object", "required": ["record_type"], "properties": {"record_type": {"type": "string", "maxLength": 200}}})
}
fn schema_output() -> Value {
    json!({"type": "object", "description": "Live materialized schema for an importable record type: JSON schema with restricted fields removed, tenant pick-list codes/labels, active custom fields, supported formats, undo availability and limits."})
}
fn load_schema() -> Value {
    json!({
        "type": "object",
        "required": ["record_type"],
        "properties": {
            "record_type": {"type": "string", "maxLength": 200, "description": "A record type key from base.bulk_data.types."},
            "company_id": {"type": "integer", "minimum": 1, "description": "For a company-scoped record type: the company its records belong to. Defaults to your current desk, else the sole operating company where you hold a desk (or all-desks) and import permission; required when several qualify. Requires a desk (or all-desks) and import permission at that company."},
            "file_name": {"type": "string", "maxLength": 255, "description": "Optional display name for the run, such as companies-2026.jsonl."},
            "columns": {"type": "array", "description": "Tabular JSON (recommended to save tokens): ordered field names matching the schema from base.bulk_data.schema. Send alongside rows.", "items": {"type": "string", "maxLength": 200}},
            "rows": {"type": "array", "description": "Tabular JSON rows: array of value arrays aligned with columns. Cells may hold strings, numbers, booleans, nulls, objects or arrays.", "items": {"type": "array", "items": {}}},
            "jsonl": {"type": "string", "description": "Alternative to columns+rows: newline-delimited JSON objects matching the target schema."},
            "csv": {"type": "string", "description": "Alternative to columns+rows: UTF-8 CSV text with a header row (for flat-compatible types)."},
            "mapping": mapping_schema(),
            "source_key": {"type": "string", "maxLength": 255, "description": "Optional column/field whose value later child imports use to name this run's rows."},
            "duplicates": {"type": "string", "enum": ["skip", "update", "create"], "description": "When the record type supports duplicate matching: skip (default), update, or create."},
            "dry_run": {"type": "boolean", "description": "Set true to check every row without writing. Default false starts the real background import immediately."}
        }
    })
}

fn mapping_schema() -> Value {
    json!({"type": "object", "required": ["fields"], "properties": {
        "fields": {"type": "array", "description": "One entry per field: the column that fills it, or a fixed value. A reference field's column is looked up, or with parent_run names a row of that earlier import by its source key.", "items": {"type": "object", "required": ["field"], "properties": {
            "field": {"type": "string", "maxLength": 100},
            "column": {"type": "string", "maxLength": 255},
            "value": {"type": "string", "maxLength": MAX_FIXED_VALUE_CHARS},
            "parent_run": {"type": "integer", "minimum": 1}
        }}},
        "source_key": {"type": "string", "maxLength": 255, "description": "The column whose value later child imports use to name this run's rows."},
        "duplicates": {"type": "string", "enum": ["skip", "update", "create"], "description": "A row matching one existing record: leave it (skip, the default), change it (update) or create a new one anyway (create). Several matches are always an error."}
    }})
}
fn id_schema() -> Value {
    json!({"type": "integer", "minimum": 1})
}
fn alias_id_schema(primary: &str) -> Value {
    json!({"type": "integer", "minimum": 1, "description": format!("Alias for {primary}.")})
}
fn no_input() -> Value {
    json!({"type": "object", "properties": {}})
}
fn list_schema() -> Value {
    json!({"type": "object", "properties": {"page": {"type": "integer", "minimum": 1, "maximum": 1000000}, "page_size": {"type": "integer", "minimum": 1, "maximum": 100}}})
}
fn get_schema() -> Value {
    json!({"type": "object", "properties": {"run_id": crate::import_run_id_schema(), "id": alias_id_schema("run_id")}})
}
fn rows_schema() -> Value {
    json!({"type": "object", "properties": {
        "run_id": crate::import_run_id_schema(),
        "id": alias_id_schema("run_id"),
        "pass": {"type": "string", "enum": ["preview", "run"]},
        "outcome": {"type": "string", "enum": ["create", "update", "action", "skip", "error"]},
        "undo": {"type": "string", "enum": ["left", "removed", "edited", "error"], "description": "After undo: records left behind, removed, edited or not removable."},
        "page": {"type": "integer", "minimum": 1, "maximum": 1000000},
        "page_size": {"type": "integer", "minimum": 1, "maximum": 100}
    }})
}
fn mappings_schema() -> Value {
    json!({"type": "object", "required": ["record_type"], "properties": {"record_type": {"type": "string", "maxLength": 200}}})
}
fn pass_schema() -> Value {
    json!({"type": "object", "required": ["version", "mapping"], "properties": {"run_id": crate::import_run_id_schema(), "id": alias_id_schema("run_id"), "version": id_schema(), "mapping": mapping_schema()}})
}
fn cancel_schema() -> Value {
    json!({"type": "object", "required": ["version"], "properties": {"run_id": crate::import_run_id_schema(), "id": alias_id_schema("run_id"), "version": id_schema()}})
}
fn save_schema() -> Value {
    json!({"type": "object", "required": ["record_type", "name", "mapping"], "properties": {"record_type": {"type": "string", "maxLength": 200}, "name": {"type": "string", "maxLength": 120}, "mapping": mapping_schema(), "run_id": crate::import_run_id_schema()}})
}
fn delete_schema() -> Value {
    json!({"type": "object", "required": ["mapping_id", "version"], "properties": {"mapping_id": id_schema(), "version": id_schema()}})
}
fn except_schema() -> Value {
    json!({"type": "array", "description": "With filter: ids of records to leave out, as text (those unticked after selecting every match).", "items": {"type": "string", "maxLength": 100}})
}
fn ids_schema() -> Value {
    json!({"type": "array", "description": "Ticked records' ids as text, instead of filter: at least one, each once, and no more than the setting allows.", "items": {"type": "string", "maxLength": 100}})
}
fn update_schema() -> Value {
    json!({"type": "object", "required": ["record_type", "field", "value"], "properties": {
        "record_type": {"type": "string", "maxLength": 200},
        "field": {"type": "string", "maxLength": 100, "description": "A field base.bulk_data.update.fields offers for the record type."},
        "value": {"type": "string", "maxLength": 1000, "description": "The value to set, as text: one of the field's choices, yes or no, a date YYYY-MM-DD, a number or a record's id."},
        "ids": ids_schema(),
        "except_ids": except_schema(),
        "filter": {"type": "string", "maxLength": 4000, "description": "Give this or ids, not both. The record type's list contract filters as JSON object text (without page and page_size); every matching record, less any except_ids, is updated. Send {} to update every record: leaving both out is refused."}
    }})
}
fn update_get_schema() -> Value {
    json!({"type": "object", "properties": {"update_id": id_schema(), "id": alias_id_schema("update_id")}})
}
fn update_cancel_schema() -> Value {
    json!({"type": "object", "required": ["version"], "properties": {"update_id": id_schema(), "id": alias_id_schema("update_id"), "version": id_schema()}})
}
fn update_rows_schema() -> Value {
    json!({"type": "object", "properties": {
        "update_id": id_schema(),
        "id": alias_id_schema("update_id"),
        "outcome": {"type": "string", "enum": ["update", "skip", "error"]},
        "page": {"type": "integer", "minimum": 1, "maximum": 1000000},
        "page_size": {"type": "integer", "minimum": 1, "maximum": 100}
    }})
}
fn update_output() -> Value {
    json!({"type": "object", "description": "A bulk update: record type, field and value, how the records were chosen (selected or filter), the records found, state (resolving, running, completed, cancelled or failed), progress, counts (update, skip, error), why it failed, whether its job stopped, trace ID and version. Another person's update of a field restricted for you reads value null and restricted true. Never the filter's values."})
}
fn export_schema() -> Value {
    json!({"type": "object", "required": ["record_type", "columns"], "properties": {
        "record_type": {"type": "string", "maxLength": 200},
        "company_id": {"type": "integer", "minimum": 1, "description": "For a company-scoped record type: the company its records belong to. Defaults to your current desk, else the sole operating company where you hold a desk (or all-desks) and export permission; required when several qualify. Requires a desk (or all-desks) and export permission at that company."},
        "ids": ids_schema(),
        "except_ids": except_schema(),
        "filter": {"type": "string", "maxLength": 4000, "description": "The record type's list contract filters as JSON object text (that contract's input without page and page_size), as the list shows them, such as {\"search\":\"tan\",\"kind\":\"human\"}. Omit for every record, or with ids."},
        "columns": {"type": "array", "description": "Grid column specs in the order the list shows them (1 to 64), such as name, email or work.company.name:list.", "items": {"type": "string", "maxLength": 200}}
    }})
}
fn export_get_schema() -> Value {
    json!({"type": "object", "properties": {"export_id": id_schema(), "id": alias_id_schema("export_id")}})
}
fn export_output() -> Value {
    json!({"type": "object", "description": "An export: record type, filter, how many ticked records it takes (selected), columns, state (running, completed or failed), the rows it holds, the reason it failed, the browser download path once completed (use base.bulk_data.export.read to read the CSV inline), and its version. Never the file's data."})
}
fn export_read_output() -> Value {
    inline_file_output("One of your ready bulk-data CSV exports, with export_id.")
}
fn run_output() -> Value {
    json!({"type": "object", "description": "An import run: file name, record type, columns, rows, state (draft, previewing, previewed, running, completed, cancelled or stopped), erased (true once a person's erasure removed its file and its rows' source keys and messages), progress, mapping, the dry run's and the real run's counts (create, update, action, skip, error), trace ID and version. Never the file's data."})
}
fn list_output() -> Value {
    json!({"type": "array", "description": "Import runs or row results."})
}

const GUIDE: &str = "# Importing records (AI Connect & CSV)\n\nAny create contract you hold permission for is importable through `base/bulk_data`.\n\n## Key rules\n\n- **Company desks:** Tenant-wide imports (such as companies and contacts) work without a company desk. Company-scoped imports and exports require a desk (or all-desks) and role permission in the target company; pass `company_id` or omit it to use your current desk (or sole eligible company).\n- **No review card needed:** Bulk imports do not use `review_entries`. Check the rows with the person in chat (or run with `dry_run: true` first), then `plan` and `commit` `base.bulk_data.import.load` directly.\n- **Linking contacts and trading partners:** Import companies first, then assign customer, vendor or prospect relationships (`core.company.relationship.assign`) to imported trading partners so they are excluded from staff Invite workplaces. Then import contacts (`core/person.contacts`) with a `company` column holding each company's exact registration number or name — Bilibi creates the affiliation link automatically. For other parent/child sheets, set `source_key` on the parent run and `parent_run` in the child mapping.\n- **Duplicates:** Set `duplicates` to `skip` (default, leaves matched records alone), `update` (updates matched records), or `create` (creates new records anyway). Skip and Update reject rows with multiple matches. Create bypasses matching. Companies match on registration number, then exact name. Contacts match on email or phone: under `skip` (and whenever two different names share an email in the same file, under `skip` or `update`), an email collision with a different person is reported as a row error rather than silently skipped; under `update`, an existing contact matched by email is updated (including renaming it).\n- **Empty cells & IDs:** Empty (`null`) cells in Tabular JSON and JSONL are treated like absent optional fields (same as blank CSV cells, so `null` on update keeps the existing value). Run, export and bulk-update operations accept `id` as an alias for `run_id`, `export_id` or `update_id`.\n\n## Fast AI load (recommended)\n\n1. Call `base.bulk_data.types` to see importable record types, formats, duplicate matching and undo support.\n2. Call `base.bulk_data.schema` with `record_type` to get the live schema (restricted fields removed, tenant pick-list codes, active custom fields and limits).\n3. Plan and commit `base.bulk_data.import.load` with **Tabular JSON** (`columns` + `rows`, saves ~45–60% tokens), `jsonl`, or `csv`. Default `dry_run: false` stages the file and starts the background import immediately; set `dry_run: true` to check first. Above the 1 MiB plan cap, POST raw CSV or JSONL to `/api/v1/bulk-data/uploads`.\n4. Follow progress with `base.bulk_data.import.get` and `base.bulk_data.import.rows` (or share `/imports/{id}`). Control runs with `.pause`, `.resume`, `.cancel`, or `.undo` (when `undo` is true).\n\n## Mapping a browser-uploaded CSV\n\nBrowser uploads on `/imports/new` open in `draft`. Read `base.bulk_data.import.get`, map columns (`base.bulk_data.import.preview` for a dry run, `base.bulk_data.import.start` to run), or reuse shared mappings (`base.bulk_data.mapping.list` / `.save`). Only the uploader can check or remap a file. Failed rows download from `/imports/{id}/failed-rows` (`?pass=preview` for dry runs).\n\n# Exporting a list to CSV\n\nPlan `base.bulk_data.export.start` with `record_type`, `filter` (JSON object text) or `ids`, and `columns`. Poll `base.bulk_data.export.get` until `completed`; read inline with `base.bulk_data.export.read` (up to 4 MiB) or download `/exports/{id}/file`.\n\n# Updating many records at once\n\n`base.bulk_data.update.fields` lists bulk-updatable fields. Plan `base.bulk_data.update.start` with `record_type`, `field`, `value`, and either `ids` or `filter` (with optional `except_ids`). Follow with `.get` and `.rows`; stop with `.cancel`.";

const LOAD_CHANNELS: Channels = Channels::Only {
    channels: &[Channel::Web, Channel::Api, Channel::Mcp],
    reason: "Loading import data stages a private file before the transaction; queued jobs cannot load imports.",
};

macro_rules! provenance {
    () => {
        crate::provenance!()
    };
}
inventory::submit! { Contribution::new(DEFINITIONS, "base/bulk_data.agent", provenance!(), &Definitions {
    operations: &[
        Operation { key: "base.bulk_data.types", title: "List importable record types", summary: "All record types you may import (explicit and auto-discovered create contracts), with their supported formats, fields, duplicate matching and undo support.", keywords: &["import", "csv", "jsonl", "tabular", "upload", "fields", "columns", "schema"], capability: VIEW, input: no_input, output: list_output, handler: Handler::Read(&Read::Types), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.schema", title: "Read an import target's live schema", summary: "Live materialized schema for one importable record type: JSON Schema with restricted fields removed, tenant pick-list codes/labels, active custom fields, formats, undo support and limits.", keywords: &["import", "schema", "picklist", "custom fields", "template", "csv", "jsonl", "tabular"], capability: VIEW, input: schema_input, output: schema_output, handler: Handler::Read(&Read::Schema), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.load", title: "Load and import records", summary: "Upload Tabular JSON (columns+rows, recommended to cut tokens), JSONL or CSV for any permitted record type and start the background import immediately (or dry_run first).", keywords: &["import", "load", "upload", "tabular", "jsonl", "csv", "bulk", "import a spreadsheet", "load an Excel file", "upload a list"], capability: CREATE, input: load_schema, output: run_output, handler: Handler::SafeWrite(&LoadWrite), channels: LOAD_CHANNELS, step_up: &[] },
        Operation { key: "base.bulk_data.import.list", title: "List imports", summary: "Import runs visible to you (tenant-wide and in your desks), newest first, with state, progress and counts.", keywords: &["import", "csv", "jsonl", "runs"], capability: VIEW, input: list_schema, output: list_output, handler: Handler::Read(&Read::List), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.get", title: "Read an import", summary: "One visible import run: its format, columns, mapping, state, progress, counts, version, fitting saved mappings and parent imports.", keywords: &["import", "csv", "jsonl", "mapping", "progress"], capability: VIEW, input: get_schema, output: run_output, handler: Handler::Read(&Read::Get), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.rows", title: "Read an import's row results", summary: "What each row of a dry run (pass preview) or the real run did or would do: create, update, action, skip or error, with the owner message, record id, safe result links and source key.", keywords: &["import", "errors", "results"], capability: VIEW, input: rows_schema, output: list_output, handler: Handler::Read(&Read::Rows), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.mapping.list", title: "List saved import mappings", summary: "Mappings saved for a record type in the tenant: which column fills each field, fixed values and the duplicate rule.", keywords: &["import", "mapping", "template"], capability: VIEW, input: mappings_schema, output: list_output, handler: Handler::Read(&Read::Mappings), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.preview", title: "Check an import", summary: "Map a run's columns and check every row against the record type's own rules in the background, writing nothing. Replaces an earlier check's results.", keywords: &["import", "dry run", "validate"], capability: CREATE, input: pass_schema, output: run_output, handler: Handler::SafeWrite(&Write::Preview), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.start", title: "Run an import", summary: "Map a run's columns and import its rows in the background, each through the record type's own write contract as you.", keywords: &["import", "csv", "load"], capability: CREATE, input: pass_schema, output: run_output, handler: Handler::SafeWrite(&Write::Start), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.pause", title: "Pause an import", summary: "Pause a working check or import after its current row. Rows already written stay, and Continue resumes from the next row.", keywords: &["import", "pause", "stop"], capability: CREATE, input: cancel_schema, output: run_output, handler: Handler::SafeWrite(&Write::Pause), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.resume", title: "Continue an import", summary: "Continue a paused or stopped check or import from its next unrecorded row without writing any row twice.", keywords: &["import", "continue", "resume"], capability: CREATE, input: cancel_schema, output: run_output, handler: Handler::SafeWrite(&Write::Resume), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.cancel", title: "Cancel an import", summary: "Permanently stop a check or import that is working or paused. Rows already written stay and can be undone when supported.", keywords: &["import", "cancel", "stop"], capability: CREATE, input: cancel_schema, output: run_output, handler: Handler::SafeWrite(&Write::Cancel), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.import.undo", title: "Undo an import", summary: "Within the configured period, remove records this finished import created and nobody changed. Changed or otherwise protected records stay and are listed.", keywords: &["import", "undo", "remove", "rollback"], capability: CREATE, input: cancel_schema, output: run_output, handler: Handler::SafeWrite(&Write::Undo), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.mapping.save", title: "Save an import mapping", summary: "Save a mapping by name for a record type, shared in the tenant and offered when a file's header has its columns. Saving a name again replaces it.", keywords: &["import", "mapping", "template"], capability: CREATE, input: save_schema, output: list_output, handler: Handler::SafeWrite(&Write::SaveMapping), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.export.get", title: "Read an export", summary: "One of your CSV exports: what it reads, its state, the rows it holds or why it failed, and the download path once ready.", keywords: &["export", "csv", "download"], capability: EXPORT_VIEW, input: export_get_schema, output: export_output, handler: Handler::Read(&Read::Export), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.export.read", title: "Read a prepared CSV export", summary: "Read one of your ready bulk-data CSV exports inline (UTF-8 text, up to 4 MiB). Needs admin.export.view and the same live access the export was built with.", keywords: &["export", "csv", "download", "read"], capability: EXPORT_VIEW, input: export_get_schema, output: export_read_output, handler: Handler::Read(&ReadExportFile), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.export.start", title: "Export a list to CSV", summary: "Take a list's filtered records, with the columns it shows, out to a CSV file in the background, read as you: a field restricted for you is blank. Needs the record type's export capability.", keywords: &["export", "csv", "download", "list", "export to Excel", "download a spreadsheet", "save a list as a file"], capability: EXPORT_VIEW, input: export_schema, output: export_output, handler: Handler::SafeWrite(&Write::Export), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.export.list", title: "List your exports", summary: "Your newest CSV exports, with their state.", keywords: &["export", "csv"], capability: EXPORT_VIEW, input: no_input, output: list_output, handler: Handler::Read(&Read::Exports), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.fields", title: "Fields you may set in bulk", summary: "The fields of a record type you may set on many records at once, with their choices.", keywords: &["bulk", "update", "mass edit", "reassign"], capability: UPDATE_VIEW, input: mappings_schema, output: list_output, handler: Handler::Read(&Read::UpdateFields), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.get", title: "Read a bulk update", summary: "One bulk update of the tenant, whoever started it: what it sets, its state, progress and counts.", keywords: &["bulk", "update"], capability: UPDATE_VIEW, input: update_get_schema, output: update_output, handler: Handler::Read(&Read::Update), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.rows", title: "Read a bulk update's results", summary: "What happened to each record of a bulk update: updated, already set, or why not.", keywords: &["bulk", "update", "results"], capability: UPDATE_VIEW, input: update_rows_schema, output: list_output, handler: Handler::Read(&Read::UpdateRows), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.list", title: "List bulk updates", summary: "The newest bulk updates of the tenant, whoever started them, with their state and counts.", keywords: &["bulk", "update"], capability: UPDATE_VIEW, input: no_input, output: list_output, handler: Handler::Read(&Read::Updates), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.start", title: "Update many records at once", summary: "Set one field on ticked records, or on every record a list's filters match, in the background, each through the record type's own update contract as you. Records changed since it started are reported, not overwritten. Needs the record type's bulk-update capability.", keywords: &["bulk", "update", "mass edit", "reassign", "owner", "change many records", "edit in bulk"], capability: UPDATE_VIEW, input: update_schema, output: update_output, handler: Handler::SafeWrite(&Write::Update), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.update.cancel", title: "Stop a bulk update", summary: "Stop a bulk update that is working. Records already updated stay and are listed.", keywords: &["bulk", "update", "cancel", "stop"], capability: UPDATE_VIEW, input: update_cancel_schema, output: update_output, handler: Handler::SafeWrite(&Write::CancelUpdate), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.bulk_data.mapping.delete", title: "Delete a saved import mapping", summary: "Delete a mapping saved for a record type in the tenant.", keywords: &["import", "mapping"], capability: CREATE, input: delete_schema, output: list_output, handler: Handler::SafeWrite(&Write::DeleteMapping), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "base.bulk_data", title: "Importing, exporting and updating records in bulk", summary: "Mapping an uploaded file, the dry run, the real run, duplicates, parent and child imports, saved mappings, CSV exports of a list and bulk updates.", keywords: &["import", "csv", "bulk", "export", "update"], capability: VIEW, body: GUIDE }],
}) }
