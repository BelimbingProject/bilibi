//! The tenant's files with their scan verdicts, clean ones included (issue
//! 141, ADR 12): what the Malware scan page and the `base.media.quarantine.*`
//! agent operations read
//! and act on. Rescan queues a new scan. Purge
//! commits the request with the `base/media-purge` job, which removes a
//! quarantined or failed file's bytes once that commit stands and records
//! that it did; the row and its audit stay as evidence. Rescan and purge
//! recheck `admin.media.quarantine.manage` inside the caller's transaction.
use crate::{
    scan::{verdict, ScanState},
    storage, stored, Error, Media, Result, ASSET_KIND, ATTACHMENT_KIND, COLUMNS,
};
use bilibi_authz::{authorize_key, authorize_proof};
use bilibi_database::Db;
use bilibi_database::{Change, MutationTransaction};
use bilibi_personal_data::RecordHolds;
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};
use std::sync::Arc;

pub use crate::web::PATH;
pub const VIEW: &str = "admin.media.quarantine.view";
pub const MANAGE: &str = "admin.media.quarantine.manage";
/// The system principal purged bytes are removed as. It holds [`REMOVE`] in
/// every tenant; a tenant that denies it keeps purged files' bytes on disk,
/// unreadable.
pub(crate) const PURGER: &str = "media-purger";
pub(crate) const REMOVE: &str = "media.file.purge";
pub(crate) const WORKER: &str = "base/media-purge";
pub(crate) const HANDLER: &str = "base/media.purge";
/// Queue's backoff (2, 4, … 2,048 seconds) retries a removal for about an
/// hour; after that the file stays purging until a manager purges it again.
pub(crate) const MAX_ATTEMPTS: i32 = 12;

pub(crate) fn display_filename(name: Option<&str>) -> &str {
    name.map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Unnamed file")
}
/// Most rows one read returns, newest first.
pub const MAX_LISTED: i64 = 1_000;
/// The most matching files one read counts or skips. A larger result says so
/// ([`QuarantinePage::more`]); older files are reached by narrowing the
/// search or reading on from an id ([`QuarantineQuery::before`]), so no
/// render of the page counts every file a tenant holds (issue 599).
pub const LIST_CAP: i64 = 10_000;
const LISTED: &str = "a.id,a.original_filename,a.mime_type,a.file_size,a.scan_state,a.scanner,a.scanner_version,a.scan_signature,a.scan_reason,floor(extract(epoch FROM a.scanned_at))::bigint AS scanned_at,floor(extract(epoch FROM a.purge_requested_at))::bigint AS purge_requested_at,floor(extract(epoch FROM a.bytes_purged_at))::bigint AS purged_at,floor(extract(epoch FROM a.created_at))::bigint AS created_at,coalesce(t.uploaded_by_id,a.created_by_id) AS uploaded_by_id,coalesce(t.uploaded_by_principal,a.created_by_principal) AS uploaded_by_principal,t.subject_type,t.subject_id";
const FROM: &str = "FROM base_media_assets a LEFT JOIN base_media_attachments t ON t.media_asset_id=a.id AND t.tenant_id=a.tenant_id WHERE a.tenant_id=$1 AND a.disk<>'external'";
const MATCHING: &str = " AND ($2::text[] IS NULL OR (a.scan_state=ANY($2) AND a.bytes_purged_at IS NULL)) AND ($3::text IS NULL OR a.original_filename ILIKE $3) AND ($4::bigint IS NULL OR a.id<$4)";

/// Every scan state, in the order the page counts them.
pub(crate) const ALL_STATES: [ScanState; 5] = [
    ScanState::Infected,
    ScanState::Failed,
    ScanState::Pending,
    ScanState::Unscanned,
    ScanState::Clean,
];

/// One stored file with its scan verdict, as a quarantine manager sees it:
/// never its disk, key or bytes.
#[derive(Clone, Debug)]
pub struct QuarantinedFile {
    pub id: i64,
    pub original_filename: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    pub state: ScanState,
    pub scanner: Option<String>,
    pub scanner_version: Option<String>,
    pub signature: Option<String>,
    /// Why a file is `failed` or `unscanned`: `too_large`,
    /// `scanner_unavailable`, `file_unavailable` or `scan_error`.
    pub reason: Option<String>,
    pub scanned_at: Option<i64>,
    /// When a manager purged it; its bytes are removed after that commits.
    pub purge_requested_at: Option<i64>,
    /// When its bytes were removed.
    pub purged_at: Option<i64>,
    pub created_at: i64,
    /// The account that stored it, when known.
    pub uploaded_by_id: Option<i64>,
    /// The system principal that stored it, when one did (`uploaded_by_id`
    /// is then `None`).
    pub uploaded_by_principal: Option<String>,
    /// The record a private attachment belongs to (`subject type`, `id`).
    pub subject: Option<(String, String)>,
}
impl QuarantinedFile {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "filename": self.original_filename, "mime_type": self.mime_type,
            "file_size": self.file_size, "scan_state": self.state.as_str(), "scanner": self.scanner,
            "scanner_version": self.scanner_version, "signature": self.signature, "reason": self.reason,
            "scanned_at": self.scanned_at, "purge_requested_at": self.purge_requested_at,
            "purged_at": self.purged_at, "created_at": self.created_at,
            "uploaded_by_id": self.uploaded_by_id,
            "uploaded_by_principal": self.uploaded_by_principal,
            "subject": self.subject.as_ref().map(|(kind, id)| json!({"type": kind, "id": id})),
        })
    }
}

/// One read of the quarantine: the states, part of a file name (any case;
/// empty matches every file) and a window, newest first.
#[derive(Clone, Copy, Debug)]
pub struct QuarantineQuery<'a> {
    /// A file whose contents a purge removed is listed only when every state
    /// is asked for: by state, only files still to be dealt with are listed,
    /// one still purging among them.
    pub states: &'a [ScanState],
    pub search: &'a str,
    /// Only files with a smaller id, such as the last id of the previous
    /// window: reads on past [`LIST_CAP`] without skipping rows.
    pub before: Option<i64>,
    /// Matching files to skip; a window that starts at [`LIST_CAP`] or later
    /// is empty.
    pub offset: i64,
    /// 1–1,000.
    pub limit: i64,
}
/// The files in a query's window, and how many match it.
#[derive(Clone, Debug)]
pub struct QuarantinePage {
    pub files: Vec<QuarantinedFile>,
    /// Matching files, counted up to [`LIST_CAP`].
    pub total: i64,
    /// More than [`LIST_CAP`] files match.
    pub more: bool,
}

/// How many of the tenant's files each scan state holds, and how many it
/// holds in all, each counted up to [`LIST_CAP`] and one more (a count above
/// [`LIST_CAP`] reads "10,000+"). Each count is the `total` of the list of
/// that state: a file whose contents a purge removed is counted in `all`
/// only, so `infected` and `failed` reach zero once nothing is left to deal
/// with. A file still purging keeps its count until its contents are gone.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanCounts {
    pub infected: i64,
    pub failed: i64,
    pub pending: i64,
    pub unscanned: i64,
    pub clean: i64,
    /// Every file, purged ones included.
    pub all: i64,
}
impl ScanCounts {
    pub fn to_json(&self) -> Value {
        json!({
            "infected": self.infected.min(LIST_CAP), "failed": self.failed.min(LIST_CAP),
            "pending": self.pending.min(LIST_CAP), "unscanned": self.unscanned.min(LIST_CAP),
            "clean": self.clean.min(LIST_CAP), "all": self.all.min(LIST_CAP),
            "more": self.all > LIST_CAP,
        })
    }
}

fn listed(row: &tokio_postgres::Row) -> QuarantinedFile {
    QuarantinedFile {
        id: row.get("id"),
        original_filename: row.get("original_filename"),
        mime_type: row.get("mime_type"),
        file_size: row.get("file_size"),
        state: ScanState::parse(row.get("scan_state")),
        scanner: row.get("scanner"),
        scanner_version: row.get("scanner_version"),
        signature: row.get("scan_signature"),
        reason: row.get("scan_reason"),
        scanned_at: row.get("scanned_at"),
        purge_requested_at: row.get("purge_requested_at"),
        purged_at: row.get("purged_at"),
        created_at: row.get("created_at"),
        uploaded_by_id: row.get("uploaded_by_id"),
        uploaded_by_principal: row.get("uploaded_by_principal"),
        subject: row
            .get::<_, Option<String>>("subject_type")
            .zip(row.get::<_, Option<String>>("subject_id")),
    }
}
/// `%text%` for ILIKE, the text's own wildcards escaped; `None` for no text.
fn containing(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| bilibi_database::like_contains(text))
}

impl Media {
    /// The tenant's live staff accounts holding [`MANAGE`], at most
    /// `bilibi_notifications::MAX_RECIPIENTS`: whom another module tells about
    /// a file held from use. A customer never manages quarantine (ADR 16),
    /// whatever its grants say. Reads on the caller's transaction.
    pub async fn quarantine_managers(
        &self,
        tx: &MutationTransaction<'_>,
        tenant: i64,
    ) -> Result<Vec<i64>> {
        let limit = i64::try_from(bilibi_notifications::MAX_RECIPIENTS).unwrap_or(500);
        let holders = bilibi_authz::holders(tx.sql(), tenant, MANAGE, limit).await?;
        let mut staff = Vec::new();
        for user in holders {
            if staff.contains(&user) {
                continue;
            }
            if let Ok(account) = self
                .authentication
                .authenticate(tx.sql(), tenant, user, String::new())
                .await
            {
                if account.actor().kind() == bilibi_tenancy::AccountKind::Staff {
                    staff.push(user);
                }
            }
        }
        Ok(staff)
    }

    /// This tenant's stored files in the query's states whose name contains
    /// its search, newest first, within its window, and how many match, up
    /// to [`LIST_CAP`]. A file whose contents a purge removed is listed only
    /// when the query asks for every state. Needs `admin.media.quarantine.view`. Reads on the caller's
    /// client: an agent operation passes the one its door hands it.
    pub async fn quarantine(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        query: QuarantineQuery<'_>,
    ) -> Result<QuarantinePage> {
        authorize_proof(client, scope, VIEW).await?;
        if !(1..=MAX_LISTED).contains(&query.limit) || query.offset < 0 || query.states.is_empty() {
            return Err(Error::InvalidRules);
        }
        // Every state asks for no state test, purged files included, so the
        // tenant-wide listing can read the id index in order instead of sorting.
        let states: Option<Vec<&str>> =
            (ALL_STATES.iter().any(|state| !query.states.contains(state)))
                .then(|| query.states.iter().map(|state| state.as_str()).collect());
        let search = containing(query.search);
        // Counted up to the cap and one more, never every file of the tenant.
        let counted: i64 = client
            .query_opt(
                &format!(
                    "SELECT count(*) FROM (SELECT 1 {FROM}{MATCHING} LIMIT {}) AS capped",
                    LIST_CAP + 1
                ),
                &[&scope.tenant(), &states, &search, &query.before],
            )
            .await?
            .map_or(0, |row| row.get(0));
        // A window past the cap holds nothing, so the skip is bounded too.
        let rows = if query.offset >= LIST_CAP {
            Vec::new()
        } else {
            client
                .query(
                    &format!(
                        "SELECT {LISTED} {FROM}{MATCHING} ORDER BY a.id DESC LIMIT $5 OFFSET $6"
                    ),
                    &[
                        &scope.tenant(),
                        &states,
                        &search,
                        &query.before,
                        &query.limit,
                        &query.offset,
                    ],
                )
                .await?
        };
        Ok(QuarantinePage {
            files: rows.iter().map(listed).collect(),
            total: counted.min(LIST_CAP),
            more: counted > LIST_CAP,
        })
    }
    /// How many files each scan state holds, so a clean file the scanner let
    /// pass is as visible as one it stopped, and how many there are in all.
    /// A file whose contents a purge removed counts in `all` only, as
    /// [`Media::quarantine`] lists it.
    /// Each count stops at [`LIST_CAP`] and one more, so no read counts every
    /// file. Needs `admin.media.quarantine.view`.
    pub async fn scan_counts(&self, client: &dyn ReadClient, scope: &Scope) -> Result<ScanCounts> {
        authorize_proof(client, scope, VIEW).await?;
        let names: Vec<&str> = ALL_STATES.iter().map(|state| state.as_str()).collect();
        let rows = client
            .query(
                &format!(
                    "SELECT s.name, (SELECT count(*) FROM (SELECT 1 FROM base_media_assets a WHERE a.tenant_id=$1 AND a.disk<>'external' AND a.scan_state=s.name AND a.bytes_purged_at IS NULL LIMIT {cap}) AS capped) AS n FROM unnest($2::text[]) AS s(name) \
                     UNION ALL SELECT NULL::text, (SELECT count(*) FROM (SELECT 1 FROM base_media_assets a WHERE a.tenant_id=$1 AND a.disk<>'external' LIMIT {cap}) AS capped)",
                    cap = LIST_CAP + 1
                ),
                &[&scope.tenant(), &names],
            )
            .await?;
        let mut counts = ScanCounts::default();
        for row in rows {
            let n: i64 = row.get("n");
            match row.get::<_, Option<&str>>("name").map(ScanState::parse) {
                Some(ScanState::Infected) => counts.infected = n,
                Some(ScanState::Failed) => counts.failed = n,
                Some(ScanState::Pending) => counts.pending = n,
                Some(ScanState::Unscanned) => counts.unscanned = n,
                Some(ScanState::Clean) => counts.clean = n,
                None => counts.all = n,
            }
        }
        Ok(counts)
    }
    /// One stored file of this tenant, whatever its state, for a review
    /// before rescan or purge. Needs `admin.media.quarantine.view`. Reads on
    /// the caller's client: a plan's preview passes the transaction it holds,
    /// so concurrent plans cannot exhaust the pool waiting on each other.
    pub async fn quarantined_file(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
    ) -> Result<QuarantinedFile> {
        authorize_proof(client, scope, VIEW).await?;
        client
            .query_opt(
                &format!("SELECT {LISTED} {FROM} AND a.id=$2"),
                &[&scope.tenant(), &id],
            )
            .await?
            .map(|row| listed(&row))
            .ok_or(Error::NotFound)
    }

    /// Scan a file again: one that failed, was quarantined (a scanner can be
    /// wrong), was stored unscanned or is stuck pending. Needs
    /// `admin.media.quarantine.manage` and a bound scanner; joins the
    /// caller's transaction, so the row and its job commit together. The new
    /// scan generation means a job still in flight can no longer decide.
    pub async fn rescan(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<Value> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        if !self.scanning() {
            return Err(Error::NoScanner);
        }
        let row = self.lock_stored(tx, scope.tenant(), id).await?;
        if row.purge_requested {
            return Err(Error::Purged);
        }
        if row.asset.scan_state == ScanState::Clean {
            return Err(Error::AlreadyClean);
        }
        let old = verdict(&row);
        let tenant = scope.tenant();
        let updated = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            &format!("UPDATE base_media_assets SET scan_state='pending',scan_generation=scan_generation+1,scanner=NULL,scanner_version=NULL,scan_signature=NULL,scan_reason=NULL,scanned_at=NULL,updated_at=now() WHERE id=$1 AND tenant_id=$2 RETURNING {COLUMNS}"),
                            &[&id, &tenant],
                        )
                        .await?;
                    let row = stored(&row);
                    let mut new = verdict(&row);
                    new["rescan"] = json!(true);
                    let change = Change { kind: "base/media/asset".into(), id, old, new };
                    Ok((row, vec![change]))
                })
            })
            .await?;
        self.enqueue_scan(tx, tenant, id, updated.generation)
            .await?;
        Ok(verdict(&updated))
    }

    /// Purge a quarantined or failed file: nobody may open or rescan it
    /// again, and the `base/media-purge` job removes its bytes once this
    /// commits. The row, its verdict and the audit trail stay as evidence (a
    /// submitted attachment keeps its binding). Joins the caller's
    /// transaction and touches no file, so a rollback leaves the row and the
    /// bytes as they were. A repeat after the removal is a no-op; while the
    /// removal is still outstanding (a storage outage outlasted the job's
    /// attempts) a repeat queues it again.
    pub async fn purge(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<Value> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let row = self.lock_stored(tx, scope.tenant(), id).await?;
        if !row.purged
            && !row.purge_requested
            && !matches!(
                row.asset.scan_state,
                ScanState::Infected | ScanState::Failed
            )
        {
            return Err(Error::NotPurgeable);
        }
        scope
            .confirm_deletion(display_filename(row.asset.original_filename.as_deref()))
            .map_err(bilibi_database::Error::from)?;
        let tenant = scope.tenant();
        let removal = json!({"asset_id": id});
        if row.purged {
            return Ok(verdict(&row));
        }
        if row.purge_requested {
            self.enqueue_as(tx, tenant, PURGER, WORKER, removal).await?;
            return Ok(verdict(&row));
        }
        let old = verdict(&row);
        let updated = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            &format!("UPDATE base_media_assets SET purge_requested_at=now(),updated_at=now() WHERE id=$1 AND tenant_id=$2 RETURNING {COLUMNS}"),
                            &[&id, &tenant],
                        )
                        .await?;
                    let row = stored(&row);
                    let change = Change { kind: "base/media/asset".into(), id, old, new: verdict(&row) };
                    Ok((row, vec![change]))
                })
            })
            .await?;
        self.enqueue_as(tx, tenant, PURGER, WORKER, removal).await?;
        Ok(verdict(&updated))
    }

    /// One attempt of the purge job: remove the bytes of a file whose purge
    /// committed, then record the removal, under the job's fenced lease and
    /// the row's lock. A failed removal or record retries, and bytes already
    /// gone count as removed, so a retry after a lost record finishes it.
    async fn remove_purged(&self, db: &mut Db, execution: &Execution, id: i64) -> Result<Outcome> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let (holds, mut hold_guard) =
            RecordHolds::acquire(&mut *client, execution.tenant()).await?;
        let client = hold_guard.client();
        let removed = self.remove_unheld(client, execution, id, &holds).await;
        hold_guard.release().await?;
        removed
    }
    /// A legal hold on the file, or on the attachment it is bound to, keeps
    /// its bytes: the job ends (`legal_hold`) and the file stays purging,
    /// unreadable; a purge repeated once the hold is released removes them.
    async fn remove_unheld(
        &self,
        client: &mut tokio_postgres::Client,
        execution: &Execution,
        id: i64,
        holds: &RecordHolds,
    ) -> Result<Outcome> {
        let tenant = execution.tenant();
        let bindings: Vec<i64> = client
            .query(
                "SELECT id FROM base_media_attachments WHERE tenant_id=$1 AND media_asset_id=$2",
                &[&tenant, &id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if !holds.records(&*client, ASSET_KIND, &[id]).await?.is_empty()
            || !holds
                .records(&*client, ATTACHMENT_KIND, &bindings)
                .await?
                .is_empty()
        {
            return Ok(Outcome::Cancel("legal_hold"));
        }
        let roots = self.disks(&*client).await?;
        // `begin` fences the lease and re-proves the principal's grant.
        let mut tx = execution.begin(client, "media.purge.removal").await?;
        let row = self.lock_stored(&mut tx, tenant, id).await?;
        if row.purged || !row.purge_requested {
            tx.rollback().await?;
            return Ok(Outcome::Completed);
        }
        if storage::delete(&roots, &row.disk, &row.key).await.is_err() {
            tx.rollback().await?;
            return Ok(Outcome::Retry("storage_unavailable"));
        }
        let old = verdict(&row);
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        &format!("UPDATE base_media_assets SET bytes_purged_at=now(),updated_at=now() WHERE id=$1 AND tenant_id=$2 RETURNING {COLUMNS}"),
                        &[&id, &tenant],
                    )
                    .await?;
                let change = Change { kind: "base/media/asset".into(), id, old, new: verdict(&stored(&row)) };
                Ok(((), vec![change]))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(Outcome::Completed)
    }

    async fn lock_stored(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        id: i64,
    ) -> Result<crate::Stored> {
        tx.sql()
            .query_opt(
                &format!("SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 AND disk<>'external' FOR UPDATE"),
                &[&id, &tenant],
            )
            .await?
            .map(|row| stored(&row))
            .ok_or(Error::NotFound)
    }
}

pub(crate) fn arguments(args: Value) -> bilibi_database::Result<Value> {
    match args.as_object() {
        Some(o)
            if o.len() == 1
                && o.get("asset_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0) =>
        {
            Ok(args)
        }
        _ => Err(bilibi_database::Error::Invalid),
    }
}

/// The `base/media-purge` job's bridge to Media.
pub(crate) struct PurgeJob {
    pub media: Arc<Media>,
}
impl Handler for PurgeJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args.get("asset_id").and_then(Value::as_i64) else {
                return Outcome::Cancel("invalid_asset_reference");
            };
            match self.media.remove_purged(db, execution, id).await {
                Ok(outcome) => outcome,
                Err(Error::NotFound) => Outcome::Cancel("asset_unavailable"),
                Err(_) => Outcome::Retry("purge_store_unavailable"),
            }
        })
    }
}
