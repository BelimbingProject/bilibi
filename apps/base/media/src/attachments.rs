//! Private subject attachments. A file a user uploads for a record of
//! someone else's module (an expense receipt, a ticket photo) lives as a
//! `private` asset bound to a `(subject type, subject id)` by one attachment
//! row: first a draft, then submitted evidence the owner keeps.
//!
//! The owning module never exposes the bytes itself. Every operation asks its
//! registered `SubjectOwner` for the live subject and the matching
//! `SubjectAction`, scoped to the caller's tenant, and a public id (ULID) from
//! another tenant is simply absent. Filesystem and database work cannot share a
//! rollback, so attachment calls that touch bytes take `&mut Db` to own their
//! transactions and release idle connections across I/O; `submit_attachments`,
//! `retain_drafts` and `release_drafts` compose into `MutationTransaction`.
use crate::{
    audit, release_if_idle, scan::ReadStatus, storage, upload, Error, FileStream, Media, NewAsset,
    Placement, Result, Rules, ScanState, Stored, StreamFile, SubjectAction, Upload,
};
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_personal_data::RecordHolds;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::{Client, GenericClient, Row};

/// Never more than this many attachments in one submit or retain.
const MAX_BIND: usize = 200;
const CLEANUP_BATCH: i64 = 500;

mod drafts;
mod personal_data;
pub(crate) use drafts::{CleanupJob, DRAFT_HANDLER};
pub use personal_data::{
    AttachmentErasure, ErasedAttachment, Removal, ASSET_KIND, ATTACHMENT_KIND,
};

/// The record a file belongs to, named as the owner registered it
/// (`orders.order`, the order's id). Callers' ids are requests, never proof.
#[derive(Clone, Copy, Debug)]
pub struct AttachmentSubject<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentState {
    Draft,
    Submitted,
}
impl AttachmentState {
    fn parse(text: &str) -> Result<Self> {
        match text {
            "draft" => Ok(Self::Draft),
            "submitted" => Ok(Self::Submitted),
            _ => Err(Error::InvalidAsset),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Submitted => "submitted",
        }
    }
}

/// Who stored an attachment: an account in person, or a declared system
/// principal (a module's mailbox import or connector job) sealed into its
/// scope by `SystemAuthentication::for_system`. Either way the subject owner
/// decided the upload; a principal's file is scanned and served exactly like
/// a person's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Uploader {
    User(i64),
    System(String),
}
impl Uploader {
    /// The account, `None` for a system principal.
    pub fn user(&self) -> Option<i64> {
        match self {
            Self::User(id) => Some(*id),
            Self::System(_) => None,
        }
    }
    /// The principal's name, `None` for an account.
    pub fn principal(&self) -> Option<&str> {
        match self {
            Self::User(_) => None,
            Self::System(name) => Some(name),
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::System(_) => "system",
        }
    }
    fn from_row(row: &Row) -> Result<Self> {
        match (
            row.get::<_, Option<i64>>("uploaded_by_id"),
            row.get::<_, Option<String>>("uploaded_by_principal"),
        ) {
            (Some(id), None) => Ok(Self::User(id)),
            (None, Some(name)) => Ok(Self::System(name)),
            _ => Err(Error::InvalidAsset),
        }
    }
}

/// What an owner may see: no disk, key or asset id. `public_id` is the ULID the
/// owner stores and later submits or downloads by.
#[derive(Clone, Debug)]
pub struct Attachment {
    pub public_id: String,
    pub subject_type: String,
    pub subject_id: String,
    pub state: AttachmentState,
    pub uploaded_by: Uploader,
    pub original_filename: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    /// The malware verdict. Show "Checking file…" while `Pending`; only a
    /// readable file downloads.
    pub scan_state: ScanState,
    pub submitted_at: Option<i64>,
    pub retained_at: Option<i64>,
    pub created_at: i64,
}

/// Outcome of a cleanup run. A file that could not be removed after its rows
/// committed is counted, never hidden: the operator reconciles the disk.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cleanup {
    pub removed: u64,
    pub file_failures: u64,
}

struct Bound {
    id: i64,
    asset_id: i64,
    summary: Attachment,
}
const SELECT: &str = "SELECT a.id,a.media_asset_id,a.public_id,a.subject_type,a.subject_id,a.state,a.uploaded_by_id,a.uploaded_by_principal,s.original_filename,s.mime_type,s.file_size,s.scan_state,s.scan_generation,s.private,s.purge_requested_at IS NOT NULL AS purge_requested,floor(extract(epoch FROM a.submitted_at))::bigint AS submitted_at,floor(extract(epoch FROM a.retained_at))::bigint AS retained_at,floor(extract(epoch FROM a.created_at))::bigint AS created_at FROM base_media_attachments a JOIN base_media_assets s ON s.id=a.media_asset_id AND s.tenant_id=a.tenant_id";
/// The audit action of a delivered private attachment.
const DOWNLOADED: &str = "media.attachment.downloaded";
/// The audit action of a download its subject's owner refused.
const DOWNLOAD_REFUSED: &str = "media.attachment.download_refused";

/// A reason code for an owner's refusal: the trail says why without naming
/// anything the reader was refused.
fn refusal_reason(error: &Error) -> &'static str {
    match error {
        Error::Database(bilibi_database::Error::Forbidden) => "forbidden",
        Error::Database(bilibi_database::Error::NotFound) | Error::NotFound => "not_found",
        Error::Database(bilibi_database::Error::Unauthorized) => "unauthorized",
        _ => "unavailable",
    }
}

/// Records a download action on the reader's connection, attributed to the
/// scope's actor and impersonator.
async fn audit_download(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    event: &str,
    payload: Value,
) -> Result<()> {
    bilibi_audit::record_action(
        client,
        &bilibi_audit::Attribution::from_scope(scope),
        None,
        event,
        payload,
        false,
    )
    .await?;
    Ok(())
}

fn bound(row: &Row) -> Result<Bound> {
    Ok(Bound {
        id: row.get("id"),
        asset_id: row.get("media_asset_id"),
        summary: Attachment {
            public_id: row.get("public_id"),
            subject_type: row.get("subject_type"),
            subject_id: row.get("subject_id"),
            state: AttachmentState::parse(row.get("state"))?,
            uploaded_by: Uploader::from_row(row)?,
            original_filename: row.get("original_filename"),
            mime_type: row.get("mime_type"),
            file_size: row.get("file_size"),
            scan_state: ScanState::parse(row.get("scan_state")),
            submitted_at: row.get("submitted_at"),
            retained_at: row.get("retained_at"),
            created_at: row.get("created_at"),
        },
    })
}
/// Audit facts name the binding, never the bytes, key or filename.
fn facts(summary: &Attachment) -> Value {
    json!({"public_id":summary.public_id,"subject_type":summary.subject_type,"subject_id":summary.subject_id,"state":summary.state.as_str(),"uploaded_by_id":summary.uploaded_by.user(),"uploaded_by_principal":summary.uploaded_by.principal(),"submitted_at":summary.submitted_at,"retained_at":summary.retained_at})
}
/// The only accepted spelling: 26 uppercase Crockford base32 characters.
fn valid_public_id(id: &str) -> bool {
    ulid::Ulid::from_string(id).is_ok_and(|parsed| parsed.to_string() == id)
}

/// Whether a record hold names the attachment or its asset.
async fn held(
    client: &dyn bilibi_tenancy::ReadClient,
    holds: &RecordHolds,
    row: &Bound,
) -> Result<bool> {
    Ok(!holds
        .records(client, ATTACHMENT_KIND, &[row.id])
        .await?
        .is_empty()
        || !holds
            .records(client, ASSET_KIND, &[row.asset_id])
            .await?
            .is_empty())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Bind {
    Submit,
    Retain,
    Release,
}

impl Media {
    /// Bytes are only ever bound through the caller's own transaction context:
    /// the scope's account in person, or its sealed, declared system principal
    /// (`Media::acting`). An impersonated session is refused: the row cannot
    /// name the operator.
    fn acting_uploader(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<Uploader> {
        if tx.context().impersonator.is_some() {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        Self::acting(tx, scope)
    }

    /// Validate, authorize `Upload`, store the bytes privately and create a
    /// draft naming the sealed user or declared system principal. `rules` may
    /// narrow the operator's size and type limits for this subject, never widen
    /// them. Releases the pooled checkout around upload inspection and storage
    /// writes; the owner is asked again inside the registering transaction.
    pub async fn upload_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        file: Upload,
        rules: Rules,
    ) -> Result<Attachment> {
        let AttachmentSubject { kind, id } = subject;
        // An undeclared principal stores no bytes at all; registration asks again.
        let uploader = Self::uploader(&scope.mutation_context("media.attachment.upload"), scope)?;
        let (max_bytes, types) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.subjects
                .authorize(&**client, scope, kind, SubjectAction::Upload, id)
                .await?;
            self.limits(&**client).await?
        };
        release_if_idle(db);
        let inspected = upload::inspect(
            &file,
            true,
            &rules,
            upload::Limits {
                max_bytes,
                attachment_types: &types,
            },
        )
        .await?;
        let disk = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let disk = self
                .setting(&**client, "media.attachment_disk")
                .await?
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::StorageNotConfigured)?;
            // Refused before any bytes are written; registration decides again.
            self.initial_state(&**client, &disk).await?;
            disk
        };
        self.room_for_draft(db, scope.tenant(), &uploader).await?;
        let roots = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.disks(&**client).await?
        };
        release_if_idle(db);
        let key = format!(
            "tenants/{}/attachments/{}",
            scope.tenant(),
            uuid::Uuid::new_v4()
        );
        storage::write(&roots, &disk, &key, &file.bytes).await?;
        let mut committing = false;
        let mut tx_clean = true;
        let result = async {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self
                .boundary
                .begin(client, scope.mutation_context("media.attachment.upload"))
                .await?;
            tx_clean = false;
            let step = async {
                self.subjects
                    .authorize(tx.sql(), scope, kind, SubjectAction::Upload, id)
                    .await?;
                let asset = self
                    .register_original(
                        &mut tx,
                        scope,
                        Placement {
                            disk: &disk,
                            key: &key,
                        },
                        NewAsset {
                            original_filename: Some(inspected.filename),
                            mime_type: Some(inspected.mime_type),
                            file_size: Some(inspected.size),
                            metadata: None,
                            private: true,
                        },
                    )
                    .await?;
                let (tenant, subject_type, subject_id, public_id) = (
                    scope.tenant(),
                    kind.to_owned(),
                    id.to_owned(),
                    ulid::Ulid::generate().to_string(),
                );
                let summary = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    "INSERT INTO base_media_attachments(public_id,tenant_id,media_asset_id,subject_type,subject_id,state,uploaded_by_type,uploaded_by_id,uploaded_by_principal) VALUES($1,$2,$3,$4,$5,'draft',$6,$7,$8) RETURNING id",
                                    &[&public_id, &tenant, &asset.id, &subject_type, &subject_id, &uploader.kind(), &uploader.user(), &uploader.principal()],
                                )
                                .await?;
                            let row_id: i64 = row.get("id");
                            let summary = Attachment {
                                public_id,
                                subject_type,
                                subject_id,
                                state: AttachmentState::Draft,
                                uploaded_by: uploader,
                                original_filename: asset.original_filename,
                                mime_type: asset.mime_type,
                                file_size: asset.file_size,
                                scan_state: asset.scan_state,
                                submitted_at: None,
                                retained_at: None,
                                created_at: asset.created_at,
                            };
                            let change = Change {
                                kind: "base/media/attachment".into(),
                                id: row_id,
                                old: json!({}),
                                new: facts(&summary),
                            };
                            Ok((summary, vec![change]))
                        })
                    })
                    .await?;
                Ok::<_, Error>(summary)
            }
            .await;
            match step {
                Ok(summary) => {
                    committing = true;
                    tx.commit().await?;
                    tx_clean = true;
                    Ok(summary)
                }
                Err(error) => {
                    if tx.rollback().await.is_ok() {
                        tx_clean = true;
                    }
                    Err(error)
                }
            }
        }
        .await;
        if tx_clean {
            release_if_idle(db);
        } else {
            db.discard();
        }
        // A failed commit may still have committed: keep the bytes rather
        // than leave a draft naming a missing file.
        if result.is_err() && !committing {
            let _ = storage::delete(&roots, &disk, &key).await;
        }
        result
    }

    /// Bind drafts to the subject as submitted evidence. Repeating it for an
    /// already submitted attachment is a no-op; evidence never changes again.
    /// Joins the owner's transaction, so a rollback undoes the binding.
    pub async fn submit_attachments(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        public_ids: &[&str],
    ) -> Result<Vec<Attachment>> {
        self.bind(tx, scope, subject, public_ids, Bind::Submit)
            .await
    }
    /// Mark drafts as kept so abandoned-draft cleanup spares them. Submitted
    /// attachments pass through unchanged.
    pub async fn retain_drafts(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        public_ids: &[&str],
    ) -> Result<Vec<Attachment>> {
        self.bind(tx, scope, subject, public_ids, Bind::Retain)
            .await
    }
    /// Undo `retain_drafts` once the owner no longer needs a draft, so
    /// abandoned-draft cleanup removes it as usual. Same checks with
    /// `Retain`; unretained and submitted attachments pass through.
    pub async fn release_drafts(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        public_ids: &[&str],
    ) -> Result<Vec<Attachment>> {
        self.bind(tx, scope, subject, public_ids, Bind::Release)
            .await
    }
    async fn bind(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        public_ids: &[&str],
        operation: Bind,
    ) -> Result<Vec<Attachment>> {
        Self::acting_uploader(tx, scope)?;
        let mut ids = public_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if ids.len() > MAX_BIND || !ids.iter().all(|id| valid_public_id(id)) {
            return Err(Error::AttachmentUnavailable);
        }
        // Stable lock order (by row id) keeps two concurrent binds deadlock-free.
        let rows = tx
            .sql()
            .query(
                &format!("{SELECT} WHERE a.tenant_id=$1 AND a.public_id=ANY($2) ORDER BY a.id FOR UPDATE OF a"),
                &[&scope.tenant(), &ids],
            )
            .await?;
        let rows: Vec<Bound> = rows.iter().map(bound).collect::<Result<_>>()?;
        if rows.len() != ids.len() {
            return Err(Error::AttachmentUnavailable);
        }
        if rows.iter().any(|row| {
            row.summary.subject_type != subject.kind || row.summary.subject_id != subject.id
        }) {
            return Err(Error::WrongSubject);
        }
        let action = match operation {
            Bind::Submit => SubjectAction::Submit,
            Bind::Retain | Bind::Release => SubjectAction::Retain,
        };
        self.subjects
            .authorize(tx.sql(), scope, subject.kind, action, subject.id)
            .await?;
        // After the owner's answer. A pending file may be submitted and stays
        // unreadable until clean; an infected one never becomes evidence.
        if operation == Bind::Submit
            && rows.iter().any(|row| {
                row.summary.state == AttachmentState::Draft
                    && row.summary.scan_state == ScanState::Infected
            })
        {
            return Err(Error::Quarantined);
        }
        let changing: Vec<&Bound> = rows
            .iter()
            .filter(|row| {
                row.summary.state == AttachmentState::Draft
                    && match operation {
                        Bind::Submit => true,
                        Bind::Retain => row.summary.retained_at.is_none(),
                        Bind::Release => row.summary.retained_at.is_some(),
                    }
            })
            .collect();
        if changing.is_empty() {
            return Ok(rows.into_iter().map(|row| row.summary).collect());
        }
        let before: Vec<(i64, Value)> = changing
            .iter()
            .map(|row| (row.id, facts(&row.summary)))
            .collect();
        let row_ids: Vec<i64> = changing.iter().map(|row| row.id).collect();
        let all: Vec<i64> = rows.iter().map(|row| row.id).collect();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let statement = match operation {
                    Bind::Submit => "UPDATE base_media_attachments SET state='submitted',submitted_at=now(),updated_at=now() WHERE id=ANY($1)",
                    Bind::Retain => "UPDATE base_media_attachments SET retained_at=now(),updated_at=now() WHERE id=ANY($1)",
                    Bind::Release => "UPDATE base_media_attachments SET retained_at=NULL,updated_at=now() WHERE id=ANY($1)",
                };
                sql.execute(statement, &[&row_ids]).await?;
                let updated = sql
                    .query(&format!("{SELECT} WHERE a.id=ANY($1) ORDER BY a.id"), &[&all])
                    .await?;
                let updated: Vec<Bound> = updated
                    .iter()
                    .map(bound)
                    .collect::<Result<_>>()
                    .map_err(|_| bilibi_database::Error::Internal)?;
                let changes = before
                    .into_iter()
                    .filter_map(|(id, old)| {
                        updated.iter().find(|row| row.id == id).map(|row| Change {
                            kind: "base/media/attachment".into(),
                            id,
                            old,
                            new: facts(&row.summary),
                        })
                    })
                    .collect();
                Ok((updated.into_iter().map(|row| row.summary).collect(), changes))
            })
        })
        .await
        .map_err(Into::into)
    }

    /// Metadata and current scan verdict for one private attachment. The
    /// registered subject owner authorizes `Inspect` on the caller's own
    /// connection before any metadata is returned; this never opens bytes or
    /// grants the quarantine manager's tenant-wide view.
    pub async fn inspect_attachment(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<Attachment> {
        Ok(self
            .inspect_bound_attachment(client, scope, public_id)
            .await?
            .summary)
    }

    /// Inspect attachment metadata after checking today's scan policy. Uses
    /// the caller's connection or transaction and the owner's `Inspect`
    /// permission. It opens no bytes and grants no download permission.
    pub async fn inspect_readable_attachment(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<Attachment> {
        let authorized = self
            .inspect_bound_attachment(client, scope, public_id)
            .await?;
        let read = async || {
            let row = client
                .query_opt(
                    &format!("{SELECT} WHERE a.tenant_id=$1 AND a.id=$2 AND a.media_asset_id=$3"),
                    &[&scope.tenant(), &authorized.id, &authorized.asset_id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            if !row.get::<_, bool>("private") {
                return Err(Error::InvalidAsset);
            }
            let summary = bound(&row)?.summary;
            let status = ReadStatus {
                state: summary.scan_state,
                generation: row.get("scan_generation"),
                purge_requested: row.get("purge_requested"),
            };
            Ok((summary, status))
        };
        self.readable_snapshot(client, read().await?, read).await
    }

    async fn inspect_bound_attachment(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<Bound> {
        if !valid_public_id(public_id) {
            return Err(Error::NotFound);
        }
        let row = client
            .query_opt(
                &format!("{SELECT} WHERE a.tenant_id=$1 AND a.public_id=$2"),
                &[&scope.tenant(), &public_id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let row = bound(&row)?;
        let summary = &row.summary;
        self.subjects
            .authorize(
                client,
                scope,
                &summary.subject_type,
                SubjectAction::Inspect,
                &summary.subject_id,
            )
            .await?;
        Ok(row)
    }

    /// Bytes for one attachment, after the subject's owner allows `Download` for
    /// this scope *now*. Releases the pooled checkout while waiting for a load
    /// slot and reading storage, then rechecks live owner permission and scan
    /// state and records `media.attachment.downloaded` before returning bytes.
    pub async fn download_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
    ) -> Result<StreamFile> {
        let (asset, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (asset, _) = self.downloadable(&**client, scope, public_id).await?;
            let roots = self.disks(&**client).await?;
            (asset, roots)
        };
        release_if_idle(db);
        let bytes = self.load(&roots, &asset.disk, &asset.key).await?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (current, trail) = self.downloadable(&**client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            if bytes.is_some() {
                audit_download(&**client, scope, DOWNLOADED, trail).await?;
            }
        }
        release_if_idle(db);
        let bytes = bytes.ok_or(Error::StorageUnavailable)?;
        Ok(StreamFile {
            bytes,
            filename: asset
                .asset
                .original_filename
                .unwrap_or_else(|| asset.key.rsplit('/').next().unwrap_or("download").into()),
            mime_type: asset.asset.mime_type,
        })
    }
    /// [`Media::download_attachment`] opened for the Web host to send as it
    /// reads: releases the pooled checkout before opening storage, then
    /// rechecks live owner permission and scan state and records the audit
    /// action before returning the stream (`Busy` when no stream slot is free).
    pub async fn open_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
    ) -> Result<FileStream> {
        let (asset, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (asset, _) = self.downloadable(&**client, scope, public_id).await?;
            let roots = self.disks(&**client).await?;
            (asset, roots)
        };
        release_if_idle(db);
        let file = self.stream(&roots, &asset).await?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (current, trail) = self.downloadable(&**client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            if file.is_some() {
                audit_download(&**client, scope, DOWNLOADED, trail).await?;
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }
    /// The one check of both downloads: the tenant's row, the owner's
    /// `Download` (a refusal is audited), a private asset, then the scan rule.
    async fn downloadable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<(Stored, Value)> {
        if !valid_public_id(public_id) {
            return Err(Error::NotFound);
        }
        let row = client
            .query_opt(
                &format!("{SELECT} WHERE a.tenant_id=$1 AND a.public_id=$2"),
                &[&scope.tenant(), &public_id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let row = bound(&row)?;
        let summary = &row.summary;
        let trail = json!({
            "attachment": summary.public_id,
            "subject_type": summary.subject_type,
            "subject_id": summary.subject_id,
        });
        if let Err(error) = self
            .subjects
            .authorize(
                client,
                scope,
                &summary.subject_type,
                SubjectAction::Download,
                &summary.subject_id,
            )
            .await
        {
            let mut refused = trail;
            refused["reason"] = json!(refusal_reason(&error));
            audit_download(client, scope, DOWNLOAD_REFUSED, refused).await?;
            return Err(error);
        }
        let asset = self.fetch(client, scope.tenant(), row.asset_id).await?;
        if !asset.private {
            return Err(Error::InvalidAsset);
        }
        // After the owner's answer, so a refused reader learns nothing more.
        let asset = self.readable(client, asset).await?;
        Ok((asset, trail))
    }

    /// Remove a draft its uploader no longer wants. Only the uploader may (the
    /// same account, or the same system principal), only while the owner still
    /// allows `Discard`, never submitted evidence, and never a draft a legal
    /// hold names, on the attachment or on its asset (`Held`).
    pub async fn discard_draft(&self, db: &mut Db, scope: &Scope, public_id: &str) -> Result<()> {
        if !valid_public_id(public_id) {
            return Err(Error::NotFound);
        }
        let mut clean = true;
        let discarded = async {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let (holds, mut hold_guard) = match RecordHolds::acquire(client, scope.tenant()).await {
                Ok(acquired) => acquired,
                Err(error) => {
                    clean = false;
                    return Err(error.into());
                }
            };
            let discarded = self
                .discard(hold_guard.client(), scope, public_id, &holds, &mut clean)
                .await;
            if clean {
                if let Err(error) = hold_guard.release().await {
                    clean = false;
                    return Err(error.into());
                }
            }
            discarded
        }
        .await;
        if clean {
            release_if_idle(db);
        } else {
            db.discard();
        }
        let (roots, file) = discarded?;
        Self::remove_files_at(&roots, &[file]).await
    }
    async fn discard(
        &self,
        client: &mut Client,
        scope: &Scope,
        public_id: &str,
        holds: &RecordHolds,
        clean: &mut bool,
    ) -> Result<(Value, (String, String))> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("media.attachment.discard"))
            .await?;
        *clean = false;
        let step = async {
            let uploader = Self::acting(&tx, scope)?;
            let row = tx
                .sql()
                .query_opt(
                    &format!("{SELECT} WHERE a.tenant_id=$1 AND a.public_id=$2 FOR UPDATE OF a"),
                    &[&scope.tenant(), &public_id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let row = bound(&row)?;
            if row.summary.state != AttachmentState::Draft {
                return Err(Error::ImmutableAttachment);
            }
            if row.summary.uploaded_by != uploader {
                return Err(Error::NotUploader);
            }
            if held(tx.sql(), holds, &row).await? {
                return Err(Error::Held);
            }
            self.subjects
                .authorize(
                    tx.sql(),
                    scope,
                    &row.summary.subject_type,
                    SubjectAction::Discard,
                    &row.summary.subject_id,
                )
                .await?;
            self.remove_draft(&mut tx, scope.tenant(), &row).await
        }
        .await;
        let file = match step {
            Ok(file) => {
                tx.commit().await?;
                *clean = true;
                file
            }
            Err(error) => {
                if tx.rollback().await.is_ok() {
                    *clean = true;
                }
                return Err(error);
            }
        };
        let roots = self.disks(&*client).await?;
        Ok((roots, file))
    }

    /// Delete the draft's rows and name its file. Both rows go in one statement
    /// order the foreign key allows: binding first, then its bytes' record.
    async fn remove_draft(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        row: &Bound,
    ) -> Result<(String, String)> {
        let asset = self.fetch(tx.sql(), tenant, row.asset_id).await?;
        let Stored { disk, key, .. } = &asset;
        let (attachment_id, asset_id) = (row.id, row.asset_id);
        let changes = vec![
            Change {
                kind: "base/media/attachment".into(),
                id: attachment_id,
                old: facts(&row.summary),
                new: json!({}),
            },
            Change {
                kind: "base/media/asset".into(),
                id: asset_id,
                old: audit(&asset),
                new: json!({}),
            },
        ];
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "DELETE FROM base_media_attachments WHERE id=$1",
                    &[&attachment_id],
                )
                .await?;
                sql.execute("DELETE FROM base_media_assets WHERE id=$1", &[&asset_id])
                    .await?;
                Ok(((), changes))
            })
        })
        .await?;
        Ok((disk.clone(), key.clone()))
    }
    /// Rows are already committed; a file that will not go is reported so the
    /// operator can reconcile the disk, and never resurrects the draft.
    async fn remove_files_at(roots: &Value, files: &[(String, String)]) -> Result<()> {
        let mut failed = false;
        for (disk, key) in files {
            failed |= storage::delete(roots, disk, key).await.is_err();
        }
        if failed {
            return Err(Error::CleanupFailed);
        }
        Ok(())
    }
}

impl Media {
    /// How many live attachments `subject` has, after its owner allows
    /// `Download` for this scope now.
    pub async fn count_attachments(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        subject: AttachmentSubject<'_>,
    ) -> Result<i64> {
        self.subjects
            .authorize(
                client,
                scope,
                subject.kind,
                SubjectAction::Download,
                subject.id,
            )
            .await?;
        Ok(client
            .query_one(
                "SELECT count(*) FROM base_media_attachments WHERE tenant_id=$1 AND subject_type=$2 AND subject_id=$3 AND state<>'erased'",
                &[&scope.tenant(), &subject.kind, &subject.id],
            )
            .await?
            .get(0))
    }
}
