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
    audit, release_if_idle, storage, AttachmentCheck, Error, Media, Result, ScanState, Stored,
    SubjectAction,
};
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_personal_data::RecordHolds;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::{Client, GenericClient, Row};

/// Never more than this many attachments in one submit or retain.
pub(super) const MAX_BIND: usize = 200;
const CLEANUP_BATCH: i64 = 500;

mod batch;
mod drafts;
mod personal_data;
mod playback;
mod store;
pub use batch::{AttachmentBatchError, InspectedAttachment, UploadRef};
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
const SELECT: &str = "SELECT a.id,a.media_asset_id,a.public_id,a.subject_type,a.subject_id,a.state,a.uploaded_by_id,a.uploaded_by_principal,s.original_filename,s.mime_type,s.file_size,s.scan_state,s.private,s.purge_requested_at IS NOT NULL AS purge_requested,floor(extract(epoch FROM a.submitted_at))::bigint AS submitted_at,floor(extract(epoch FROM a.retained_at))::bigint AS retained_at,floor(extract(epoch FROM a.created_at))::bigint AS created_at FROM base_media_attachments a JOIN base_media_assets s ON s.id=a.media_asset_id AND s.tenant_id=a.tenant_id";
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

    /// Inspect attachment metadata under the current scan policy. Requires the
    /// owner's `Inspect` permission. It opens no bytes and grants no download
    /// permission.
    pub async fn inspect_readable_attachment(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<Attachment> {
        let authorized = self
            .inspect_bound_attachment(client, scope, public_id)
            .await?;
        let (row, policy) = self
            .scan_snapshot(
                client,
                &format!("{SELECT} WHERE a.tenant_id=$1 AND a.id=$2 AND a.media_asset_id=$3"),
                &[&scope.tenant(), &authorized.id, &authorized.asset_id],
            )
            .await?;
        if !row.get::<_, bool>("private") {
            return Err(Error::InvalidAsset);
        }
        let summary = bound(&row)?.summary;
        Self::check_readability(
            summary.scan_state,
            row.get("purge_requested"),
            std::future::ready(policy),
        )
        .await?;
        Ok(summary)
    }

    /// Inspect the metadata and current scan verdict of several private
    /// attachments. Every id is checked with the same tenant predicate, owner
    /// `Inspect` permission, private-asset rule and readability policy as
    /// [`Self::inspect_readable_attachment`], and the returned vector has one
    /// result per id in the same order: an invalid, missing or foreign id is
    /// `NotFound`, and one refused file never hides another's answer. It opens
    /// no bytes and grants no download permission.
    pub async fn inspect_readable_attachments(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_ids: &[&str],
    ) -> Vec<Result<Attachment>> {
        if public_ids.is_empty() {
            return Vec::new();
        }
        for (index, id) in public_ids.iter().enumerate() {
            if public_ids[..index].contains(id) {
                let mut results = Vec::with_capacity(public_ids.len());
                for id in public_ids {
                    results.push(self.inspect_readable_attachment(client, scope, id).await);
                }
                return results;
            }
        }
        let tenant = scope.tenant();
        let mut valid: Vec<&str> = Vec::with_capacity(public_ids.len());
        for id in public_ids {
            if valid_public_id(id) && !valid.contains(id) {
                valid.push(*id);
            }
        }
        let mut rows: HashMap<String, Bound> = HashMap::new();
        let mut failed: HashMap<String, Error> = HashMap::new();
        if !valid.is_empty() {
            match client
                .query(
                    &format!("{SELECT} WHERE a.tenant_id=$1 AND a.public_id=ANY($2)"),
                    &[&tenant, &valid],
                )
                .await
            {
                Ok(found) => {
                    for row in found {
                        let public_id: String = row.get("public_id");
                        match bound(&row) {
                            Ok(entry) => {
                                rows.insert(public_id, entry);
                            }
                            Err(error) => {
                                failed.insert(public_id, error);
                            }
                        }
                    }
                }
                Err(_) => {
                    let mut results = Vec::with_capacity(public_ids.len());
                    for id in public_ids {
                        results.push(self.inspect_readable_attachment(client, scope, id).await);
                    }
                    return results;
                }
            }
        }
        let mut checks = Vec::with_capacity(rows.len());
        for id in &valid {
            if let Some(row) = rows.get(*id) {
                checks.push(AttachmentCheck {
                    subject_type: &row.summary.subject_type,
                    subject_id: &row.summary.subject_id,
                    public_id: &row.summary.public_id,
                });
            }
        }
        let mut authorized_results: HashMap<String, Result<()>> = HashMap::new();
        if !checks.is_empty() {
            match self
                .subjects
                .authorize_attachments(client, scope, SubjectAction::Inspect, &checks)
                .await
            {
                Ok(answers) if answers.len() == checks.len() => {
                    for (check, answer) in checks.iter().zip(answers) {
                        authorized_results.insert(check.public_id.to_owned(), answer);
                    }
                }
                _ => {
                    for check in &checks {
                        let answer = self
                            .subjects
                            .authorize_attachment(
                                client,
                                scope,
                                check.subject_type,
                                SubjectAction::Inspect,
                                check.subject_id,
                                check.public_id,
                            )
                            .await;
                        authorized_results.insert(check.public_id.to_owned(), answer);
                    }
                }
            }
        }
        let mut results: Vec<Option<Result<Attachment>>> =
            (0..public_ids.len()).map(|_| None).collect();
        let mut authorized: Vec<usize> = Vec::with_capacity(public_ids.len());
        for (index, id) in public_ids.iter().enumerate() {
            if !valid_public_id(id) {
                results[index] = Some(Err(Error::NotFound));
                continue;
            }
            if let Some(error) = failed.remove(*id) {
                results[index] = Some(Err(error));
                continue;
            }
            if !rows.contains_key(*id) {
                results[index] = Some(Err(Error::NotFound));
                continue;
            }
            match authorized_results.remove(*id) {
                Some(Ok(())) => authorized.push(index),
                Some(Err(error)) => results[index] = Some(Err(error)),
                None => results[index] = Some(Err(Error::NotFound)),
            }
        }
        if authorized.is_empty() {
            return results
                .into_iter()
                .map(|result| result.unwrap_or(Err(Error::NotFound)))
                .collect();
        }
        let ids: Vec<i64> = authorized
            .iter()
            .filter_map(|&index| rows.get(public_ids[index]).map(|row| row.id))
            .collect();
        let snapshots = match client
            .query(
                &format!("{SELECT} WHERE a.tenant_id=$1 AND a.id=ANY($2)"),
                &[&tenant, &ids],
            )
            .await
        {
            Ok(snapshots) => snapshots,
            Err(_) => {
                let mut results = Vec::with_capacity(public_ids.len());
                for id in public_ids {
                    results.push(self.inspect_readable_attachment(client, scope, id).await);
                }
                return results;
            }
        };
        let mut snapshots_by_id: HashMap<i64, Row> = HashMap::with_capacity(snapshots.len());
        for row in snapshots {
            snapshots_by_id.insert(row.get("id"), row);
        }
        let mut policy: Option<Value> = None;
        let mut policy_failed = false;
        for index in authorized {
            let id = public_ids[index];
            let Some(expected) = rows.get(id) else {
                results[index] = Some(Err(Error::NotFound));
                continue;
            };
            let Some(row) = snapshots_by_id.remove(&expected.id) else {
                results[index] = Some(Err(Error::NotFound));
                continue;
            };
            if row.get::<_, i64>("media_asset_id") != expected.asset_id {
                results[index] = Some(Err(Error::NotFound));
                continue;
            }
            if !row.get::<_, bool>("private") {
                results[index] = Some(Err(Error::InvalidAsset));
                continue;
            }
            let summary = match bound(&row) {
                Ok(entry) => entry.summary,
                Err(error) => {
                    results[index] = Some(Err(error));
                    continue;
                }
            };
            let state = summary.scan_state;
            let purge_requested = row.get::<_, bool>("purge_requested");
            let checked = if state == ScanState::Unscanned {
                if policy_failed {
                    results[index] =
                        Some(self.inspect_readable_attachment(client, scope, id).await);
                    continue;
                }
                if policy.is_none() {
                    match self.settings.get_global(client, crate::scan::POLICY).await {
                        Ok(value) => policy = Some(value),
                        Err(_) => {
                            policy_failed = true;
                            results[index] =
                                Some(self.inspect_readable_attachment(client, scope, id).await);
                            continue;
                        }
                    }
                }
                Self::check_readability(
                    state,
                    purge_requested,
                    std::future::ready(Ok(policy.clone().unwrap_or(Value::Null))),
                )
                .await
            } else {
                Self::check_readability(state, purge_requested, std::future::ready(Ok(Value::Null)))
                    .await
            };
            results[index] = Some(checked.map(|()| summary));
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or(Err(Error::NotFound)))
            .collect()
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
            .authorize_attachment(
                client,
                scope,
                &summary.subject_type,
                SubjectAction::Inspect,
                &summary.subject_id,
                &summary.public_id,
            )
            .await?;
        Ok(row)
    }

    /// A download's check, before and after the file opens: the tenant's row,
    /// the owner's `Download` (a refusal is audited), a private asset, then
    /// the scan rule.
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
            .authorize_attachment(
                client,
                scope,
                &summary.subject_type,
                SubjectAction::Download,
                &summary.subject_id,
                &summary.public_id,
            )
            .await
        {
            let mut refused = trail;
            refused["reason"] = json!(refusal_reason(&error));
            audit_download(client, scope, DOWNLOAD_REFUSED, refused).await?;
            return Err(error);
        }
        let asset = self
            .fetch_scan_snapshot(client, scope.tenant(), row.asset_id)
            .await?;
        if !asset.row.private {
            return Err(Error::InvalidAsset);
        }
        // After the owner's answer, so a refused reader learns nothing more.
        let asset = asset.readable().await?;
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
