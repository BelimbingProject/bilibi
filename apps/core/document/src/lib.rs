//! A library of documents with revisions, related to records in any area
//! (`core/document`). See `README.md`.
//! Files are private `base/artifacts` documents owned here
//! (the owner adapter pattern of Core Company's files), and related records
//! are `base/records` references (the records reference holder).
mod agent_operations;
mod contributions;
mod custom;
mod customer;
mod customer_operations;
mod deletion;
mod discard;
mod email;
mod events;
mod expiry;
mod files;
mod filing;
mod history;
mod library;
mod model;
mod privacy;
mod reminders;
mod retention;
mod scan;
mod store;
mod web;

use bilibi_agent::AgentAccess;
use bilibi_artifacts::Artifacts;
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_media::Media;
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_notifications::NotificationBoundary;
use bilibi_picklists::PickLists;
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_records::Records;
use bilibi_settings::Settings;
use bilibi_tenancy::{Authentication, PortalScope, ReadClient, Scope};
use jiff::{civil::Date, Timestamp};
use std::{collections::HashMap, sync::Arc, time::SystemTime};
use store::On;
use tokio::io::AsyncRead;

pub use bilibi_records::Reference;
pub use contributions::{
    ACTIVE, ALLOWED_TYPES, DOWNLOAD, EXPIRED, LIST_CATEGORY, LIST_STATUS, LIST_SUB_CATEGORY,
    LIST_TYPE, MANAGE, MAX_UPLOAD_BYTES, MERGE, RETENTION_DAYS, RETENTION_FROM_EXPIRY,
    UPLOAD_LINK_MINUTES, VIEW,
};
// The facade's upload-link type; its module stays private.
pub use customer::{
    CustomerShare, CustomerShareInput, PortalFilter, Recipient, SharedDocument, SharedPage,
    CUSTOMER_SHARE_RECORD, PORTAL_INDEX, PORTAL_VIEW,
};
pub use email::{ACTOR_PER_HOUR, EMAIL_RECORD, RECIPIENT_PER_DAY, TENANT_PER_HOUR};
pub use expiry::SCHEDULE as EXPIRY_SCHEDULE;
pub use files::UploadLink;
pub(crate) use model::FieldError;
pub use model::{
    Custom, Draft, Patch, RevisionInput, ScanStatus, Source, Upload, FILE_TYPES, FIRST_CHANGE_LOG,
};
pub use reminders::{
    ExpiryReminder, ReminderPlan, ReminderStatus, SetReminderPlan, REASON_ACCESS_ENDED,
    REASON_ASSIGNEE_INELIGIBLE, REASON_NO_ACTIVITY_ACCESS, REASON_SYSTEM_FILER,
    REASON_TASK_MISSING, REASON_TASK_UNLINKED,
};

pub const MODULE: &str = "core/document";
pub const SERVICE: &str = "core/document.documents";
/// The audit kind of a document and its `base/records` kind.
pub const RECORD: &str = "core.document.document";
/// The audit kind of a revision.
pub const REVISION_RECORD: &str = "core.document.revision";
/// The audit kind of a durable reference protecting a document revision.
pub const PROTECTION_RECORD: &str = "core.document.revision.protection";
/// The audit kind of a link to a related record.
pub const LINK_RECORD: &str = "core.document.link";
/// The audit kind of an explicit document access grant.
pub const ACCESS_RECORD: &str = "core.document.access";
/// The audit kind of a stored file's ledger row.
pub const FILE_RECORD: &str = "core.document.file";
/// The audit kind of a person's favourite and follow marks.
pub const MARK_RECORD: &str = "core.document.mark";
/// The audit action of a metadata export (the list's CSV).
const EXPORTED: &str = "core.document.exported";
/// Recorded when a document is attached or linked to a record; see `README.md`.
pub const LINKED: &str = "core/document.linked";

/// One document as stored.
#[derive(Clone, Debug)]
pub struct Document {
    pub id: i64,
    /// The responsible filing company. Access remains explicit and is never
    /// inferred from company membership.
    pub company_id: i64,
    pub name: String,
    pub publish_date: Date,
    pub source: Source,
    /// An external document's latest link.
    pub external_url: Option<String>,
    pub category: Option<String>,
    pub sub_category: Option<String>,
    pub document_type: Option<String>,
    pub status: String,
    /// When the document expires. Past that date it counts as expired
    /// whatever its status says.
    pub expires_on: Option<Date>,
    /// The Core Activity task that reminds of the expiry, when there is one.
    pub expiry_activity_id: Option<i64>,
    /// Whose task that is: the person who set or covers the renewal reminder.
    pub expiry_user_id: Option<i64>,
    /// Why an automatic reminder task was skipped or dropped, when known.
    pub expiry_reminder_reason: Option<String>,
    /// The tenant's custom field values (`base/custom_fields`).
    pub custom: Custom,
    pub sync_id: Option<String>,
    pub related_document_id: Option<i64>,
    pub related_revision_id: Option<i64>,
    pub relation: Option<String>,
    /// The latest revision's number.
    pub revision: i32,
    pub last_revision_at: Timestamp,
    /// The account that filed it. `0` when a system principal did: the account
    /// column is null and [`Self::created_by_principal`] is set.
    pub created_by: i64,
    pub created_by_principal: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Set while Artifacts handles every revision's bytes before metadata is removed.
    pub deleting_at: Option<Timestamp>,
    pub version: i64,
}

/// One revision of a document. An internal revision has a file; an external
/// one a link.
#[derive(Clone, Debug)]
pub struct Revision {
    pub id: i64,
    pub document_id: i64,
    pub revision: i32,
    pub name: String,
    pub artifact_id: Option<String>,
    pub file_name: Option<String>,
    pub content_type: Option<String>,
    pub byte_size: Option<i64>,
    pub sha256: Option<String>,
    pub external_url: Option<String>,
    pub change_log: String,
    pub label: Option<String>,
    pub replaces_revision_id: Option<i64>,
    pub scan_status: ScanStatus,
    /// The account that added it. `0` when a system principal did.
    pub created_by: i64,
    pub created_by_principal: Option<String>,
    pub created_at: Timestamp,
}

/// One explicit document authority granted to one person.
#[derive(Clone, Debug)]
pub struct AccessGrant {
    pub id: i64,
    pub user_id: i64,
    pub can_view: bool,
    pub can_download: bool,
    pub can_manage: bool,
    pub can_share: bool,
    /// When the grant ends; `None` for one that does not expire.
    pub expires_at: Option<Timestamp>,
}

/// What a share did: the grant, and what became of the email request.
#[derive(Clone, Debug)]
pub struct Shared {
    pub grant: AccessGrant,
    /// `None` when no email was asked for.
    pub email: Option<EmailOutcome>,
}

/// What became of a request to email a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailOutcome {
    /// Recorded and queued for delivery.
    Queued,
    /// Not sent: a limit was reached (`actor_limit`, `recipient_limit` or
    /// `tenant_limit`). The share itself stands.
    RateLimited(&'static str),
}
impl EmailOutcome {
    pub fn code(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::RateLimited(_) => "rate_limited",
        }
    }
}

/// An explicit grant to give one active account. `until` is the last day it
/// works on the filing company's calendar; `email` sends the person a link to the
/// document after the change commits.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShareInput {
    pub user_id: i64,
    pub can_download: bool,
    pub can_manage: bool,
    pub can_share: bool,
    pub until: Option<Date>,
    pub email: bool,
}

/// A record a document relates to.
#[derive(Clone, Debug)]
pub struct Link {
    pub id: i64,
    pub record: Reference,
    /// The account that linked it. `0` when a system principal did.
    pub linked_by: i64,
    pub linked_by_principal: Option<String>,
    pub linked_at: Timestamp,
}

/// A file `store_file` kept, ready to become a revision.
#[derive(Clone, Debug)]
pub struct StoredFile {
    /// The owner-issued file token passed to create/add_revision. For a held
    /// upload it has the form `upload:<uuid>`; it is never stored as an
    /// Artifact id. Clean files retain their existing Artifact UUID token.
    pub artifact_id: String,
    pub scan_status: ScanStatus,
    pub file_name: String,
    pub content_type: String,
    pub byte_size: i64,
    pub sha256: String,
    /// The effective limit this upload was checked against.
    pub max_bytes: u64,
}

/// A file read from `reader` as it arrives, for `store_file_stream`.
pub struct StreamUpload<R> {
    pub file_name: String,
    pub reader: R,
}

/// What a short-lived upload link would offer, before it is made.
#[derive(Clone, Debug)]
pub struct PlannedUploadLink {
    pub file_name: String,
    pub expires_in_minutes: i64,
    pub max_bytes: u64,
}

/// A revision's file, read for one download. Never cache it for another
/// reader.
pub struct File {
    pub file_name: String,
    pub content_type: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// A revision `add_revision` would add, as its preview shows it.
#[derive(Clone, Debug)]
pub struct PlannedRevision {
    pub revision: i32,
    pub label: Option<String>,
    pub replaces_revision_id: Option<i64>,
    pub file_name: Option<String>,
    pub external_url: Option<String>,
    pub change_log: String,
}

/// What `delete` staged: the files still to delete from `base/artifacts`
/// once the caller's transaction commits.
#[derive(Clone, Debug, Default)]
pub struct Deleted {
    pub files: Vec<String>,
}

/// One reader's own favourite and follow marks on one document. Marks are
/// personal: they grant nothing and nobody else sees them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub favourite: bool,
    pub following: bool,
}

/// The marks a change sets; `None` leaves a mark as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarkPatch {
    pub favourite: Option<bool>,
    pub following: Option<bool>,
}

/// Narrows the library by expiry date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryFilter {
    /// The expiry date has passed.
    Expired,
    /// Expires within the next 30 days.
    Soon,
    /// Has an expiry date without a live linked reminder whose owner still has access.
    NeedsReminder,
}
impl ExpiryFilter {
    pub fn code(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Soon => "soon",
            Self::NeedsReminder => "needs_reminder",
        }
    }
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "expired" => Some(Self::Expired),
            "soon" => Some(Self::Soon),
            "needs_reminder" => Some(Self::NeedsReminder),
            _ => None,
        }
    }
}

/// Narrows the library to the reader's own marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkFilter {
    Favourites,
    Following,
}
impl MarkFilter {
    pub fn code(self) -> &'static str {
        match self {
            Self::Favourites => "favourites",
            Self::Following => "following",
        }
    }
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "favourites" => Some(Self::Favourites),
            "following" => Some(Self::Following),
            _ => None,
        }
    }
}

/// Why another document looks like the one asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateReason {
    /// Some revision holds a file with the same content.
    SameFile,
    /// An external document with the same latest link.
    SameLink,
    /// The same name, ignoring case and spaces at the ends.
    SameName,
}
impl DuplicateReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::SameFile => "same_file",
            Self::SameLink => "same_link",
            Self::SameName => "same_name",
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Self::SameFile => "Same file",
            Self::SameLink => "Same link",
            Self::SameName => "Same name",
        }
    }
}

/// A document the reader may see that looks like another one.
#[derive(Clone, Debug)]
pub struct Duplicate {
    pub document: Document,
    pub reasons: Vec<DuplicateReason>,
}

/// One document a merge removes, fenced on the version the reader saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeSource {
    pub id: i64,
    pub version: i64,
}

/// What a merge does, as its preview shows it.
#[derive(Clone, Debug)]
pub struct MergePlan {
    pub survivor: Document,
    /// The documents that go, in id order.
    pub sources: Vec<Document>,
    /// Revisions that move to the survivor, renumbered after its latest.
    pub revisions: i64,
    /// Links the survivor does not have yet.
    pub links: i64,
}

/// What a merge did.
#[derive(Clone, Debug)]
pub struct Merged {
    pub survivor: Document,
    pub removed: Vec<i64>,
    pub revisions: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    LastRevision,
    Name,
    PublishDate,
    Created,
    /// When the document was shared with a customer. In `shared_with_me` it
    /// is the signed-in customer's own share time (`SharedDocument::shared_at`);
    /// the staff list orders it as `LastRevision`.
    SharedAt,
}

/// A page of the documents the reader may see. `page` counts from 1.
#[derive(Clone, Debug)]
pub struct Filter {
    /// Part of the name, ignoring case.
    pub search: String,
    pub category: Option<String>,
    pub document_type: Option<String>,
    pub status: Option<String>,
    /// Related to this record.
    pub related: Option<Reference>,
    /// Only the reader's own favourites or follows.
    pub marked: Option<MarkFilter>,
    pub expiry: Option<ExpiryFilter>,
    /// Show only private documents whose complete revision set is due.
    pub retention_due: bool,
    pub sort: Sort,
    pub descending: bool,
    pub page: i64,
    pub page_size: i64,
}
impl Default for Filter {
    fn default() -> Self {
        Self {
            search: String::new(),
            category: None,
            document_type: None,
            status: None,
            related: None,
            marked: None,
            expiry: None,
            retention_due: false,
            sort: Sort::LastRevision,
            descending: true,
            page: 1,
            page_size: 25,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Page {
    pub entries: Vec<Document>,
    pub total: i64,
    /// For the due view, the latest retain-until among each document's files.
    pub retention_due_at: HashMap<i64, SystemTime>,
}

pub type WriteResult<T> = std::result::Result<T, WriteError>;
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("The document could not be found.")]
    NotFound,
    #[error("You do not have permission to change this document. Ask your administrator if you need access.")]
    Forbidden,
    #[error("Someone else changed this. Reload and try again.")]
    Stale,
    #[error("Invalid input")]
    Invalid(Vec<FieldError>),
    /// `base/records.check` refused the related record; the text completes
    /// "The related record …".
    #[error("The related record {0}.")]
    RelatedRefused(&'static str),
    #[error("The file is larger than the {} MiB allowed.", max_bytes / (1024 * 1024))]
    TooLarge { max_bytes: u64 },
    #[error(
        "The file is too large to read inline ({byte_size} bytes; limit is {max_bytes} bytes)."
    )]
    ReadTooLarge { max_bytes: usize, byte_size: i64 },
    #[error("This file is quarantined and cannot be downloaded.")]
    Quarantined,
    #[error("This document has a file still being scanned; try again after the check settles.")]
    ScanPending,
    #[error("The documents cannot be merged: {0}.")]
    MergeRefused(&'static str),
    #[error("This file is retained until its retain-until date and cannot be deleted yet.")]
    Retained,
    #[error("This file is under legal hold and cannot be deleted.")]
    LegalHold,
    #[error("This document has a revision protected by a related record.")]
    Protected,
    #[error(transparent)]
    Access(#[from] Error),
}
impl WriteError {
    pub(crate) fn field(field: &'static str, message: impl Into<String>) -> Self {
        Self::Invalid(vec![FieldError::new(field, message)])
    }
}

/// The `core/document` facade. Every call refreshes the scope and checks its
/// capability; no call takes a tenant, company or actor from input.
pub struct Documents {
    authentication: Arc<Authentication>,
    agent: Arc<AgentAccess>,
    boundary: Arc<MutationBoundary>,
    artifacts: Arc<Artifacts>,
    media: Arc<Media>,
    records: Arc<Records>,
    picklists: Arc<PickLists>,
    settings: Arc<Settings>,
    directory: Arc<PrincipalDirectory>,
    notifications: Arc<NotificationBoundary>,
    custom: Arc<bilibi_custom_fields::CustomFields>,
    activities: Arc<bilibi_activity::Activities>,
    events: Arc<bilibi_events::Events>,
    queue: Arc<bilibi_queue::Queue>,
}
impl Documents {
    async fn fresh(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        self.authentication.reprove(client, scope).await
    }
    fn store(&self) -> store::Store<'_> {
        store::Store {
            authentication: &self.authentication,
            records: &self.records,
            picklists: &self.picklists,
            directory: &self.directory,
            notifications: &self.notifications,
            settings: &self.settings,
            custom: &self.custom,
            activities: &self.activities,
            events: &self.events,
            artifacts: &self.artifacts,
            queue: &self.queue,
            media: &self.media,
        }
    }

    /// Keeps `upload` as a private file under the `core.document` artifacts
    /// owner, filed under the actor's company, outside any business
    /// transaction (as `base/artifacts` requires). Needs
    /// `core.document.manage`. The type comes from the file name's extension,
    /// must be one of `core.document.allowed_types` and must match the bytes;
    /// the size must be within `core.document.max_upload_bytes` and the
    /// operator's `artifacts.max_bytes`. Attach the result with `attach`,
    /// `create` or `add_revision`; a file still not attached a day later is
    /// removed by its discard job (`discard.rs`).
    pub async fn store_file(
        &self,
        db: &mut Db,
        scope: &Scope,
        upload: Upload<'_>,
    ) -> WriteResult<StoredFile> {
        let scope = {
            let client = db.get().await.map_err(Error::from)?;
            self.fresh(&**client, scope).await?
        };
        files::store(
            db,
            &scope,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            upload,
        )
        .await
    }

    /// [`store_file`](Self::store_file) for a system principal, stored under
    /// `company`. The principal must hold `core.document.manage`, and that grant
    /// must name `company`. A person is refused. There is no desk fallback.
    pub async fn store_file_for_company(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        upload: Upload<'_>,
    ) -> WriteResult<StoredFile> {
        let scope = {
            let client = db.get().await.map_err(Error::from)?;
            self.fresh(&**client, scope).await?
        };
        files::store_with_company(
            db,
            &scope,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            Some(company),
            upload,
        )
        .await
    }

    /// [`store_file`](Self::store_file) for a body read from `upload.reader`
    /// as it arrives, so a large AI upload is never held whole in memory.
    /// Media checks and hashes it while writing it to disk; the same type,
    /// size, scan and permission rules apply.
    pub async fn store_file_stream<R: AsyncRead + Unpin + Send>(
        &self,
        db: &mut Db,
        scope: &Scope,
        upload: StreamUpload<R>,
    ) -> WriteResult<StoredFile> {
        let scope = {
            let client = db.get().await.map_err(Error::from)?;
            self.fresh(&**client, scope).await?
        };
        files::store_stream(
            db,
            &scope,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            upload.file_name,
            upload.reader,
        )
        .await
    }

    /// [`store_file_stream`](Self::store_file_stream) for a system principal,
    /// stored under `company`. Refuses a person and requires `company` in the
    /// principal's `core.document.manage` grant.
    pub async fn store_file_stream_for_company<R: AsyncRead + Unpin + Send>(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        upload: StreamUpload<R>,
    ) -> WriteResult<StoredFile> {
        let scope = {
            let client = db.get().await.map_err(Error::from)?;
            self.fresh(&**client, scope).await?
        };
        files::store_stream_with_company(
            db,
            &scope,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            Some(company),
            upload.file_name,
            upload.reader,
        )
        .await
    }

    /// Makes a short-lived, single-use upload link for `file_name`, for an AI
    /// app that cannot hold the connection's bearer token. Needs
    /// `core.document.manage`; the URL is returned once in the commit.
    pub async fn create_upload_link(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        file_name: &str,
    ) -> WriteResult<UploadLink> {
        files::create_upload_link(tx, scope, &self.settings, file_name).await
    }

    /// [`create_upload_link`](Self::create_upload_link)'s checks without the
    /// write, for its preview.
    pub async fn preview_upload_link(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        file_name: &str,
    ) -> WriteResult<PlannedUploadLink> {
        let terms = files::preview_upload_link(client, scope, &self.settings, file_name).await?;
        Ok(PlannedUploadLink {
            file_name: terms.file_name,
            expires_in_minutes: terms.minutes,
            max_bytes: terms.max_bytes,
        })
    }

    /// Consumes an upload link's ticket once and stores the bytes `reader`
    /// sends for it, as the link's owner. The owner, workplace and their live
    /// permissions are re-proved; the file rules are those of `store_file`.
    pub async fn store_link_upload<R: AsyncRead + Unpin + Send>(
        &self,
        db: &mut Db,
        token: &str,
        reader: R,
    ) -> WriteResult<StoredFile> {
        files::store_link_upload(
            db,
            &self.authentication,
            &self.agent,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            token,
            reader,
        )
        .await
    }

    /// this actor, and links it to `related` after `base/records.check` for
    /// the actor. Idempotent on `artifact_id`: once attached, a second call
    /// returns the same document and adds the link. Needs
    /// `core.document.manage`.
    pub async fn attach(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        related: &Reference,
        artifact_id: &str,
        name: Option<&str>,
        category: Option<&str>,
    ) -> WriteResult<i64> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .attach(tx, &scope, related, artifact_id, name, category)
            .await
    }

    /// Creates a document from `draft` with its first revision and links.
    /// Needs `core.document.manage`. The filing company is the actor's desk.
    pub async fn create(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
    ) -> WriteResult<Document> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create(tx, &scope, draft).await
    }

    /// [`Self::create`] for a system principal, filed under `company`.
    /// The principal must hold `core.document.manage`, and that grant must
    /// name `company`. A person is refused. There is no desk fallback.
    pub async fn create_for_company(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        draft: &Draft,
    ) -> WriteResult<Document> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .create_for_company(tx, &scope, company, draft)
            .await
    }

    /// Protects one exact revision for a related record. A protected revision
    /// cannot be deleted or merged out from under that record. Needs `core.document.manage`
    /// and the document's explicit manage grant.
    pub async fn protect_revision(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        revision: i32,
        owner: &Reference,
        reason: &str,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .protect_revision(tx, &scope, id, revision, owner, reason)
            .await
    }

    /// Changes the fields `patch` names, fenced on `version`. Needs
    /// `core.document.manage` and a document the actor may see.
    pub async fn update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        patch: &Patch,
    ) -> WriteResult<Document> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().update(tx, &scope, id, version, patch).await
    }

    /// Adds a revision: a new stored file for an internal document, a new
    /// link for an external one. The number defaults to the latest plus one
    /// and must be above it; skipped numbers stay skipped. Fenced on the
    /// document's `version`, which it moves on.
    pub async fn add_revision(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        input: &RevisionInput,
    ) -> WriteResult<Revision> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .add_revision(tx, &scope, id, version, input)
            .await
    }

    /// Relates the document to `record` after `base/records.check` for the
    /// actor. Linking a record already linked returns that link.
    pub async fn link(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        record: &Reference,
    ) -> WriteResult<Link> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().link(tx, &scope, id, record).await
    }

    /// Removes the document's link to `record`.
    pub async fn unlink(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        record: &Reference,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().unlink(tx, &scope, id, record).await
    }

    /// Marks the document as deleting in the caller's transaction, fenced on
    /// `version`, and queues the durable job that deletes its files as one
    /// protected `base/artifacts` batch and then its revisions, links and
    /// marks (`deletion.rs`). A retained or held revision refuses the delete
    /// before anything is marked (`WriteError::Retained` or `LegalHold`, in
    /// `preview_delete` too), so the document stays readable with its full
    /// history; the later batch check is the same fence under its own locks.
    pub async fn delete(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<Deleted> {
        let scope = self.fresh(tx.sql(), scope).await?;
        let deleted = self.store().delete(tx, &scope, id, version).await?;
        self.store().finish_delete(tx, &scope, id).await?;
        Ok(deleted)
    }

    /// Deletes files this actor stored but never attached. Released document
    /// revisions are refused here; `delete` handles their history as one
    /// protected batch.
    pub async fn discard_files(
        &self,
        db: &mut Db,
        scope: &Scope,
        artifact_ids: &[String],
    ) -> Result<Vec<(String, WriteError)>> {
        let scope = self.fresh(&**db.get().await?, scope).await?;
        Ok(files::discard(db, &scope, &self.boundary, &self.artifacts, artifact_ids).await)
    }

    /// One document the reader may see through an explicit user
    /// grant. Links never grant access.
    pub async fn get(&self, db: &Db, scope: &Scope, id: i64) -> Result<Document> {
        let client = db.get().await?;
        self.get_on(&**client, scope, id).await
    }
    /// [`Documents::get`] on the caller's connection or transaction, for a
    /// caller that already holds one (ADR 38): the same live-scope check,
    /// explicit-grant access rule and answer, taking no pooled connection.
    pub async fn get_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Document> {
        let scope = self.fresh(client, scope).await?;
        self.store().get(client, &scope, id).await
    }
    /// The document's revisions, newest number first.
    pub async fn revisions(&self, db: &Db, scope: &Scope, id: i64) -> Result<Vec<Revision>> {
        let client = db.get().await?;
        self.revisions_on(&**client, scope, id).await
    }
    /// [`Documents::revisions`] on the caller's connection or transaction,
    /// for a caller that already holds one (ADR 38): the same live-scope
    /// check, explicit-grant access rule and newest-first revision list,
    /// taking no pooled connection.
    pub async fn revisions_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Vec<Revision>> {
        let scope = self.fresh(client, scope).await?;
        self.store().get(client, &scope, id).await?;
        store::revisions(client, &scope, id).await
    }
    /// Base retention and legal hold for each private revision this manager
    /// may change. A viewer without the document's manage grant learns none.
    pub async fn retention_statuses(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
    ) -> Result<HashMap<i32, bilibi_artifacts::RetentionStatus>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        let document = self.store().get(&**client, &scope, id).await?;
        bilibi_authz::authorize_proof(&**client, &scope, MANAGE).await?;
        if !store::permission(&**client, &scope, id, "manage").await? {
            return Err(Error::Forbidden);
        }
        let rows = client.query(
            "SELECT revision,artifact_id FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 AND artifact_id IS NOT NULL ORDER BY revision",
            &[&scope.tenant(), &id],
        ).await?;
        let mut revisions = HashMap::new();
        for row in rows {
            revisions.insert(row.get::<_, String>(1), row.get::<_, i32>(0));
        }
        let ids: Vec<String> = revisions.keys().cloned().collect();
        let company = bilibi_party_ids::OrganisationId::new(document.company_id)
            .map_err(|_| Error::Internal)?;
        let owned = self.artifacts.for_owner(&scope, company, &files::FILES);
        let mut result = HashMap::new();
        for chunk in ids.chunks(1000) {
            let states =
                owned
                    .retention_statuses(client, chunk)
                    .await
                    .map_err(|error| match error {
                        bilibi_artifacts::Error::Database(Error::Forbidden) => Error::Forbidden,
                        bilibi_artifacts::Error::NotFound => Error::NotFound,
                        other => {
                            bilibi_module_registry::server_log!(
                                Error,
                                "error: document retention status unavailable: {}",
                                other.code()
                            );
                            Error::Internal
                        }
                    })?;
            for state in states {
                if let Some(revision) = revisions.get(&state.id) {
                    result.insert(*revision, state);
                }
            }
        }
        Ok(result)
    }
    /// The latest revision of each document given, by document id, in one
    /// read, for the pages. The documents are ones `list` or `get` returned
    /// to this reader.
    pub(crate) async fn latest_revisions(
        &self,
        db: &Db,
        scope: &Scope,
        documents: &[Document],
    ) -> Result<std::collections::HashMap<i64, Revision>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        let ids: Vec<i64> = documents.iter().map(|d| d.id).collect();
        store::latest_revisions(&**client, &scope, &ids).await
    }
    /// The filing company names for `documents`, by company id, in one
    /// tenant-scoped read, for the CSV export. The documents are ones `list`
    /// already returned to this reader.
    pub(crate) async fn company_names(
        &self,
        db: &Db,
        scope: &Scope,
        documents: &[Document],
    ) -> Result<std::collections::HashMap<i64, String>> {
        let mut ids: Vec<i64> = documents.iter().map(|d| d.company_id).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::company_names(&**client, &scope, &ids).await
    }
    /// Which of `ids` the reader holds `permission` (`"manage"` or
    /// `"download"`) on, in one read, for the pages that draw a control per row.
    pub(crate) async fn granted(
        &self,
        db: &Db,
        scope: &Scope,
        ids: &[i64],
        permission: &str,
    ) -> Result<std::collections::HashSet<i64>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        library::granted(&**client, &scope, ids, permission).await
    }
    /// The largest file `store_file` accepts in this tenant now, so a page
    /// declares its file input with it and refuses a larger file before any
    /// byte arrives; `store_file` still checks it.
    pub(crate) async fn upload_limit(&self, db: &Db, scope: &Scope) -> Result<u64> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        files::upload_limit(&**client, &scope, &self.settings).await
    }
    /// Records a `core.document.exported` action for a metadata export:
    /// the filter it used and how many of how many matches it wrote.
    pub(crate) async fn exported(
        &self,
        db: &Db,
        scope: &Scope,
        filter: &Filter,
        rows: usize,
        total: usize,
    ) -> Result<()> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        bilibi_audit::record_action(
            &**client,
            &bilibi_audit::Attribution::from_scope(&scope),
            None,
            EXPORTED,
            serde_json::json!({
                "format": "csv",
                "rows": rows,
                "total": total,
                "filter": {
                    "search": filter.search,
                    "category": filter.category,
                    "document_type": filter.document_type,
                    "status": filter.status,
                    "related": filter.related.as_ref().map(|r| format!("{}:{}", r.kind, r.id)),
                    "marked": filter.marked.map(|m| m.code()),
                    "expiry": filter.expiry.map(|e| e.code()),
                    "retention_due": filter.retention_due,
                },
            }),
            false,
        )
        .await?;
        Ok(())
    }
    /// The records the document relates to, oldest link first.
    pub async fn links(&self, db: &Db, scope: &Scope, id: i64) -> Result<Vec<Link>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        self.store().get(&**client, &scope, id).await?;
        store::links(&**client, &scope, id).await
    }
    /// A page of the library restricted to explicit user
    /// grants. `related` filters that already-authorized set; it grants no
    /// additional access.
    pub async fn list(&self, db: &Db, scope: &Scope, filter: &Filter) -> Result<Page> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        self.store().list(client, &scope, filter).await
    }
    /// The documents linked to `record`, newest revision first; the record
    /// must be one the reader may view.
    pub async fn for_record(
        &self,
        db: &Db,
        scope: &Scope,
        record: &Reference,
        page_size: i64,
    ) -> Result<Page> {
        let filter = Filter {
            related: Some(record.clone()),
            page_size,
            ..Filter::default()
        };
        self.list(db, scope, &filter).await
    }
    /// One revision's file, read through `base/artifacts` (which rechecks
    /// access and audits the read) every time. Needs
    /// `core.document.download` and the document's live download grant.
    /// Filing-company desks grant no document access (ADR 23).
    pub async fn read_file(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        revision: i32,
    ) -> WriteResult<File> {
        self.read_file_bounded(db, scope, id, Some(revision), None)
            .await
            .map(|(_, file)| file)
    }

    /// [`read_file`](Self::read_file) bounded to `max_bytes` for inline reads
    /// (such as AI Connect). When `revision` is omitted, reads the document's
    /// latest revision. Authorization, clean-scan and state checks run before
    /// the size cap and before reading bytes from disk.
    pub async fn read_file_within(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        revision: Option<i32>,
        max_bytes: usize,
    ) -> WriteResult<(i32, File)> {
        self.read_file_bounded(db, scope, id, revision, Some(max_bytes))
            .await
    }

    async fn read_file_bounded(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        revision: Option<i32>,
        max_bytes: Option<usize>,
    ) -> WriteResult<(i32, File)> {
        let (scope, document) = {
            let client = db.get().await.map_err(Error::from)?;
            let scope = self.fresh(&**client, scope).await?;
            let document = self.store().get(&**client, &scope, id).await;
            (scope, document)
        };
        let target_revision = match &document {
            Ok(doc) => revision.unwrap_or(doc.revision),
            Err(_) => revision.unwrap_or(0),
        };
        let read = match document {
            Ok(document) => {
                files::read_bounded(
                    db,
                    &scope,
                    &self.artifacts,
                    &document,
                    target_revision,
                    max_bytes,
                )
                .await
            }
            Err(error) => Err(error.into()),
        };
        if matches!(
            read,
            Err(WriteError::Forbidden | WriteError::Access(Error::Forbidden))
        ) {
            files::record_refused(
                &**db.get().await.map_err(Error::from)?,
                &scope,
                id,
                target_revision,
            )
            .await?;
        }
        read.map(|file| (target_revision, file))
    }
    /// What `create` would store, with no write, on the client a plan hands
    /// its preview: the draft with its defaults filled in and its records
    /// in their one spelling. An omitted publish date stays `None` (today on
    /// commit).
    pub async fn preview_create(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        draft: &Draft,
    ) -> WriteResult<Draft> {
        Ok(self
            .store()
            .prepare_create(On::Preview(client), scope, draft, None)
            .await?
            .draft())
    }
    /// What [`Self::create_for_company`] would store, with no write.
    pub async fn preview_create_for_company(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: i64,
        draft: &Draft,
    ) -> WriteResult<Draft> {
        Ok(self
            .store()
            .prepare_create(On::Preview(client), scope, draft, Some(company))
            .await?
            .draft())
    }
    /// What `update` would store, with no write: the document before and
    /// after.
    pub async fn preview_update(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        patch: &Patch,
    ) -> WriteResult<(Document, Document)> {
        let (before, after, _) = self
            .store()
            .prepare_update(On::Preview(client), scope, id, version, patch)
            .await?;
        Ok((before, after))
    }
    /// What `add_revision` would add, with no write.
    pub async fn preview_revision(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        input: &RevisionInput,
    ) -> WriteResult<(Document, PlannedRevision)> {
        let plan = self
            .store()
            .prepare_revision(On::Preview(client), scope, id, version, input)
            .await?;
        let planned = PlannedRevision {
            revision: plan.revision,
            label: plan.label,
            replaces_revision_id: plan.replaces_revision_id,
            file_name: plan.file.as_ref().map(|f| f.file_name().to_owned()),
            external_url: plan.external_url,
            change_log: plan.change_log,
        };
        Ok((plan.document, planned))
    }
    /// What `link` would do, with no write: the document, the record in its
    /// one spelling, and whether it is linked already.
    pub async fn preview_link(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        record: &Reference,
    ) -> WriteResult<(Document, Reference, bool)> {
        let (document, record, existing) = self
            .store()
            .prepare_link(On::Preview(client), scope, id, record)
            .await?;
        Ok((document, record, existing.is_some()))
    }
    /// The link `unlink` would remove, with no write.
    pub async fn preview_unlink(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        record: &Reference,
    ) -> WriteResult<(Document, Link)> {
        self.store()
            .prepare_unlink(On::Preview(client), scope, id, record)
            .await
    }
    /// The document `delete` would remove, with no write.
    pub async fn preview_delete(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<Document> {
        self.store()
            .prepare_delete(On::Preview(client), scope, id, version)
            .await
    }
    /// The reader's own favourite and follow marks on `ids`, in one read.
    /// Only documents the reader may see are answered; a document without
    /// marks is `Marks::default()`.
    pub async fn marks(
        &self,
        db: &Db,
        scope: &Scope,
        ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, Marks>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        library::marks(&**client, &scope, ids).await
    }

    /// Sets the reader's own marks on a document they may see. Needs
    /// `core.document.view` and an explicit view grant; it changes nothing but
    /// the reader's marks.
    pub async fn mark(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        patch: MarkPatch,
    ) -> WriteResult<Marks> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().mark(tx, &scope, id, patch).await
    }

    /// The document and the marks `mark` would leave, with no write.
    pub async fn preview_mark(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        patch: MarkPatch,
    ) -> WriteResult<(Document, Marks)> {
        self.store().preview_mark(client, scope, id, patch).await
    }

    /// The other documents the reader may see that look like `id`: the same
    /// file in any revision, the same latest link or the same name. A document
    /// the reader has no grant on is never named and never counted.
    pub async fn duplicates(&self, db: &Db, scope: &Scope, id: i64) -> Result<Vec<Duplicate>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        self.store().duplicates(&**client, &scope, id).await
    }

    /// The documents the reader may see that already hold a file with this
    /// SHA-256, for the warning after an upload.
    pub async fn duplicates_of_file(
        &self,
        db: &Db,
        scope: &Scope,
        sha256: &str,
    ) -> Result<Vec<Document>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        library::duplicates_of_file(&**client, &scope, sha256).await
    }

    /// Stores a private copy of the document's latest file under the actor's
    /// company. `core.document.copy` calls this before its transaction: the
    /// bytes cannot ride inside the contract. The discard job removes the
    /// file if it is not attached within a day. Needs `core.document.manage`,
    /// the download grant and a clean latest file. A link has no file to copy.
    pub async fn copy_file(&self, db: &mut Db, scope: &Scope, id: i64) -> WriteResult<StoredFile> {
        let (scope, document) = {
            let client = db.get().await.map_err(Error::from)?;
            let scope = self.fresh(&**client, scope).await?;
            let document = self.store().copyable(&**client, &scope, id).await?;
            (scope, document)
        };
        let file = files::read(db, &scope, &self.artifacts, &document, document.revision).await?;
        db.release();
        files::store(
            db,
            &scope,
            &self.boundary,
            &self.artifacts,
            &self.media,
            &self.settings,
            &self.queue,
            Upload {
                bytes: &file.bytes,
                file_name: &file.file_name,
            },
        )
        .await
    }

    /// Copies the document: the same name (prefixed "Copy of"), publication
    /// date, category, sub-category and type, and only the latest revision,
    /// whose change log is "Document created". For a file, `artifact_id` is
    /// the duplicate `copy_file` stored; a link needs none. The copy is filed under the
    /// actor's company with the list's default status. Links, access grants
    /// and marks are not copied: only the actor can see the copy until they
    /// share it. Needs `core.document.manage`.
    pub async fn copy(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        artifact_id: Option<&str>,
    ) -> WriteResult<Document> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().copy(tx, &scope, id, artifact_id).await
    }

    /// The draft `copy` would create, with no write.
    pub async fn preview_copy(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        artifact_id: Option<&str>,
    ) -> WriteResult<Draft> {
        self.store()
            .preview_copy(client, scope, id, artifact_id)
            .await
    }

    /// What merging `sources` into `survivor` would do, with no write.
    pub async fn preview_merge(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        survivor: MergeSource,
        sources: &[MergeSource],
    ) -> WriteResult<MergePlan> {
        self.store()
            .preview_merge(client, scope, survivor, sources)
            .await
    }

    /// Merges duplicate documents into `survivor`. Each source's revisions
    /// move to the survivor after its latest, renumbered and with the change
    /// log saying where they came from; links, explicit grants of active
    /// accounts and marks are combined; each source is removed and
    /// `base/records` repoints every reference to it. Needs
    /// `core.document.merge` and, on every document, `core.document.manage`
    /// with the explicit manage and share grants, because a merge unites who
    /// may read them. The documents must be of one source (files or links) and
    /// filed under one company. Files stay where they are.
    pub async fn merge(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        survivor: MergeSource,
        sources: &[MergeSource],
    ) -> WriteResult<Merged> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().merge(tx, &scope, survivor, sources).await
    }

    /// Whether the reader may merge: the capability, plus manage and share
    /// grants on `document`.
    pub async fn may_merge(&self, db: &Db, scope: &Scope, document: &Document) -> Result<bool> {
        let client = db.get().await?;
        if !bilibi_authz::holds_proof(&**client, scope, MERGE).await?
            || !bilibi_authz::holds_proof(&**client, scope, MANAGE).await?
        {
            return Ok(false);
        }
        Ok(
            store::permission(&**client, scope, document.id, "manage").await?
                && store::permission(&**client, scope, document.id, "share").await?
                && store::full_open_grant(&**client, scope, document.id).await?,
        )
    }
    /// Names references with the reader's permissions (`base/records`).
    pub(crate) fn records(&self) -> &Records {
        &self.records
    }
    /// Whether the reader may create and change documents.
    pub async fn may_manage(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        bilibi_authz::holds_proof(&**client, scope, MANAGE).await
    }
    /// Whether the reader holds the module capability and an explicit manage
    /// grant on `document`.
    pub async fn may_change(&self, db: &Db, scope: &Scope, document: &Document) -> Result<bool> {
        let client = db.get().await?;
        if !bilibi_authz::holds_proof(&**client, scope, MANAGE).await? {
            return Ok(false);
        }
        store::permission(&**client, scope, document.id, "manage").await
    }
    /// The tenant's active custom fields for documents, in the order defined.
    pub async fn custom_fields(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<Vec<bilibi_custom_fields::Definition>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        bilibi_authz::authorize_proof(&**client, &scope, VIEW).await?;
        self.custom
            .active(&**client, &scope, custom::RECORD_TYPE)
            .await
    }
    /// Base Custom Fields, for the pages' shared reading and editing of
    /// pick-list and record values.
    pub(crate) fn custom_values(&self) -> &bilibi_custom_fields::CustomFields {
        &self.custom
    }
    /// Whether the reader may download files.
    pub async fn may_download(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        self.may_download_on(&**client, scope).await
    }
    /// [`Documents::may_download`] on the caller's connection or transaction,
    /// for a caller that already holds one (ADR 38): the same
    /// `core.document.download` check and answer, taking no pooled connection.
    pub async fn may_download_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool> {
        bilibi_authz::holds_proof(client, scope, DOWNLOAD).await
    }

    /// The explicit grants, visible only to someone allowed to share this document.
    pub async fn access(&self, db: &Db, scope: &Scope, id: i64) -> WriteResult<Vec<AccessGrant>> {
        let client = db.get().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        self.store().access(&**client, &scope, id).await
    }

    /// Adds or replaces one explicit user grant, optionally ending after a
    /// day (`until`). With `email`, the request to mail the person a link
    /// to the document is recorded (audited) and queued as a durable job
    /// unless a limit is reached (`EmailOutcome::RateLimited`; the grant still
    /// stands). The link carries no token: it opens the document only for
    /// that account, while the grant lasts, and delivery rechecks both.
    pub async fn share(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        input: &ShareInput,
    ) -> WriteResult<Shared> {
        let scope = self.fresh(tx.sql(), scope).await?;
        let (grant, document) = self.store().share(tx, &scope, id, input).await?;
        let email = if input.email {
            Some(
                self.store()
                    .request_email(tx, &scope, &document, grant.user_id)
                    .await?,
            )
        } else {
            None
        };
        Ok(Shared { grant, email })
    }

    /// The explicit grant `share` would add or replace, without writing it.
    pub async fn preview_share(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        input: &ShareInput,
    ) -> WriteResult<AccessGrant> {
        self.store().preview_share(client, scope, id, input).await
    }

    /// Removes one explicit grant. The caller's own grant cannot be removed.
    pub async fn unshare(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        grant: i64,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().unshare(tx, &scope, id, grant).await
    }

    /// The explicit grant `unshare` would remove, without writing it.
    pub async fn preview_unshare(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        grant: i64,
    ) -> WriteResult<AccessGrant> {
        self.store().preview_unshare(client, scope, id, grant).await
    }

    /// Every share of the document with a portal customer, ended ones too.
    /// Visible only to someone allowed to share the document.
    pub async fn customer_shares(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
    ) -> WriteResult<Vec<CustomerShare>> {
        let client = db.get().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        self.store().customer_shares(&**client, &scope, id).await
    }

    /// Shares a document that keeps a file with a portal customer: one
    /// Person, or every business customer who signs in for one Company.
    /// Sharing again with the same customer replaces the end. Needs
    /// `core.document.manage` and the share permission, as `share` does; the
    /// recipient must be a record the actor may see (`base/records`).
    pub async fn share_customer(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        input: &CustomerShareInput,
    ) -> WriteResult<CustomerShare> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().share_customer(tx, &scope, id, input).await
    }

    /// The share `share_customer` would add or replace, without writing it.
    pub async fn preview_share_customer(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        input: &CustomerShareInput,
    ) -> WriteResult<CustomerShare> {
        self.store()
            .preview_share_customer(client, scope, id, input)
            .await
    }

    /// Revokes one customer share: the customer stops seeing the document
    /// on their next read.
    pub async fn unshare_customer(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        share: i64,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().unshare_customer(tx, &scope, id, share).await
    }

    /// Resolves renewal reminder state for `documents` in one batch.
    pub async fn reminders(
        &self,
        db: &Db,
        scope: &Scope,
        documents: &[Document],
    ) -> Result<HashMap<i64, ExpiryReminder>> {
        let client = db.get().await?;
        self.reminders_on(&**client, scope, documents).await
    }

    /// [`Documents::reminders`] on the caller's connection or transaction.
    pub async fn reminders_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        documents: &[Document],
    ) -> Result<HashMap<i64, ExpiryReminder>> {
        let scope = self.fresh(client, scope).await?;
        self.store()
            .resolve_reminders_on(client, &scope, documents)
            .await
    }

    /// Describes what creating or updating `expires_on` would do to the
    /// document's renewal reminder, without writing.
    pub async fn preview_expiry_plan(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        before: Option<&Document>,
        after_expires_on: Option<Date>,
        explicit_date_in_patch: bool,
    ) -> Result<Option<ReminderPlan>> {
        self.store()
            .preview_expiry_plan(
                client,
                scope,
                before,
                after_expires_on,
                explicit_date_in_patch,
            )
            .await
    }

    /// Checks `set_reminder` without writing.
    pub async fn preview_set_reminder(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        assignee_user_id: Option<i64>,
    ) -> WriteResult<SetReminderPlan> {
        self.store()
            .preview_set_reminder(client, scope, id, version, assignee_user_id)
            .await
    }

    /// Sets or hands over a document's renewal reminder atomically under the
    /// document lock and version fence.
    pub async fn set_reminder(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        assignee_user_id: Option<i64>,
    ) -> WriteResult<Document> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .set_reminder(tx, &scope, id, version, assignee_user_id)
            .await
    }

    /// Whether the reader holds `core.activity.manage` (for offering Set
    /// reminder and Assign cover on the page).
    pub async fn may_manage_activities(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        Ok(scope.principal().is_none()
            && bilibi_authz::holds_proof(&**client, &scope, bilibi_activity::MANAGE).await?)
    }

    /// The customer share `unshare_customer` would revoke, without writing.
    pub async fn preview_unshare_customer(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        share: i64,
    ) -> WriteResult<CustomerShare> {
        self.store()
            .customer_share(On::Preview(client), scope, id, share)
            .await
    }

    /// A page of the documents visible to the signed-in portal customer
    /// (`portal.document.view`). Visibility contract: `README.md`,
    /// "Shared with portal customers".
    pub async fn shared_with_me(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        filter: &PortalFilter,
    ) -> Result<SharedPage> {
        let rules = self.records.unverified_portal_rules(portal).await?;
        let client = db.get_mut_to_read().await?;
        bilibi_authz::authorize_portal(&**client, portal, PORTAL_VIEW).await?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let page = customer::list(&tx, portal, filter, &rules).await?;
        tx.commit().await?;
        Ok(page)
    }

    /// The latest file of a document shared with the signed-in portal
    /// customer, read through `base/artifacts` every time and audited as the
    /// customer. Download restrictions and audited refusals: `README.md`,
    /// "Shared with portal customers".
    pub async fn read_shared_file(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        id: i64,
    ) -> WriteResult<File> {
        let rules = self
            .records
            .unverified_portal_rules(portal)
            .await
            .map_err(WriteError::from)?;
        customer::read(db, &self.artifacts, portal, id, &rules).await
    }
}

inventory::submit! { Module {
    id: MODULE, layer: Layer::Core,
    dependencies: &["base/table_columns", "base/agent_api", "base/artifacts", "base/audit", "base/authz", "base/bulk_data", "base/custom_fields", "base/database", "base/datetime", "base/events", "base/grid", "base/locale", "base/mail", "base/templates", "base/media", "base/menu", "base/notifications", "base/party_ids", "base/personal_data", "base/picklists", "base/principal_directory", "base/queue", "base/records", "base/schedule", "base/search", "base/settings", "base/step_up", "base/tenancy", "base/ui", "core/activity", "core/agent", "core/company", "core/portal", "core/user"],
    migrations: &[
        ("core-document-001-documents", include_str!("../migrations/001-documents.sql")),
        ("core-document-002-marks", include_str!("../migrations/002-marks.sql")),
        ("core-document-003-expiry-sharing-custom", include_str!("../migrations/003-expiry-sharing-custom.sql")),
        ("core-document-004-email-outbox", include_str!("../migrations/004-email-outbox.sql")),
        ("core-document-005-governance-references", include_str!("../migrations/005-governance-references.sql")),
        ("core-document-006-email-job", include_str!("../migrations/006-email-job.sql")),
        ("core-document-007-scan-held-revisions", include_str!("../migrations/007-scan-held-revisions.sql")),
        ("core-document-008-list-order", include_str!("../migrations/008-list-order.sql")),
        ("core-document-009-customer-shares", include_str!("../migrations/009-customer-shares.sql")),
        ("core-document-010-file-discard", include_str!("../migrations/010-file-discard.sql")),
        ("core-document-011-personal-data", include_str!("../migrations/011-personal-data.sql")),
        ("core-document-012-erasure", include_str!("../migrations/012-erasure.sql")),
        ("core-document-013-search", include_str!("../migrations/013-search.sql")),
        ("core-document-014-custom-search", include_str!("../migrations/014-custom-search.sql")),
        ("core-document-015-title-trigrams", include_str!("../migrations/015-title-trigrams.sql")),
        ("core-document-016-revision-protections", include_str!("../migrations/016-revision-protections.sql")),
        ("core-document-017-related-revision", include_str!("../migrations/017-related-revision.sql")),
        ("core-document-018-search-normalize", include_str!("../migrations/018-search-normalize.sql")),
        ("core-document-019-upload-links", include_str!("../migrations/019-upload-links.sql")),
        ("core-document-020-duplicate-lookups", include_str!("../migrations/020-duplicate-lookups.sql")),
        ("core-document-021-system-filer", include_str!("../migrations/021-system-filer.sql")),
        ("core-document-022-expiry-reminder-reason", include_str!("../migrations/022-expiry-reminder-reason.sql")),
    ],
    services: &[Service { id: SERVICE, factory: |s| {
        files::bind(s.get("base/tenancy.parties")?)?;
        privacy::bind(
            s.get("base/artifacts.store")?,
            s.get(bilibi_media::SERVICE)?,
            s.get("base/database.mutations")?,
            s.get("core/agent.grants")?,
        )?;
        let documents = Arc::new(Documents {
            authentication: s.get("base/tenancy.authentication")?,
            agent: s.get("core/agent.grants")?,
            boundary: s.get("base/database.mutations")?,
            artifacts: s.get("base/artifacts.store")?,
            media: s.get(bilibi_media::SERVICE)?,
            records: s.get(bilibi_records::SERVICE)?,
            picklists: s.get(bilibi_picklists::SERVICE)?,
            settings: s.get("base/settings.store")?,
            directory: s.get("base/principal_directory.directory")?,
            notifications: s.get("base/notifications.sink")?,
            custom: s.get(bilibi_custom_fields::SERVICE)?,
            activities: s.get(bilibi_activity::SERVICE)?,
            events: s.get(bilibi_events::SERVICE)?,
            queue: s.get("base/queue.store")?,
        });
        agent_operations::bind(documents.clone())?;
        Ok(documents)
    }}, Service { id: email::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(email::EmailJob {
            mailer: s.get("base/mail.mailer")?,
            display: s.get("base/datetime.display")?,
            templates: s.get(bilibi_templates::SERVICE)?,
            locales: s.get("base/locale.locales")?,
            authentication: s.get("base/tenancy.authentication")?,
            origin: std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned(),
        }))))
    }}, Service { id: email::ENDED, factory: |_| {
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(email::EmailEnded))))
    }}, Service { id: scan::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(scan::ScanJob {
            documents: s.get(SERVICE)?,
        }))))
    }}, Service { id: scan::ENDED, factory: |s| {
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(scan::ScanEnded {
            documents: s.get(SERVICE)?,
        }))))
    }}, Service { id: discard::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(discard::DiscardJob {
            artifacts: s.get("base/artifacts.store")?,
        }))))
    }}, Service { id: discard::ENDED, factory: |s| {
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(discard::DiscardEnded {
            queue: s.get("base/queue.store")?,
        }))))
    }}, Service { id: deletion::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(deletion::DeleteJob {
            documents: s.get(SERVICE)?,
        }))))
    }}, Service { id: deletion::ENDED, factory: |s| {
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(deletion::DeleteEnded {
            documents: s.get(SERVICE)?,
        }))))
    }}, Service { id: expiry::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(expiry::Sweep {
            schedule: s.get("base/schedule.store")?,
        }))))
    }}, Service { id: web::SERVICE, factory: |s| {
        Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages::new(s)?))))
    }}, Service { id: web::FILES, factory: |s| {
        Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(web::Files::new(s)?))))
    }}, Service { id: web::PORTAL, factory: |s| {
        Ok(Arc::new(bilibi_ui::page::PageService::<PortalScope, Error>(Arc::new(web::PortalPages(s.get(SERVICE)?)))))
    }}, Service { id: web::PORTAL_FILES, factory: |s| {
        Ok(Arc::new(bilibi_ui::download::DownloadService::<PortalScope, Error>(Arc::new(web::PortalFiles(s.get(SERVICE)?)))))
    }}],
} }

bilibi_table_columns::owned_table! { "core/document",
    bilibi_table_columns::OwnedTable::new("core_documents")
        .labels(&[
            ("created_by_principal", "Created by program"),
            ("deleting_at", "Being deleted since"),
            ("erased_at", "Details erased"),
            ("expiry_activity_id", "Expiry reminder"),
            ("expiry_user_id", "Reminds about expiry"),
            ("external_url", "Web address"),
            ("related_document_id", "Related document"),
            ("relation", "How it relates"),
            ("sub_category", "Sub-category"),
        ])
        .exclude(&[
            ("sync_id", "An internal key of the program"),
            ("expiry_reminder_reason", "Shown as part of the renewal reminder status"),
        ])
}
