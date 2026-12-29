//! The import job: one pass over a run's file as the person who queued it.
//! Each row becomes the record type's create (or, for a match, update)
//! contract input; the dry run asks the owner's preview and writes nothing,
//! the real run commits each row in its own short transaction
//! (`Execution::begin`, so the lease, person and trace hold) with the row's
//! result beside it. A pass works in bounded slices: when its time is up it
//! queues its own continuation from the next unrecorded row, so it fits the
//! Queue's attempt timeout, and a retried attempt never records a row twice.
use crate::stats::Written;
use crate::{
    csv, files::FILES, mapping::convert, record::Registered, store, structured, BulkData, Field,
    Format, Mapping, Outcome, Pass, Policy, Run, RunState, WORKER,
};
use bilibi_agent_api::{Error as ContractError, ReservedValues};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_notifications::Notice;
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome as JobOutcome};
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) const SERVICE: &str = "base/bulk_data.import-job";
/// How long one attempt works before it queues its continuation.
const SLICE: Duration = Duration::from_secs(120);
/// Dry-run results recorded per transaction.
const BATCH: usize = 50;
/// Live UI wake throttle during real runs: fast progress without flooding sockets.
const WAKE_EVERY: usize = 5;
const WAKE_INTERVAL: Duration = Duration::from_millis(250);

pub(crate) struct ImportJob(pub Arc<BulkData>);

impl Handler for ImportJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let (Some(run), Some(pass)) = (
                args["run"].as_i64(),
                args["pass"].as_str().and_then(Pass::parse),
            ) else {
                return JobOutcome::Cancel("worker_args_refused");
            };
            match self.0.work(db, execution, run, pass).await {
                Ok(()) => JobOutcome::Completed,
                Err(Error::Unauthorized | Error::Forbidden) => JobOutcome::Cancel("actor_refused"),
                Err(Error::NotFound) => JobOutcome::Cancel("run_missing"),
                Err(Error::Conflict) => JobOutcome::Retry("lease_lost"),
                Err(_) => JobOutcome::Retry("import_unavailable"),
            }
        })
    }
}

/// Queue's argument check: a run id and a pass, nothing else.
pub(crate) fn arguments(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    let valid = object.len() == 2
        && object
            .get("run")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
        && object
            .get("pass")
            .and_then(Value::as_str)
            .and_then(Pass::parse)
            .is_some();
    if valid {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}

/// What one row will do.
enum Planned {
    Write {
        contract: &'static str,
        input: Value,
        outcome: Outcome,
        /// The record the write is known to touch, for an update.
        record: Option<String>,
        /// A note beside the owner's result, such as columns it did not take.
        notice: Option<String>,
    },
    Skip {
        id: String,
        unapplied: Option<String>,
    },
    Conflict {
        message: String,
        in_file: bool,
    },
    Refused(String),
}

type Answer = (
    Outcome,
    Option<String>,
    Option<i64>,
    Option<String>,
    Vec<crate::ResultLink>,
);

/// One row's recorded result.
struct Recorded {
    row: i32,
    outcome: Outcome,
    record: Option<String>,
    version: Option<i64>,
    key: Option<String>,
    message: Option<String>,
    links: Vec<crate::ResultLink>,
    data: Option<Value>,
    reservations: ReservedValues,
}

const UNSUPPORTED_TEXT: &str = "The row contains text with an unsupported NUL character.";

const MAX_PREVIEW_FIELDS: usize = 8;
const MAX_PREVIEW_VALUE_CHARS: usize = 120;

fn insert_path(target: &mut Map<String, Value>, path: &str, value: Value) {
    let Some((head, tail)) = path.split_once('.') else {
        target.insert(path.to_owned(), value);
        return;
    };
    let child = target
        .entry(head.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !child.is_object() {
        *child = Value::Object(Map::new());
    }
    if let Value::Object(map) = child {
        insert_path(map, tail, value);
    }
}

fn push_snapshot(out: &mut Map<String, Value>, prefix: &str, input: &Map<String, Value>) {
    for (key, value) in input {
        if out.len() >= MAX_PREVIEW_FIELDS {
            break;
        }
        let full = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let display = match value {
            Value::Null => continue,
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.chars().count() > MAX_PREVIEW_VALUE_CHARS {
                    let mut truncated: String =
                        trimmed.chars().take(MAX_PREVIEW_VALUE_CHARS - 1).collect();
                    truncated.push('…');
                    Value::String(truncated)
                } else {
                    Value::String(trimmed.to_owned())
                }
            }
            Value::Bool(b) => Value::String(if *b { "Yes" } else { "No" }.into()),
            Value::Number(n) => Value::String(n.to_string()),
            Value::Array(items) => {
                if items.is_empty() {
                    continue;
                }
                Value::String(format!(
                    "{} {}",
                    items.len(),
                    if items.len() == 1 { "item" } else { "items" }
                ))
            }
            Value::Object(obj) => {
                if !obj.is_empty() {
                    push_snapshot(out, &full, obj);
                }
                continue;
            }
        };
        out.insert(full, display);
    }
}

/// Compact non-restricted field snapshot saved beside each row result so
/// people can inspect live imported values directly on `/imports/{id}`.
fn row_snapshot(input: &Map<String, Value>) -> Option<Value> {
    let mut out = Map::new();
    push_snapshot(&mut out, "", input);
    (!out.is_empty()).then_some(Value::Object(out))
}

/// One pass's working state.
struct Work<'a> {
    bulk: &'a BulkData,
    execution: &'a Execution,
    scope: Scope,
    registered: &'a Registered,
    mapping: Mapping,
    header: Vec<String>,
    offered: Vec<Field>,
    restricted: HashSet<String>,
    run: i64,
    pass: Pass,
    found: HashMap<(String, String), std::result::Result<String, String>>,
    /// Record IDs created earlier in this real run, to distinguish in-file collisions.
    created_in_run: HashSet<String>,
    /// Rows the real pass has written in this slice, per table.
    written: Written,
    last_wake: Option<Instant>,
    since_wake: usize,
}

enum SourceRows {
    Csv(Vec<Vec<String>>),
    Jsonl(Vec<Map<String, Value>>),
}
impl SourceRows {
    fn len(&self) -> usize {
        match self {
            Self::Csv(rows) => rows.len(),
            Self::Jsonl(rows) => rows.len(),
        }
    }
}

/// A refusal one row can carry, in words; `None` when the cause is the
/// system (the database), so the attempt stops and is retried.
pub(crate) fn refusal(error: &ContractError, offered: &[Field]) -> Option<String> {
    Some(match error {
        ContractError::InvalidInput(fields) => fields
            .iter()
            .map(|(path, messages)| {
                let name = path.rsplit('.').next().unwrap_or(path);
                let label = offered
                    .iter()
                    .find(|field| field.name == *path)
                    .or_else(|| {
                        offered
                            .iter()
                            .find(|field| field.name.rsplit('.').next() == Some(name))
                    })
                    .map_or(path.as_str(), |field| field.label.as_str());
                format!("{label}: {}", messages.join(", "))
            })
            .collect::<Vec<_>>()
            .join("; "),
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            bilibi_ui::forbidden("make this change")
        }
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
            "A record it names was not found.".into()
        }
        ContractError::Backend(Error::Conflict | Error::Stale { .. }) => {
            "The record changed after it was matched, so it was not overwritten.".into()
        }
        ContractError::Backend(Error::Refused(message)) => message.clone(),
        ContractError::Backend(Error::Invalid) => "The record was refused.".into(),
        ContractError::Backend(Error::StepUpRequired { .. }) => {
            "This change needs a confirmation code, which an import cannot give.".into()
        }
        ContractError::UnknownOperation
        | ContractError::WritesNotEnabled
        | ContractError::ChannelNotAllowed => {
            "This record type can no longer be imported this way.".into()
        }
        _ => return None,
    })
}

pub(crate) fn bounded(text: String) -> String {
    if text.len() <= 2000 {
        return text;
    }
    let mut end = 1996;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

impl Work<'_> {
    fn cell<'c>(&self, cells: &'c [String], column: &str) -> &'c str {
        let text = self
            .header
            .iter()
            .position(|name| name == column)
            .and_then(|index| cells.get(index))
            .map_or("", String::as_str);
        csv::unguard(text)
    }

    /// The row as the create contract's input, or why it cannot be, along with a
    /// non-restricted display snapshot of its mapped fields.
    async fn plan(
        &mut self,
        client: &mut tokio_postgres::Client,
        cells: &[String],
    ) -> Result<(Planned, Option<Value>)> {
        let mut input = Map::new();
        let mut problems = Vec::new();
        for entry in self.mapping.fields.clone() {
            let Some(field) = self
                .offered
                .iter()
                .find(|field| field.name == entry.field)
                .cloned()
            else {
                problems.push(format!(
                    "{}: is no longer available for import",
                    entry.field
                ));
                continue;
            };
            let text = match (&entry.column, &entry.value) {
                (Some(column), _) => self.cell(cells, column).to_owned(),
                (None, Some(value)) => value.clone(),
                (None, None) => continue,
            };
            if text.contains('\0') {
                return Ok((Planned::Refused(UNSUPPORTED_TEXT.into()), None));
            }
            let value = match (field.reference, entry.parent_run, &entry.column) {
                (Some(_), Some(parent), Some(_)) => {
                    self.parent(client, &field, parent, &text).await?
                }
                (Some(reference), None, Some(_)) if reference.lookup.is_some() => {
                    self.lookup(client, &field, &text).await?
                }
                _ => convert(&field, &text),
            };
            match value {
                Ok(Some(value)) => {
                    insert_path(&mut input, &field.name, value);
                }
                Ok(None) => {}
                Err(message) => problems.push(format!("{}: {message}", field.label)),
            }
        }
        if !structured::postgres_safe(&Value::Object(input.clone())) {
            return Ok((Planned::Refused(UNSUPPORTED_TEXT.into()), None));
        }
        let snapshot = row_snapshot(&input);
        if !problems.is_empty() {
            return Ok((Planned::Refused(problems.join("; ")), snapshot));
        }
        Ok((self.plan_input(client, input, false).await?, snapshot))
    }

    /// Plans one structured JSON row directly against the create contract's
    /// schema, enforcing restricted fields and optional duplicate matching.
    async fn plan_json(
        &mut self,
        client: &mut tokio_postgres::Client,
        row: &Map<String, Value>,
    ) -> Result<(Planned, Option<Value>)> {
        if row
            .iter()
            .any(|(field, value)| field.contains('\0') || !structured::postgres_safe(value))
        {
            return Ok((Planned::Refused(UNSUPPORTED_TEXT.into()), None));
        }
        let mut input = row.clone();
        if let Some(key_col) = self.mapping.source_key.as_deref() {
            let in_schema = self
                .registered
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|props| props.contains_key(key_col));
            if !in_schema
                && !key_col.starts_with("cf_")
                && !self
                    .registered
                    .field_restricted(key_col, None, &self.restricted)
            {
                input.remove(key_col);
            }
        }
        let mut problems = Vec::new();
        let mut visible = Map::new();
        for (key, value) in &input {
            if self
                .registered
                .value_restricted(key, value, &self.restricted)
            {
                problems.push("The row includes a field you cannot import.".to_owned());
            } else if self.offered.iter().any(|field| {
                field.name == *key
                    || field
                        .name
                        .strip_prefix(key.as_str())
                        .is_some_and(|rest| rest.starts_with('.'))
            }) {
                visible.insert(key.clone(), value.clone());
            } else if !self.registered.input_schema["properties"]
                .as_object()
                .is_some_and(|properties| properties.contains_key(key))
            {
                problems.push("The row includes an unknown import field.".to_owned());
            }
        }
        let snapshot = row_snapshot(&visible);
        if !problems.is_empty() {
            return Ok((Planned::Refused(problems.join("; ")), snapshot));
        }
        // Empty (`null`) cells in structured rows act like blank CSV cells:
        // omitted so optional fields default cleanly and updates keep existing values.
        input.retain(|_, value| !value.is_null());
        Ok((self.plan_input(client, input, true).await?, snapshot))
    }

    /// Finalizes a prepared create input (custom fields + optional duplicate policy).
    async fn plan_input(
        &mut self,
        client: &mut tokio_postgres::Client,
        mut input: Map<String, Value>,
        structured: bool,
    ) -> Result<Planned> {
        let import = self.registered.import()?;
        let custom = self
            .registered
            .custom
            .map(|_| crate::custom::take(&mut input));
        let defaults: Vec<(String, Value)> = self
            .offered
            .iter()
            .filter_map(|field| Some((field.name.clone(), field.default.clone()?)))
            .collect();
        let create_input = |mut input: Map<String, Value>| {
            for (name, default) in &defaults {
                input.entry(name.clone()).or_insert_with(|| default.clone());
            }
            if let (Some(binding), Some(custom)) = (self.registered.custom, &custom) {
                if !custom.is_empty() {
                    input.insert(binding.create_field.into(), json!(custom));
                }
            }
            Value::Object(input)
        };
        let create = |input| Planned::Write {
            contract: import.create,
            input: create_input(input),
            outcome: Outcome::Create,
            record: None,
            notice: None,
        };
        if structured && import.duplicates.is_some() && self.mapping.duplicates != Policy::Create {
            if let Err(error) = self
                .bulk
                .jobs
                .validate(import.create, &create_input(input.clone()))
            {
                return Ok(Planned::Refused(
                    refusal(&error, &self.offered).ok_or(Error::Internal)?,
                ));
            }
        }
        let Some(duplicates) = import.duplicates else {
            return Ok(create(input));
        };
        if self.mapping.duplicates == Policy::Create {
            return Ok(create(input));
        }
        let mut query: Map<String, Value> = duplicates
            .fields
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), input.get(*name)?.clone())))
            .collect();
        if query.is_empty() {
            return Ok(create(input));
        }
        if self.registered.limited.get(duplicates.read) == Some(&true) {
            query.insert("limit".into(), json!(2));
        }
        let answer = match self
            .bulk
            .jobs
            .read_on(
                client,
                self.execution,
                duplicates.read,
                &Value::Object(query),
            )
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                return match refusal(&error, &self.offered) {
                    Some(message) => Ok(Planned::Refused(format!(
                        "Could not look for duplicates: {message}"
                    ))),
                    None => Err(error_of(error)),
                }
            }
        };
        let candidates = answer["result"].as_array().cloned().unwrap_or_default();
        let id_key = self.registered.id_property();
        match candidates.as_slice() {
            [] => Ok(create(input)),
            [candidate] => {
                if structured {
                    if let Err(error) = self
                        .bulk
                        .jobs
                        .validate_supplied_fields(
                            client,
                            self.execution,
                            import.create,
                            &create_input(input.clone()),
                        )
                        .await
                    {
                        return match refusal(&error, &self.offered) {
                            Some(message) => Ok(Planned::Refused(message)),
                            None => Err(error_of(error)),
                        };
                    }
                }
                let id = text_id(&candidate[id_key]).ok_or(Error::Internal)?;
                let in_file = self.created_in_run.contains(&id);
                if self.mapping.duplicates == Policy::Skip || in_file {
                    if let Some(conflict) = self
                        .registered
                        .duplicate_conflict
                        .and_then(|guard| (guard.check)(&input, candidate))
                    {
                        return Ok(Planned::Conflict {
                            message: conflict,
                            in_file,
                        });
                    }
                }
                if self.mapping.duplicates == Policy::Skip {
                    let labels: Vec<&str> = self
                        .offered
                        .iter()
                        .filter(|field| {
                            self.registered.update_beside.contains(&field.name)
                                && input.get(&field.name).is_some_and(|value| {
                                    !value.is_null() && value.as_str() != Some("")
                                })
                        })
                        .map(|field| field.label.as_str())
                        .collect();
                    let unapplied = (!labels.is_empty()).then(|| {
                        format!(
                            " {} was not applied because the row was skipped.",
                            labels.join(", ")
                        )
                    });
                    return Ok(Planned::Skip { id, unapplied });
                }
                let mut fields = Map::new();
                for name in &self.registered.update_fields {
                    if self.registered.custom.is_some_and(|binding| {
                        binding.update_field.rsplit('.').next() == Some(name.as_str())
                    }) {
                        continue;
                    }
                    let value = input.get(name).cloned().or_else(|| {
                        candidate
                            .get(name)
                            .filter(|value| !value.is_null() && value.get("restricted").is_none())
                            .cloned()
                    });
                    if let Some(value) = value {
                        fields.insert(name.clone(), value);
                    }
                }
                let mut update = Map::new();
                for name in &self.registered.update_beside {
                    if let Some(value) = input.get(name) {
                        update.insert(name.clone(), value.clone());
                    }
                }
                update.insert(duplicates.update_id.into(), candidate[id_key].clone());
                update.insert(
                    duplicates.update_version.into(),
                    candidate["version"].clone(),
                );
                if duplicates.update_fields.is_empty() {
                    update.extend(fields);
                } else {
                    update.insert(duplicates.update_fields.into(), Value::Object(fields));
                }
                if let (Some(binding), Some(custom)) = (self.registered.custom, custom) {
                    if !custom.is_empty() {
                        match binding.update_field.split_once('.') {
                            Some((holder, name)) => {
                                update.entry(holder).or_insert_with(|| json!({}))[name] =
                                    json!(custom)
                            }
                            None => {
                                update.insert(binding.update_field.into(), json!(custom));
                            }
                        }
                    }
                }
                let mut unapplied: Vec<&str> = Vec::new();
                for field in &self.offered {
                    if self.registered.update_fields.contains(&field.name)
                        || self.registered.update_beside.contains(&field.name)
                        || self.registered.custom.is_some_and(|binding| {
                            binding.update_field.rsplit('.').next() == Some(field.name.as_str())
                        })
                    {
                        continue;
                    }
                    if input
                        .get(&field.name)
                        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
                    {
                        unapplied.push(&field.label);
                    }
                }
                let notice = (!unapplied.is_empty())
                    .then(|| format!("Not applied by this update: {}.", unapplied.join(", ")));
                Ok(Planned::Write {
                    contract: duplicates.update,
                    input: Value::Object(update),
                    outcome: Outcome::Update,
                    record: Some(id),
                    notice,
                })
            }
            _ => {
                let keys: Vec<_> = duplicates
                    .fields
                    .iter()
                    .copied()
                    .filter(|key| input.get(*key).is_some_and(|v| !v.is_null() && v != ""))
                    .collect();
                Ok(Planned::Refused(format!(
                    "Several records match this row. Correct {} in the file.",
                    crate::mapping::match_labels(&self.offered, &keys)
                )))
            }
        }
    }

    /// A row of the parent import, by its source key.
    async fn parent(
        &mut self,
        client: &tokio_postgres::Client,
        field: &Field,
        parent: i64,
        text: &str,
    ) -> Result<std::result::Result<Option<Value>, String>> {
        let key = text.trim();
        if key.is_empty() {
            return Ok(Ok(None));
        }
        let parent_type = field
            .reference
            .and_then(|reference| reference.parent)
            .ok_or(Error::Internal)?;
        let types = self.bulk.parent_types(parent_type);
        let desk = self.scope.current_company().map(|company| company.get());
        let rows = client
            .query(
                &format!("SELECT r.record_id FROM base_bulk_data_rows r JOIN base_bulk_data_runs p ON p.tenant_id=r.tenant_id AND p.id=r.run_id WHERE {} AND p.id=$5 AND r.pass='run' AND r.source_key=$6 AND r.record_id IS NOT NULL LIMIT 2", store::ELIGIBLE_PARENT),
                &[&self.scope.tenant(), &types.shared, &types.company_bound, &desk, &parent, &key],
            )
            .await?;
        Ok(match rows.as_slice() {
            [] => Err(format!("no row of import {parent} has the key \"{key}\"")),
            [row] => id_value(field, row.get(0)),
            _ => Err(format!(
                "the key \"{key}\" names more than one row of import {parent}"
            )),
        })
    }

    /// The one record a lookup read finds for the cell's value.
    async fn lookup(
        &mut self,
        client: &mut tokio_postgres::Client,
        field: &Field,
        text: &str,
    ) -> Result<std::result::Result<Option<Value>, String>> {
        let value = text.trim().to_owned();
        if value.is_empty() {
            return Ok(Ok(None));
        }
        let Some(lookup) = field
            .reference
            .and_then(|reference| reference.lookup.as_ref())
        else {
            return Ok(Err("cannot be looked up".into()));
        };
        let cache = (field.name.clone(), value.clone());
        if let Some(found) = self.found.get(&cache) {
            return Ok(found
                .clone()
                .map(|id| id_value(field, id))
                .and_then(|id| id));
        }
        let mut query = Map::new();
        query.insert(lookup.by.into(), Value::String(value.clone()));
        if self.registered.limited.get(lookup.read) == Some(&true) {
            query.insert("limit".into(), json!(2));
        }
        let found = match self
            .bulk
            .jobs
            .read_on(client, self.execution, lookup.read, &Value::Object(query))
            .await
        {
            Ok(answer) => match answer["result"].as_array().map(Vec::as_slice) {
                Some([record]) => text_id(&record["id"])
                    .ok_or_else(|| format!("no {} matches \"{value}\"", lookup.noun)),
                Some([]) | None => Err(format!("no {} matches \"{value}\"", lookup.noun)),
                Some(_) => Err(format!("\"{value}\" matches more than one {}", lookup.noun)),
            },
            Err(error) => match refusal(&error, &self.offered) {
                Some(message) => Err(format!("could not look up \"{value}\": {message}")),
                None => return Err(error_of(error)),
            },
        };
        self.found.insert(cache, found.clone());
        Ok(found.and_then(|id| id_value(field, id)))
    }

    fn source_key(&self, cells: &[String]) -> Option<String> {
        let column = self.mapping.source_key.as_deref()?;
        let key: String = self.cell(cells, column).trim().chars().take(255).collect();
        (!key.is_empty()
            && !key.contains('\0')
            && !self
                .registered
                .source_key_restricted(&self.mapping, &key, &self.restricted))
        .then_some(key)
    }

    fn json_source_key(&self, row: &Map<String, Value>) -> Option<String> {
        let column = self.mapping.source_key.as_deref()?;
        let value = row.get(column)?;
        let raw = match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            _ => return None,
        };
        let key: String = raw.chars().take(255).collect();
        (!key.is_empty()
            && !key.contains('\0')
            && !self
                .registered
                .source_key_restricted(&self.mapping, &key, &self.restricted))
        .then_some(key)
    }

    fn maybe_wake(&mut self, tenant: i64, force: bool) {
        self.since_wake += 1;
        let due = force
            || self.last_wake.is_none()
            || self.since_wake >= WAKE_EVERY
            || self
                .last_wake
                .is_some_and(|at| at.elapsed() >= WAKE_INTERVAL);
        if due {
            self.bulk.wake_runs(tenant);
            self.last_wake = Some(Instant::now());
            self.since_wake = 0;
        }
    }
}

pub(crate) fn error_of(error: ContractError) -> Error {
    match error {
        ContractError::Backend(error) => error,
        _ => Error::Internal,
    }
}
pub(crate) fn text_id(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}
fn id_value(field: &Field, id: String) -> std::result::Result<Option<Value>, String> {
    match field.kind {
        crate::Kind::Integer => id
            .parse::<i64>()
            .map(|id| Some(Value::from(id)))
            .map_err(|_| "names a record whose id this field cannot hold".into()),
        _ => Ok(Some(Value::String(id))),
    }
}

/// Locks the run (no counts: `store::lock`); may this pass still record?
/// Only for the job the run names: a pass cancelled and started again has a
/// new job, and the old one may still hold rows planned with the mapping it
/// began with.
async fn current(
    bulk: &BulkData,
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    run: i64,
    pass: Pass,
    job: i64,
) -> Result<Option<Run>> {
    let run = store::lock(tx.sql(), scope, run).await?;
    if !matches!(run.state, RunState::Previewing | RunState::Running)
        || run.pass != Some(pass)
        || run.job_id != Some(job)
    {
        return Ok(None);
    }
    if !bulk.source_available(tx.sql(), scope, &run).await? {
        return Err(Error::NotFound);
    }
    Ok(Some(run))
}

async fn record(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    run: i64,
    pass: Pass,
    results: Vec<Recorded>,
    next: i32,
) -> Result<()> {
    tx.mutate(move |sql| {
        Box::pin(async move {
            // Records this run created, which a later row of the same file may match.
            let mut created: std::collections::HashSet<String> = sql
                .query(
                    "SELECT record_id FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND outcome='create' AND record_id IS NOT NULL",
                    &[&tenant, &run],
                )
                .await?
                .into_iter()
                .map(|row| row.get::<_, String>(0))
                .collect();
            created.extend(
                results
                    .iter()
                    .filter(|result| result.outcome == Outcome::Create)
                    .filter_map(|result| result.record.clone()),
            );
            let values: Vec<Value> = results.iter().map(|result| {
                // A row skipped for matching an earlier row of this file keeps no
                // key, because the key belongs to that earlier row. A row that
                // matched a record from before the run keeps its key.
                let in_file_duplicate = result.outcome == Outcome::Skip
                    && result.record.as_ref().is_none_or(|id| created.contains(id));
                let source_key = if in_file_duplicate {
                    None
                } else {
                    result.key.as_deref()
                };
                let value = json!({
                "row_number": result.row,
                "outcome": result.outcome.as_str(),
                "record_id": result.record,
                "record_version": result.version,
                "source_key": source_key,
                "message": result.message,
                "links": result.links,
                "row_data": result.data,
                "preview_reservations": (!result.reservations.is_empty()).then_some(&result.reservations),
                });
                if structured::postgres_safe(&value) {
                    value
                } else {
                    json!({"row_number":result.row,"outcome":"error","message":UNSUPPORTED_TEXT,"links":[]})
                }
            }).collect();
            let inserted = sql.query(
                "INSERT INTO base_bulk_data_rows(tenant_id,run_id,pass,row_number,outcome,record_id,record_version,source_key,message,links,row_data,preview_reservations) \
                 SELECT $1,$2,$3,row_number,outcome,record_id,record_version,source_key,message,links, \
                 CASE WHEN EXISTS (SELECT 1 FROM base_bulk_data_runs WHERE tenant_id=$1 AND id=$2 AND source_artifact IS NOT NULL) THEN row_data END,preview_reservations \
                 FROM jsonb_to_recordset($4::jsonb) AS input(row_number integer,outcome text,record_id text,record_version bigint,source_key text,message text,links jsonb,row_data jsonb,preview_reservations jsonb) \
                 RETURNING id,row_number,outcome,record_id",
                &[&tenant, &run, &pass.as_str(), &json!(values)],
            ).await?;
            let changes = inserted.into_iter().map(|row| Change {
                kind: "base/bulk_data.row".into(),
                id: row.get(0),
                old: Value::Null,
                new: json!({"run":run,"pass":pass.as_str(),"row":row.get::<_,i32>(1),"outcome":row.get::<_,String>(2),"record_id":row.get::<_,Option<String>>(3)}),
            }).collect();
            sql.execute("UPDATE base_bulk_data_runs SET next_row=$3,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &run, &next]).await?;
            Ok(((), changes))
        })
    })
    .await
}

impl BulkData {
    pub(crate) async fn work(
        &self,
        db: &mut Db,
        execution: &Execution,
        id: i64,
        pass: Pass,
    ) -> Result<()> {
        let scope = execution.scope().ok_or(Error::Forbidden)?.clone();
        if scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        let run = store::load(&**db.get().await?, &scope, id, false).await?;
        if !matches!(run.state, RunState::Previewing | RunState::Running)
            || run.pass != Some(pass)
            || run.job_id != Some(execution.job_id)
        {
            return Ok(());
        }
        let registered = self
            .types
            .get(run.record_type.as_str())
            .ok_or(Error::NotFound)?;
        let mapping = run.mapping.clone().unwrap_or_default();
        let company = OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
        let source = run.source.clone().ok_or(Error::NotFound)?;
        let document = self
            .artifacts
            .for_owner(&scope, company, &FILES)
            .read(db, &source)
            .await
            .map_err(crate::artifact)?;
        let (header, rows) = match run.format {
            Format::Csv => {
                let parsed =
                    csv::parse(&document.bytes, usize::MAX).map_err(|_| Error::Internal)?;
                (parsed.header, SourceRows::Csv(parsed.rows))
            }
            Format::Jsonl => {
                let parsed = structured::parse_jsonl(&document.bytes, usize::MAX)
                    .map_err(|_| Error::Internal)?;
                (parsed.header, SourceRows::Jsonl(parsed.rows))
            }
        };
        let client = db.get().await?;
        registered.authorize_import(&**client, &scope).await?;
        let (offered, _) = self.offered(&**client, &scope, registered).await?;
        let restricted = registered.restrictions_for(&**client, &scope).await?;
        let mut reservations = ReservedValues::new();
        if pass == Pass::Preview && run.next_row > 0 {
            for row in client.query(
                "SELECT preview_reservations FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass='preview' AND row_number<=$3 AND preview_reservations IS NOT NULL",
                &[&scope.tenant(), &run.id, &run.next_row],
            ).await? {
                let stored: ReservedValues =
                    serde_json::from_value(row.get(0)).map_err(|_| Error::Internal)?;
                reservations.extend(stored);
            }
        }
        let mut created_in_run = HashSet::new();
        if pass == Pass::Run && run.next_row > 0 {
            for row in client
                .query(
                    "SELECT record_id FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass='run' AND outcome='create' AND record_id IS NOT NULL",
                    &[&scope.tenant(), &run.id],
                )
                .await?
            {
                created_in_run.insert(row.get(0));
            }
        }
        let mut work = Work {
            bulk: self,
            execution,
            scope: scope.clone(),
            registered,
            mapping,
            header,
            offered,
            restricted,
            run: id,
            pass,
            found: HashMap::new(),
            created_in_run,
            written: Written::default(),
            last_wake: None,
            since_wake: 0,
        };
        let started = Instant::now();
        let mut next = usize::try_from(run.next_row).map_err(|_| Error::Internal)?;
        let mut batch = Vec::new();
        while next < rows.len() && started.elapsed() < SLICE {
            let client: &mut tokio_postgres::Client = db.get_mut().await?;
            let row = next as i32 + 1;
            let (planned, data, key) = match &rows {
                SourceRows::Csv(csv_rows) => {
                    let cells = &csv_rows[next];
                    let (planned, data) = work.plan(client, cells).await?;
                    (planned, data, work.source_key(cells))
                }
                SourceRows::Jsonl(json_rows) => {
                    let object = &json_rows[next];
                    let (planned, data) = work.plan_json(client, object).await?;
                    (planned, data, work.json_source_key(object))
                }
            };
            match pass {
                Pass::Preview => {
                    let structured = matches!(rows, SourceRows::Jsonl(_));
                    let checked = work
                        .check(client, planned, structured, row, key, data, &reservations)
                        .await?;
                    reservations.extend(checked.reservations.iter().cloned());
                    batch.push(checked);
                    next += 1;
                    if batch.len() == BATCH
                        && !self
                            .flush(
                                execution,
                                client,
                                &scope,
                                &work,
                                std::mem::take(&mut batch),
                                next,
                            )
                            .await?
                    {
                        return Ok(());
                    }
                }
                Pass::Run => {
                    if !work.write(client, planned, row, key, data).await? {
                        work.written.analyze(client).await;
                        self.wake_runs(scope.tenant());
                        return Ok(());
                    }
                    next += 1;
                }
            }
        }
        let client: &mut tokio_postgres::Client = db.get_mut().await?;
        std::mem::take(&mut work.written).analyze(client).await;
        if !batch.is_empty()
            && !self
                .flush(execution, client, &scope, &work, batch, next)
                .await?
        {
            return Ok(());
        }
        if next < rows.len() {
            self.wake_runs(scope.tenant());
            self.later(execution, client, &scope, id, pass).await
        } else {
            self.finish(execution, client, &scope, id, pass).await
        }
    }

    /// Records a batch of dry-run results; false when the pass was cancelled.
    async fn flush(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        work: &Work<'_>,
        results: Vec<Recorded>,
        next: usize,
    ) -> Result<bool> {
        let mut tx = execution
            .begin(client, "base.bulk_data.import.check")
            .await?;
        let Some(run) = current(self, &tx, scope, work.run, work.pass, execution.job_id).await?
        else {
            return Ok(false);
        };
        let first = results.first().map_or(0, |result| result.row - 1);
        if run.next_row != first {
            // Another attempt recorded these rows already: go on past them.
            return Ok(run.next_row > first);
        }
        record(
            &mut tx,
            scope.tenant(),
            work.run,
            work.pass,
            results,
            next as i32,
        )
        .await?;
        tx.commit().await?;
        self.wake_runs(scope.tenant());
        Ok(true)
    }

    /// Queues the rest of the pass as its own job, from the next row.
    async fn later(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        id: i64,
        pass: Pass,
    ) -> Result<()> {
        let mut tx = execution
            .begin(client, "base.bulk_data.import.continue")
            .await?;
        if current(self, &tx, scope, id, pass, execution.job_id)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let job = self
            .queue
            .enqueue_next(
                &mut tx,
                execution,
                scope,
                WORKER,
                json!({"run": id, "pass": pass.as_str()}),
            )
            .await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute("UPDATE base_bulk_data_runs SET job_id=$3,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &job.id()]).await?;
                Ok(((), vec![Change { kind: "base/bulk_data.run".into(), id, old: Value::Null, new: json!({"continued": true, "pass": pass.as_str()}) }]))
            })
        })
        .await?;
        tx.commit().await
    }

    /// Ends the pass and, for the real run, tells the person.
    async fn finish(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        id: i64,
        pass: Pass,
    ) -> Result<()> {
        let mut tx = execution
            .begin(client, "base.bulk_data.import.finish")
            .await?;
        let Some(old) = current(self, &tx, scope, id, pass, execution.job_id).await? else {
            return Ok(());
        };
        let state = match pass {
            Pass::Preview => "previewed",
            Pass::Run => "completed",
        };
        let tenant = scope.tenant();
        let run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_runs SET state=$3,finished_at=clock_timestamp(),version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}", store::COLUMNS), &[&tenant, &id, &state]).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.run".into(), id, old: crate::evidence(&old), new: crate::evidence(&run) }]))
                })
            })
            .await?;
        if pass == Pass::Run {
            let mut counted = vec![run];
            store::count(tx.sql(), tenant, &mut counted).await?;
            let run = &counted[0];
            let counts = run.run;
            let actions = if self.reports_actions(&run.record_type) || counts.action > 0 {
                format!(" {} actions completed,", counts.action)
            } else {
                String::new()
            };
            let notice = Notice::new(format!("Import of {} finished", run.file_name))
                .kind("bulk_data.import")
                .body(format!(
                    "{} created, {} updated,{actions} {} skipped, {} not imported.",
                    counts.create, counts.update, counts.skip, counts.error
                ))
                .url(format!("/imports/{id}"));
            self.notifications
                .notify(&mut tx, scope, &[scope.user()], &notice)
                .await?;
        }
        tx.commit().await?;
        self.wake_runs(tenant);
        Ok(())
    }
}

impl Work<'_> {
    /// Interpret the actual answer, never a previously saved preview.
    fn answer(
        &self,
        contract: &str,
        outcome: Outcome,
        known: Option<&str>,
        answer: &Value,
        preview: bool,
    ) -> Result<Answer> {
        let created_version = |outcome| -> Result<Option<i64>> {
            if preview || outcome != Outcome::Create {
                return Ok(None);
            }
            let Some(undo) = self.registered.undo else {
                return Ok(None);
            };
            let version_value = if undo.created_version.starts_with('/') {
                answer["result"].pointer(undo.created_version)
            } else {
                answer["result"].get(undo.created_version)
            };
            version_value
                .and_then(Value::as_i64)
                .filter(|version| *version > 0)
                .map(Some)
                .ok_or(Error::Internal)
        };
        if contract == self.registered.import()?.create {
            if let Some(results) = self.registered.results {
                let result = (results.interpret)(&answer["result"])?;
                result.validate()?;
                let outcome = match result.outcome {
                    crate::ImportOutcome::Create => Outcome::Create,
                    crate::ImportOutcome::Update => Outcome::Update,
                    crate::ImportOutcome::Action => Outcome::Action,
                };
                return Ok((
                    outcome,
                    result.record_id,
                    created_version(outcome)?,
                    result.message,
                    result.links,
                ));
            }
        }
        Ok((
            outcome,
            if preview {
                None
            } else if outcome == Outcome::Update {
                known.map(str::to_owned)
            } else {
                answer["result"]
                    .pointer(&self.registered.id_pointer)
                    .and_then(text_id)
            },
            created_version(outcome)?,
            None,
            Vec::new(),
        ))
    }

    fn checked_answer(
        &self,
        contract: &str,
        outcome: Outcome,
        known: Option<&str>,
        answer: &Value,
        preview: bool,
    ) -> std::result::Result<Answer, ContractError> {
        if !structured::postgres_safe(answer) {
            return Err(bilibi_agent_api::invalid("row", UNSUPPORTED_TEXT));
        }
        let result = self.answer(contract, outcome, known, answer, preview)?;
        if !structured::postgres_safe(&json!([result.1, result.3, result.4])) {
            return Err(bilibi_agent_api::invalid("row", UNSUPPORTED_TEXT));
        }
        Ok(result)
    }

    /// What a later row of the file would match this new record by. Only the
    /// dry run needs it: the real run finds the committed record itself.
    fn row_keys(&self, outcome: Outcome, input: &Value) -> ReservedValues {
        let (Outcome::Create, Some(keys), Some(input)) =
            (outcome, self.registered.row_keys, input.as_object())
        else {
            return ReservedValues::new();
        };
        if self.mapping.duplicates == Policy::Create {
            return ReservedValues::new();
        }
        keys(input)
            .into_iter()
            .map(|key| ("base.bulk_data.row".to_owned(), key))
            .collect()
    }

    /// Compact candidate facts reserved per match key during a dry run so a
    /// later row of the same file can report duplicate conflicts before commit.
    fn candidate_reservations(&self, outcome: Outcome, input: &Value) -> ReservedValues {
        let (Outcome::Create, Some(guard), Some(input)) = (
            outcome,
            self.registered.duplicate_conflict,
            input.as_object(),
        ) else {
            return ReservedValues::new();
        };
        let (Some(keys), Some(candidate)) = (guard.keys, guard.candidate) else {
            return ReservedValues::new();
        };
        if self.mapping.duplicates == Policy::Create {
            return ReservedValues::new();
        }
        let keys = keys(input);
        if keys.is_empty() {
            return ReservedValues::new();
        }
        let snapshot = candidate(input).to_string();
        keys.into_iter()
            .map(|key| {
                (
                    format!("base.bulk_data.row_candidate:{key}"),
                    snapshot.clone(),
                )
            })
            .collect()
    }

    /// Checks whether a create row in a dry run collides with an earlier row
    /// of the same file. Returns `Some(Err(conflict))` for a different record
    /// sharing a match key, `Some(Ok(()))` for the same record repeated, or
    /// `None` when no earlier row matched.
    fn prior_candidate_match(
        &self,
        outcome: Outcome,
        input: &Value,
        prior: &ReservedValues,
    ) -> Option<std::result::Result<(), String>> {
        let (Outcome::Create, Some(guard), Some(input)) = (
            outcome,
            self.registered.duplicate_conflict,
            input.as_object(),
        ) else {
            return None;
        };
        let keys = guard.keys?;
        if self.mapping.duplicates == Policy::Create {
            return None;
        }
        let mut matched_same = false;
        for key in keys(input) {
            let namespace = format!("base.bulk_data.row_candidate:{key}");
            for (entry_ns, entry_val) in prior.range((namespace.clone(), String::new())..) {
                if entry_ns != &namespace {
                    break;
                }
                if let Ok(candidate) = serde_json::from_str::<Value>(entry_val) {
                    if let Some(conflict) = (guard.check)(input, &candidate) {
                        return Some(Err(conflict));
                    }
                    matched_same = true;
                }
            }
        }
        matched_same.then_some(Ok(()))
    }

    /// Why the real run would refuse a row matching an earlier row of its
    /// file. That record does not exist yet, so the owner checks the values
    /// apart from it: all of a JSON row, as for any match, and what an update
    /// would take from a CSV row.
    async fn earlier_match_refusal(
        &self,
        client: &tokio_postgres::Client,
        create: &str,
        input: &Value,
        structured: bool,
    ) -> Result<Option<String>> {
        let mut input = input.clone();
        if !structured {
            if self.mapping.duplicates != Policy::Update {
                return Ok(None);
            }
            let custom = self.registered.custom.map(|binding| binding.create_field);
            let fields = input.as_object_mut().ok_or(Error::Internal)?;
            fields.retain(|name, _| {
                self.registered.update_fields.contains(name) || custom == Some(name.as_str())
            });
            // An update keeps the record's value where the cell is blank.
            for name in self.registered.input_schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                fields.entry(name).or_insert_with(|| json!("-"));
            }
        }
        match self
            .bulk
            .jobs
            .validate_supplied_fields(client, self.execution, create, &input)
            .await
        {
            Ok(()) => Ok(None),
            Err(error) => match refusal(&error, &self.offered) {
                Some(message) => Ok(Some(message)),
                None => Err(error_of(error)),
            },
        }
    }

    /// A dry-run row: the owner's preview of the write, nothing written.
    async fn check(
        &self,
        client: &mut tokio_postgres::Client,
        planned: Planned,
        structured: bool,
        row: i32,
        key: Option<String>,
        data: Option<Value>,
        prior: &ReservedValues,
    ) -> Result<Recorded> {
        let mut reservations = ReservedValues::new();
        let mut key = key;
        let (outcome, record, version, message, links) = match planned {
            Planned::Refused(message) => (Outcome::Error, None, None, Some(message), Vec::new()),
            Planned::Conflict { message, in_file } => {
                if in_file {
                    key = None;
                }
                (Outcome::Error, None, None, Some(message), Vec::new())
            }
            Planned::Skip { id, unapplied } => (
                Outcome::Skip,
                Some(id),
                None,
                Some(format!(
                    "Matches an existing record, which is left alone.{}",
                    unapplied.unwrap_or_default()
                )),
                Vec::new(),
            ),
            Planned::Write {
                contract,
                input,
                outcome,
                record: known,
                notice,
            } => {
                let keys = self.row_keys(outcome, &input);
                let candidate_match = self.prior_candidate_match(outcome, &input, prior);
                if let Some(Err(conflict)) = candidate_match {
                    return Ok(Recorded {
                        row,
                        outcome: Outcome::Error,
                        record: None,
                        version: None,
                        key: None,
                        message: Some(bounded(conflict)),
                        links: Vec::new(),
                        data,
                        reservations,
                    });
                }
                if candidate_match.is_some() || keys.iter().any(|key| prior.contains(key)) {
                    if let Some(message) = self
                        .earlier_match_refusal(client, contract, &input, structured)
                        .await?
                    {
                        return Ok(Recorded {
                            row,
                            outcome: Outcome::Error,
                            record: None,
                            version: None,
                            key,
                            message: Some(bounded(message)),
                            links: Vec::new(),
                            data,
                            reservations,
                        });
                    }
                    let (outcome, message) = match self.mapping.duplicates {
                        Policy::Update => (
                            Outcome::Update,
                            "Matches an earlier row of this file, which it would update.",
                        ),
                        _ => (
                            Outcome::Skip,
                            "Matches an earlier row of this file, so it would be skipped.",
                        ),
                    };
                    return Ok(Recorded {
                        row,
                        outcome,
                        record: None,
                        version: None,
                        key,
                        message: Some(message.into()),
                        links: Vec::new(),
                        data,
                        reservations,
                    });
                }
                let candidate_keys = self.candidate_reservations(outcome, &input);
                match self
                    .bulk
                    .jobs
                    .preview_with_reservations(client, self.execution, contract, &input, prior)
                    .await
                    .and_then(|(answer, added)| {
                        if added
                            .iter()
                            .any(|(key, value)| key.contains('\0') || value.contains('\0'))
                        {
                            return Err(bilibi_agent_api::invalid("row", UNSUPPORTED_TEXT));
                        }
                        Ok((
                            self.checked_answer(
                                contract,
                                outcome,
                                known.as_deref(),
                                &answer,
                                true,
                            )?,
                            added,
                        ))
                    }) {
                    Ok((answer, added)) => {
                        reservations = added;
                        reservations.extend(keys);
                        reservations.extend(candidate_keys);
                        let (outcome, record, version, mut message, links) = answer;
                        if let Some(note) = notice {
                            message = Some(match message {
                                Some(message) => format!("{message} {note}"),
                                None => note,
                            });
                        }
                        (outcome, record, version, message, links)
                    }
                    Err(error) => match refusal(&error, &self.offered) {
                        Some(message) => (Outcome::Error, None, None, Some(message), Vec::new()),
                        None => return Err(error_of(error)),
                    },
                }
            }
        };
        Ok(Recorded {
            row,
            outcome,
            record,
            version,
            key,
            message: message.map(bounded),
            links,
            data,
            reservations,
        })
    }

    /// A real row: the owner's write and its result in one transaction.
    /// False when the run was cancelled or ended meanwhile.
    async fn write(
        &mut self,
        client: &mut tokio_postgres::Client,
        planned: Planned,
        row: i32,
        key: Option<String>,
        data: Option<Value>,
    ) -> Result<bool> {
        let tenant = self.scope.tenant();
        let action = match &planned {
            Planned::Write { contract, .. } => *contract,
            _ => "base.bulk_data.import.row",
        };
        let mut tx = self.execution.begin(client, action).await?;
        let Some(run) = current(
            self.bulk,
            &tx,
            &self.scope,
            self.run,
            self.pass,
            self.execution.job_id,
        )
        .await?
        else {
            return Ok(false);
        };
        if run.next_row >= row {
            return Ok(true);
        }
        let permitted = match self
            .registered
            .authorize_import(tx.sql(), &self.scope)
            .await
        {
            Ok(()) => true,
            Err(Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        let result = if !permitted {
            Recorded {
                row,
                outcome: Outcome::Error,
                record: None,
                version: None,
                links: Vec::new(),
                reservations: ReservedValues::new(),
                key,
                message: Some(format!(
                    "You no longer have permission to import {}.",
                    self.registered.label.to_lowercase()
                )),
                data,
            }
        } else {
            match planned {
                Planned::Refused(message) => Recorded {
                    row,
                    outcome: Outcome::Error,
                    record: None,
                    version: None,
                    links: Vec::new(),
                    reservations: ReservedValues::new(),
                    key,
                    message: Some(bounded(message)),
                    data,
                },
                Planned::Conflict { message, in_file } => Recorded {
                    row,
                    outcome: Outcome::Error,
                    record: None,
                    version: None,
                    links: Vec::new(),
                    reservations: ReservedValues::new(),
                    key: if in_file { None } else { key },
                    message: Some(bounded(message)),
                    data,
                },
                Planned::Skip { id, unapplied } => Recorded {
                    row,
                    outcome: Outcome::Skip,
                    record: Some(id),
                    version: None,
                    links: Vec::new(),
                    reservations: ReservedValues::new(),
                    key,
                    message: Some(format!(
                        "Matched an existing record, which was left alone.{}",
                        unapplied.unwrap_or_default()
                    )),
                    data,
                },
                Planned::Write {
                    contract,
                    input,
                    outcome,
                    record: known,
                    notice,
                } => {
                    match self
                        .bulk
                        .jobs
                        .commit(&mut tx, self.execution, contract, &input)
                        .await
                        .and_then(|answer| {
                            self.checked_answer(contract, outcome, known.as_deref(), &answer, false)
                        }) {
                        Ok((outcome, record, version, mut message, links)) => {
                            if let Some(note) = notice {
                                message = Some(match message {
                                    Some(message) => format!("{message} {note}"),
                                    None => note,
                                });
                            }
                            Recorded {
                                row,
                                outcome,
                                record,
                                version,
                                key,
                                message,
                                links,
                                data,
                                reservations: ReservedValues::new(),
                            }
                        }
                        Err(error) => {
                            let Some(message) = refusal(&error, &self.offered) else {
                                return Err(error_of(error));
                            };
                            // The owner's refusal may have poisoned the
                            // transaction: record the row in a fresh one.
                            drop(tx);
                            tx = self
                                .execution
                                .begin(client, "base.bulk_data.import.row")
                                .await?;
                            let Some(run) = current(
                                self.bulk,
                                &tx,
                                &self.scope,
                                self.run,
                                self.pass,
                                self.execution.job_id,
                            )
                            .await?
                            else {
                                return Ok(false);
                            };
                            if run.next_row >= row {
                                return Ok(true);
                            }
                            Recorded {
                                row,
                                outcome: Outcome::Error,
                                record: None,
                                version: None,
                                links: Vec::new(),
                                reservations: ReservedValues::new(),
                                key,
                                message: Some(bounded(message)),
                                data,
                            }
                        }
                    }
                }
            }
        };
        let created_record = (result.outcome == Outcome::Create)
            .then(|| result.record.clone())
            .flatten();
        record(&mut tx, tenant, self.run, self.pass, vec![result], row).await?;
        self.written.add(tx.sql()).await?;
        tx.commit().await?;
        if let Some(record_id) = created_record {
            self.created_in_run.insert(record_id);
        }
        self.maybe_wake(tenant, row == 1);
        Ok(true)
    }
}
