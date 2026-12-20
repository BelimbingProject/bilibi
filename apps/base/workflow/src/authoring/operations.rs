//! The definition operations agents and the editor page call (ADR 44). The
//! input schema is generated from the step catalogue, so an agent cannot
//! invent a step kind or a setting.
use super::{
    catalogue::{settings_schema, StepFieldKind, StepKind},
    describe,
    document::{self, Document, Problem, LABEL_MAX},
    store::{Checked, Definition},
    MANAGE, MODULE, PUBLISH, PUBLISH_STEP_UP, VIEW,
};
use crate::{Contribution as Workflow, Engine, CONTRIBUTIONS};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::Contribution;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use tokio_postgres::Transaction;

pub(crate) const LIST: &str = "base.workflow.definitions.list";
pub(crate) const VERSIONS: &str = "base.workflow.definitions.versions";
pub(crate) const GET: &str = "base.workflow.definitions.get";
pub(crate) const VALIDATE: &str = "base.workflow.definitions.validate";
pub(crate) const DIFF: &str = "base.workflow.definitions.diff";
pub(crate) const SAVE: &str = "base.workflow.definitions.draft.save";
pub(crate) const DISCARD: &str = "base.workflow.definitions.draft.discard";
pub(crate) const PUBLISH_DRAFT: &str = "base.workflow.definitions.publish";
pub(crate) const RESTORE: &str = "base.workflow.definitions.restore";
pub(crate) const COPY: &str = "base.workflow.definitions.copy";

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

pub(crate) fn bind(engine: Arc<Engine>) -> bilibi_module_registry::Result<()> {
    ENGINE.set(engine).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate definition operation binding".into(),
        )
    })
}

fn engine() -> bilibi_agent_api::Result<&'static Engine> {
    Ok(ENGINE.get().ok_or(Error::Internal)?)
}

fn id(input: &Value, name: &str) -> bilibi_agent_api::Result<i64> {
    Ok(input[name]
        .as_i64()
        .filter(|value| *value >= 0)
        .ok_or(Error::Invalid)?)
}

fn version(input: &Value) -> bilibi_agent_api::Result<i32> {
    Ok(i32::try_from(id(input, "version")?).map_err(|_| Error::Invalid)?)
}

fn document(input: &Value) -> bilibi_agent_api::Result<Document> {
    serde_json::from_value(input["document"].clone()).map_err(|_| {
        bilibi_agent_api::invalid("document", "The document does not match the schema.")
    })
}

/// The refusal an agent reads: each problem under its step and field.
pub(crate) fn refused(problems: &[Problem]) -> bilibi_agent_api::Error {
    let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for problem in problems {
        let mut path = "document".to_owned();
        for part in [&problem.step, &problem.field].into_iter().flatten() {
            path.push('.');
            path.push_str(part);
        }
        let message = if problem.hint.is_empty() {
            problem.message.clone()
        } else {
            format!("{} {}", problem.message, problem.hint)
        };
        fields.entry(path).or_default().push(message);
    }
    bilibi_agent_api::Error::InvalidInput(fields)
}

fn checked<T>(result: Checked<T>) -> bilibi_agent_api::Result<T> {
    result.map_err(|problems| refused(&problems))
}

/// The steps as the editor's cards read them.
async fn cards(
    engine: &Engine,
    sql: &Transaction<'_>,
    scope: &Scope,
    document: &Document,
) -> bilibi_agent_api::Result<Vec<Value>> {
    let kinds = engine.step_kinds(&document.subject);
    let names = engine
        .record_names_in(sql, scope, &document.subject, &[document])
        .await?;
    Ok(document
        .steps
        .iter()
        .enumerate()
        .map(|(at, step)| {
            let kind = kinds.get(step.kind.as_str());
            json!({
                "number": at + 1,
                "key": step.key,
                "label": step.label,
                "kind": kind.map_or(step.kind.as_str(), |k| k.label),
                "settings": kind
                    .map(|k| describe::settings(document, k, step, &names))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(label, value)| format!("{label}: {value}"))
                    .collect::<Vec<_>>(),
                "paths": describe::paths(document, &kinds, step)
                    .into_iter()
                    .map(|(lead, path)| format!("{lead}, {path}"))
                    .collect::<Vec<_>>(),
            })
        })
        .collect())
}

async fn lines(
    engine: &Engine,
    sql: &Transaction<'_>,
    scope: &Scope,
    before: Option<&Document>,
    after: &Document,
) -> bilibi_agent_api::Result<Vec<String>> {
    let kinds = engine.step_kinds(&after.subject);
    let empty = Document::new(after.key.clone(), after.subject.clone());
    let before = before.unwrap_or(&empty);
    let names = engine
        .record_names_in(sql, scope, &after.subject, &[before, after])
        .await?;
    Ok(describe::changes(before, after, &kinds, &names))
}

async fn catalogue(
    engine: &Engine,
    sql: &Transaction<'_>,
    scope: &Scope,
    subject: &str,
) -> bilibi_agent_api::Result<Vec<Value>> {
    let Ok((_, owner)) = engine.process_owner(subject) else {
        return Ok(Vec::new());
    };
    let mut kinds = Vec::new();
    for kind in engine.catalogue(subject) {
        let mut fields = Vec::new();
        for field in kind.fields {
            let mut value = json!({
                "key": field.key,
                "label": field.label,
                "hint": field.hint,
                "required": field.required,
                "type": field.kind.name(),
            });
            match field.kind {
                StepFieldKind::Text { max } => value["max_length"] = json!(max),
                StepFieldKind::Number { min, max } => {
                    value["minimum"] = json!(min);
                    value["maximum"] = json!(max);
                }
                StepFieldKind::Duration { max_minutes } => {
                    value["unit"] = json!("minutes");
                    value["maximum"] = json!(max_minutes);
                }
                StepFieldKind::Choice(options) => {
                    value["options"] = options
                        .iter()
                        .map(|(option, label)| json!({"value": option, "label": label}))
                        .collect();
                }
                StepFieldKind::Record { source } => {
                    value["records"] = owner
                        .rules
                        .records(sql, scope, source)
                        .await?
                        .into_iter()
                        .map(|(id, name)| json!({"id": id, "name": name}))
                        .collect();
                }
                StepFieldKind::Step { kinds } => value["step_kinds"] = json!(kinds),
                StepFieldKind::Weighted { min, max } => {
                    value["minimum_paths"] = json!(min);
                    value["maximum_paths"] = json!(max);
                }
            }
            fields.push(value);
        }
        let outcomes: Vec<Value> = kind
            .rules
            .outcomes(&Default::default())
            .into_iter()
            .map(|outcome| json!({"key": outcome.key, "path": outcome.lead}))
            .collect();
        kinds.push(json!({
            "kind": kind.key,
            "label": kind.label,
            "summary": kind.summary,
            "rules": kind.guidance,
            "fields": fields,
            "outcomes": outcomes,
            "publishing_needs_2fa": kind.sensitive,
        }));
    }
    Ok(kinds)
}

fn summary(definition: &Definition) -> Value {
    json!({
        "definition_id": definition.id,
        "key": definition.key,
        "subject": definition.subject,
        "title": definition.described.as_ref().map(|d| d.title.as_str()),
        "path": format!("{}/{}", super::web::INDEX, definition.id),
        "draft_version": definition.draft_version,
        "has_draft": definition.draft.is_some(),
        "published_version": definition.published.as_ref().map(|(v, _)| *v),
    })
}

enum Read {
    List,
    Versions,
    Get,
    Validate,
    Diff,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_transaction(&self) -> bool {
        true
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = engine()?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let value = match self {
                Self::List => engine
                    .definitions_in(sql, scope)
                    .await?
                    .into_iter()
                    .map(|d| {
                        json!({
                            "definition_id": d.id,
                            "key": d.key,
                            "subject": d.subject,
                            "title": d.described.as_ref().map(|r| r.title.as_str()),
                            "published_version": d.published_version,
                            "has_draft": d.has_draft,
                            "code_default_version": d.code_version,
                        })
                    })
                    .collect(),
                Self::Versions => {
                    let definition = engine
                        .definition_in(sql, scope, id(input, "definition_id")?)
                        .await?;
                    definition
                        .versions
                        .iter()
                        .map(|v| json!({"version": v.version, "published_at": v.published_at}))
                        .collect()
                }
                Self::Get => {
                    let definition = engine
                        .definition_in(sql, scope, id(input, "definition_id")?)
                        .await?;
                    let mut value = summary(&definition);
                    value["draft"] = json!(definition.draft);
                    value["published"] = json!(definition.published.as_ref().map(|(_, d)| d));
                    if let Some(older) = input["version"].as_i64() {
                        let older = i32::try_from(older).map_err(|_| Error::Invalid)?;
                        value["version_document"] = json!(
                            engine
                                .definition_version_in(sql, scope, definition.id, older)
                                .await?
                        );
                    }
                    value["catalogue"] =
                        json!(catalogue(engine, sql, scope, &definition.subject).await?);
                    value
                }
                Self::Validate => {
                    let definition = engine
                        .definition_in(sql, scope, id(input, "definition_id")?)
                        .await?;
                    let checked = if input["document"].is_object() {
                        Some(document(input)?)
                    } else {
                        definition
                            .draft
                            .clone()
                            .or(definition.published.clone().map(|(_, d)| d))
                    };
                    let problems = match checked {
                        Some(document) if document.subject == definition.subject => {
                            engine.check_definition_in(sql, scope, &document).await?
                        }
                        Some(_) => {
                            vec![Problem::new("This document belongs to another definition.")]
                        }
                        None => vec![Problem::new("Add a step.")],
                    };
                    json!({"valid": problems.is_empty(), "problems": problems})
                }
                Self::Diff => {
                    let definition = engine
                        .definition_in(sql, scope, id(input, "definition_id")?)
                        .await?;
                    let changes = match &definition.draft {
                        Some(draft) => {
                            let published = definition.published.as_ref().map(|(_, d)| d);
                            lines(engine, sql, scope, published, draft).await?
                        }
                        None => Vec::new(),
                    };
                    json!({
                        "has_draft": definition.draft.is_some(),
                        "published_version": definition.published.as_ref().map(|(v, _)| *v),
                        "changes": changes,
                    })
                }
            };
            Ok(Output::Data(Data::restricted(value, &Default::default())))
        })
    }
}

enum Write {
    Save,
    Discard,
    Publish,
    Restore,
    Copy,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Copy).then_some(bilibi_agent_api::CreatedRecord {
            kind: "workflow_definition",
            id_pointer: "/definition_id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_either(
            "/workflow/definitions/{id}",
            "/definition_id",
            "/definition_id",
        ))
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
            let engine = engine()?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            if let Self::Copy = self {
                engine.may_define(sql, scope, MANAGE).await?;
                let key = input["key"].as_str().ok_or(Error::Invalid)?;
                let process = engine
                    .registry
                    .process(key, None)
                    .map_err(|_| Error::NotFound)?;
                let document = engine.code_document(process).ok_or(Error::NotFound)?;
                return Ok(json!({
                    "key": key,
                    "copies_code_version": process.version,
                    "steps": cards(engine, sql, scope, &document).await?,
                })
                .into());
            }
            let capability = if let Self::Publish = self {
                PUBLISH
            } else {
                MANAGE
            };
            let scope = engine.may_define(sql, scope, capability).await?;
            let definition = engine
                .definition_in(sql, &scope, id(input, "definition_id")?)
                .await?;
            if id(input, "draft_version")? != definition.draft_version {
                return Err(Error::Conflict.into());
            }
            let published = definition.published.as_ref().map(|(_, d)| d);
            let current = definition.draft.as_ref().or(published);
            let mut value = json!({
                "definition_id": definition.id,
                "title": definition.described.as_ref().map(|d| d.title.as_str()).unwrap_or(&definition.key),
            });
            match self {
                Self::Save => {
                    let after = document(input)?;
                    if after.key != definition.key || after.subject != definition.subject {
                        return Err(refused(&[Problem::new(
                            "This document belongs to another definition.",
                        )]));
                    }
                    let (_, owner) = engine.process_owner(&definition.subject)?;
                    let kinds = engine.step_kinds(&definition.subject);
                    let problems = document::shape(&after, &kinds, owner.max_steps);
                    if !problems.is_empty() {
                        return Err(refused(&problems));
                    }
                    value["changes"] = json!(lines(engine, sql, &scope, current, &after).await?);
                    value["problems"] =
                        json!(engine.check_definition_in(sql, &scope, &after).await?);
                    value["steps"] = json!(cards(engine, sql, &scope, &after).await?);
                }
                Self::Discard => {
                    let draft = definition.draft.as_ref().ok_or(Error::NotFound)?;
                    value["discards"] = json!(lines(engine, sql, &scope, published, draft).await?);
                }
                Self::Publish => {
                    let draft = definition.draft.as_ref().ok_or(Error::NotFound)?;
                    let problems = engine.check_definition_in(sql, &scope, draft).await?;
                    if !problems.is_empty() {
                        return Err(refused(&problems));
                    }
                    value["new_version"] =
                        json!(definition.published.as_ref().map_or(1, |(v, _)| v + 1));
                    value["changes"] = json!(lines(engine, sql, &scope, published, draft).await?);
                    value["steps"] = json!(cards(engine, sql, &scope, draft).await?);
                }
                Self::Restore => {
                    let version = version(input)?;
                    let older = engine
                        .definition_version_in(sql, &scope, definition.id, version)
                        .await?;
                    value["restores_version"] = json!(version);
                    value["changes"] = json!(lines(engine, sql, &scope, current, &older).await?);
                }
                Self::Copy => {}
            }
            Ok(value.into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = engine()?;
            if let Self::Copy = self {
                let key = input["key"].as_str().ok_or(Error::Invalid)?;
                let id = engine.copy_default_in(tx, scope, key).await?;
                return Ok(json!({"definition_id": id, "draft_version": 1}).into());
            }
            let definition_id = id(input, "definition_id")?;
            let fence = id(input, "draft_version")?;
            let value = match self {
                Self::Save => {
                    let next = checked(
                        engine
                            .save_draft_in(tx, scope, definition_id, fence, document(input)?)
                            .await?,
                    )?;
                    json!({"definition_id": definition_id, "draft_version": next})
                }
                Self::Discard => {
                    let next = engine
                        .discard_draft_in(tx, scope, definition_id, fence)
                        .await?;
                    json!({"definition_id": definition_id, "draft_version": next})
                }
                Self::Publish => {
                    let version =
                        checked(engine.publish_in(tx, scope, definition_id, fence).await?)?;
                    json!({"definition_id": definition_id, "published_version": version})
                }
                Self::Restore => {
                    let next = checked(
                        engine
                            .restore_in(tx, scope, definition_id, version(input)?, fence)
                            .await?,
                    )?;
                    json!({"definition_id": definition_id, "draft_version": next})
                }
                Self::Copy => return Err(Error::Internal.into()),
            };
            Ok(value.into())
        })
    }
}

/// Every contributed step kind, for the schema built at registration.
fn contributed_kinds() -> Vec<&'static StepKind> {
    inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == CONTRIBUTIONS)
        .filter_map(|entry| match entry.get::<Workflow>() {
            Ok(Workflow::StepKind(kind)) => Some(*kind),
            _ => None,
        })
        .collect()
}

fn document_schema() -> Value {
    let kinds = contributed_kinds();
    let mut keys: Vec<&str> = kinds.iter().map(|k| k.key).collect();
    keys.sort_unstable();
    let mut kind = json!({"type":"string","maxLength":255,"description":"A kind from the definition's catalogue."});
    if !keys.is_empty() {
        kind["enum"] = json!(keys);
    }
    json!({"type":"object","required":["key","subject","steps"],"properties":{
        "key":{"type":"string","maxLength":255},
        "subject":{"type":"string","maxLength":255},
        "schema_version":{"type":"integer","minimum":1,"maximum":1},
        "start":{"type":"string","maxLength":64,"description":"The first step's key."},
        "steps":{"type":"array","items":{"type":"object","required":["key","kind","label"],"properties":{
            "key":{"type":"string","maxLength":64,"description":"Stable lowercase key, unique in the document."},
            "kind":kind,
            "label":{"type":"string","maxLength":LABEL_MAX},
            "settings":settings_schema(kinds.iter().copied()),
            "depends_on":{"type":"array","items":{"type":"object","required":["step","outcomes"],"properties":{
                "step":{"type":"string","maxLength":64},
                "outcomes":{"type":"array","items":{"type":"string","maxLength":64}}
            }},"description":"The paths that lead to this step."},
            "mode":{"type":"string","enum":["all","any"]},
            "required_signal":{"type":"string","nullable":true,"maxLength":255},
            "delay_seconds":{"type":"integer","minimum":0},
            "max_attempts":{"type":"integer","minimum":1},
            "priority":{"type":"integer"}
        }}}
    }})
}

fn empty() -> Value {
    json!({"type":"object","properties":{}})
}
fn one() -> Value {
    json!({"type":"object","required":["definition_id"],"properties":{
        "definition_id":{"type":"integer","minimum":1,"description":"From base.workflow.definitions.list."}
    }})
}
fn get() -> Value {
    let mut schema = one();
    schema["properties"]["version"] = json!({"type":"integer","minimum":1,"description":"Also return this older published version."});
    schema
}
fn validate() -> Value {
    let mut schema = one();
    schema["properties"]["document"] = document_schema();
    schema
}
fn fenced() -> Value {
    let mut schema = one();
    schema["required"] = json!(["definition_id", "draft_version"]);
    schema["properties"]["draft_version"] = json!({"type":"integer","minimum":0,"description":"The draft_version that base.workflow.definitions.get returned."});
    schema
}
fn save() -> Value {
    let mut schema = fenced();
    schema["required"] = json!(["definition_id", "draft_version", "document"]);
    schema["properties"]["document"] = document_schema();
    schema
}
fn restore() -> Value {
    let mut schema = fenced();
    schema["required"] = json!(["definition_id", "draft_version", "version"]);
    schema["properties"]["version"] = json!({"type":"integer","minimum":1});
    schema
}
fn copy() -> Value {
    json!({"type":"object","required":["key"],"properties":{
        "key":{"type":"string","maxLength":255,"description":"A key that base.workflow.definitions.list shows with a code default and no definition_id."}
    }})
}
fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"}})
}
fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS, "base/workflow.definitions.agent", bilibi_module_registry::Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: LIST, title: "List workflow definitions", summary: "Find the processes this tenant can edit, with their draft and published version.", keywords: &["workflow","process","steps","definition"], capability: VIEW, input: empty, output: list_output, handler: Handler::Read(&Read::List), channels: Channels::Every, step_up: &[] },
        Operation { key: VERSIONS, title: "List workflow versions", summary: "List the published versions of one definition.", keywords: &["workflow","history","rollback"], capability: VIEW, input: one, output: list_output, handler: Handler::Read(&Read::Versions), channels: Channels::Every, step_up: &[] },
        Operation { key: GET, title: "Read a workflow definition", summary: "Read the draft, the published version and the step catalogue with its fields and rules.", keywords: &["workflow","process","steps"], capability: VIEW, input: get, output, handler: Handler::Read(&Read::Get), channels: Channels::Every, step_up: &[] },
        Operation { key: VALIDATE, title: "Check a workflow definition", summary: "List what stops a document, or the saved draft, from being published.", keywords: &["workflow","validate"], capability: VIEW, input: validate, output, handler: Handler::Read(&Read::Validate), channels: Channels::Every, step_up: &[] },
        Operation { key: DIFF, title: "Compare a workflow draft", summary: "Say in sentences what the draft changes from the published version.", keywords: &["workflow","diff","changes"], capability: VIEW, input: one, output, handler: Handler::Read(&Read::Diff), channels: Channels::Every, step_up: &[] },
        Operation { key: SAVE, title: "Save a workflow draft", summary: "Replace the draft that the step editor shows.", keywords: &["workflow","edit","draft","steps"], capability: MANAGE, input: save, output, handler: Handler::SafeWrite(&Write::Save), channels: Channels::Every, step_up: &[] },
        Operation { key: DISCARD, title: "Discard a workflow draft", summary: "Remove the draft and keep the published versions.", keywords: &["workflow","draft"], capability: MANAGE, input: fenced, output, handler: Handler::SafeWrite(&Write::Discard), channels: Channels::Every, step_up: &[] },
        Operation { key: PUBLISH_DRAFT, title: "Publish a workflow", summary: "Publish the draft as the next version. New runs use it.", keywords: &["workflow","publish"], capability: PUBLISH, input: fenced, output, handler: Handler::SafeWrite(&Write::Publish), channels: Channels::Every, step_up: &[PUBLISH_STEP_UP] },
        Operation { key: RESTORE, title: "Restore a workflow version", summary: "Copy an older published version into the draft.", keywords: &["workflow","rollback","restore"], capability: MANAGE, input: restore, output, handler: Handler::SafeWrite(&Write::Restore), channels: Channels::Every, step_up: &[] },
        Operation { key: COPY, title: "Copy a default workflow", summary: "Start a tenant draft from a built-in process.", keywords: &["workflow","default","copy"], capability: MANAGE, input: copy, output, handler: Handler::SafeWrite(&Write::Copy), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "base.workflow.definitions", title: "Edit a workflow", summary: "Change the steps of a process with a draft, then publish it.", keywords: &["workflow","process","steps","journey","automation"], capability: VIEW, body: "List the definitions, then read one. The read returns the draft (or null), the published version, the draft_version and the catalogue of step kinds with their fields and rules. Start from the draft, or from the published version when there is no draft. Keep the key and subject. Steps are listed in order; depends_on names the paths that lead to a step, as the source step key and its outcomes. Validate the document, save it with the draft_version you read, then compare the draft and publish it when the person asks. The person can continue the same draft on the definition page." }],
}) }
