//! Operation contracts for documents. The pages and panels call the write
//! contracts too, so every door shares one rule set. Records are
//! `{kind, id}` in input; reads add `label` and `path`. A new file is stored
//! by `store_file`: an agent names it by its `artifact_id`, sends it inline
//! as base64 `content`, or keeps an external document's link. Copying a file
//! document duplicates its clean latest file on the server; the caller does
//! not send one.
use crate::{
    store, AccessGrant, Document, Documents, Draft, Duplicate, Filter, Link, MarkFilter, MarkPatch,
    Marks, MergeSource, Patch, PlannedRevision, Reference, Revision, RevisionInput, Sort, Source,
    WriteError, DOWNLOAD, MANAGE, MERGE, VIEW,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::version;
use bilibi_agent_api::{
    inline_file as encode_inline_file, inline_file_output, Channels, Definitions, Guide, Handler,
    InlineFile, Operation, OperationClient, OperationFuture, PrepareFuture, ReadHandler,
    WriteHandler, DEFINITIONS, INLINE_FILE_BASE64, INLINE_FILE_BYTES, INLINE_READ_BYTES,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_records::Resolved;
use bilibi_tenancy::Scope;
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

static OWNER: OnceLock<Arc<Documents>> = OnceLock::new();
pub(crate) fn bind(owner: Arc<Documents>) -> bilibi_module_registry::Result<()> {
    OWNER.set(owner).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate document operations binding".into(),
        )
    })
}
pub(crate) fn owner() -> bilibi_agent_api::Result<&'static Documents> {
    OWNER.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}

use bilibi_agent_api::Reader;

trait DocumentReader {
    fn relation_id(&mut self, key: &str, nullable: bool) -> Option<Option<i64>>;
    fn date(&mut self, key: &str) -> Option<Option<Date>>;
    fn reference(&self, value: &Value) -> Reference;
}
impl DocumentReader for Reader<'_> {
    fn relation_id(&mut self, key: &str, nullable: bool) -> Option<Option<i64>> {
        let value = self.at().get(key)?;
        match value.as_i64() {
            Some(id) if id > 0 => Some(Some(id)),
            _ if nullable && value.is_null() => Some(None),
            _ => {
                self.refuse(key, "must be a whole number from 1 to 9223372036854775807");
                None
            }
        }
    }
    fn date(&mut self, key: &str) -> Option<Option<Date>> {
        let value = self.text(key)?;
        if value.trim().is_empty() {
            return Some(None);
        }
        match value.trim().parse::<Date>() {
            Ok(date) => Some(Some(date)),
            Err(_) => {
                self.refuse(key, "must be a date, such as 2026-11-02");
                None
            }
        }
    }
    fn reference(&self, value: &Value) -> Reference {
        Reference::new(
            value["kind"].as_str().unwrap_or_default(),
            value["id"].as_str().unwrap_or_default(),
        )
    }
}

/// Custom values from the contract's list of `{key, value, values}` pairs
/// (the input dialect has no free-form object, and each tenant's keys
/// differ). A pair carries exactly one of `value` (a string, or null to
/// clear) and `values` (a several-choices field's codes, empty to clear);
/// validation decides whether that shape suits the field.
fn custom_input(reader: &mut Reader<'_>, key: &str) -> crate::Custom {
    let mut custom = crate::Custom::new();
    let Some(pairs) = reader.at()[key].as_array() else {
        return custom;
    };
    for (index, pair) in pairs.iter().enumerate() {
        let Some(name) = pair["key"].as_str() else {
            continue;
        };
        let value = match (pair.get("value"), pair.get("values")) {
            (Some(value), None) => match value {
                Value::String(_) | Value::Null => value.clone(),
                _ => {
                    reader.refuse(&format!("{key}.{index}.value"), "must be text or null");
                    continue;
                }
            },
            (None, Some(Value::Array(codes))) if codes.iter().all(Value::is_string) => {
                Value::Array(codes.clone())
            }
            (None, Some(_)) => {
                reader.refuse(&format!("{key}.{index}.values"), "must be a list of codes");
                continue;
            }
            (Some(_), Some(_)) => {
                reader.refuse(&format!("{key}.{index}"), "takes value or values, not both");
                continue;
            }
            (None, None) => {
                reader.refuse(&format!("{key}.{index}"), "needs value or values");
                continue;
            }
        };
        custom.insert(name.to_owned(), value);
    }
    custom
}

fn draft(input: &Value) -> bilibi_agent_api::Result<Draft> {
    let mut reader = Reader::new(input, "");
    let source = match reader.text("source").as_deref() {
        None | Some("internal") => Source::Internal,
        Some(_) => Source::External,
    };
    let related = input["related"]
        .as_array()
        .map(|items| items.iter().map(|r| reader.reference(r)).collect())
        .unwrap_or_default();
    let draft = Draft {
        name: reader.text("name"),
        publish_date: reader.date("publish_date").flatten(),
        source,
        artifact_id: reader.text("artifact_id"),
        external_url: reader.text("external_url"),
        category: reader.text("category"),
        sub_category: reader.text("sub_category"),
        document_type: reader.text("document_type"),
        status: reader.text("status"),
        expires_on: reader.date("expires_on").flatten(),
        custom: custom_input(&mut reader, "custom"),
        sync_id: reader.text("sync_id"),
        related_document_id: reader.relation_id("related_document_id", false).flatten(),
        related_revision_id: reader.relation_id("related_revision_id", false).flatten(),
        relation: reader.text("relation"),
        revision_label: reader.text("revision_label"),
        change_log: reader.text("change_log"),
        related,
    };
    reader.done(draft)
}

fn patch(input: &Value) -> bilibi_agent_api::Result<Patch> {
    let mut reader = Reader::new(input, "patch");
    let patch = Patch {
        name: reader.text("name"),
        publish_date: reader.date("publish_date").flatten(),
        category: reader.clearable_text("category"),
        sub_category: reader.clearable_text("sub_category"),
        document_type: reader.clearable_text("document_type"),
        status: reader.text("status"),
        expires_on: reader.date("expires_on"),
        custom: custom_input(&mut reader, "custom"),
        sync_id: reader.clearable_text("sync_id"),
        related_document_id: reader.relation_id("related_document_id", true),
        related_revision_id: reader.relation_id("related_revision_id", true),
        relation: reader.clearable_text("relation"),
    };
    if reader
        .text("publish_date")
        .is_some_and(|v| v.trim().is_empty())
    {
        reader.refuse("publish_date", "can't be blank");
    }
    reader.done(patch)
}

fn revision_input(input: &Value) -> RevisionInput {
    RevisionInput {
        artifact_id: input["artifact_id"].as_str().map(str::to_owned),
        external_url: input["external_url"].as_str().map(str::to_owned),
        revision: input["revision"]
            .as_i64()
            .and_then(|r| i32::try_from(r).ok()),
        change_log: bilibi_agent_api::text_field(input, "change_log"),
        label: input["label"].as_str().map(str::to_owned),
        replaces_revision_id: input["replaces_revision_id"].as_i64(),
    }
}

fn id(input: &Value) -> bilibi_agent_api::Result<i64> {
    Ok(input["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)?)
}
fn record_input(input: &Value) -> Reference {
    Reference::new(
        input["record"]["kind"].as_str().unwrap_or_default(),
        input["record"]["id"].as_str().unwrap_or_default(),
    )
}

/// The file an input carries as base64 `content`, decoded, with its name.
fn inline_file(input: &Value) -> bilibi_agent_api::Result<Option<(Vec<u8>, &str)>> {
    let file_name = input["file_name"].as_str();
    let Some(content) = input["content"].as_str() else {
        return match file_name {
            Some(_) => Err(bilibi_agent_api::invalid("file_name", "goes with content")),
            None => Ok(None),
        };
    };
    if input.get("artifact_id").is_some() {
        return Err(bilibi_agent_api::invalid(
            "content",
            "give content or artifact_id, not both",
        ));
    }
    let file_name = file_name
        .ok_or_else(|| bilibi_agent_api::invalid("file_name", "is needed with content"))?;
    let bytes = STANDARD
        .decode(content)
        .map_err(|_| bilibi_agent_api::invalid("content", "is not valid base64"))?;
    if bytes.len() > INLINE_FILE_BYTES {
        return Err(bilibi_agent_api::invalid(
            "content",
            format!("must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"),
        ));
    }
    Ok(Some((bytes, file_name)))
}

/// Stores inline content through `store_file`, outside the plan's
/// transaction. A refusal is kept for the preview to answer.
async fn store_inline(
    db: &mut Db,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Option<Value>> {
    let Some((bytes, file_name)) = inline_file(input)? else {
        return Ok(None);
    };
    let company = if scope.principal().is_some() {
        if let Some(company) = filing_company(scope, input)? {
            Some(company)
        } else if let Some(id) = input.get("id").and_then(Value::as_i64) {
            Some(owner()?.get(db, scope, id).await?.company_id)
        } else {
            None
        }
    } else {
        None
    };
    let upload = crate::Upload {
        bytes: &bytes,
        file_name,
    };
    let stored = match company {
        Some(company) => {
            owner()?
                .store_file_for_company(db, scope, company, upload)
                .await
        }
        None => owner()?.store_file(db, scope, upload).await,
    };
    match stored {
        Ok(file) => Ok(Some(json!({
            "artifact_id": file.artifact_id,
            "file": {
                "file_name": file.file_name,
                "byte_size": file.byte_size,
                "sha256": file.sha256,
                "max_bytes": INLINE_FILE_BYTES,
            },
        }))),
        Err(error) => match invalid(error, "", "content") {
            bilibi_agent_api::Error::InvalidInput(fields) => Ok(Some(json!({"fields": fields}))),
            error => Err(error),
        },
    }
}

/// The input with inline content replaced by the file stored for it.
fn with_stored_file(input: &Value, stored: Option<&Value>) -> bilibi_agent_api::Result<Value> {
    let mut input = input.clone();
    if inline_file(&input)?.is_none() {
        return Ok(input);
    }
    let stored = stored.ok_or_else(|| {
        bilibi_agent_api::invalid("content", "was not stored; send it through plan and commit")
    })?;
    if let Some(artifact) = stored.get("artifact_id") {
        input["artifact_id"] = artifact.clone();
        return Ok(input);
    }
    Err(bilibi_agent_api::Error::InvalidInput(
        serde_json::from_value(stored["fields"].clone()).map_err(|_| Error::Internal)?,
    ))
}

fn refuse_review_content(input: &Value) -> bilibi_agent_api::Result<()> {
    if input.get("content").is_some() {
        return Err(bilibi_agent_api::invalid(
            "content",
            "cannot go through a review card; use plan and commit",
        ));
    }
    Ok(())
}

/// An owner refusal, typed for every door. Field errors keep their input
/// path (`patch.` for an update); a refused record is a field error on
/// `field`.
pub(crate) fn invalid(error: WriteError, prefix: &str, field: &str) -> bilibi_agent_api::Error {
    match error {
        WriteError::Access(Error::NotFound) | WriteError::NotFound => {
            bilibi_agent_api::Error::NotFound
        }
        WriteError::Access(Error::Forbidden) | WriteError::Forbidden => {
            bilibi_agent_api::Error::Forbidden
        }
        WriteError::Access(error) => error.into(),
        WriteError::Stale => Error::Conflict.into(),
        WriteError::RelatedRefused(message) => bilibi_agent_api::invalid(field, message),
        error @ WriteError::MergeRefused(_) => {
            bilibi_agent_api::invalid("merge", error.to_string())
        }
        WriteError::ReadTooLarge {
            max_bytes,
            byte_size,
        } => bilibi_agent_api::file_too_large(max_bytes, byte_size),
        error @ (WriteError::TooLarge { .. }
        | WriteError::Quarantined
        | WriteError::ScanPending
        | WriteError::Retained
        | WriteError::LegalHold
        | WriteError::Protected) => bilibi_agent_api::invalid("file", error.to_string()),
        WriteError::Invalid(errors) => {
            bilibi_agent_api::invalid_fields(errors.into_iter().map(|e| {
                let field = if prefix.is_empty() || e.field == "company" {
                    e.field.to_owned()
                } else {
                    format!("{prefix}.{}", e.field)
                };
                bilibi_agent_api::FieldError {
                    field,
                    message: e.message,
                }
            }))
        }
    }
}

fn reference(reference: &Reference, resolved: Option<&Resolved>) -> Value {
    let mut value = json!({"kind": reference.kind, "id": reference.id});
    if let Some(resolved) = resolved {
        value["label"] = json!(resolved.label);
        value["path"] = json!(resolved.path);
    }
    value
}
pub(crate) fn record(d: &Document) -> Value {
    json!({
        "id": d.id,
        "name": d.name,
        "publish_date": d.publish_date.to_string(),
        "source": d.source.code(),
        "external_url": d.external_url,
        "category": d.category,
        "sub_category": d.sub_category,
        "document_type": d.document_type,
        "status": d.status,
        "expires_on": d.expires_on.map(|d| d.to_string()),
        "sync_id": d.sync_id,
        "related_document_id": d.related_document_id,
        "related_revision_id": d.related_revision_id,
        "relation": d.relation,
        "revision": d.revision,
        "last_revision_at": d.last_revision_at.to_string(),
        "company_id": d.company_id,
        "created_by": d.created_by,
        "created_by_principal": d.created_by_principal,
        "created_at": d.created_at.to_string(),
        "updated_at": d.updated_at.to_string(),
        "version": d.version,
        "path": crate::web::path(d.id),
    })
}
/// Resolves the document's live renewal reminder state in one batch read.
async fn with_reminder(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    document: &Document,
) -> bilibi_agent_api::Result<Value> {
    let mut value = record(document);
    let reminders = owner()?
        .reminders_on(client, scope, std::slice::from_ref(document))
        .await?;
    value["expiry_reminder"] = reminders
        .get(&document.id)
        .map_or(Value::Null, crate::ExpiryReminder::to_json);
    Ok(value)
}

fn marks_record(marks: Marks) -> Value {
    json!({"favourite": marks.favourite, "following": marks.following})
}
fn with_marks(mut value: Value, marks: Marks) -> Value {
    value["favourite"] = json!(marks.favourite);
    value["following"] = json!(marks.following);
    value
}
fn duplicate_record(duplicate: &Duplicate) -> Value {
    let mut value = record(&duplicate.document);
    value["reasons"] = json!(duplicate
        .reasons
        .iter()
        .map(|reason| reason.code())
        .collect::<Vec<_>>());
    value
}
fn revision_record(document: i64, r: &Revision) -> Value {
    json!({
        "id": r.id,
        "revision": r.revision,
        "name": r.name,
        "file_name": r.file_name,
        "content_type": r.content_type,
        "byte_size": r.byte_size,
        "sha256": r.sha256,
        "external_url": r.external_url,
        "change_log": r.change_log,
        "label": r.label,
        "replaces_revision_id": r.replaces_revision_id,
        "scan_status": r.scan_status.code(),
        "created_by": r.created_by,
        "created_by_principal": r.created_by_principal,
        "created_at": r.created_at.to_string(),
        "download_path": (r.scan_status == crate::ScanStatus::Clean && r.file_name.is_some()).then(|| crate::web::file_path(document, r.revision)),
    })
}
fn draft_record(d: &Draft) -> Value {
    json!({
        "name": d.name,
        "expires_on": d.expires_on.map(|date| date.to_string()),
        "publish_date": d.publish_date.map_or(json!("today"), |d| json!(d.to_string())),
        "source": d.source.code(),
        "artifact_id": d.artifact_id,
        "external_url": d.external_url,
        "category": d.category,
        "sub_category": d.sub_category,
        "document_type": d.document_type,
        "status": d.status.as_ref().map_or(json!("the list's default"), |s| json!(s)),
        "sync_id": d.sync_id,
        "related_document_id": d.related_document_id,
        "related_revision_id": d.related_revision_id,
        "relation": d.relation,
        "revision_label": d.revision_label,
        "change_log": d.change_log,
        "related": d.related.iter().map(|r| reference(r, None)).collect::<Vec<_>>(),
    })
}
fn planned_record(p: &PlannedRevision) -> Value {
    json!({
        "revision": p.revision,
        "label": p.label,
        "replaces_revision_id": p.replaces_revision_id,
        "file_name": p.file_name,
        "external_url": p.external_url,
        "change_log": p.change_log,
    })
}
fn link_record(link: &Link) -> Value {
    json!({"record": reference(&link.record, None), "linked_by": link.linked_by, "linked_by_principal": link.linked_by_principal, "linked_at": link.linked_at.to_string()})
}
fn access_record(grant: &AccessGrant) -> Value {
    json!({
        "id": grant.id,
        "user_id": grant.user_id,
        "view": grant.can_view,
        "download": grant.can_download,
        "manage": grant.can_manage,
        "share": grant.can_share,
        "expires_at": grant.expires_at.map(|t| t.to_string()),
    })
}

pub(crate) async fn filing_zone(
    owner: &Documents,
    db: &bilibi_database::Db,
    scope: &Scope,
    id: i64,
) -> bilibi_agent_api::Result<TimeZone> {
    let company = owner
        .get(db, scope, id)
        .await
        .map_err(|e| invalid(e.into(), "", "id"))?
        .company_id;
    let client = db
        .get()
        .await
        .map_err(|e| invalid(Error::from(e).into(), "", "id"))?;
    store::filing_zone(&**client, scope, company)
        .await
        .map_err(|e| invalid(e.into(), "", "id"))
}

/// A grant or share as read, with the last day it works beside `expires_at`.
pub(crate) fn with_last_day(mut value: Value, end: Option<Timestamp>, zone: &TimeZone) -> Value {
    value["last_day"] = json!(end.map(|end| store::last_day(end, zone).to_string()));
    value
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let reader = Reader::new(input, "");
            let sort = match reader.text("sort").as_deref() {
                Some("name") => Sort::Name,
                Some("publish_date") => Sort::PublishDate,
                Some("created") => Sort::Created,
                _ => Sort::LastRevision,
            };
            let filter = Filter {
                search: reader.text("search").unwrap_or_default(),
                category: reader.text("category"),
                document_type: reader.text("document_type"),
                status: reader.text("status"),
                related: input.get("related").map(|r| reader.reference(r)),
                marked: reader.text("mark").as_deref().and_then(MarkFilter::parse),
                expiry: reader
                    .text("expiry")
                    .as_deref()
                    .and_then(crate::ExpiryFilter::parse),
                retention_due: input["retention_due"].as_bool().unwrap_or(false),
                sort,
                descending: sort != Sort::Name,
                page: input["page"].as_i64().unwrap_or(1).max(1),
                page_size: input["page_size"].as_i64().unwrap_or(25).clamp(1, 100),
            };
            let filter = reader.done(filter)?;
            let owner = owner()?;
            let page = owner.list(db, scope, &filter).await?;
            let ids: Vec<i64> = page.entries.iter().map(|d| d.id).collect();
            let marks = owner.marks(db, scope, &ids).await?;
            let latest = owner.latest_revisions(db, scope, &page.entries).await?;
            let reminders = owner.reminders(db, scope, &page.entries).await?;
            let documents: Vec<Value> = page
                .entries
                .iter()
                .map(|d| {
                    let mut value =
                        with_marks(record(d), marks.get(&d.id).copied().unwrap_or_default());
                    value["expiry_reminder"] = reminders
                        .get(&d.id)
                        .map_or(Value::Null, crate::ExpiryReminder::to_json);
                    if let Some(revision) = latest.get(&d.id) {
                        value["latest_scan_status"] = json!(revision.scan_status.code());
                    }
                    if let (Some(at), Some(object)) =
                        (page.retention_due_at.get(&d.id), value.as_object_mut())
                    {
                        if let Ok(at) = jiff::Timestamp::try_from(*at) {
                            object.insert("retention_due_at".into(), json!(at.to_string()));
                        }
                    }
                    value
                })
                .collect();
            Ok(json!({"documents": documents, "total": page.total, "page": filter.page, "page_size": filter.page_size}).into())
        })
    }
}

struct Get;
impl ReadHandler for Get {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let owner = owner()?;
            let id = id(input)?;
            let document = owner.get(db, scope, id).await?;
            let revisions = owner.revisions(db, scope, id).await?;
            let links = owner.links(db, scope, id).await?;
            let records: Vec<Reference> = links.iter().map(|l| l.record.clone()).collect();
            let named = owner.records().resolve(db, scope, &records).await?;
            let marks = owner.marks(db, scope, &[id]).await?;
            let definitions = owner.custom_fields(db, scope).await?;
            let retention = if owner.may_manage(db, scope).await?
                && owner
                    .granted(db, scope, &[id], "manage")
                    .await?
                    .contains(&id)
            {
                Some(owner.retention_statuses(db, scope, id).await?)
            } else {
                None
            };
            let mut value = with_marks(
                with_reminder(&**db.get().await.map_err(Error::from)?, scope, &document).await?,
                marks.get(&id).copied().unwrap_or_default(),
            );
            value["custom"] = json!(definitions
                .iter()
                .map(|d| {
                    let mut field = json!({
                        "key": d.key,
                        "label": d.label,
                        "type": d.kind.as_str(),
                        "value": document.custom.get(&d.key),
                    });
                    if let Some(target) = &d.target {
                        field["target"] = json!(target);
                    }
                    field
                })
                .collect::<Vec<_>>());
            value["revisions"] = json!(revisions
                .iter()
                .map(|r| {
                    let mut value = revision_record(id, r);
                    if let Some(state) = retention
                        .as_ref()
                        .and_then(|states| states.get(&r.revision))
                    {
                        value["retention"] = json!({
                            "retain_until": state.retain_until
                                .and_then(|at| jiff::Timestamp::try_from(at).ok())
                                .map(|at| at.to_string()),
                            "legal_hold": state.legal_hold,
                            "due": state.due,
                        });
                    }
                    value
                })
                .collect::<Vec<_>>());
            value["related"] = json!(links
                .iter()
                .zip(&named)
                .map(|(l, n)| reference(&l.record, Some(n)))
                .collect::<Vec<_>>());
            Ok(value.into())
        })
    }
}

struct ReadFile;
impl ReadHandler for ReadFile {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let document_id = id(input)?;
            let revision = match input.get("revision") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            bilibi_agent_api::invalid("revision", "must be a positive whole number")
                        })?,
                ),
            };
            let (revision, file) = owner()?
                .read_file_within(db, scope, document_id, revision, INLINE_READ_BYTES)
                .await
                .map_err(|e| invalid(e, "", "id"))?;
            let mut value = encode_inline_file(
                InlineFile {
                    file_name: &file.file_name,
                    content_type: &file.content_type,
                    bytes: &file.bytes,
                    sha256: Some(&file.sha256),
                },
                INLINE_READ_BYTES,
            )?;
            value["document_id"] = json!(document_id);
            value["revision"] = json!(revision);
            Ok(value.into())
        })
    }
}

struct Access;
impl ReadHandler for Access {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let owner = owner()?;
            let grants = owner
                .access(db, scope, id(input)?)
                .await
                .map_err(|e| invalid(e, "", "id"))?;
            let zone = filing_zone(owner, db, scope, id(input)?).await?;
            Ok(json!({"access": grants
                .iter()
                .map(|grant| with_last_day(access_record(grant), grant.expires_at, &zone))
                .collect::<Vec<_>>()})
            .into())
        })
    }
}

fn share_input(input: &Value) -> bilibi_agent_api::Result<crate::ShareInput> {
    let mut reader = Reader::new(input, "");
    let until = reader.date("until").flatten();
    reader.done(crate::ShareInput {
        user_id: input["user_id"].as_i64().unwrap_or_default(),
        can_download: input["download"].as_bool().unwrap_or(false),
        can_manage: input["manage"].as_bool().unwrap_or(false),
        can_share: input["share"].as_bool().unwrap_or(false),
        until,
        email: input["email"].as_bool().unwrap_or(false),
    })
}

struct Share;
impl WriteHandler for Share {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let grant = owner()?
                .preview_share(client, scope, id(input)?, &share_input(input)?)
                .await
                .map_err(|e| invalid(e, "", "user_id"))?;
            Ok(json!({"grants": access_record(&grant)}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let grant = owner()?
                .share(tx, scope, id(input)?, &share_input(input)?)
                .await
                .map_err(|e| invalid(e, "", "user_id"))?;
            let mut value = access_record(&grant.grant);
            if let Some(email) = grant.email {
                value["email"] = json!(email.code());
                if let crate::EmailOutcome::RateLimited(reason) = email {
                    value["email_refused"] = json!(reason);
                }
            }
            Ok(value.into())
        })
    }
}

struct Unshare;
impl WriteHandler for Unshare {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let grant = owner()?
                .preview_unshare(
                    client,
                    scope,
                    id(input)?,
                    input["grant"].as_i64().unwrap_or_default(),
                )
                .await
                .map_err(|e| invalid(e, "", "grant"))?;
            Ok(json!({"removes": access_record(&grant)}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            owner()?
                .unshare(
                    tx,
                    scope,
                    id(input)?,
                    input["grant"].as_i64().unwrap_or_default(),
                )
                .await
                .map_err(|e| invalid(e, "", "grant"))?;
            Ok(json!({"removed": true}).into())
        })
    }
}

struct Create;
impl WriteHandler for Create {
    fn record_name(&self) -> Option<&'static str> {
        Some("Document")
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        // Several document kinds are mounted, so the create verb does not select this one.
        Some(bilibi_agent_api::CreatedRecord {
            kind: crate::RECORD,
            id_pointer: "/id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/documents/{id}",
            "/id",
        ))
    }
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        input["content"].as_str().map_or(0, str::len)
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> Pin<Box<dyn Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>> {
        Box::pin(async move { refuse_review_content(input) })
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(store_inline(db, scope, input))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.preview_prepared(client, scope, input, None)
    }
    fn preview_prepared<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let input = &with_stored_file(input, stored)?;
            let draft = draft(input)?;
            let checked = match filing_company(scope, input)? {
                Some(company) => {
                    owner()?
                        .preview_create_for_company(client, scope, company, &draft)
                        .await
                }
                None => owner()?.preview_create(client, scope, &draft).await,
            }
            .map_err(|e| invalid(e, "", "related"))?;
            let mut creates = draft_record(&checked);
            if let Some(file) = stored.and_then(|stored| stored.get("file")) {
                if let Some(fields) = creates.as_object_mut() {
                    fields.remove("artifact_id");
                }
                creates["file"] = file.clone();
            }
            let mut result = json!({"creates": creates});
            if let Some(plan) = owner()?
                .preview_expiry_plan(
                    client,
                    scope,
                    None,
                    checked.expires_on,
                    checked.expires_on.is_some(),
                )
                .await?
            {
                result["expiry_reminder_plan"] = plan.to_json();
            }
            Ok(result.into())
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
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let input = &with_stored_file(input, stored)?;
            let draft = draft(input)?;
            let document = match filing_company(scope, input)? {
                Some(company) => {
                    owner()?
                        .create_for_company(tx, scope, company, &draft)
                        .await
                }
                None => owner()?.create(tx, scope, &draft).await,
            }
            .map_err(|e| invalid(e, "", "related"))?;
            Ok(with_reminder(tx.sql(), scope, &document).await?.into())
        })
    }
}

struct Update;
impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (id, version, patch) = (id(input)?, version(input)?, patch(input)?);
            let (before, after) = owner()?
                .preview_update(client, scope, id, version, &patch)
                .await
                .map_err(|e| invalid(e, "patch", "patch"))?;
            let mut result = json!({"before": record(&before), "after": record(&after)});
            if let Some(plan) = owner()?
                .preview_expiry_plan(
                    client,
                    scope,
                    Some(&before),
                    after.expires_on,
                    patch.expires_on.is_some(),
                )
                .await?
            {
                result["expiry_reminder_plan"] = plan.to_json();
            }
            Ok(result.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (id, version, patch) = (id(input)?, version(input)?, patch(input)?);
            let document = owner()?
                .update(tx, scope, id, version, &patch)
                .await
                .map_err(|e| invalid(e, "patch", "patch"))?;
            Ok(with_reminder(tx.sql(), scope, &document).await?.into())
        })
    }
}

struct AddRevision;
impl WriteHandler for AddRevision {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "document_revision",
            id_pointer: "/id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        input["content"].as_str().map_or(0, str::len)
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> Pin<Box<dyn Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>> {
        Box::pin(async move { refuse_review_content(input) })
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(store_inline(db, scope, input))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.preview_prepared(client, scope, input, None)
    }
    fn preview_prepared<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let input = &with_stored_file(input, stored)?;
            let (id, version) = (id(input)?, version(input)?);
            let (document, planned) = owner()?
                .preview_revision(client, scope, id, version, &revision_input(input))
                .await
                .map_err(|e| invalid(e, "", "artifact_id"))?;
            Ok(json!({"document": record(&document), "adds": planned_record(&planned)}).into())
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
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let input = &with_stored_file(input, stored)?;
            let (id, version) = (id(input)?, version(input)?);
            let revision = owner()?
                .add_revision(tx, scope, id, version, &revision_input(input))
                .await
                .map_err(|e| invalid(e, "", "artifact_id"))?;
            Ok(revision_record(id, &revision).into())
        })
    }
}

struct LinkRecord;
impl WriteHandler for LinkRecord {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = id(input)?;
            let (document, record_ref, linked) = owner()?
                .preview_link(client, scope, id, &record_input(input))
                .await
                .map_err(|e| invalid(e, "", "record"))?;
            let path = owner()?
                .records()
                .kind(&record_ref.kind)
                .and_then(|kind| kind.path_of(&record_ref.id));
            let mut target = reference(&record_ref, None);
            if let Some(path) = path {
                target["path"] = json!(path);
            }
            Ok(
                json!({"document": record(&document), "links": target, "already_linked": linked})
                    .into(),
            )
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = id(input)?;
            let link = owner()?
                .link(tx, scope, id, &record_input(input))
                .await
                .map_err(|e| invalid(e, "", "record"))?;
            Ok(link_record(&link).into())
        })
    }
}

struct Unlink;
impl WriteHandler for Unlink {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = id(input)?;
            let (document, link) = owner()?
                .preview_unlink(client, scope, id, &record_input(input))
                .await
                .map_err(|e| invalid(e, "", "record"))?;
            Ok(json!({"document": record(&document), "unlinks": link_record(&link)}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = id(input)?;
            let record_ref = record_input(input);
            owner()?
                .unlink(tx, scope, id, &record_ref)
                .await
                .map_err(|e| invalid(e, "", "record"))?;
            Ok(json!({"id": id, "unlinked": reference(&record_ref, None)}).into())
        })
    }
}

struct Delete;
impl WriteHandler for Delete {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/documents"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (id, version) = (id(input)?, version(input)?);
            let document = owner()?
                .preview_delete(client, scope, id, version)
                .await
                .map_err(|e| invalid(e, "", ""))?;
            Ok(json!({"deletes": record(&document), "with_every_revision_up_to": document.revision}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (id, version) = (id(input)?, version(input)?);
            let deleted = owner()?
                .delete(tx, scope, id, version)
                .await
                .map_err(|e| invalid(e, "", ""))?;
            Ok(json!({"id": id, "deleted": true, "files": deleted.files.len()}).into())
        })
    }
}

struct Duplicates;
impl ReadHandler for Duplicates {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let duplicates = owner()?.duplicates(db, scope, id(input)?).await?;
            Ok(
                json!({"duplicates": duplicates.iter().map(duplicate_record).collect::<Vec<_>>()})
                    .into(),
            )
        })
    }
}

struct Mark;
impl WriteHandler for Mark {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (document, marks) = owner()?
                .preview_mark(client, scope, id(input)?, mark_patch(input))
                .await
                .map_err(|e| invalid(e, "", "id"))?;
            Ok(json!({"document": record(&document), "marks": marks_record(marks)}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let marks = owner()?
                .mark(tx, scope, id(input)?, mark_patch(input))
                .await
                .map_err(|e| invalid(e, "", "id"))?;
            Ok(marks_record(marks).into())
        })
    }
}

/// Duplicates a file document's clean latest file before the write's
/// transaction. A link has nothing to store. The same checks as the page:
/// manage, the download grant, a clean scan, and the actor's company.
async fn stage_copy(
    db: &mut Db,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Option<Value>> {
    let source = {
        let client = db.get().await.map_err(Error::from)?;
        owner()?
            .get_on(&**client, scope, id(input)?)
            .await
            .map_err(bilibi_agent_api::Error::from)?
    };
    db.release();
    if source.source != Source::Internal {
        return Ok(None);
    }
    match owner()?.copy_file(db, scope, source.id).await {
        Ok(file) => Ok(Some(json!({
            "artifact_id": file.artifact_id,
            "file": {
                "file_name": file.file_name,
                "byte_size": file.byte_size,
                "sha256": file.sha256,
            },
        }))),
        Err(error) => match invalid(error, "", "file") {
            bilibi_agent_api::Error::InvalidInput(fields) => Ok(Some(json!({"fields": fields}))),
            error => Err(error),
        },
    }
}

/// The duplicate `stage_copy` stored, or a field refusal from that store.
fn staged_copy(stored: Option<&Value>) -> bilibi_agent_api::Result<Option<&str>> {
    let Some(stored) = stored else {
        return Ok(None);
    };
    if let Some(artifact) = stored.get("artifact_id").and_then(Value::as_str) {
        return Ok(Some(artifact));
    }
    Err(bilibi_agent_api::Error::InvalidInput(
        serde_json::from_value(stored["fields"].clone()).map_err(|_| Error::Internal)?,
    ))
}

struct Copy;
impl WriteHandler for Copy {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: crate::RECORD,
            id_pointer: "/id",
        })
    }
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/documents/{id}",
            "/id",
        ))
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(stage_copy(db, scope, input))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.preview_prepared(client, scope, input, None)
    }
    fn preview_prepared<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let artifact = staged_copy(stored)?;
            let draft = owner()?
                .preview_copy(client, scope, id(input)?, artifact)
                .await
                .map_err(|e| invalid(e, "", "file"))?;
            let mut creates = draft_record(&draft);
            if let Some(file) = stored.and_then(|stored| stored.get("file")) {
                if let Some(fields) = creates.as_object_mut() {
                    fields.remove("artifact_id");
                }
                creates["file"] = file.clone();
            }
            Ok(json!({"creates": creates}).into())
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
        stored: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let document = owner()?
                .copy(tx, scope, id(input)?, staged_copy(stored)?)
                .await
                .map_err(|e| invalid(e, "", "file"))?;
            Ok(record(&document).into())
        })
    }
}

fn mark_patch(input: &Value) -> MarkPatch {
    MarkPatch {
        favourite: input["favourite"].as_bool(),
        following: input["following"].as_bool(),
    }
}
/// The survivor and the documents merged into it, each with the version the
/// caller read.
fn merge_input(input: &Value) -> bilibi_agent_api::Result<(MergeSource, Vec<MergeSource>)> {
    let named = |value: &Value| -> bilibi_agent_api::Result<MergeSource> {
        Ok(MergeSource {
            id: value["id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?,
            version: value["version"]
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or(Error::Invalid)?,
        })
    };
    let survivor = named(input)?;
    let sources = input["merge"]
        .as_array()
        .ok_or(Error::Invalid)?
        .iter()
        .map(named)
        .collect::<bilibi_agent_api::Result<Vec<_>>>()?;
    Ok((survivor, sources))
}

struct Merge;
impl WriteHandler for Merge {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (survivor, sources) = merge_input(input)?;
            let plan = owner()?
                .preview_merge(client, scope, survivor, &sources)
                .await
                .map_err(|e| invalid(e, "", "merge"))?;
            Ok(json!({
                "survivor": record(&plan.survivor),
                "removes": plan.sources.iter().map(record).collect::<Vec<_>>(),
                "revisions_moved": plan.revisions,
                "links_added": plan.links,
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
            let (survivor, sources) = merge_input(input)?;
            let merged = owner()?
                .merge(tx, scope, survivor, &sources)
                .await
                .map_err(|e| invalid(e, "", "merge"))?;
            let mut value = record(&merged.survivor);
            value["removed"] = json!(merged.removed);
            value["revisions_moved"] = json!(merged.revisions);
            Ok(value.into())
        })
    }
}

// ---- Schemas ----------------------------------------------------------------

fn reference_schema(description: &str) -> Value {
    json!({"type":"object","required":["kind","id"],"description":description,"properties":{
        "kind":{"type":"string","maxLength":100},
        "id":{"type":"string","maxLength":64}
    }})
}
/// `company_id` is only for a system principal. A person who sets it is refused
/// before the company is read. Omitting it files under the desk.
fn filing_company(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<Option<i64>> {
    match input.get("company_id") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let id = value
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| bilibi_agent_api::invalid("company_id", "must name a company"))?;
            if scope.principal().is_none() {
                return Err(bilibi_agent_api::Error::Forbidden);
            }
            Ok(Some(id))
        }
    }
}

fn create_schema() -> Value {
    json!({"type":"object","properties":{
        "name":{"type":"string","maxLength":255,"description":"1–255 characters; the file's name when omitted."},
        "company_id":{"type":"integer","minimum":1,"description":"Only a system principal may set this: a company its core.document.manage grant names. Omit it to file under your desk. A person who sets it is refused."},
        "publish_date":{"type":"string","format":"date","description":"Today where the filing company is when omitted."},
        "source":{"type":"string","enum":["internal","external"],"description":"internal (a stored file, the default) or external (an https link)."},
        "content":{"type":"string","writeOnly":true,"maxLength":INLINE_FILE_BASE64,"description":"An internal document's file, sent here as standard base64, at most 8 MiB (8388608 bytes) decoded, with file_name and without artifact_id. Use plan and commit, sending content in both; plan does not echo it."},
        "file_name":{"type":"string","maxLength":255,"description":"The name of the file in content, with its extension."},
        "artifact_id":{"type":"string","maxLength":64,"description":"An internal document's file already stored. On /api/v1 (including bilibi-axi): do not use this to send a file; send it as content (at most 8 MiB decoded). On MCP: send content, or, for a larger file (at most 64 MiB) and only if you hold the connection's bearer token, POST it to the MCP-only /mcp/uploads?file_name=... as application/octet-stream and give the artifact_id it answers."},
        "external_url":{"type":"string","maxLength":2000,"description":"An external document's https link."},
        "category":{"type":"string","maxLength":64,"x-bilibi-picklist":crate::LIST_CATEGORY,"description":"A code of the core.document.category pick-list."},
        "sub_category":{"type":"string","maxLength":64,"x-bilibi-picklist":crate::LIST_SUB_CATEGORY,"description":"A code of core.document.sub_category under the category."},
        "document_type":{"type":"string","maxLength":64,"x-bilibi-picklist":crate::LIST_TYPE,"description":"A code of core.document.type."},
        "status":{"type":"string","maxLength":64,"x-bilibi-picklist":crate::LIST_STATUS,"description":"A code of core.document.status; the list's default when omitted."},
        "expires_on":{"type":"string","format":"date","description":"When the document expires. Check expiry_reminder after saving to see whether you have a task."},
        "custom":custom_schema(),
        "sync_id":{"type":"string","maxLength":255,"description":"Optional external integration identifier, unique within this tenant."},
        "related_document_id":{"type":"integer","minimum":1,"maximum":i64::MAX,"description":"A document you may view."},
        "related_revision_id":{"type":"integer","minimum":1,"maximum":i64::MAX,"description":"Optional revision ID belonging to related_document_id."},
        "relation":{"type":"string","enum":["supersedes","replaces"],"description":"How this document relates to related_document_id."},
        "revision_label":{"type":"string","maxLength":100,"description":"Optional label for revision 1."},
        "change_log":{"type":"string","maxLength":2000,"description":"Revision 1's change log; \"Document created\" when omitted."},
        "related":{"type":"array","description":"Records the document relates to, from base.records.search.","items":reference_schema("A record: its kind and id.")}
    }})
}
fn update_schema() -> Value {
    json!({"type":"object","required":["id","version","patch"],"properties":{
        "id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1,"description":"The stored version; a changed document refuses the save."},
        "patch":{"type":"object","description":"Only the fields to change. An empty string clears a field that may be empty. The revision and files change only through core.document.add_revision.","properties":{
            "name":{"type":"string","maxLength":255},
            "publish_date":{"type":"string","format":"date"},
            "category":{"type":"string","maxLength":64,"description":"A new category clears a sub-category you do not name."},
            "sub_category":{"type":"string","maxLength":64},
            "document_type":{"type":"string","maxLength":64},
            "status":{"type":"string","maxLength":64},
            "expires_on":{"type":"string","maxLength":10,"description":"A date such as 2026-12-31. An empty string clears the date and reminder. Check expiry_reminder after saving."},
            "custom":custom_schema(),
            "sync_id":{"type":"string","maxLength":255,"description":"Empty clears it; unique within this tenant."},
            "related_document_id":{"type":"integer","minimum":1,"maximum":i64::MAX,"nullable":true,"description":"Null clears the whole relation. Changing the document without specifying a revision clears the old revision."},
            "related_revision_id":{"type":"integer","minimum":1,"maximum":i64::MAX,"nullable":true,"description":"Optional revision ID belonging to the related document. Null clears the revision."},
            "relation":{"type":"string","enum":["","supersedes","replaces"],"description":"Specify a kind when adding a relation. Empty clears the whole relation."}
        }}
    }})
}
fn custom_schema() -> Value {
    json!({"type":"array","description":"The tenant's custom fields as {key, value} or {key, values} pairs; find the keys, types, pick-lists and record kinds with base.custom_fields.list. A record field's value is the record's ID. An empty or null value clears a field.","items":{"type":"object","required":["key"],"properties":{
        "key":{"type":"string","maxLength":40},
        "value":{"type":"string","maxLength":2000,"nullable":true,"description":"Every field but several choices: the text, number, date, true or false, pick-list code, or record ID. Null clears it."},
        "values":{"type":"array","items":{"type":"string","maxLength":64},"description":"For a several-choices field, the pick-list codes; an empty list clears it."}
    }}})
}
fn revision_schema() -> Value {
    json!({"type":"object","required":["id","version","change_log"],"properties":{
        "id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1},
        "content":{"type":"string","writeOnly":true,"maxLength":INLINE_FILE_BASE64,"description":"An internal document's new file, sent here as standard base64, at most 8 MiB (8388608 bytes) decoded, with file_name and without artifact_id. Use plan and commit, sending content in both; plan does not echo it."},
        "file_name":{"type":"string","maxLength":255,"description":"The name of the file in content, with its extension."},
        "artifact_id":{"type":"string","maxLength":64,"description":"An internal document's new file already stored. On /api/v1 (including bilibi-axi): do not use this to send a file; send it as content (at most 8 MiB decoded). On MCP: send content, or, for a larger file (at most 64 MiB) and only if you hold the connection's bearer token, POST it to the MCP-only /mcp/uploads?file_name=... as application/octet-stream and give the artifact_id it answers."},
        "external_url":{"type":"string","maxLength":2000,"description":"An external document's new https link."},
        "revision":{"type":"integer","minimum":1,"description":"Above the latest; the latest plus one when omitted."},
        "change_log":{"type":"string","maxLength":2000,"description":"What changed, 1–2,000 characters."},
        "label":{"type":"string","maxLength":100,"description":"Optional revision label."},
        "replaces_revision_id":{"type":"integer","minimum":1,"description":"An earlier revision ID of this document."}
    }})
}
fn link_schema() -> Value {
    json!({"type":"object","required":["id","record"],"properties":{
        "id":{"type":"integer","minimum":1},
        "record":reference_schema("A record from base.records.search: its kind and id.")
    }})
}
fn share_schema() -> Value {
    json!({"type":"object","required":["id","user_id"],"properties":{
        "id":{"type":"integer","minimum":1},
        "user_id":{"type":"integer","minimum":1,"description":"The active account to share with: not yourself, and not the document's creator unless you are the creator."},
        "download":{"type":"boolean","description":"Allow file downloads as well as metadata viewing; only when your own access allows downloads."},
        "manage":{"type":"boolean","description":"Allow document changes; only when your own access allows managing."},
        "share":{"type":"boolean","description":"Allow changing this document's access."},
        "until":{"type":"string","format":"date","description":"The last day the access works, on the filing company's calendar; it does not expire when omitted. Required, and no later than your own last day, when your own access ends."},
        "email":{"type":"boolean","description":"Email the person a link to the document after the change commits. The link opens it only for their account, while the access lasts."}
    }})
}
fn unshare_schema() -> Value {
    json!({"type":"object","required":["id","grant"],"properties":{
        "id":{"type":"integer","minimum":1},
        "grant":{"type":"integer","minimum":1,"description":"The access grant ID returned by core.document.access."}
    }})
}
fn mark_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"integer","minimum":1},
        "favourite":{"type":"boolean","description":"Your own favourite mark; unchanged when omitted."},
        "following":{"type":"boolean","description":"Follow the document to be notified of new revisions; unchanged when omitted."}
    }})
}
fn copy_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The document to copy. A file document copies its own latest file when that file is clean. Do not send a file."}
    }})
}
fn merge_schema() -> Value {
    json!({"type":"object","required":["id","version","merge"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The document that stays."},
        "version":{"type":"integer","minimum":1,"description":"The survivor's stored version."},
        "merge":{"type":"array","description":"One to twenty duplicates to merge into it; each is removed.","items":{"type":"object","required":["id","version"],"properties":{
            "id":{"type":"integer","minimum":1},
            "version":{"type":"integer","minimum":1}
        }}}
    }})
}
fn version_schema() -> Value {
    json!({"type":"object","required":["id","version"],"properties":{
        "id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1}
    }})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn read_file_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The document's ID."},
        "revision":{"type":"integer","minimum":1,"description":"The revision number to read; the latest revision when omitted."}
    }})
}
fn read_file_output() -> Value {
    inline_file_output("One clean revision's file, with document_id and revision.")
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "search":{"type":"string","maxLength":200,"description":"Part of the name."},
        "category":{"type":"string","maxLength":64},
        "document_type":{"type":"string","maxLength":64},
        "status":{"type":"string","maxLength":64},
        "related":reference_schema("Only documents linked to this record."),
        "mark":{"type":"string","enum":["favourites","following"],"description":"Only your own favourites or the documents you follow."},
        "expiry":{"type":"string","enum":["expired","soon","needs_reminder"],"description":"Only documents past their expiry date, expiring within 30 days, or needing a renewal reminder."},
        "retention_due":{"type":"boolean","description":"Only private documents you may manage where every file revision is clean and past its retention window, and no revision is pinned or under legal hold. Returns the latest elapsed deadline as retention_due_at."},
        "sort":{"type":"string","enum":["last_revision","name","publish_date","created"],"description":"Newest revision first by default."},
        "page":{"type":"integer","minimum":1},
        "page_size":{"type":"integer","minimum":1,"maximum":100}
    }})
}
fn document_output() -> Value {
    json!({"type":"object","description":"A document: id, name, publish_date, source, external_url, category, sub_category, document_type, status, expires_on, sync_id, related_document_id, related_revision_id, relation, revision, last_revision_at, company_id, created_by, created_by_principal (set when a system principal filed it; created_by is then 0), created_at, updated_at, version and path. expiry_reminder is null without a date, otherwise its status is missing, stale, private, unavailable, open or closed (with optional reason on missing/stale; visible tasks include activity_id, assignee_user_id, due_at, reminder_minutes, alerts_can_run and site_reminders_off). get adds revisions (newest first, each with scan_status; download_path for browser download on clean files, and manager-visible Base retention state; use core.document.read_file to read a clean file inline) and related records {kind, id, label, path}."})
}
fn list_output() -> Value {
    json!({"type":"object","description":"documents (each with expiry_reminder, latest_scan_status and, when due, retention_due_at), total, page and page_size."})
}
fn set_reminder_schema() -> Value {
    json!({"type":"object","required":["id","version"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The document's ID."},
        "version":{"type":"integer","minimum":1,"description":"The document's stored version."},
        "assignee_user_id":{"type":"integer","minimum":1,"description":"Active staff account with access to this document. Defaults to you."}
    }})
}
fn upload_link_schema() -> Value {
    json!({"type":"object","properties":{
        "file_name":{"type":"string","maxLength":255,"description":"The file's name with its extension; Documents checks the type it names."}
    },"required":["file_name"]})
}
fn upload_link_output() -> Value {
    json!({"type":"object","x-one-time-secret":true,"description":"The commit returns the upload URL once. It accepts one file and expires."})
}
fn review_output() -> Value {
    json!({"type":"object","description":"The review shows what will change; the commit returns the result."})
}

struct CreateUploadLink;
impl WriteHandler for CreateUploadLink {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let file_name = input["file_name"].as_str().unwrap_or_default();
            let sql = client.sql_client().await?;
            let planned = owner()?
                .preview_upload_link(sql, scope, file_name)
                .await
                .map_err(|error| invalid(error, "", "file_name"))?;
            Ok(json!({
                "creates": "upload link",
                "file_name": planned.file_name,
                "expires_in_minutes": planned.expires_in_minutes,
                "max_bytes": planned.max_bytes,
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
            let file_name = input["file_name"].as_str().unwrap_or_default();
            let link = owner()?
                .create_upload_link(tx, scope, file_name)
                .await
                .map_err(|error| invalid(error, "", "file_name"))?;
            Ok(json!({
                "url": link.url,
                "file_name": link.file_name,
                "expires_at": link.expires_at,
                "max_bytes": link.max_bytes,
                "notice": "This link works once and expires. Anyone who has it can upload one file as you until it is used.",
            })
            .into())
        })
    }
}

struct SetReminder;
impl WriteHandler for SetReminder {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/documents/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let assignee = input.get("assignee_user_id").and_then(Value::as_i64);
            let plan = owner()?
                .preview_set_reminder(client, scope, id(input)?, version(input)?, assignee)
                .await
                .map_err(|e| invalid(e, "", "assignee_user_id"))?;
            let mut result = json!({
                "document_id": plan.document.id,
                "expires_on": plan.document.expires_on.map(|d| d.to_string()),
                "assignee_user_id": plan.assignee_user_id,
                "due_at": plan.due_at.to_string(),
                "replaces_existing": plan.replaces_existing,
            });
            if let Some(alerts) = plan.alerts_can_run {
                result["alerts_can_run"] = json!(alerts);
            }
            if let Some(off) = plan.site_reminders_off {
                result["site_reminders_off"] = json!(off);
            }
            Ok(result.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let assignee = input.get("assignee_user_id").and_then(Value::as_i64);
            let document = owner()?
                .set_reminder(tx, scope, id(input)?, version(input)?, assignee)
                .await
                .map_err(|e| invalid(e, "", "assignee_user_id"))?;
            Ok(with_reminder(tx.sql(), scope, &document).await?.into())
        })
    }
}

static LIST: List = List;
static GET: Get = Get;
static READ_FILE: ReadFile = ReadFile;
static ACCESS: Access = Access;
static SHARE: Share = Share;
static UNSHARE: Unshare = Unshare;
static CREATE: Create = Create;
static UPDATE: Update = Update;
static ADD_REVISION: AddRevision = AddRevision;
static LINK: LinkRecord = LinkRecord;
static UNLINK: Unlink = Unlink;
static DELETE: Delete = Delete;
static DUPLICATES: Duplicates = Duplicates;
static MARK: Mark = Mark;
static COPY: Copy = Copy;
static MERGE_HANDLER: Merge = Merge;
static CREATE_UPLOAD_LINK: CreateUploadLink = CreateUploadLink;
static SET_REMINDER: SetReminder = SetReminder;
const KEYWORDS: &[&str] = &[
    "document",
    "file",
    "revision",
    "agreement",
    "attachment",
    "crm",
];
inventory::submit! { Contribution::new(DEFINITIONS, "core/document.operations", Provenance { module: crate::MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "core.document.list", title: "List documents", summary: "Documents you may see, including private documents past all file retention windows and clear of holds and pinned revisions.", keywords: &["document", "file", "revision", "agreement", "attachment", "crm", "find a file", "look for a signed contract"], capability: VIEW, input: list_schema, output: list_output, handler: Handler::Read(&LIST), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.get", title: "Read a document", summary: "One document with its revisions and related records.", keywords: KEYWORDS, capability: VIEW, input: get_schema, output: document_output, handler: Handler::Read(&GET), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.read_file", title: "Read a document file", summary: "Read a clean revision's file inline (UTF-8 text or base64, up to 4 MiB). Needs core.document.download and download permission on the document.", keywords: KEYWORDS, capability: DOWNLOAD, input: read_file_schema, output: read_file_output, handler: Handler::Read(&READ_FILE), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.access", title: "List document access", summary: "The people explicitly allowed to use one document. Needs sharing permission on that document.", keywords: KEYWORDS, capability: VIEW, input: get_schema, output: review_output, handler: Handler::Read(&ACCESS), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.share", title: "Share a document", summary: "Give an active account explicit document access.", keywords: &["document", "file", "revision", "agreement", "attachment", "crm", "let a colleague see a file"], capability: MANAGE, input: share_schema, output: review_output, handler: Handler::SafeWrite(&SHARE), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.unshare", title: "Remove document access", summary: "Remove one explicit access grant. You cannot remove your own grant.", keywords: KEYWORDS, capability: MANAGE, input: unshare_schema, output: review_output, handler: Handler::SafeWrite(&UNSHARE), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.create", title: "Create a document", summary: "A document from a file you stored or send, or an external https link, optionally related to records. A system principal may set company_id to a company its grant names.", keywords: &["document", "file", "revision", "agreement", "attachment", "crm", "attach a file", "upload a document", "keep a PDF or photo with a customer"], capability: MANAGE, input: create_schema, output: review_output, handler: Handler::SafeWrite(&CREATE), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.upload_link", title: "Make a short-lived upload link", summary: "A single-use URL that accepts one file without the connection's bearer token, for an AI app whose client cannot send raw HTTP. The file still follows the Documents type, size, scan and permission rules.", keywords: KEYWORDS, capability: MANAGE, input: upload_link_schema, output: upload_link_output, handler: Handler::SafeWrite(&CREATE_UPLOAD_LINK), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.update", title: "Change a document", summary: "Change the fields named in patch, using the stored version.", keywords: KEYWORDS, capability: MANAGE, input: update_schema, output: review_output, handler: Handler::SafeWrite(&UPDATE), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.reminder.set", title: "Set or assign a renewal reminder", summary: "Create or hand over the renewal reminder task for an expiring document to an active colleague with access to it.", keywords: &["document", "expiry", "renewal", "reminder", "cover", "assign"], capability: MANAGE, input: set_reminder_schema, output: review_output, handler: Handler::SafeWrite(&SET_REMINDER), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.add_revision", title: "Add a revision", summary: "A new file (or link) for a document, with a change log.", keywords: KEYWORDS, capability: MANAGE, input: revision_schema, output: review_output, handler: Handler::SafeWrite(&ADD_REVISION), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.link", title: "Relate a document to a record", summary: "Link a document to a record in any area, such as a company or a contact.", keywords: KEYWORDS, capability: MANAGE, input: link_schema, output: review_output, handler: Handler::SafeWrite(&LINK), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.unlink", title: "Remove a document's link to a record", summary: "The document stays; only its link to the record goes.", keywords: KEYWORDS, capability: MANAGE, input: link_schema, output: review_output, handler: Handler::SafeWrite(&UNLINK), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.duplicates", title: "Find duplicate documents", summary: "Other documents you may see with the same file, link or name as this one.", keywords: KEYWORDS, capability: VIEW, input: get_schema, output: list_output, handler: Handler::Read(&DUPLICATES), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.mark", title: "Favourite or follow a document", summary: "Set your own favourite and follow marks. Followers are notified of new revisions.", keywords: KEYWORDS, capability: VIEW, input: mark_schema, output: review_output, handler: Handler::SafeWrite(&MARK), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.copy", title: "Copy a document", summary: "A new document with the latest revision only. A clean file is duplicated for you. Only you can see the copy until you share it.", keywords: KEYWORDS, capability: MANAGE, input: copy_schema, output: review_output, handler: Handler::SafeWrite(&COPY), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.merge", title: "Merge duplicate documents", summary: "Merge duplicates into one survivor: revisions, links, access of active accounts and marks are combined and the duplicates are removed.", keywords: KEYWORDS, capability: MERGE, input: merge_schema, output: review_output, handler: Handler::SafeWrite(&MERGE_HANDLER), channels: Channels::Every, step_up: &[] },
        Operation { key: "core.document.delete", title: "Delete a document", summary: "Remove a document with every revision and file, using the stored version.", keywords: KEYWORDS, capability: MANAGE, input: version_schema, output: review_output, handler: Handler::SafeWrite(&DELETE), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.document", title: "Documents", summary: "The shared document library: files and links with revisions and explicit access.", keywords: KEYWORDS, capability: VIEW, body: include_str!("../guide.md") }],
}) }
