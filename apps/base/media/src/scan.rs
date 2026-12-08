//! Malware scanning (issue 141, ADR 12). An Extension binds the installation's one
//! `Scanner`; while one is bound every file Media stores starts `pending`, and
//! the `base/media-scan` job, run as the `media-scanner` system principal,
//! records the verdict. Only a clean file, or an unscanned one while
//! `media.scan.policy` allows it, is ever read back: `pending`, `infected` and
//! `failed` bytes stay on disk, unreadable. A scanner outage never makes a
//! file readable; it retries with Queue's backoff, then marks the file
//! `failed` for a quarantine manager to rescan. Each job carries the file's
//! scan generation, which a rescan raises: only the newest job may decide.
use crate::{
    quarantine::MANAGE, storage, stored, Error, Media, Result, Stored, ASSET_BY_ID, COLUMNS,
    EXTERNAL,
};
use bilibi_authz::SystemScope;
use bilibi_database::Db;
use bilibi_database::{Change, MutationTransaction};
use bilibi_notifications::{Notice, MAX_RECIPIENTS};
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, ReadBuf, Take};
use tokio_postgres::{types::ToSql, GenericClient, Row};

/// The system principal scans run as. Media holds [`SCAN`] for it in every
/// tenant (`StandingGrant`); a tenant administrator may deny it, and that
/// tenant's files then stay `pending`.
pub const PRINCIPAL: &str = "media-scanner";
pub const SCAN: &str = "media.file.scan";
pub(crate) const WORKER: &str = "base/media-scan";
pub(crate) const HANDLER: &str = "base/media.scan";
/// Queue's backoff (2, 4, … 256 seconds) gives a scanner about eight minutes
/// to come back before its files are marked `failed`.
pub(crate) const SCAN_ATTEMPTS: i32 = 8;
/// The attempts after the last scan ask no scanner. They settle a file whose
/// scans all ended without a recorded verdict (a store, audit or notice
/// error, a crash, a lost lease) as `failed` with reason `scan_error`, so no
/// file is left `pending`. Queue's backoff spreads them over about thirty
/// minutes.
pub(crate) const MAX_ATTEMPTS: i32 = SCAN_ATTEMPTS + 3;
pub(crate) const POLICY: &str = "media.scan.policy";
pub(crate) const TIMEOUT: &str = "media.scan.timeout_seconds";

/// What a scanner says about one file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    Clean,
    /// `signature` names what was found, as the scanner reports it.
    Infected {
        signature: String,
    },
    /// No answer now (the daemon is down, the service refused); the job retries.
    Unavailable,
}
/// All a scanner learns besides the file's bytes: never the tenant, the
/// record, the filename or who uploaded it.
#[derive(Clone, Copy, Debug)]
pub struct ScanFacts<'a> {
    /// The type libmagic detected when the file was stored.
    pub mime_type: Option<&'a str>,
    pub size: u64,
}
pub type ScanFuture<'a> = Pin<Box<dyn Future<Output = Verdict> + Send + 'a>>;
/// Implemented by the Extension that adapts a scanner (a ClamAV daemon, a
/// vendor service) and bound once with `Media::bind_scanner` from its service
/// factory. `scan` runs outside every transaction and is cut off after
/// `media.scan.timeout_seconds`; do network IO through `base/integration` or
/// a local socket, with the connection settings and secrets your own.
///
/// `file` yields the stored bytes as they are read from disk: pass them on in
/// chunks, never collect them, and read to the end before answering `Clean`.
/// A read that fails leaves the attempt without a verdict.
pub trait Scanner: Send + Sync {
    /// Kept with each verdict as evidence: 1–64 printable characters.
    fn name(&self) -> &str;
    /// The engine and signature version now; it may change between calls.
    fn version(&self) -> String;
    /// The largest file it accepts. A larger file is never sent: it is
    /// `failed` under the `required` policy and `unscanned` otherwise.
    fn max_bytes(&self) -> Option<u64> {
        None
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn AsyncRead + Send + Unpin),
        facts: ScanFacts<'a>,
    ) -> ScanFuture<'a>;
}

/// The stored file as a scanner reads it. A read that fails, or a file that
/// ends before the size it had when opened, is remembered.
struct ScannedFile {
    file: Take<tokio::fs::File>,
    failed: bool,
}
impl AsyncRead for ScannedFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let (filled, room) = (buffer.filled().len(), buffer.remaining());
        let read = match Pin::new(&mut self.file).poll_read(context, buffer) {
            Poll::Ready(Ok(()))
                if room > 0 && buffer.filled().len() == filled && self.file.limit() > 0 =>
            {
                Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
            }
            read => read,
        };
        self.failed |= matches!(read, Poll::Ready(Err(_)));
        read
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanState {
    Unscanned,
    Pending,
    Clean,
    Infected,
    Failed,
}
impl ScanState {
    /// An unknown stored value reads as `failed`: it is never served.
    pub(crate) fn parse(text: &str) -> Self {
        match text {
            "unscanned" => Self::Unscanned,
            "pending" => Self::Pending,
            "clean" => Self::Clean,
            "infected" => Self::Infected,
            _ => Self::Failed,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unscanned => "unscanned",
            Self::Pending => "pending",
            Self::Clean => "clean",
            Self::Infected => "infected",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Policy {
    /// Scan when a scanner is installed; without one, store and serve as before.
    WhenAvailable,
    /// Refuse uploads without a scanner, and never serve an unscanned file.
    Required,
}

impl Policy {
    fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("required") => Ok(Self::Required),
            Some("when_available") => Ok(Self::WhenAvailable),
            _ => Err(Error::InvalidRules),
        }
    }
}

pub(crate) struct AssetScanSnapshot {
    pub row: Stored,
    policy: bilibi_database::Result<Value>,
}

impl AssetScanSnapshot {
    pub(crate) async fn readable(self) -> Result<Stored> {
        Media::check_readability(
            self.row.asset.scan_state,
            self.row.purge_requested,
            std::future::ready(self.policy),
        )
        .await?;
        Ok(self.row)
    }
}

/// Scanner names and versions are evidence shown to people: printable and bounded.
fn label(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= 64 && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}
fn signature(text: &str) -> String {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).take(255).collect();
    match cleaned.trim() {
        "" => "unnamed".into(),
        trimmed => trimmed.to_owned(),
    }
}
/// What the scan facts say, for audit and agents: never filename, key or bytes.
pub(crate) fn verdict(row: &Stored) -> Value {
    json!({"scan_state":row.asset.scan_state.as_str(),"scanner":row.scanner,"scanner_version":row.scanner_version,"signature":row.signature,"reason":row.reason,"purge_requested":row.purge_requested,"purged":row.purged})
}

pub(crate) fn arguments(args: Value) -> bilibi_database::Result<Value> {
    match args.as_object() {
        Some(o)
            if o.len() == 2
                && o.get("asset_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
                && o.get("generation")
                    .and_then(Value::as_i64)
                    .is_some_and(|generation| generation >= 0) =>
        {
            Ok(args)
        }
        _ => Err(bilibi_database::Error::Invalid),
    }
}

/// How one attempt ended before anything is written.
enum Finding {
    Clean,
    Infected(String),
    TooLarge,
    NoAnswer(&'static str),
}
/// What one attempt writes.
struct Decision {
    state: ScanState,
    reason: Option<&'static str>,
    signature: Option<String>,
    scanner: Option<String>,
    version: Option<String>,
}
/// Still waiting for the job queued at `generation`: anything else was
/// decided by an earlier attempt or belongs to a rescan's newer job.
fn awaits(row: &Stored, generation: i64) -> bool {
    row.asset.scan_state == ScanState::Pending && row.generation == generation
}

impl Media {
    /// Bind the installation's scanner, once, from the Extension's service
    /// factory. A second scanner, or a name that is not 1–64 printable
    /// characters, refuses boot.
    pub fn bind_scanner(&self, scanner: Arc<dyn Scanner>) -> bilibi_module_registry::Result<()> {
        if label(scanner.name()).is_none() {
            return Err(bilibi_module_registry::RegistryError::Service(
                "invalid media scanner name".into(),
            ));
        }
        self.scanner.set(scanner).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "a media scanner is already bound; an installation has one".into(),
            )
        })
    }
    /// Whether a scanner is bound, for an owner's page ("Checking file…").
    pub fn scanning(&self) -> bool {
        self.scanner.get().is_some()
    }

    pub(crate) async fn policy(&self, client: &(impl GenericClient + Sync)) -> Result<Policy> {
        Policy::parse(&self.setting(client, POLICY).await?)
    }
    /// The state a new file starts in. Linked (`external`) files are never
    /// stored here, so there is nothing to scan.
    pub(crate) async fn initial_state(
        &self,
        client: &(impl GenericClient + Sync),
        disk: &str,
    ) -> Result<ScanState> {
        if disk == EXTERNAL {
            return Ok(ScanState::Unscanned);
        }
        if self.scanning() {
            return Ok(ScanState::Pending);
        }
        match self.policy(client).await? {
            Policy::Required => Err(Error::ScanningRequired),
            Policy::WhenAvailable => Ok(ScanState::Unscanned),
        }
    }
    pub(crate) async fn fetch_scan_snapshot(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        id: i64,
    ) -> Result<AssetScanSnapshot> {
        let (row, policy) = self
            .scan_snapshot(
                client,
                &format!("SELECT {COLUMNS} {ASSET_BY_ID}"),
                &[&id, &tenant],
            )
            .await?;
        Ok(AssetScanSnapshot {
            row: stored(&row),
            policy,
        })
    }

    pub(crate) async fn scan_snapshot(
        &self,
        client: &(impl GenericClient + Sync),
        select: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<(Row, bilibi_database::Result<Value>)> {
        self.settings
            .get_global_with_row(client, POLICY, select, params)
            .await?
            .ok_or(Error::NotFound)
    }

    /// Shared scan check for readable inspection and access to stored bytes.
    /// Defer the policy result so an invalid setting cannot override a clean
    /// verdict or a refusal already determined by the file's state.
    pub(crate) async fn check_readability(
        state: ScanState,
        purge_requested: bool,
        policy: impl Future<Output = bilibi_database::Result<Value>>,
    ) -> Result<()> {
        if purge_requested {
            return Err(Error::Quarantined);
        }
        match state {
            ScanState::Clean => Ok(()),
            ScanState::Unscanned => match Policy::parse(&policy.await?)? {
                Policy::WhenAvailable => Ok(()),
                Policy::Required => Err(Error::NotScanned),
            },
            ScanState::Pending => Err(Error::ScanPending),
            ScanState::Infected => Err(Error::Quarantined),
            ScanState::Failed => Err(Error::ScanFailed),
        }
    }

    /// Queue the scan in the transaction that stores or rescans the file, so
    /// the row never commits without its job. The job runs as `media-scanner`.
    pub(crate) async fn enqueue_scan(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        id: i64,
        generation: i64,
    ) -> Result<()> {
        let args = json!({"asset_id": id, "generation": generation});
        self.enqueue_as(tx, tenant, PRINCIPAL, WORKER, args).await
    }
    /// Queue `worker` as `principal` in the transaction that writes the
    /// file's row, so the row never commits without its job. A refusal here
    /// poisons the caller's transaction.
    pub(crate) async fn enqueue_as(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        principal: &str,
        worker: &str,
        args: Value,
    ) -> Result<()> {
        let enqueued = async {
            let system = SystemScope::rehydrate(tx.sql(), tenant, Some(principal)).await?;
            self.queue
                .enqueue_system_within(tx, &system, worker, args)
                .await
        }
        .await;
        if let Err(error) = enqueued {
            tx.mutate(move |_| Box::pin(async move { Err::<((), Vec<Change>), _>(error) }))
                .await?;
        }
        Ok(())
    }

    /// One attempt of the job: open the file, let the scanner read it with no
    /// connection held, then record the verdict under the job's fenced lease.
    /// An attempt after [`SCAN_ATTEMPTS`] asks no scanner and settles the file
    /// `failed` (`scan_error`).
    async fn scan(
        &self,
        db: &mut Db,
        execution: &Execution,
        id: i64,
        generation: i64,
    ) -> Result<Outcome> {
        let tenant = execution.tenant();
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let row = client
            .query_opt(
                &format!("SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2"),
                &[&id, &tenant],
            )
            .await?
            .map(|row| stored(&row))
            .ok_or(Error::NotFound)?;
        if !awaits(&row, generation) {
            return Ok(Outcome::Completed);
        }
        if execution.attempt > SCAN_ATTEMPTS {
            db.release();
            let settled = Decision {
                state: ScanState::Failed,
                reason: Some("scan_error"),
                signature: None,
                scanner: None,
                version: None,
            };
            return self.record(db, execution, id, generation, settled).await;
        }
        let policy = self.policy(&**client).await?;
        let timeout = self
            .setting(&**client, TIMEOUT)
            .await?
            .as_u64()
            .ok_or(Error::InvalidRules)?;
        let roots = self.disks(&**client).await?;
        db.release();
        let scanner = self.scanner.get().cloned();
        let (finding, name, version) = match &scanner {
            None => (Finding::NoAnswer("scanner_unavailable"), None, None),
            Some(scanner) => {
                let finding = match storage::open(&roots, &row.disk, &row.key).await {
                    // Measured on disk, never the size an owner declared.
                    Ok(Some(opened))
                        if scanner.max_bytes().is_some_and(|max| opened.size() > max) =>
                    {
                        Finding::TooLarge
                    }
                    Ok(Some(opened)) => {
                        let facts = ScanFacts {
                            mime_type: row.asset.mime_type.as_deref(),
                            size: opened.size(),
                        };
                        let mut file = ScannedFile {
                            file: opened.into_reader(),
                            failed: false,
                        };
                        let answer = tokio::time::timeout(
                            Duration::from_secs(timeout),
                            scanner.scan(&mut file, facts),
                        )
                        .await;
                        match answer {
                            _ if file.failed => Finding::NoAnswer("file_unavailable"),
                            Ok(Verdict::Clean) => Finding::Clean,
                            Ok(Verdict::Infected { signature: found }) => {
                                Finding::Infected(signature(&found))
                            }
                            Ok(Verdict::Unavailable) | Err(_) => {
                                Finding::NoAnswer("scanner_unavailable")
                            }
                        }
                    }
                    Ok(None) | Err(_) => Finding::NoAnswer("file_unavailable"),
                };
                (
                    finding,
                    label(scanner.name()),
                    label(&scanner.version()).or_else(|| Some("unknown".into())),
                )
            }
        };
        let (state, reason, found) = match finding {
            Finding::Clean => (ScanState::Clean, None, None),
            Finding::Infected(found) => (ScanState::Infected, None, Some(found)),
            Finding::TooLarge => match policy {
                Policy::Required => (ScanState::Failed, Some("too_large"), None),
                Policy::WhenAvailable => (ScanState::Unscanned, Some("too_large"), None),
            },
            Finding::NoAnswer(code) if execution.attempt < SCAN_ATTEMPTS => {
                return Ok(Outcome::Retry(code))
            }
            Finding::NoAnswer(code) => (ScanState::Failed, Some(code), None),
        };
        let decision = Decision {
            state,
            reason,
            signature: found,
            scanner: name,
            version,
        };
        self.record(db, execution, id, generation, decision).await
    }

    /// Write one attempt's decision under the job's fenced lease, while the
    /// file still awaits this job's generation.
    async fn record(
        &self,
        db: &mut Db,
        execution: &Execution,
        id: i64,
        generation: i64,
        decision: Decision,
    ) -> Result<Outcome> {
        let tenant = execution.tenant();
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        // `begin` fences the lease and re-proves the principal's grant.
        let mut tx = execution.begin(&mut *client, "media.scan.verdict").await?;
        let locked = tx
            .sql()
            .query_opt(
                &format!("SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 FOR UPDATE"),
                &[&id, &tenant],
            )
            .await?
            .map(|row| stored(&row))
            .ok_or(Error::NotFound)?;
        if !awaits(&locked, generation) {
            tx.rollback().await?;
            return Ok(Outcome::Completed);
        }
        let old = verdict(&locked);
        let Decision {
            state,
            reason,
            signature,
            scanner,
            version,
        } = decision;
        let state_text = state.as_str();
        let updated = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            &format!("UPDATE base_media_assets SET scan_state=$3,scanner=$4,scanner_version=$5,scan_signature=$6,scan_reason=$7,scanned_at=now(),updated_at=now() WHERE id=$1 AND tenant_id=$2 AND scan_generation=$8 RETURNING {COLUMNS}"),
                            &[&id, &tenant, &state_text, &scanner, &version, &signature, &reason, &generation],
                        )
                        .await?;
                    let row = stored(&row);
                    let change = Change { kind: "base/media/asset".into(), id, old, new: verdict(&row) };
                    Ok((row, vec![change]))
                })
            })
            .await?;
        if state == ScanState::Infected {
            let scope = execution.scope().ok_or(Error::NotFound)?;
            self.notify_quarantined(&mut tx, scope, &updated).await?;
        }
        tx.commit().await?;
        Ok(Outcome::Completed)
    }

    /// Tell the uploader and the tenant's quarantine managers, in the
    /// verdict's transaction. A system principal's upload has no account to
    /// tell, so only the managers hear of it. Only live accounts are told;
    /// nobody live is nobody told, never a failed verdict.
    async fn notify_quarantined(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        row: &Stored,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let attachment = tx
            .sql()
            .query_opt(
                "SELECT uploaded_by_id,subject_type,subject_id FROM base_media_attachments WHERE media_asset_id=$1 AND tenant_id=$2",
                &[&row.asset.id, &tenant],
            )
            .await?;
        let uploader = match &attachment {
            // A system principal's attachment names no account to tell.
            Some(attachment) => attachment.get::<_, Option<i64>>(0),
            None => row.created_by,
        };
        // The notice names the record the file is attached to, never the
        // file: a file name can be personal data, and a notification is never
        // erased (#702). Managers see the name on the Malware scan page.
        let file = format!("File {}", row.asset.id);
        let name = match &attachment {
            Some(attachment) => format!(
                "{file}, attached to {} {},",
                attachment.get::<_, &str>(1),
                attachment.get::<_, &str>(2)
            ),
            None => file,
        };
        let mut live = Vec::new();
        let limit = i64::try_from(MAX_RECIPIENTS).unwrap_or(500);
        let managers = bilibi_authz::holders(tx.sql(), tenant, MANAGE, limit).await?;
        for user in uploader.into_iter().chain(managers) {
            if live.contains(&user) {
                continue;
            }
            // A manager is staff: a customer never holds `MANAGE` (ADR 16),
            // whatever its grants say. The uploader is told whoever it is.
            if let Ok(account) = self
                .authentication
                .authenticate(tx.sql(), tenant, user, String::new())
                .await
            {
                if Some(user) == uploader
                    || account.actor().kind() == bilibi_tenancy::AccountKind::Staff
                {
                    live.push(user);
                }
            }
        }
        let found = row.signature.as_deref().unwrap_or("unnamed");
        let (told_uploader, managers): (Vec<i64>, Vec<i64>) =
            live.into_iter().partition(|user| Some(*user) == uploader);
        if !told_uploader.is_empty() {
            let notice = Notice::new("A file you uploaded was quarantined")
                .kind("media.quarantined")
                .icon("shield-exclamation")
                .body(format!("{name} failed a malware check, so nobody can open it. Upload a clean copy instead."));
            self.notifications
                .notify(tx, scope, &told_uploader, &notice)
                .await?;
        }
        if !managers.is_empty() {
            let notice = Notice::new("A file was quarantined")
                .kind("media.quarantined")
                .icon("shield-exclamation")
                .url(crate::web::PATH)
                .body(format!("{name} failed a malware check ({found})."));
            self.notifications
                .notify(tx, scope, &managers, &notice)
                .await?;
        }
        Ok(())
    }
}

/// The `base/media-scan` job's bridge to Media.
pub(crate) struct ScanJob {
    pub media: Arc<Media>,
}
impl Handler for ScanJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let (Some(id), Some(generation)) = (
                args.get("asset_id").and_then(Value::as_i64),
                args.get("generation").and_then(Value::as_i64),
            ) else {
                return Outcome::Cancel("invalid_asset_reference");
            };
            match self.media.scan(db, execution, id, generation).await {
                Ok(outcome) => outcome,
                Err(Error::NotFound) => Outcome::Cancel("asset_unavailable"),
                Err(_) => Outcome::Retry("scan_store_unavailable"),
            }
        })
    }
}
