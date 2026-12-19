//! Disposable-database walkthrough proving additive Platform contract file-upload
//! support across `base/ui`, `base/agent_api`, and `base/media`:
//! 1. `Uploads::ready` borrows completed entries without draining; `consume`
//!    clears them only after a successful submission.
//! 2. `PageContracts::submit_with_files` inside `page_write::during(Permit::Contracts(...))`
//!    stages and binds multiple private attachments through
//!    `Media::upload_attachments_for_plan` + `Media::submit_attachments` in one step.
//! 3. Refusal of an active, disallowed, or oversized second file in a multi-file
//!    batch returns `AttachmentBatchError::File { index: 1, .. }` and leaves zero
//!    disk files and zero draft rows.
//! 4. `Media::inspect_attachments` validates read-only with zero disk/DB writes,
//!    refuses impersonated scopes, and enforces `ScanningRequired` when
//!    `media.scan.policy = "required"` without a bound scanner.
//! 5. Revoked authority causes `reprove_stage_scope` to reject staging with zero
//!    leftover drafts or disk files (including mid-batch revocation cleanup).
//! 6. Shared inline base64 helpers enforce `INLINE_FILE_BASE64` before decoding,
//!    `INLINE_FILE_BYTES` total, `MAX_CONTRACT_FILES`, `writeOnly` scrubbing,
//!    `refuse_review_files`, mutual exclusion of uploaded + inline files, AI
//!    Connect parity through `Plans::preview`/`Plans::commit`, and boot-time
//!    rejection of `accepts_files() && !prepares()`.
//! 7. A handler implements only `prepare_with_files`, and its files are saved
//!    from a page and over AI Connect. An AI caller reads why a file was
//!    refused. A write whose files were not stored is refused at every door:
//!    plan and commit, a page submit, a step linked to a new record, and a
//!    queued job. Boot refuses a file list `inline_file_len` does not count.
//!
//! Never prints credentials.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{
    decode_inline_files, has_inline_files, inline_files_len, inline_files_schema, invalid,
    job::JobContracts,
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    refuse_review_files, schema, Channels, ContractFileRef, CreatedRecord, Definitions,
    Error as AgentError, Handler, Operation, OperationClient, OperationFuture, PlanReferences,
    PrepareFuture, Registry, WriteHandler, DEFINITIONS, INLINE_FILE_BASE64, INLINE_FILE_BYTES,
    MAX_CONTRACT_FILES, SIGNED_IN,
};
use bilibi_base::{authz::grants::Grants, session::Sessions};
use bilibi_database::{
    page_write::{self, Event},
    Db, Error as DbError, MutationBoundary, MutationTransaction,
};
use bilibi_media::{
    AttachmentBatchError, AttachmentState, AttachmentSubject, Error as MediaError, Media, Rules,
    Subject, SubjectAction, SubjectOwner, UploadRef, SERVICE as MEDIA_SERVICE, SUBJECTS,
};
use bilibi_module_registry::{
    contributions::{PageWrites, Pending, PAGE_WRITES},
    Catalog, Consumer, Contribution, Layer, Module, Provenance, RegistryError, Service,
};
use bilibi_queue::{
    Config, Execution, Executor, Handler as JobHandler, HandlerBinding, HandlerFuture,
    HandlerService, Outcome, Queue, State, Worker,
};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
use bilibi_ui::upload::{ClientEntry, UploadBudget, UploadSpec, Uploads};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type WalkthroughResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SUBJECT_KIND: &str = "walkthrough.contract_ticket";
const PAGE_SERVICE: &str = "base/media.pages";
const OP_ATTACH: &str = "base.media.walkthrough_attach";
const OP_PLAIN: &str = "base.media.walkthrough_plain";
const OP_OPEN: &str = "base.media.walkthrough_open";
const OP_FORGETFUL: &str = "base.media.walkthrough_forgetful";
const TICKET_RECORD: &str = "walkthrough_ticket";

/// Tiny valid 1x1 PNG.
const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;

static MEDIA_HANDLE: OnceLock<Arc<Media>> = OnceLock::new();
static PREPARE_CALLS: AtomicUsize = AtomicUsize::new(0);
static FORGETFUL_COMMITS: AtomicUsize = AtomicUsize::new(0);

fn media_handle() -> bilibi_agent_api::Result<&'static Arc<Media>> {
    MEDIA_HANDLE.get().ok_or(DbError::Internal.into())
}

struct Tickets;
impl SubjectOwner for Tickets {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let action = format!("{action:?}").to_lowercase();
            let live = client
                .query_opt(
                    "SELECT 1 FROM walkthrough_contract_tickets \
                     WHERE id=$1 AND tenant_id=$2 AND open AND NOT ($3 = ANY(denied))",
                    &[&subject_id, &scope.tenant(), &action],
                )
                .await?;
            live.map(|_| ()).ok_or(DbError::Forbidden)
        })
    }
}
static TICKETS: Tickets = Tickets;
inventory::submit! {
    Contribution::new(
        SUBJECTS,
        SUBJECT_KIND,
        Provenance { module: "base/media", source: file!(), line: line!() },
        &Subject { owner: &TICKETS },
    )
}

fn batch_err_to_agent(err: AttachmentBatchError) -> AgentError {
    match err {
        AttachmentBatchError::File {
            index,
            filename,
            error,
        } => invalid(&format!("files.{index}"), format!("{filename}: {error}")),
        AttachmentBatchError::Batch(MediaError::Database(db)) => db.into(),
        AttachmentBatchError::Batch(other) => invalid("files", other.to_string()),
    }
}

fn attach_rules(input: &Value) -> Rules {
    Rules {
        max_bytes: input.get("max_bytes").and_then(Value::as_u64),
        allowed_mime_types: None,
    }
}

struct AttachWrite;
impl WriteHandler for AttachWrite {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn uses_selected_work_company(&self) -> bool {
        false
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        inline_files_len(input, "files")
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepares_preview_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let decoded = decode_inline_files(input, "files", 5)?;
            if decoded.is_empty() {
                return Ok(None);
            }
            let ticket_id = input["ticket_id"]
                .as_str()
                .ok_or_else(|| invalid("ticket_id", "is required"))?;
            let refs: Vec<UploadRef<'_>> = decoded
                .iter()
                .map(|file| UploadRef::from(file.as_ref()))
                .collect();
            let inspected = media_handle()?
                .inspect_attachments(
                    db,
                    scope,
                    AttachmentSubject {
                        kind: SUBJECT_KIND,
                        id: ticket_id,
                    },
                    &refs,
                    &attach_rules(input),
                )
                .await
                .map_err(batch_err_to_agent)?;
            let summary: Vec<Value> = inspected
                .into_iter()
                .map(|item| {
                    json!({
                        "file_name": item.filename,
                        "mime_type": item.mime_type,
                        "file_size": item.file_size,
                    })
                })
                .collect();
            Ok(Some(json!({ "inspected": summary })))
        })
    }
    fn accepts_references(&self) -> &'static [(&'static str, &'static str)] {
        &[("ticket_id", TICKET_RECORD)]
    }
    fn preview_dependent<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
        _references: &'a PlanReferences,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({ "ticket_id": "new" }).into()) })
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
        Box::pin(async move { refuse_review_files(input, "files") })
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
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let ticket_id = input["ticket_id"]
                .as_str()
                .ok_or_else(|| invalid("ticket_id", "is required"))?;
            let live = client
                .query_opt(
                    "SELECT 1 FROM walkthrough_contract_tickets WHERE id=$1 AND tenant_id=$2 AND open",
                    &[&ticket_id, &scope.tenant()],
                )
                .await?;
            if live.is_none() {
                return Err(AgentError::NotFound);
            }
            if has_inline_files(input, "files") && prepared.is_none() {
                return Err(invalid("files", "inline files were not inspected"));
            }
            Ok(json!({
                "ticket_id": ticket_id,
                "inspected": prepared.and_then(|v| v.get("inspected")).cloned().unwrap_or(json!([])),
            })
            .into())
        })
    }
    fn prepares(&self) -> bool {
        true
    }
    fn prepares_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn prepare_with_files<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        authority: &'a dyn PlanAuthority,
        files: &'a [ContractFileRef<'a>],
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            PREPARE_CALLS.fetch_add(1, Ordering::SeqCst);
            let ticket_id = input["ticket_id"]
                .as_str()
                .ok_or_else(|| invalid("ticket_id", "is required"))?;
            let decoded = if files.is_empty() {
                decode_inline_files(input, "files", 5)?
            } else {
                Vec::new()
            };
            let refs: Vec<UploadRef<'_>> = if !files.is_empty() {
                files.iter().copied().map(UploadRef::from).collect()
            } else {
                decoded
                    .iter()
                    .map(|file| UploadRef::from(file.as_ref()))
                    .collect()
            };
            if refs.is_empty() {
                return Ok(None);
            }
            let staged = media_handle()?
                .upload_attachments_for_plan(
                    db,
                    scope,
                    authority,
                    AttachmentSubject {
                        kind: SUBJECT_KIND,
                        id: ticket_id,
                    },
                    &refs,
                    &attach_rules(input),
                )
                .await
                .map_err(batch_err_to_agent)?;
            let ids: Vec<String> = staged.into_iter().map(|a| a.public_id).collect();
            Ok(Some(json!({ "public_ids": ids })))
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
            let ticket_id = input["ticket_id"]
                .as_str()
                .ok_or_else(|| invalid("ticket_id", "is required"))?;
            let ids: Vec<&str> = prepared
                .and_then(|v| v.get("public_ids"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let submitted = if ids.is_empty() {
                Vec::new()
            } else {
                media_handle()?
                    .submit_attachments(
                        tx,
                        scope,
                        AttachmentSubject {
                            kind: SUBJECT_KIND,
                            id: ticket_id,
                        },
                        &ids,
                    )
                    .await
                    .map_err(|error| match error {
                        MediaError::Database(db) => db.into(),
                        other => invalid("files", other.to_string()),
                    })?
            };
            let out: Vec<Value> = submitted
                .into_iter()
                .map(|item| {
                    json!({
                        "public_id": item.public_id,
                        "state": item.state.as_str(),
                        "original_filename": item.original_filename,
                        "mime_type": item.mime_type,
                        "file_size": item.file_size,
                    })
                })
                .collect();
            Ok(json!({ "ticket_id": ticket_id, "attachments": out }).into())
        })
    }
}

struct PlainWrite;
impl WriteHandler for PlainWrite {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn uses_selected_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({ "ok": true }).into()) })
    }
    fn commit<'a>(
        &'a self,
        _tx: &'a mut MutationTransaction<'_>,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({ "ok": true }).into()) })
    }
}

/// Creates the ticket a later step of the same plan links to.
struct OpenWrite;
impl WriteHandler for OpenWrite {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn uses_selected_work_company(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<CreatedRecord> {
        Some(CreatedRecord {
            kind: TICKET_RECORD,
            id_pointer: "/ticket_id",
        })
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({ "ticket_id": input["ticket_id"] }).into()) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            tx.sql()
                .execute(
                    "INSERT INTO walkthrough_contract_tickets(id, tenant_id) VALUES ($1, $2)",
                    &[&input["ticket_id"].as_str(), &scope.tenant()],
                )
                .await
                .map_err(DbError::from)?;
            Ok(json!({ "ticket_id": input["ticket_id"] }).into())
        })
    }
}

/// Declares files but stages none: the mistake Base must refuse.
struct ForgetfulWrite;
impl WriteHandler for ForgetfulWrite {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn uses_selected_work_company(&self) -> bool {
        false
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn prepares(&self) -> bool {
        true
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        inline_files_len(input, "files")
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({ "ok": true }).into()) })
    }
    fn prepare_with_files<'a>(
        &'a self,
        _db: &'a mut Db,
        _scope: &'a Scope,
        _input: &'a Value,
        _authority: &'a dyn PlanAuthority,
        _files: &'a [ContractFileRef<'a>],
    ) -> PrepareFuture<'a> {
        Box::pin(async { Ok(None) })
    }
    fn commit<'a>(
        &'a self,
        _tx: &'a mut MutationTransaction<'_>,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async {
            FORGETFUL_COMMITS.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "ok": true }).into())
        })
    }
}

/// Accepts files but leaves `inline_file_len` at its default.
struct BadUncountedFiles;
impl WriteHandler for BadUncountedFiles {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn prepares(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({}).into()) })
    }
    fn commit<'a>(
        &'a self,
        _tx: &'a mut MutationTransaction<'_>,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({}).into()) })
    }
}

/// A queued job that calls the attach contract as the person who started it:
/// with inline files it must be refused, without them it goes through.
struct AttachJob {
    contracts: Arc<JobContracts>,
}
impl JobHandler for AttachJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let outcome: bilibi_agent_api::Result<()> = async {
                let client = db.get_mut().await.map_err(DbError::from)?;
                let mut tx = execution.begin(client, "walkthrough.attach").await?;
                self.contracts
                    .commit(&mut tx, execution, OP_ATTACH, &args)
                    .await?;
                tx.commit().await?;
                Ok(())
            }
            .await;
            match outcome {
                Ok(()) => Outcome::Completed,
                Err(AgentError::InvalidInput(fields))
                    if fields.get("files").is_some_and(|messages| {
                        messages.iter().any(|m| m.contains("background job"))
                    }) =>
                {
                    Outcome::Cancel("files_refused")
                }
                Err(error) => {
                    eprintln!("attach job failed: {error}");
                    Outcome::Cancel("unexpected")
                }
            }
        })
    }
}

const JOB_MODULE: &str = "extensions/contract_uploads_walkthrough";
const JOB_WORKER: &str = "contract-uploads-walkthrough/attach";
const JOB_SERVICE: &str = "extensions/contract_uploads_walkthrough.worker";
const JOB_SOURCE: Provenance = Provenance {
    module: JOB_MODULE,
    source: file!(),
    line: line!(),
};
inventory::submit! { Module {
    id: JOB_MODULE, layer: Layer::Extensions,
    dependencies: &["base/agent_api", "base/database", "base/queue"],
    migrations: &[], services: &[Service { id: JOB_SERVICE, factory: |services| {
        Ok(Arc::new(HandlerService(Arc::new(AttachJob {
            contracts: services.get(bilibi_agent_api::job::SERVICE)?,
        }))))
    }}],
} }
inventory::submit! { Contribution::new(bilibi_queue::WORKERS, JOB_WORKER, JOB_SOURCE, &Worker {
    max_attempts: 1,
    validate: Ok,
}) }
inventory::submit! { Contribution::new(bilibi_queue::HANDLERS, JOB_WORKER, JOB_SOURCE, &HandlerBinding {
    service: JOB_SERVICE, capability: "companies.view",
}) }

struct BadAcceptsWithoutPrepare;
impl WriteHandler for BadAcceptsWithoutPrepare {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({}).into()) })
    }
    fn commit<'a>(
        &'a self,
        _tx: &'a mut MutationTransaction<'_>,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({}).into()) })
    }
}

fn attach_schema() -> Value {
    json!({
        "type": "object",
        "required": ["ticket_id"],
        "properties": {
            "ticket_id": { "type": "string", "maxLength": 64 },
            "max_bytes": { "type": "integer", "minimum": 1, "maximum": 10485760 },
            "files": inline_files_schema("Optional inline base64 files for AI Connect")
        }
    })
}

fn plain_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

fn open_schema() -> Value {
    json!({
        "type": "object",
        "required": ["ticket_id"],
        "properties": { "ticket_id": { "type": "string", "maxLength": 64 } }
    })
}

fn files_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "files": inline_files_schema("Optional inline base64 files") }
    })
}

fn generic_output() -> Value {
    json!({ "type": "object" })
}

static ATTACH_WRITE: AttachWrite = AttachWrite;
static PLAIN_WRITE: PlainWrite = PlainWrite;
static OPEN_WRITE: OpenWrite = OpenWrite;
static FORGETFUL_WRITE: ForgetfulWrite = ForgetfulWrite;
static BAD_UNCOUNTED: BadUncountedFiles = BadUncountedFiles;
static BAD_WRITE: BadAcceptsWithoutPrepare = BadAcceptsWithoutPrepare;

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "base/media.walkthrough_contract_uploads",
        Provenance { module: "base/media", source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation {
                    key: OP_ATTACH,
                    title: "Attach files to walkthrough ticket",
                    summary: "Stage and submit attachments through contract upload support.",
                    keywords: &["walkthrough", "upload", "attachment"],
                    capability: SIGNED_IN,
                    input: attach_schema,
                    output: generic_output,
                    handler: Handler::SafeWrite(&ATTACH_WRITE),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: OP_PLAIN,
                    title: "Plain walkthrough write",
                    summary: "Write contract that does not accept uploaded files.",
                    keywords: &["walkthrough", "plain"],
                    capability: SIGNED_IN,
                    input: plain_schema,
                    output: generic_output,
                    handler: Handler::SafeWrite(&PLAIN_WRITE),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: OP_OPEN,
                    title: "Open walkthrough ticket",
                    summary: "Create the ticket a later step links to.",
                    keywords: &["walkthrough", "ticket"],
                    capability: SIGNED_IN,
                    input: open_schema,
                    output: generic_output,
                    handler: Handler::SafeWrite(&OPEN_WRITE),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: OP_FORGETFUL,
                    title: "Walkthrough write that stages nothing",
                    summary: "Accepts files but never stores them, so Base must refuse it.",
                    keywords: &["walkthrough", "upload"],
                    capability: SIGNED_IN,
                    input: files_schema,
                    output: generic_output,
                    handler: Handler::SafeWrite(&FORGETFUL_WRITE),
                    channels: Channels::Every,
                    step_up: &[],
                },
            ],
            guides: &[],
        },
    )
}

static WALKTHROUGH_PAGE_WRITES: PageWrites = PageWrites {
    service: PAGE_SERVICE,
    contracts: &[
        ("submit", OP_ATTACH),
        ("plain", OP_PLAIN),
        ("forgetful", OP_FORGETFUL),
    ],
    pending: Pending::None,
};

struct SessionAuthority<'a> {
    sessions: &'a Sessions,
    token: &'a str,
}
impl PlanAuthority for SessionAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("walkthrough-session:{}", self.token),
            })
        })
    }
}

/// Authority that succeeds `allow_calls` times and then fails with `Unauthorized`,
/// proving mid-batch revocation cleans up earlier drafts and removes disk files.
struct FlakyAuthority<'a> {
    sessions: &'a Sessions,
    token: &'a str,
    remaining: AtomicUsize,
}
impl PlanAuthority for FlakyAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let prev = self
                .remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if prev.is_err() {
                return Err(DbError::Unauthorized);
            }
            let scope = self.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("flaky-session:{}", self.token),
            })
        })
    }
}

fn count_disk_files(root: &Path) -> WalkthroughResult<usize> {
    fn walk(dir: &Path, total: &mut usize) -> std::io::Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                walk(&entry.path(), total)?;
            } else if meta.is_file() {
                *total += 1;
            }
        }
        Ok(())
    }
    let mut total = 0;
    walk(root, &mut total)?;
    Ok(total)
}

async fn count_sql(db: &Db, sql: &str) -> WalkthroughResult<i64> {
    Ok(db.get().await?.query_one(sql, &[]).await?.get(0))
}

fn load_uploads(spec: UploadSpec, items: &[(&str, &[u8])]) -> Uploads {
    let mut uploads = Uploads::new([spec]);
    let budget = UploadBudget::default();
    let mut next_id = 0;
    let chosen: Vec<ClientEntry> = items
        .iter()
        .enumerate()
        .map(|(idx, (name, bytes))| ClientEntry {
            client_ref: format!("f{idx}"),
            name: (*name).into(),
            size: bytes.len() as u64,
            content_type: "application/octet-stream".into(),
        })
        .collect();
    let regs = uploads
        .register("attachments", chosen, &mut next_id)
        .expect("upload input declared");
    for (reg, (_, bytes)) in regs.into_iter().zip(items) {
        if let bilibi_ui::upload::Registration::Accepted { id, .. } = reg {
            if !bytes.is_empty() {
                uploads
                    .append(id, 0, bytes, &budget, 64 * 1024 * 1024)
                    .expect("chunk fits budget");
            }
        }
    }
    uploads
}

#[tokio::main]
async fn main() -> WalkthroughResult<()> {
    if std::env::var("BILIBI_DISPOSABLE_MEDIA_DEMO").as_deref() != Ok("yes") {
        return Err(
            "set BILIBI_DISPOSABLE_MEDIA_DEMO=yes, BILIBI_MEDIA_DEMO_ROOT and DATABASE_URL to a disposable seeded database"
                .into(),
        );
    }
    let root = std::env::var("BILIBI_MEDIA_DEMO_ROOT")?;
    let root_path = Path::new(&root);
    std::fs::create_dir_all(root_path)?;
    std::fs::set_permissions(root_path, std::fs::Permissions::from_mode(0o700))?;

    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    {
        let client = db.get().await?;
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS walkthrough_contract_tickets (\
                 id TEXT NOT NULL, tenant_id BIGINT NOT NULL, open BOOLEAN NOT NULL DEFAULT true, \
                 denied TEXT[] NOT NULL DEFAULT '{}', PRIMARY KEY (tenant_id, id)); \
                 INSERT INTO walkthrough_contract_tickets(id, tenant_id, open) VALUES ('T-1', 1, true) \
                 ON CONFLICT (tenant_id, id) DO UPDATE SET open=true, denied='{}';",
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('media.disks',0,'global',0,$1,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[&json!({ "local": root })],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('media.attachment_disk',0,'global',0,$1,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[&json!("local")],
            )
            .await?;
    }

    let app = bilibi_web::App::new(&pool, "http://localhost:35586")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let media = app.services.get::<Media>(MEDIA_SERVICE)?;
    let _ = MEDIA_HANDLE.set(Arc::clone(&media));
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let sessions = app.services.get::<Sessions>("base/session.sessions")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;

    // Build a real PageContracts catalog whose PageWrites binds the walkthrough
    // events on base/media.pages to our walkthrough contracts.
    let page_writes_contrib = Contribution::new(
        PAGE_WRITES,
        PAGE_SERVICE,
        Provenance {
            module: "base/media",
            source: file!(),
            line: line!(),
        },
        &WALKTHROUGH_PAGE_WRITES,
    );
    let consumers: Vec<&Consumer> = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> = inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| !(entry.consumer == PAGE_WRITES && entry.id == PAGE_SERVICE))
        .collect();
    contributions.push(&page_writes_contrib);
    let page_catalog = Catalog::build(&modules, consumers.clone(), contributions)?;
    let page_contracts = PageContracts::new(
        Arc::clone(&registry),
        Arc::clone(&plans),
        Arc::clone(&sessions),
        &page_catalog,
    )?;

    // -------------------------------------------------------------------------
    // Check 6a: Boot validation rejects accepts_files() && !prepares().
    // -------------------------------------------------------------------------
    println!("== check 6a: boot invariant accepts_files() && !prepares()");
    static BAD_DEFS: Definitions = Definitions {
        operations: &[Operation {
            key: "base.media.walkthrough_bad_files",
            title: "Invalid files contract",
            summary: "Must fail boot validation because prepares() is false.",
            keywords: &["invalid"],
            capability: SIGNED_IN,
            input: plain_schema,
            output: generic_output,
            handler: Handler::SafeWrite(&BAD_WRITE),
            channels: Channels::Every,
            step_up: &[],
        }],
        guides: &[],
    };
    let bad_contrib = Contribution::new(
        DEFINITIONS,
        "base/media.walkthrough_bad_files",
        Provenance {
            module: "base/media",
            source: file!(),
            line: line!(),
        },
        &BAD_DEFS,
    );
    let mut bad_contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    bad_contributions.push(&bad_contrib);
    let boot_err = Catalog::build(&modules, consumers.clone(), bad_contributions)
        .err()
        .expect("accepts_files() without prepares() must fail boot validation");
    assert!(
        matches!(boot_err, RegistryError::Contribution(ref msg) if msg.contains("accepts files without preparing them")),
        "unexpected boot error: {boot_err}"
    );
    println!("boot invariant refused as expected: {boot_err}");

    static UNCOUNTED_DEFS: Definitions = Definitions {
        operations: &[Operation {
            key: "base.media.walkthrough_uncounted_files",
            title: "Uncounted files contract",
            summary: "Must fail boot validation because inline_file_len ignores its files.",
            keywords: &["invalid"],
            capability: SIGNED_IN,
            input: files_schema,
            output: generic_output,
            handler: Handler::SafeWrite(&BAD_UNCOUNTED),
            channels: Channels::Every,
            step_up: &[],
        }],
        guides: &[],
    };
    let uncounted_contrib = Contribution::new(
        DEFINITIONS,
        "base/media.walkthrough_uncounted_files",
        Provenance {
            module: "base/media",
            source: file!(),
            line: line!(),
        },
        &UNCOUNTED_DEFS,
    );
    let mut uncounted_contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    uncounted_contributions.push(&uncounted_contrib);
    let uncounted_err = Catalog::build(&modules, consumers, uncounted_contributions)
        .err()
        .expect("a file list inline_file_len ignores must fail boot validation");
    assert!(
        matches!(uncounted_err, RegistryError::Contribution(ref msg) if msg.contains("inline_file_len ignores `files`")),
        "unexpected boot error: {uncounted_err}"
    );

    // -------------------------------------------------------------------------
    // Check 1: Uploads::ready borrows completed entries without draining.
    // -------------------------------------------------------------------------
    println!("== check 1: Uploads::ready borrows without draining");
    let mut uploads = Uploads::new([UploadSpec::new("attachments", 1024 * 1024).max_entries(5)]);
    let budget = UploadBudget::default();
    let mut next_id = 0;
    let regs = uploads
        .register(
            "attachments",
            vec![
                ClientEntry {
                    client_ref: "a".into(),
                    name: "receipt.png".into(),
                    size: PNG.len() as u64,
                    content_type: "image/png".into(),
                },
                ClientEntry {
                    client_ref: "b".into(),
                    name: "partial.txt".into(),
                    size: 100,
                    content_type: "text/plain".into(),
                },
                ClientEntry {
                    client_ref: "c".into(),
                    name: "notes.txt".into(),
                    size: 12,
                    content_type: "text/plain".into(),
                },
            ],
            &mut next_id,
        )
        .expect("declared");
    let ids: Vec<u64> = regs
        .into_iter()
        .map(|reg| match reg {
            bilibi_ui::upload::Registration::Accepted { id, .. } => id,
            other => panic!("expected accepted registration, got {other:?}"),
        })
        .collect();
    uploads
        .append(ids[0], 0, PNG, &budget, 1024 * 1024)
        .expect("chunk 0");
    // Only send 4 of 100 bytes for entry 1 so it remains in-progress.
    uploads
        .append(ids[1], 0, b"half", &budget, 1024 * 1024)
        .expect("chunk 1");
    uploads
        .append(ids[2], 0, b"hello world\n", &budget, 1024 * 1024)
        .expect("chunk 2");
    let first_borrow = uploads.ready("attachments");
    assert_eq!(first_borrow.len(), 2, "only completed entries are ready");
    assert_eq!(first_borrow[0].name, "receipt.png");
    assert_eq!(first_borrow[0].bytes, PNG);
    assert_eq!(first_borrow[1].name, "notes.txt");
    assert_eq!(first_borrow[1].bytes, b"hello world\n");
    // Borrowing again proves nothing was drained.
    assert_eq!(uploads.ready("attachments").len(), 2);
    let consumed = uploads.consume("attachments");
    assert_eq!(consumed.len(), 2);
    assert_eq!(uploads.ready("attachments").len(), 0);
    assert!(
        uploads.in_progress("attachments"),
        "in-progress entry remains untouched after consume"
    );
    println!("Uploads::ready & consume verified.");

    // Sign in a live browser user for real PageContracts + Media calls.
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let submit_permit = page_contracts.permit(PAGE_SERVICE, "submit");
    let plain_permit = page_contracts.permit(PAGE_SERVICE, "plain");

    // -------------------------------------------------------------------------
    // Check 2: PageContracts::submit_with_files inside page_write::during
    // stages & binds multiple attachments in one step.
    // -------------------------------------------------------------------------
    println!("== check 2: PageContracts::submit_with_files stages & binds in one step");
    // First check fast-path: submit_with_files with no files skips prepare when prepares_input is false.
    let calls_before = PREPARE_CALLS.load(Ordering::SeqCst);
    let empty_res = page_write::during(
        Event {
            service: PAGE_SERVICE,
            name: "submit".into(),
            permit: page_contracts.permit(PAGE_SERVICE, "submit"),
        },
        page_contracts.submit_with_files(
            db,
            &Call {
                scope: &scope,
                credential: &login.token,
                service: PAGE_SERVICE,
                event: "submit",
                contract: OP_ATTACH,
            },
            json!({ "ticket_id": "T-1" }),
            &[],
        ),
    )
    .await?;
    assert_eq!(
        PREPARE_CALLS.load(Ordering::SeqCst),
        calls_before,
        "prepares_input=false must skip prepare when no files are supplied"
    );
    assert_eq!(empty_res["result"]["attachments"], json!([]));

    // Now submit 2 real files borrowed from Uploads::ready inside page_write::during.
    let mut page_uploads = load_uploads(
        UploadSpec::new("attachments", 1024 * 1024).max_entries(5),
        &[
            ("receipt-1.png", PNG),
            ("summary-2.txt", b"Expense receipt details.\n"),
        ],
    );
    let files_before = count_disk_files(root_path)?;
    let submit_result = {
        let ready = page_uploads.ready("attachments");
        let refs: Vec<ContractFileRef<'_>> = ready.iter().copied().map(Into::into).collect();
        page_write::during(
            Event {
                service: PAGE_SERVICE,
                name: "submit".into(),
                permit: submit_permit,
            },
            page_contracts.submit_with_files(
                db,
                &Call {
                    scope: &scope,
                    credential: &login.token,
                    service: PAGE_SERVICE,
                    event: "submit",
                    contract: OP_ATTACH,
                },
                json!({ "ticket_id": "T-1" }),
                &refs,
            ),
        )
        .await?
    };
    // Only consume after submit_with_files succeeded!
    let drained = page_uploads.consume("attachments");
    assert_eq!(drained.len(), 2);
    assert_eq!(page_uploads.ready("attachments").len(), 0);
    let attached = submit_result["result"]["attachments"]
        .as_array()
        .expect("attachments array");
    assert_eq!(attached.len(), 2);
    assert_eq!(attached[0]["state"], "submitted");
    assert_eq!(attached[0]["mime_type"], "image/png");
    assert_eq!(attached[1]["state"], "submitted");
    assert_eq!(attached[1]["mime_type"], "text/plain");
    assert_eq!(count_disk_files(root_path)?, files_before + 2);
    for item in attached {
        let public_id = item["public_id"].as_str().expect("public_id");
        let stream = media.open_attachment(db, &scope, public_id).await?;
        assert!(stream.len > 0);
    }

    // Plain contract without accepts_files() must refuse uploaded files.
    let plain_refused = page_write::during(
        Event {
            service: PAGE_SERVICE,
            name: "plain".into(),
            permit: plain_permit,
        },
        page_contracts.submit_with_files(
            db,
            &Call {
                scope: &scope,
                credential: &login.token,
                service: PAGE_SERVICE,
                event: "plain",
                contract: OP_PLAIN,
            },
            json!({}),
            &[ContractFileRef {
                filename: "a.png",
                bytes: PNG,
            }],
        ),
    )
    .await;
    assert!(
        matches!(plain_refused, Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files")),
        "contract with accepts_files()=false must refuse uploaded files, got {plain_refused:?}"
    );

    // > MAX_CONTRACT_FILES must be refused before staging.
    let too_many: Vec<ContractFileRef<'_>> = (0..=MAX_CONTRACT_FILES)
        .map(|_| ContractFileRef {
            filename: "x.png",
            bytes: PNG,
        })
        .collect();
    let too_many_res = page_write::during(
        Event {
            service: PAGE_SERVICE,
            name: "submit".into(),
            permit: page_contracts.permit(PAGE_SERVICE, "submit"),
        },
        page_contracts.submit_with_files(
            db,
            &Call {
                scope: &scope,
                credential: &login.token,
                service: PAGE_SERVICE,
                event: "submit",
                contract: OP_ATTACH,
            },
            json!({ "ticket_id": "T-1" }),
            &too_many,
        ),
    )
    .await;
    assert!(
        matches!(too_many_res, Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files")),
        "more than MAX_CONTRACT_FILES must be refused, got {too_many_res:?}"
    );
    println!("submit_with_files multi-file bind + refusals verified.");

    // -------------------------------------------------------------------------
    // Check 3: Refusal of active / disallowed / oversized 2nd file leaves ZERO
    // disk files and ZERO draft rows, and keeps Uploads::ready intact.
    // -------------------------------------------------------------------------
    println!("== check 3: 2nd-file rejection writes zero disk files and zero draft rows");
    let disk_before = count_disk_files(root_path)?;
    let drafts_before = count_sql(
        db,
        "SELECT count(*) FROM base_media_attachments WHERE state='draft'",
    )
    .await?;
    let assets_before = count_sql(db, "SELECT count(*) FROM base_media_assets").await?;

    let authority = SessionAuthority {
        sessions: &sessions,
        token: &login.token,
    };
    let active_err = media
        .upload_attachments_for_plan(
            db,
            &scope,
            &authority,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[
                UploadRef {
                    filename: "good.png",
                    bytes: PNG,
                },
                UploadRef {
                    filename: "evil.svg",
                    bytes: SVG,
                },
            ],
            &Rules::default(),
        )
        .await;
    assert!(
        matches!(
            active_err,
            Err(AttachmentBatchError::File {
                index: 1,
                ref filename,
                error: MediaError::DisallowedType,
            }) if filename == "evil.svg"
        ),
        "expected File index 1 DisallowedType, got {active_err:?}"
    );
    assert_eq!(count_disk_files(root_path)?, disk_before);
    assert_eq!(
        count_sql(
            db,
            "SELECT count(*) FROM base_media_attachments WHERE state='draft'"
        )
        .await?,
        drafts_before
    );
    assert_eq!(
        count_sql(db, "SELECT count(*) FROM base_media_assets").await?,
        assets_before
    );

    // Oversized 2nd file through PageContracts::submit_with_files leaves Uploads::ready intact.
    let refused_uploads = load_uploads(
        UploadSpec::new("attachments", 1024 * 1024).max_entries(5),
        &[("ok.png", PNG), ("big.txt", &[b'A'; 512])],
    );
    let oversized_res = {
        let ready = refused_uploads.ready("attachments");
        let refs: Vec<ContractFileRef<'_>> = ready.iter().copied().map(Into::into).collect();
        page_write::during(
            Event {
                service: PAGE_SERVICE,
                name: "submit".into(),
                permit: page_contracts.permit(PAGE_SERVICE, "submit"),
            },
            page_contracts.submit_with_files(
                db,
                &Call {
                    scope: &scope,
                    credential: &login.token,
                    service: PAGE_SERVICE,
                    event: "submit",
                    contract: OP_ATTACH,
                },
                json!({ "ticket_id": "T-1", "max_bytes": 128 }),
                &refs,
            ),
        )
        .await
    };
    assert!(
        matches!(oversized_res, Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files.1")),
        "expected files.1 refusal, got {oversized_res:?}"
    );
    assert_eq!(
        refused_uploads.ready("attachments").len(),
        2,
        "refused submit must leave Uploads::ready intact"
    );
    assert_eq!(count_disk_files(root_path)?, disk_before);
    assert_eq!(
        count_sql(
            db,
            "SELECT count(*) FROM base_media_attachments WHERE state='draft'"
        )
        .await?,
        drafts_before
    );
    println!("all-or-nothing pre-write inspection verified (0 disk files, 0 draft rows).");

    // -------------------------------------------------------------------------
    // Check 4: Media::inspect_attachments read-only, impersonation refusal,
    // and ScanningRequired when scan policy is required without scanner.
    // -------------------------------------------------------------------------
    println!("== check 4: Media::inspect_attachments read-only, impersonation & ScanningRequired");
    let inspected = media
        .inspect_attachments(
            db,
            &scope,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[
                UploadRef {
                    filename: "folder/check.png",
                    bytes: PNG,
                },
                UploadRef {
                    filename: "memo.txt",
                    bytes: b"Plain text memo.\n",
                },
            ],
            &Rules::default(),
        )
        .await?;
    assert_eq!(inspected.len(), 2);
    assert_eq!(inspected[0].filename, "check.png");
    assert_eq!(inspected[0].mime_type, "image/png");
    assert_eq!(inspected[0].file_size, PNG.len() as i64);
    assert_eq!(inspected[1].filename, "memo.txt");
    assert_eq!(inspected[1].mime_type, "text/plain");
    assert_eq!(count_disk_files(root_path)?, disk_before);
    assert_eq!(
        count_sql(db, "SELECT count(*) FROM base_media_assets").await?,
        assets_before
    );

    // Impersonated scope must be refused by inspect_attachments and upload_attachments_for_plan.
    // Alex Admin (4) viewing as Ada Manager (1), as an impersonated session does.
    let impersonated = {
        let client = db.get().await?;
        auth.authenticate_session(&**client, 1, 1, Some(4), None, String::new())
            .await?
    };
    let imp_inspect = media
        .inspect_attachments(
            db,
            &impersonated,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[UploadRef {
                filename: "a.png",
                bytes: PNG,
            }],
            &Rules::default(),
        )
        .await;
    assert!(
        matches!(
            imp_inspect,
            Err(AttachmentBatchError::Batch(MediaError::Database(
                DbError::Forbidden
            )))
        ),
        "impersonated inspect_attachments must fail closed with Forbidden, got {imp_inspect:?}"
    );
    let imp_stage = media
        .upload_attachments_for_plan(
            db,
            &impersonated,
            &authority,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[UploadRef {
                filename: "a.png",
                bytes: PNG,
            }],
            &Rules::default(),
        )
        .await;
    assert!(
        matches!(
            imp_stage,
            Err(AttachmentBatchError::Batch(MediaError::Database(
                DbError::Forbidden
            )))
        ),
        "impersonated upload_attachments_for_plan must fail closed with Forbidden, got {imp_stage:?}"
    );

    // Enforce ScanningRequired when media.scan.policy = "required" with no scanner bound.
    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
             VALUES('media.scan.policy',0,'global',0,$1,false) \
             ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&json!("required")],
        )
        .await?;
    let scan_req_inspect = media
        .inspect_attachments(
            db,
            &scope,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[UploadRef {
                filename: "a.png",
                bytes: PNG,
            }],
            &Rules::default(),
        )
        .await;
    let scan_req_stage = media
        .upload_attachments_for_plan(
            db,
            &scope,
            &authority,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[UploadRef {
                filename: "a.png",
                bytes: PNG,
            }],
            &Rules::default(),
        )
        .await;
    // Restore policy right away.
    db.get()
        .await?
        .execute(
            "UPDATE base_settings SET value=$1 WHERE key='media.scan.policy' AND tenant_id=0 AND scope_type='global' AND scope_id=0",
            &[&json!("when_available")],
        )
        .await?;
    assert!(
        matches!(
            scan_req_inspect,
            Err(AttachmentBatchError::Batch(MediaError::ScanningRequired))
        ),
        "expected ScanningRequired on inspect, got {scan_req_inspect:?}"
    );
    assert!(
        matches!(
            scan_req_stage,
            Err(AttachmentBatchError::Batch(MediaError::ScanningRequired))
        ),
        "expected ScanningRequired on stage, got {scan_req_stage:?}"
    );
    assert_eq!(count_disk_files(root_path)?, disk_before);
    println!("inspect_attachments, impersonation refusal, and ScanningRequired verified.");

    // -------------------------------------------------------------------------
    // Check 5: Revoked authority causes reprove_stage_scope to reject staging
    // with zero leftover drafts or disk files (both immediate and mid-batch).
    // -------------------------------------------------------------------------
    println!("== check 5: revoked authority & mid-batch revocation cleanup");
    let flaky_mid = FlakyAuthority {
        sessions: &sessions,
        token: &login.token,
        remaining: AtomicUsize::new(1),
    };
    let mid_err = media
        .upload_attachments_for_plan(
            db,
            &scope,
            &flaky_mid,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[
                UploadRef {
                    filename: "first.png",
                    bytes: PNG,
                },
                UploadRef {
                    filename: "second.txt",
                    bytes: b"Second file fails reproof.\n",
                },
            ],
            &Rules::default(),
        )
        .await;
    assert!(
        matches!(
            mid_err,
            Err(AttachmentBatchError::Batch(MediaError::Database(
                DbError::Unauthorized
            )))
        ),
        "expected Unauthorized on 2nd file reproof, got {mid_err:?}"
    );
    assert_eq!(
        count_disk_files(root_path)?,
        disk_before,
        "mid-batch revocation must leave zero leftover disk files"
    );
    assert_eq!(
        count_sql(
            db,
            "SELECT count(*) FROM base_media_attachments WHERE state='draft'"
        )
        .await?,
        drafts_before,
        "mid-batch revocation must discard draft #1 leaving zero leftover drafts"
    );

    // Real session logout revokes authority completely.
    let temp_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let temp_scope = app.security.guard(db, &temp_login.token).await?;
    app.user
        .logout(db, &temp_login.token, &temp_login.csrf)
        .await?;
    let revoked_auth = SessionAuthority {
        sessions: &sessions,
        token: &temp_login.token,
    };
    let revoked_err = media
        .upload_attachments_for_plan(
            db,
            &temp_scope,
            &revoked_auth,
            AttachmentSubject {
                kind: SUBJECT_KIND,
                id: "T-1",
            },
            &[UploadRef {
                filename: "after-logout.png",
                bytes: PNG,
            }],
            &Rules::default(),
        )
        .await;
    assert!(
        matches!(
            revoked_err,
            Err(AttachmentBatchError::Batch(MediaError::Database(
                DbError::Unauthorized
            )))
        ),
        "logged-out session must fail reprove_stage_scope, got {revoked_err:?}"
    );
    assert_eq!(count_disk_files(root_path)?, disk_before);
    assert_eq!(
        count_sql(
            db,
            "SELECT count(*) FROM base_media_attachments WHERE state='draft'"
        )
        .await?,
        drafts_before
    );
    println!("revoked authority & mid-batch cleanup verified.");

    // -------------------------------------------------------------------------
    // Check 6b: Shared inline base64 helpers, writeOnly scrubbing, mutual
    // exclusion with uploaded files, and AI Connect Plans::preview/commit parity.
    // -------------------------------------------------------------------------
    println!("== check 6b: inline base64 helpers, scrubbing, mutual exclusion & plan parity");
    schema::check(&attach_schema()).expect("inline_files_schema must pass schema::check");

    // Pre-decode cumulative INLINE_FILE_BASE64 bound (using invalid base64 chars
    // proves the size bound fires BEFORE base64 decoding!).
    let half_plus = "!".repeat(INLINE_FILE_BASE64 / 2 + 16);
    let over_b64_input = json!({
        "files": [
            { "file_name": "a.bin", "content": half_plus },
            { "file_name": "b.bin", "content": half_plus }
        ]
    });
    assert_eq!(
        inline_files_len(&over_b64_input, "files"),
        half_plus.len() * 2
    );
    let over_b64_err = decode_inline_files(&over_b64_input, "files", 5);
    assert!(
        matches!(
            over_b64_err,
            Err(AgentError::InvalidInput(ref fields))
            if fields.get("files").is_some_and(|msgs| msgs.iter().any(|m| m.contains("8 MiB")))
        ),
        "cumulative INLINE_FILE_BASE64 bound must fire before decoding, got {over_b64_err:?}"
    );

    // Cumulative INLINE_FILE_BYTES decoded check (boundary: 8 MiB + 1 byte in base64).
    let exact_limit_b64 = STANDARD.encode(vec![b'x'; INLINE_FILE_BYTES]);
    let decoded_max = decode_inline_files(
        &json!({ "files": [{ "file_name": "max.txt", "content": exact_limit_b64 }] }),
        "files",
        5,
    )?;
    assert_eq!(decoded_max[0].bytes.len(), INLINE_FILE_BYTES);
    let over_decoded_b64 = STANDARD.encode(vec![b'x'; INLINE_FILE_BYTES + 1]);
    let over_decoded_err = decode_inline_files(
        &json!({ "files": [{ "file_name": "over.txt", "content": over_decoded_b64 }] }),
        "files",
        5,
    );
    assert!(
        matches!(over_decoded_err, Err(AgentError::InvalidInput(_))),
        "exceeding INLINE_FILE_BYTES must fail, got {over_decoded_err:?}"
    );

    // MAX_CONTRACT_FILES cap, control chars, blank filename, bad base64.
    let png_b64 = STANDARD.encode(PNG);
    let many_items: Vec<Value> = (0..=MAX_CONTRACT_FILES)
        .map(|i| json!({ "file_name": format!("f{i}.png"), "content": png_b64 }))
        .collect();
    assert!(matches!(
        decode_inline_files(&json!({ "files": many_items }), "files", 100),
        Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files")
    ));
    assert!(matches!(
        decode_inline_files(
            &json!({ "files": [{ "file_name": "bad\nname.png", "content": png_b64 }] }),
            "files",
            5
        ),
        Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files.0.file_name")
    ));
    assert!(matches!(
        decode_inline_files(
            &json!({ "files": [{ "file_name": "   ", "content": png_b64 }] }),
            "files",
            5
        ),
        Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files.0.file_name")
    ));
    assert!(matches!(
        decode_inline_files(
            &json!({ "files": [{ "file_name": "a.png", "content": "not*base64" }] }),
            "files",
            5
        ),
        Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files.0.content")
    ));

    // refuse_review_files refuses non-empty inline files, allows empty/absent.
    assert!(refuse_review_files(&json!({}), "files").is_ok());
    assert!(refuse_review_files(&json!({ "files": [] }), "files").is_ok());
    assert!(matches!(
        refuse_review_files(
            &json!({ "files": [{ "file_name": "a.png", "content": png_b64 }] }),
            "files"
        ),
        Err(AgentError::InvalidInput(ref fields)) if fields.contains_key("files")
    ));

    // Mutual exclusion: supplying BOTH uploaded files and inline files is refused.
    let both_res = page_write::during(
        Event {
            service: PAGE_SERVICE,
            name: "submit".into(),
            permit: page_contracts.permit(PAGE_SERVICE, "submit"),
        },
        page_contracts.submit_with_files(
            db,
            &Call {
                scope: &scope,
                credential: &login.token,
                service: PAGE_SERVICE,
                event: "submit",
                contract: OP_ATTACH,
            },
            json!({
                "ticket_id": "T-1",
                "files": [{ "file_name": "inline.png", "content": png_b64 }]
            }),
            &[ContractFileRef {
                filename: "uploaded.png",
                bytes: PNG,
            }],
        ),
    )
    .await;
    assert!(
        matches!(
            both_res,
            Err(AgentError::InvalidInput(ref fields))
            if fields.get("files").is_some_and(|msgs| msgs.iter().any(|m| m.contains("cannot supply both inline files and uploaded files")))
        ),
        "supplying both inline and uploaded files must be refused, got {both_res:?}"
    );

    // AI Connect parity: Plans::preview scrubs writeOnly `content`, writes nothing,
    // and Plans::commit stages & submits the inline files cleanly.
    let inline_op = PlannedOperation {
        key: OP_ATTACH.into(),
        input: json!({
            "ticket_id": "T-1",
            "files": [
                { "file_name": "ai-receipt.png", "content": png_b64 },
                { "file_name": "ai-note.txt", "content": STANDARD.encode(b"AI Connect attachment.\n") }
            ]
        }),
    };
    let preview = plans
        .preview(db, &authority, std::slice::from_ref(&inline_op))
        .await?;
    assert_eq!(preview["valid"], true, "preview should be valid: {preview}");
    let shown_files = preview["operations"][0]["input"]["files"]
        .as_array()
        .expect("shown files");
    assert_eq!(shown_files.len(), 2);
    assert_eq!(shown_files[0]["file_name"], "ai-receipt.png");
    assert!(
        shown_files[0].get("content").is_none(),
        "writeOnly content must be scrubbed from dry-run preview"
    );
    assert!(
        shown_files[1].get("content").is_none(),
        "writeOnly content must be scrubbed from dry-run preview"
    );
    assert_eq!(
        count_disk_files(root_path)?,
        disk_before,
        "preview must write zero files to disk"
    );

    let committed = plans
        .commit(db, &scope, &authority, std::slice::from_ref(&inline_op))
        .await?;
    let ai_attachments = committed["results"][0]["result"]["result"]["attachments"]
        .as_array()
        .expect("committed attachments");
    assert_eq!(ai_attachments.len(), 2);
    assert_eq!(
        ai_attachments[0]["state"],
        AttachmentState::Submitted.as_str()
    );
    assert_eq!(
        ai_attachments[1]["state"],
        AttachmentState::Submitted.as_str()
    );
    assert_eq!(count_disk_files(root_path)?, disk_before + 2);

    // -------------------------------------------------------------------------
    // Check 7: files reach storage through `prepare_with_files` alone (the
    // commits above), an AI caller sees why a file was refused, and no door
    // reports success after dropping a file.
    // -------------------------------------------------------------------------
    println!("== check 7: refusal reasons, and no door drops a file silently");
    let stored = count_disk_files(root_path)?;
    let says = |fields: &std::collections::BTreeMap<String, Vec<String>>, text: &str| {
        fields
            .get("files")
            .is_some_and(|messages| messages.iter().any(|message| message.contains(text)))
    };

    // The dry run and the commit both name the refused file and the reason.
    let svg_op = PlannedOperation {
        key: OP_ATTACH.into(),
        input: json!({
            "ticket_id": "T-1",
            "files": [
                { "file_name": "fine.png", "content": png_b64 },
                { "file_name": "evil.svg", "content": STANDARD.encode(SVG) }
            ]
        }),
    };
    let refused = plans
        .preview(db, &authority, std::slice::from_ref(&svg_op))
        .await?;
    assert_eq!(refused["valid"], false, "{refused}");
    let reason = refused["results"][0]["error"]["fields"]["files.1"][0]
        .as_str()
        .unwrap_or_default();
    assert!(
        reason.contains("evil.svg") && reason.contains(&MediaError::DisallowedType.to_string()),
        "the dry run must say why the file was refused: {refused}"
    );
    println!("dry run answers: {reason}");
    let refused_commit = plans
        .commit(db, &scope, &authority, std::slice::from_ref(&svg_op))
        .await;
    assert!(
        matches!(refused_commit, Err(AgentError::PlanRejected(ref results))
            if results[0]["error"]["fields"]["files.1"][0].as_str() == Some(reason)),
        "commit must give the same reason, got {refused_commit:?}"
    );

    // A handler that stages nothing: plan and commit, then the page's door
    // with inline and with uploaded files. Without files it saves.
    let inline = json!({ "files": [{ "file_name": "lost.png", "content": png_b64 }] });
    let dropped = plans
        .commit(
            db,
            &scope,
            &authority,
            &[PlannedOperation {
                key: OP_FORGETFUL.into(),
                input: inline.clone(),
            }],
        )
        .await;
    assert!(
        matches!(dropped, Err(AgentError::InvalidInput(ref fields)) if says(fields, "were not stored")),
        "commit must refuse files nothing stored, got {dropped:?}"
    );
    let uploaded = [ContractFileRef {
        filename: "lost.png",
        bytes: PNG,
    }];
    for (input, files) in [(inline, &[][..]), (json!({}), &uploaded[..])] {
        let dropped = page_write::during(
            Event {
                service: PAGE_SERVICE,
                name: "forgetful".into(),
                permit: page_contracts.permit(PAGE_SERVICE, "forgetful"),
            },
            page_contracts.submit_with_files(
                db,
                &Call {
                    scope: &scope,
                    credential: &login.token,
                    service: PAGE_SERVICE,
                    event: "forgetful",
                    contract: OP_FORGETFUL,
                },
                input,
                files,
            ),
        )
        .await;
        assert!(
            matches!(dropped, Err(AgentError::InvalidInput(ref fields)) if says(fields, "were not stored")),
            "a page submit must refuse files nothing stored, got {dropped:?}"
        );
    }
    assert_eq!(FORGETFUL_COMMITS.load(Ordering::SeqCst), 0);
    plans
        .commit(
            db,
            &scope,
            &authority,
            &[PlannedOperation {
                key: OP_FORGETFUL.into(),
                input: json!({}),
            }],
        )
        .await?;
    assert_eq!(FORGETFUL_COMMITS.load(Ordering::SeqCst), 1);

    // A step linked to an earlier step's new record is never prepared, so the
    // dry run already refuses its files. Without files the plan saves.
    let linked = |files: Value| {
        [
            PlannedOperation {
                key: OP_OPEN.into(),
                input: json!({ "ticket_id": "T-2" }),
            },
            PlannedOperation {
                key: OP_ATTACH.into(),
                input: json!({ "ticket_id": { "$ref": "1.id" }, "files": files }),
            },
        ]
    };
    let with_files = linked(json!([{ "file_name": "linked.png", "content": png_b64 }]));
    let linked_preview = plans.preview(db, &authority, &with_files).await?;
    assert_eq!(linked_preview["valid"], false, "{linked_preview}");
    assert!(
        linked_preview["results"][1]["error"]["fields"]["files"][0]
            .as_str()
            .is_some_and(|message| message.contains("save that record first")),
        "{linked_preview}"
    );
    let linked_commit = plans.commit(db, &scope, &authority, &with_files).await;
    assert!(
        matches!(linked_commit, Err(AgentError::PlanRejected(_))),
        "a linked step with files must not commit, got {linked_commit:?}"
    );
    assert_eq!(
        count_sql(
            db,
            "SELECT count(*) FROM walkthrough_contract_tickets WHERE id='T-2'"
        )
        .await?,
        0
    );
    plans
        .commit(db, &scope, &authority, &linked(json!([])))
        .await?;

    // A queued job holds its transaction, so it refuses files too.
    let queue = app.services.get::<Queue>(bilibi_queue::SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let mut tx = boundary
        .begin(
            db.get_mut().await?,
            scope.mutation_context("walkthrough.attach_job"),
        )
        .await?;
    let mut jobs = Vec::new();
    for args in [
        json!({ "ticket_id": "T-1", "files": [{ "file_name": "job.png", "content": png_b64 }] }),
        json!({ "ticket_id": "T-1" }),
    ] {
        jobs.push(
            queue
                .enqueue_for(&mut tx, &scope, JOB_WORKER, args)
                .await?
                .id(),
        );
    }
    tx.commit().await?;
    db.release();
    let executor = Executor::from_services(&app.services, &pool, Config::default())?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(stopped));
    let mut ended = Vec::new();
    for id in jobs {
        let status = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let client = db.get().await?;
                let status = bilibi_queue::lookup(&**client, scope.tenant(), id).await?;
                if status.state.terminal() {
                    break Ok::<_, DbError>(status);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        ended.push((status.state, status.failure_code));
    }
    let _ = stop.send(true);
    worker.await??;
    assert_eq!(ended[0].0, State::Cancelled, "{ended:?}");
    assert_eq!(
        ended[0].1.as_deref(),
        Some("files_refused"),
        "a job must refuse inline files"
    );
    assert_eq!(ended[1].0, State::Completed, "{ended:?}");
    assert_eq!(
        count_disk_files(root_path)?,
        stored,
        "a refused write must store no file"
    );
    println!("refusal reasons and the plan, page, linked-step and job doors verified.");

    // Clean up browser session.
    app.user.logout(db, &login.token, &login.csrf).await?;
    println!("All contract file-upload walkthrough checks passed.");
    Ok(())
}
