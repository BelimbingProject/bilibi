//! Private business documents. Call outside an owner's transaction: durable
//! reservations/tombstones must commit independently of filesystem work.
mod contributions;
mod engine;
mod install;
mod lifecycle;
pub mod pdf;
mod print_error;
mod protect;
mod queued;
mod render;
mod retention;
mod storage;
mod stream;
mod sweep;

pub use protect::{PdfArtifact, PdfOptions, Secret};
pub use queued::{
    validate_args as validate_render_job, CompletionFuture, PdfMode, PdfRenderHandler, PdfRequest,
    QueuedPdfOwner, Rendered, RequestFuture, Unrendered, RENDER_WORKER,
};
pub use retention::{PurgeHold, Retention, RetentionEvent, RetentionStatus};

use bilibi_database::{Change, MutationBoundary, MutationTransaction};
use bilibi_module_registry::Service;
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::{Disclosure, Erasure};
use bilibi_queue::Queue;
use bilibi_settings::Settings;
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
pub use render::{
    HtmlFuture, HtmlOwner, InlineDocument, PdfPaper, PreparedInlineDocument, Served,
    RENDER_HEADERS, RENDER_ROUTE,
};
use serde_json::{json, Value};
use std::{any::type_name, future::Future, pin::Pin, sync::Arc};
use tokio_postgres::{Client, GenericClient, Row};

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Database(#[from] bilibi_database::Error),
    #[error("Database unavailable")]
    Sql(#[from] tokio_postgres::Error),
    #[error("Storage unavailable; reservation or tombstone retained for recovery")]
    Storage(#[from] std::io::Error),
    #[error("Storage root must be an existing private 0700 absolute directory")]
    UnsafeRoot,
    #[error("The storage folder {0} does not exist. Check the drive is connected, or change Private document folder in Settings.")]
    MissingRoot(String),
    #[error("Configure storage and a positive retention period first")]
    Policy,
    #[error("Invalid artifact input")]
    Invalid,
    #[error("Invalid PDF document structure")]
    InvalidDocument,
    #[error("Text contains characters the built-in PDF font cannot show")]
    UnsupportedText,
    #[error("Not a structurally valid PDF")]
    InvalidPdf,
    #[error("PDF engine unavailable; configure a Chromium executable in Settings")]
    PdfEngineUnavailable,
    #[error("PDF rendering failed")]
    PdfFailed,
    #[error("PDF protection unavailable; configure a qpdf executable in Settings")]
    PdfProtectionUnavailable,
    #[error("PDF protection failed")]
    PdfProtectionFailed,
    #[error("A PDF password must be 1-127 bytes of printable text")]
    InvalidPassword,
    #[error("PDF rendering timed out")]
    PdfTimeout,
    #[error("Configure pdf.render_origin before printing through a signed render URL")]
    RenderOrigin,
    #[error("Too many pending render requests")]
    RenderTokensFull,
    #[error("Artifact not found")]
    NotFound,
    #[error("Artifact integrity failure")]
    Integrity,
    #[error("Physical cleanup pending")]
    CleanupPending,
    #[error("Artifact is under legal hold")]
    LegalHold,
    #[error("Artifact is retained until its retain-until time")]
    Retained,
    #[error("Retention needs a future time and a bounded reason")]
    InvalidRetention,
    #[error("Retain-until must move later")]
    RetentionNotExtended,
    #[error("Artifact is not retained")]
    NotRetained,
    #[error("Artifact is already on legal hold")]
    AlreadyOnHold,
    #[error("Artifact is not on legal hold")]
    NotOnHold,
    #[error("Private bytes are still present")]
    BytesPresent,
    #[error("Artifact exceeds the {max_bytes}-byte read limit ({byte_size} bytes)")]
    TooLarge { max_bytes: usize, byte_size: i64 },
}
impl Error {
    /// Stable, content-free label kept as a purge attempt's last error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Database(bilibi_database::Error::Forbidden) => "forbidden",
            Self::Database(_) | Self::Sql(_) => "database",
            Self::Storage(_) | Self::CleanupPending => "storage",
            Self::UnsafeRoot => "unsafe_root",
            Self::MissingRoot(_) => "missing_root",
            Self::Policy => "policy",
            Self::Invalid | Self::InvalidDocument | Self::UnsupportedText | Self::InvalidPdf => {
                "invalid"
            }
            Self::NotFound => "not_found",
            Self::Integrity => "integrity",
            Self::LegalHold => "legal_hold",
            Self::Retained => "retained",
            Self::InvalidRetention => "invalid_retention",
            Self::RetentionNotExtended => "retention_not_extended",
            Self::NotRetained => "not_retained",
            Self::AlreadyOnHold => "already_on_hold",
            Self::NotOnHold => "not_on_hold",
            Self::BytesPresent => "bytes_present",
            Self::TooLarge { .. } => "too_large",
            Self::PdfEngineUnavailable => "pdf_engine_unavailable",
            Self::PdfFailed => "pdf_failed",
            Self::PdfProtectionUnavailable => "pdf_protection_unavailable",
            Self::PdfProtectionFailed => "pdf_protection_failed",
            Self::InvalidPassword => "invalid_password",
            Self::PdfTimeout => "pdf_timeout",
            Self::RenderOrigin => "render_origin",
            Self::RenderTokensFull => "render_tokens_full",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Create,
    Read,
    Delete,
    Purge,
    Retain,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub subject: String,
    pub kind: String,
}
pub trait CreationProof: Sync {
    fn verify<'a>(&'a self, tx: &'a tokio_postgres::Transaction<'_>) -> ProofFuture<'a, ()>;
}

/// Select a concrete adapter in trusted server code, never from request input.
/// Check live company state and current subject permissions on every callback.
/// Desk checks apply unless this owner explicitly waives them for an operation (`requires_desk`). Purge requires company maintenance authority. A kind-scoped purge passes a reference with an empty subject.
/// Base binds both this stable owner ID and the concrete Rust adapter type.
pub trait Owner: Send + Sync + 'static {
    fn owner_id(&self) -> &'static str;
    /// Whether a staff `operation` also requires a desk in the filing company
    /// (default: always). An owner whose own grants decide access (explicit
    /// per-record grants, or a tenant-wide capability on tenant-wide records)
    /// may return false, but must then prove the tenant's live company and
    /// that grant in `authorize` (and `authorize_all`) on every such operation.
    fn requires_desk(&self, _operation: Operation) -> bool {
        true
    }
    /// Lock the mutable owner records that `authorize` depends on for these
    /// `references` (the target, and copy source when protecting a copy),
    /// before `base_artifacts` rows are locked.
    fn lock_for<'a>(
        &'a self,
        _tx: &'a MutationTransaction<'_>,
        _scope: &'a Scope,
        _company: OrganisationId,
        _operation: Operation,
        _references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Check the owner's current policy on the operation's own connection or
    /// transaction. This client can also read settings and other owner data.
    fn authorize<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        operation: Operation,
        reference: Option<&'a Reference>,
    ) -> ProofFuture<'a, ()>;
    /// `authorize` for every one of `references` at once, for a batch read
    /// (`retention_statuses`): refuse the whole set when any one is refused.
    /// The default asks `authorize` for each; an owner whose rule is a set
    /// query overrides it so a batch costs a few statements, not a few per file.
    fn authorize_all<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        operation: Operation,
        references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            for reference in references {
                self.authorize(client, scope, company, operation, Some(reference))
                    .await?;
            }
            Ok(())
        })
    }
    fn expire<'a>(
        &'a self,
        _tx: &'a mut MutationTransaction<'_>,
        _company: OrganisationId,
        _metadata: &'a Metadata,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Whether `subject`, one of this owner's subjects that is not a person ID
    /// (such as a request about a person), names a document of the erasure
    /// grant's own person, so the erasure may delete it in any company of the
    /// tenant. Owners that file by person ID, or hold no one's documents,
    /// answer no.
    fn erasure_subject<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _grant: &'a Erasure,
        _subject: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Whether `subject`, one of this owner's subjects that is not a person
    /// ID, names a document of the access grant's own person, so the access
    /// export may read it (`for_disclosure`) in any company of the tenant.
    /// The same answer as `erasure_subject`, for an access request.
    fn disclosure_subject<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _grant: &'a Disclosure,
        _subject: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}
pub type RenderFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + 'a>>;
pub type PdfDataFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
/// Implement on an owner that generates PDFs. Base authorizes `Create` before
/// calling `pdf_data` to select visible facts and `render_pdf` to produce bytes.
/// Use `pdf::render` for text and tables. Never log document contents.
pub trait PdfOwner: Owner {
    type PdfData: Send;
    /// `client` is the caller's connection or transaction (ADR 38), for the
    /// owner's own records.
    fn pdf_data<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        reference: &'a Reference,
        data: &'a Value,
    ) -> PdfDataFuture<'a, Self::PdfData>;
    fn render_pdf(&self, data: Self::PdfData) -> RenderFuture<'_>;
}
/// No storage location or raw database row escapes the facade.
#[derive(Clone, Debug)]
pub struct Metadata {
    pub id: String,
    pub reference: Reference,
    pub content_type: String,
    pub byte_size: i64,
    pub sha256: String,
    /// Set for an ordinary document; a records-grade or kept one has none.
    pub expires_at: Option<String>,
    pub retain_until: Option<String>,
    pub legal_hold_at: Option<String>,
}
/// Intentionally has no Debug implementation: document contents are private.
pub struct Document {
    pub metadata: Metadata,
    pub bytes: Vec<u8>,
}
struct Stored {
    key: i64,
    metadata: Metadata,
    root: String,
    ready: bool,
    deleted: bool,
    purged: bool,
    expired: bool,
    /// Retain-until still lies in the future.
    retained: bool,
    attempts: i32,
    last_error: Option<String>,
    attempted_at: Option<String>,
    held_at: Option<String>,
}
impl Stored {
    fn readable(&self) -> bool {
        self.ready && !self.deleted && !self.expired && !self.purged
    }
    fn on_hold(&self) -> bool {
        self.metadata.legal_hold_at.is_some()
    }
    /// A hold or an unreached retain-until refuses deletion and purge.
    fn refusal(&self) -> Option<Error> {
        if self.on_hold() {
            Some(Error::LegalHold)
        } else if self.retained {
            Some(Error::Retained)
        } else {
            None
        }
    }
}
const COLUMNS: &str = "id,public_id,subject,kind,content_type,byte_size,sha256,storage_root,expires_at::text,retain_until::text,legal_hold_at::text,ready_at IS NOT NULL AS ready,deleted_at IS NOT NULL AS deleted,purged_at IS NOT NULL AS purged,COALESCE(expires_at <= clock_timestamp(),false) AS expired,COALESCE(retain_until > clock_timestamp(),false) AS retained,purge_attempts,purge_last_error,purge_attempted_at::text,purge_held_at::text";
fn stored(row: Row) -> Stored {
    Stored {
        key: row.get("id"),
        metadata: Metadata {
            id: row.get("public_id"),
            reference: Reference {
                subject: row.get("subject"),
                kind: row.get("kind"),
            },
            content_type: row.get("content_type"),
            byte_size: row.get("byte_size"),
            sha256: row.get("sha256"),
            expires_at: row.get("expires_at"),
            retain_until: row.get("retain_until"),
            legal_hold_at: row.get("legal_hold_at"),
        },
        root: row.get("storage_root"),
        ready: row.get("ready"),
        deleted: row.get("deleted"),
        purged: row.get("purged"),
        expired: row.get("expired"),
        retained: row.get("retained"),
        attempts: row.get("purge_attempts"),
        last_error: row.get("purge_last_error"),
        attempted_at: row.get("purge_attempted_at"),
        held_at: row.get("purge_held_at"),
    }
}
fn evidence(row: &Stored) -> Value {
    // Deliberately exclude subject, kind, content, MIME, digest and path.
    json!({"artifact_id":row.metadata.id,"ready":row.ready,"deleted":row.deleted,"purged":row.purged,
        "retain_until":row.metadata.retain_until,"legal_hold":row.on_hold(),"purge_held":row.held_at.is_some()})
}
fn bounded(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

pub struct Artifacts {
    boundary: Arc<MutationBoundary>,
    settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    tokens: render::Tokens,
    queue: Arc<Queue>,
}
impl Artifacts {
    pub fn for_owner<'a, O: Owner>(
        &'a self,
        scope: &'a Scope,
        company: OrganisationId,
        owner: &'a O,
    ) -> Owned<'a, O> {
        Owned {
            store: self,
            scope,
            company,
            owner,
            creation_proof: None,
            grant: None,
        }
    }
    /// A facade for one subject's documents under an approved access request
    /// (ADR 05): `read` needs no owner permission for that subject's documents
    /// (the grant's person ID under a declared person-keyed kind, or one the
    /// owner's `disclosure_subject` says is that person's), so a retired
    /// record's or another company's documents are still read.
    /// Everything else is asked of the owner as usual.
    pub fn for_disclosure<'a, O: Owner>(
        &'a self,
        scope: &'a Scope,
        company: OrganisationId,
        owner: &'a O,
        grant: &'a Disclosure,
        subject: &'a str,
    ) -> Owned<'a, O> {
        Owned {
            store: self,
            scope,
            company,
            owner,
            creation_proof: None,
            grant: Some(Granted::Disclose(grant, subject)),
        }
    }
    /// A facade for a portal customer's reads (ADR 16). A customer reads a
    /// file the tenant files under its own company, which is never the
    /// customer's company, so the company check that keeps a business
    /// customer to its own company's files is not made; `read` alone is
    /// allowed, and the owner's `authorize` still decides it with the
    /// customer's live scope (a share it keeps for that customer). Every other
    /// operation is refused. The read is audited as the customer.
    pub fn for_portal<'a, O: Owner>(
        &'a self,
        portal: &'a bilibi_tenancy::PortalScope,
        company: OrganisationId,
        owner: &'a O,
    ) -> Owned<'a, O> {
        Owned {
            store: self,
            scope: portal.scope(),
            company,
            owner,
            creation_proof: None,
            grant: Some(Granted::Portal),
        }
    }
    /// A facade for one subject's documents under an approved erasure (ADR
    /// 05): `delete` needs no owner permission for that subject's documents,
    /// when the subject is the grant's person ID under a declared person-keyed
    /// kind, or the owner's `erasure_subject` says it is that person's.
    /// Retention and legal holds still refuse, and every step is audited.
    pub fn for_erasure<'a, O: Owner>(
        &'a self,
        scope: &'a Scope,
        company: OrganisationId,
        owner: &'a O,
        grant: &'a Erasure,
        subject: &'a str,
    ) -> Owned<'a, O> {
        Owned {
            store: self,
            scope,
            company,
            owner,
            creation_proof: None,
            grant: Some(Granted::Erase(grant, subject)),
        }
    }
    /// One subject's live documents of this owner, in every company of the
    /// scope's tenant, keeping only those the owner lets this scope `Read` now.
    pub async fn subject_documents<O: Owner>(
        &self,
        client: &Client,
        scope: &Scope,
        owner: &O,
        subject: &str,
    ) -> Result<Vec<(OrganisationId, Metadata)>> {
        let mut documents = Vec::new();
        for (company, metadata) in self
            .documents_of(client, scope, owner, subject, false)
            .await?
        {
            match owner
                .authorize(
                    client,
                    scope,
                    company,
                    Operation::Read,
                    Some(&metadata.reference),
                )
                .await
            {
                Ok(()) => documents.push((company, metadata)),
                Err(bilibi_database::Error::Forbidden | bilibi_database::Error::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(documents)
    }
    /// Every live document of `subject` of this owner in the scope's tenant,
    /// however many, for an approved access request.
    pub async fn disclosed_documents<O: Owner>(
        &self,
        client: &Client,
        scope: &Scope,
        grant: &Disclosure,
        owner: &O,
        subject: &str,
    ) -> Result<Vec<(OrganisationId, Metadata)>> {
        grant.check_file_subject(scope, owner.owner_id(), subject)?;
        self.documents_of(client, scope, owner, subject, false)
            .await
    }
    /// Every unpurged document of `subject` an approved erasure must finish,
    /// including unpublished reservations whose bytes may already be durable.
    pub async fn erasable_documents<O: Owner>(
        &self,
        client: &Client,
        scope: &Scope,
        grant: &Erasure,
        owner: &O,
        subject: &str,
    ) -> Result<Vec<(OrganisationId, Metadata)>> {
        if grant
            .check_file_subject(scope, owner.owner_id(), subject)
            .is_err()
        {
            grant.check(scope)?;
            if !owner.erasure_subject(client, grant, subject).await? {
                return Err(bilibi_database::Error::Forbidden.into());
            }
        }
        self.documents_of(client, scope, owner, subject, true).await
    }
    async fn documents_of<O: Owner>(
        &self,
        client: &Client,
        scope: &Scope,
        owner: &O,
        subject: &str,
        unpurged: bool,
    ) -> Result<Vec<(OrganisationId, Metadata)>> {
        if !bounded(subject, 255) {
            return Err(Error::Invalid);
        }
        let state = if unpurged {
            "purged_at IS NULL"
        } else {
            "ready_at IS NOT NULL AND deleted_at IS NULL"
        };
        let (mut documents, mut after) = (Vec::new(), 0_i64);
        loop {
            let rows = client
                .query(
                    &format!("SELECT id AS row_id,company_id,{COLUMNS} FROM base_artifacts WHERE tenant_id=$1 AND owner_id=$2 AND owner_adapter=$3 AND subject=$4 AND {state} AND id>$5 ORDER BY id LIMIT 500"),
                    &[&scope.tenant(), &owner.owner_id(), &type_name::<O>(), &subject, &after],
                )
                .await?;
            let done = rows.len() < 500;
            for row in rows {
                after = row.get("row_id");
                let Ok(company) = OrganisationId::new(row.get("company_id")) else {
                    continue;
                };
                documents.push((company, stored(row).metadata));
            }
            if done {
                return Ok(documents);
            }
        }
    }
}
/// What a grant-checked facade may do without asking the owner.
enum Granted<'a> {
    Disclose(&'a Disclosure, &'a str),
    Erase(&'a Erasure, &'a str),
    /// A portal customer's read: the owner still decides, see `for_portal`.
    Portal,
}
/// Scoped facade; the concrete adapter cannot be swapped by a client string.
pub struct Owned<'a, O: Owner> {
    store: &'a Artifacts,
    scope: &'a Scope,
    company: OrganisationId,
    owner: &'a O,
    grant: Option<Granted<'a>>,
    creation_proof: Option<&'a dyn CreationProof>,
}
impl<'a, O: Owner> Owned<'a, O> {
    pub fn with_creation_proof(mut self, proof: &'a dyn CreationProof) -> Self {
        self.creation_proof = Some(proof);
        self
    }
}
const PDF: &str = "application/pdf";
impl<O: PdfOwner> Owned<'_, O> {
    /// Authorize, render through the owner, validate the output and store it as
    /// a private `application/pdf` artifact. Same call rules as `put`.
    pub async fn generate_pdf(
        &self,
        db: &mut bilibi_database::Db,
        reference: Reference,
        data: &Value,
    ) -> Result<Metadata> {
        if !data.is_object() {
            return Err(Error::Invalid);
        }
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.authorize(&**client, Operation::Create, Some(&reference))
            .await?;
        let facts = self
            .owner
            .pdf_data(&**client, self.scope, self.company, &reference, data)
            .await?;
        lifecycle::release_if_idle(db);
        let bytes = self.owner.render_pdf(facts).await?;
        self.store_pdf(db, reference, &bytes).await
    }
}
impl<O: Owner> Owned<'_, O> {
    /// Store PDF bytes made elsewhere (for example by the HTML engine) after
    /// the same structural validation; `put` rechecks authority.
    pub async fn store_pdf(
        &self,
        db: &mut bilibi_database::Db,
        reference: Reference,
        bytes: &[u8],
    ) -> Result<Metadata> {
        pdf::validate(bytes)?;
        self.put(db, reference, bytes, PDF).await
    }
}
impl Artifacts {
    pub(crate) async fn protect_tool(&self, client: &Client) -> Result<protect::Tool> {
        let get = |key: &'static str| async move {
            self.settings
                .get_global(client, key)
                .await
                .map_err(Error::from)
        };
        let seconds = get("pdf.qpdf.timeout_seconds").await?.as_u64();
        let max = get("artifacts.max_bytes").await?.as_u64();
        Ok(protect::Tool {
            binary: get("pdf.qpdf.binary")
                .await?
                .as_str()
                .ok_or(Error::PdfProtectionUnavailable)?
                .to_owned(),
            timeout: std::time::Duration::from_secs(
                seconds
                    .filter(|s| (1..=600).contains(s))
                    .ok_or(Error::Policy)?,
            ),
            max_bytes: max.filter(|max| *max > 0).ok_or(Error::Policy)? as usize,
        })
    }
    /// Whether the configured qpdf executable exists, so a caller can offer
    /// password protection. Protected renders fail closed when it does not.
    pub async fn protection_available(&self, client: &Client) -> bool {
        match self.protect_tool(client).await {
            Ok(tool) => engine::executable(&tool.binary).is_ok(),
            Err(_) => false,
        }
    }
}
impl<O: Owner> Owned<'_, O> {
    /// The PDF writer seam for bytes made elsewhere: validates, authorizes,
    /// optionally encrypts with AES-256 and stores through `put`. Encryption
    /// happens before publication, so a protected request never stores an
    /// unprotected copy. Passwords reach only the tool's private job file.
    pub async fn persist_pdf(
        &self,
        db: &mut bilibi_database::Db,
        reference: Reference,
        bytes: &[u8],
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        options.validate()?;
        pdf::validate(bytes)?;
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.authorize(&**client, Operation::Create, Some(&reference))
            .await?;
        let protected = match options.passwords() {
            None => None,
            Some((user, owner)) => {
                let tool = self.store.protect_tool(client).await?;
                lifecycle::release_if_idle(db);
                Some(protect::encrypt(&tool, bytes, user, owner).await?)
            }
        };
        let bytes = protected.as_deref().unwrap_or(bytes);
        self.publish_pdf(db, reference, bytes, options).await
    }

    pub async fn persist_unprotected_pdf(
        &self,
        db: &mut bilibi_database::Db,
        reference: Reference,
        bytes: &[u8],
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        options.validate()?;
        if options.passwords().is_some() {
            return Err(Error::Invalid);
        }
        pdf::validate(bytes)?;
        self.publish_pdf(db, reference, bytes, options).await
    }

    async fn publish_pdf(
        &self,
        db: &mut bilibi_database::Db,
        reference: Reference,
        bytes: &[u8],
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        let metadata = match (options.retention(), options.expiry()) {
            (Some(retention), _) => {
                self.put_retained(db, reference, bytes, PDF, retention.clone())
                    .await?
            }
            (None, Some(days)) => self.put_expiring(db, reference, bytes, PDF, days).await?,
            (None, None) => self.put(db, reference, bytes, PDF).await?,
        };
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let produced_at = self.clock(client).await?;
        Ok(PdfArtifact::new(
            metadata,
            options,
            self.scope.user(),
            produced_at,
        ))
    }
    /// Stores an AES-256 protected copy of an existing PDF, leaving the source
    /// unchanged. Reads (and audits) the source, then writes like `persist_pdf`.
    pub async fn protect_with_password(
        &self,
        db: &mut bilibi_database::Db,
        source: &PdfArtifact,
        user: &Secret,
        owner: Option<&Secret>,
    ) -> Result<PdfArtifact> {
        let document = self.read(db, &source.document.id).await?;
        if document.metadata.content_type != PDF {
            return Err(Error::InvalidPdf);
        }
        let reference = document.metadata.reference.clone();
        let tool = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.authorize(&**client, Operation::Create, Some(&reference))
                .await?;
            self.store.protect_tool(client).await?
        };
        lifecycle::release_if_idle(db);
        let encrypted = protect::encrypt(&tool, &document.bytes, user, owner).await?;
        let metadata = self
            .store(
                db,
                reference,
                encrypted.as_slice().into(),
                PDF,
                (None, None),
                Some(&document.metadata),
            )
            .await?;
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let produced_at = self.clock(client).await?;
        Ok(source.encrypted_copy(metadata, self.scope.user(), produced_at))
    }
    async fn clock(&self, client: &Client) -> Result<String> {
        Ok(client
            .query_one(
                "SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
                &[],
            )
            .await?
            .get(0))
    }
}
#[derive(Debug, Default)]
pub struct Recovery {
    pub purged: Vec<String>,
    pub failed: Vec<(String, Error)>,
}
/// What one authorization covers: one reference (none for `Purge`) or a set.
enum Target<'r> {
    One(Option<&'r Reference>),
    All(&'r [Reference]),
}
impl<O: Owner> Owned<'_, O> {
    async fn authorize(
        &self,
        client: &(impl GenericClient + Sync),
        operation: Operation,
        reference: Option<&Reference>,
    ) -> Result<()> {
        self.admit(client, operation, Target::One(reference)).await
    }
    /// One live-account and desk check for the set, then the owner's set rule.
    async fn authorize_all(
        &self,
        client: &(impl GenericClient + Sync),
        operation: Operation,
        references: &[Reference],
    ) -> Result<()> {
        self.admit(client, operation, Target::All(references)).await
    }
    async fn admit(
        &self,
        client: &(impl GenericClient + Sync),
        operation: Operation,
        target: Target<'_>,
    ) -> Result<()> {
        if !bounded(self.owner.owner_id(), 255) || type_name::<O>().len() > 1024 {
            return Err(Error::Invalid);
        }
        let live = self
            .store
            .authentication
            .reprove(client, self.scope)
            .await?;
        // An approved request is the authority for its subject's documents:
        // the account must still be live, but the owner is not asked. It
        // covers one file; a set is always the owner's to decide.
        let granted = match (&self.grant, operation, &target) {
            (
                Some(Granted::Disclose(grant, subject)),
                Operation::Read,
                Target::One(Some(reference)),
            ) => {
                reference.subject == *subject
                    && (grant
                        .check_file_subject(&live, self.owner.owner_id(), subject)
                        .is_ok()
                        || (grant.check(&live).is_ok()
                            && self
                                .owner
                                .disclosure_subject(client, grant, subject)
                                .await?))
            }
            (
                Some(Granted::Erase(grant, subject)),
                Operation::Delete,
                Target::One(Some(reference)),
            ) => {
                reference.subject == *subject
                    && (grant
                        .check_file_subject(&live, self.owner.owner_id(), subject)
                        .is_ok()
                        || (grant.check(&live).is_ok()
                            && self.owner.erasure_subject(client, grant, subject).await?))
            }
            _ => false,
        };
        if granted {
            return Ok(());
        }
        let portal = matches!(self.grant, Some(Granted::Portal));
        if portal
            && (operation != Operation::Read
                || live.actor().kind() != bilibi_tenancy::AccountKind::Customer)
        {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        if live.actor().person() != self.scope.actor().person()
            || live.actor().organisation() != self.scope.actor().organisation()
            || live.actor().affiliation() != self.scope.actor().affiliation()
        {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        if live.principal().is_none()
            && live.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && self.owner.requires_desk(operation)
        {
            self.store
                .authentication
                .require_work_company(client, &live, self.company)
                .await?;
        }
        if live.actor().kind() == bilibi_tenancy::AccountKind::Customer
            && !portal
            && live
                .actor()
                .organisation()
                .is_some_and(|id| id != self.company)
        {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        match target {
            Target::One(reference) => {
                self.owner
                    .authorize(client, &live, self.company, operation, reference)
                    .await?
            }
            Target::All(references) => {
                self.owner
                    .authorize_all(client, &live, self.company, operation, references)
                    .await?
            }
        }
        Ok(())
    }
    /// Refuses with `Retained` or `LegalHold` when any of this owner's
    /// documents `ids` is still protected, reading on the caller's own
    /// connection so the check and the owner's write see one state. On the
    /// owner's mutation transaction pass `lock`: the rows are held `FOR SHARE`,
    /// so a hold placed meanwhile waits for the owner's commit. An owner calls
    /// this after authorizing its own records, before it changes or moves
    /// anything a protected document belongs to; it names no document and
    /// reads no bytes. Unknown ids are `NotFound`.
    pub async fn ensure_unprotected(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        ids: &[String],
        lock: bool,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let ids = ids.to_vec();
        let rows = client
            .query(
                &format!("SELECT {COLUMNS} FROM base_artifacts WHERE public_id = ANY($1) AND tenant_id=$2 AND company_id=$3 AND owner_id=$4 AND owner_adapter=$5 ORDER BY id{}", if lock { " FOR SHARE" } else { "" }),
                &[&ids, &self.scope.tenant(), &self.company.get(), &self.owner.owner_id(), &type_name::<O>()],
            )
            .await
            .map_err(Error::from)?;
        let mut found = 0;
        for row in rows {
            let row = stored(row);
            found += 1;
            if !row.deleted {
                if let Some(refusal) = row.refusal() {
                    return Err(refusal);
                }
            }
        }
        if found == ids.len() {
            Ok(())
        } else {
            Err(Error::NotFound)
        }
    }
    async fn fetch(&self, tx: &MutationTransaction<'_>, id: &str) -> Result<Stored> {
        self.find(tx.sql(), id, " FOR UPDATE").await
    }
    /// `lock` is a module-chosen suffix, never client text.
    async fn find(
        &self,
        sql: &(impl GenericClient + Sync),
        id: &str,
        lock: &str,
    ) -> Result<Stored> {
        sql.query_opt(&format!("SELECT {COLUMNS} FROM base_artifacts WHERE public_id=$1 AND tenant_id=$2 AND company_id=$3 AND owner_id=$4 AND owner_adapter=$5{lock}"), &[&id,&self.scope.tenant(),&self.company.get(),&self.owner.owner_id(),&type_name::<O>()]).await?.map(stored).ok_or(Error::NotFound)
    }
    async fn begin<'c>(
        &self,
        client: &'c mut Client,
        action: &str,
    ) -> Result<MutationTransaction<'c>> {
        Ok(self
            .store
            .boundary
            .begin(client, self.scope.mutation_context(action))
            .await?)
    }
    async fn audit(&self, tx: &MutationTransaction<'_>, row: &Stored, action: &str) -> Result<()> {
        self.audit_with(tx, row, action, json!({})).await
    }
    /// `details` are content-free facts such as times, counts and reason codes.
    async fn audit_with(
        &self,
        tx: &MutationTransaction<'_>,
        row: &Stored,
        action: &str,
        details: Value,
    ) -> Result<()> {
        let mut payload = json!({"artifact_id":row.metadata.id,"company_id":self.company.get(),"owner_id":self.owner.owner_id()});
        if let (Some(payload), Some(details)) = (payload.as_object_mut(), details.as_object()) {
            payload.extend(details.clone());
        }
        bilibi_audit::record_action(
            tx.sql(),
            &bilibi_audit::Attribution::from_context(tx.context())?,
            None,
            action,
            payload,
            false,
        )
        .await?;
        Ok(())
    }
    async fn transition(
        &self,
        tx: &mut MutationTransaction<'_>,
        row: &Stored,
        column: &str,
    ) -> Result<Stored> {
        // column is chosen only by this module; never accept an SQL identifier.
        let query = match column {
            "ready" => "UPDATE base_artifacts SET ready_at=clock_timestamp() WHERE id=$1",
            "deleted" => "UPDATE base_artifacts SET deleted_at=clock_timestamp() WHERE id=$1",
            "purged" => "UPDATE base_artifacts SET purged_at=clock_timestamp() WHERE id=$1",
            _ => return Err(Error::Invalid),
        };
        tx.sql().execute(query, &[&row.key]).await?;
        let next = self.fetch(tx, &row.metadata.id).await?;
        tx.record(Change {
            kind: "base/artifacts.document".into(),
            id: row.key,
            old: evidence(row),
            new: evidence(&next),
        })
        .await?;
        Ok(next)
    }
}
inventory::submit! {
    bilibi_module_registry::Module {
        id:"base/artifacts",layer:bilibi_module_registry::Layer::Base,
        dependencies:&["base/audit","base/authz","base/database","base/queue","base/settings","base/tenancy","base/party_ids","base/personal_data"],
        migrations:&[("base-artifacts-001",include_str!("../migrations/001-artifacts.sql")),("base-artifacts-002",include_str!("../migrations/002-retention.sql")),("base-artifacts-003-kept",include_str!("../migrations/003-kept.sql"))],
        services:&[Service {id:"base/artifacts.install-policy",factory:|_| Ok(Arc::new(bilibi_database::seeds::SeedService(Arc::new(install::InstallPolicy))))},Service {id:"base/artifacts.store",factory:|services| Ok(Arc::new(Artifacts {
            boundary:services.get("base/database.mutations")?, settings:services.get("base/settings.store")?, authentication:services.get("base/tenancy.authentication")?,
            queue:services.get("base/queue.store")?, tokens:render::Tokens::new().map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?,
        }))}],
    }
}
