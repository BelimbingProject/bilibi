//! Manual walkthrough of malware scanning and quarantine (issue 141) against an
//! explicitly supplied disposable DB. The owner-scoped inspection seam has
//! explicit assertions; the rest of the walkthrough prints outcomes to inspect. The fixture scanner lives only in this executable:
//! production builds carry none.
//!
//! The fixture scanner calls a file holding the EICAR test string infected,
//! answers `Unavailable` while the flag file `<BILIBI_MEDIA_DEMO_ROOT>-scanner-down`
//! exists (a stopped scanner), and calls everything else clean. While
//! `…-scanner-slow` exists each scan takes three seconds, and a scan that
//! starts while `…-scanner-stale` exists calls the file infected
//! (`Stale-Signature`, an outdated signature database). It accepts at most
//! 1 MiB.
//!
//! `prepare` (default) binds it and runs Queue's executor in process, then
//! shows pending then clean or infected files, refused downloads and
//! submissions, notices, the quarantine list per tenant, a stopped scanner
//! ending in `failed`, rescan, a rescan overtaking an older scan still
//! running, the size limit read from the stored bytes, a verdict that cannot
//! be recorded settling `failed`, a purge that cannot be recorded leaving the
//! bytes, purge and its removal job, and the audit trail. `no-scanner` shows
//! the policy without a scanner: `when_available` stores unscanned, `required`
//! refuses, and the quarantine list over more than 10,000 unscanned files
//! counts at most that many while every file stays reachable by id. `pdf-text`
//! checks `Media::pdf_text` and `UploadEntry::share` against the real sandbox
//! (`support/pdf_text.rs`). `serve` runs the real Bilibi host with the fixture scanner (unless
//! `BILIBI_SCAN_FIXTURE=none`), the fixture ticket owner and the executor, for
//! the Malware scan page and `/media/attachments/{public_id}`.
//!
//! `prepare` ends with a declared system principal (`walkthrough-mailbox`, the
//! fixture's mail import) storing, submitting and discarding attachments under
//! the same checks as a person.
use bilibi_authz::{
    SystemAuthentication, SystemPrincipalDefinition, SystemScope, VocabularyContribution,
    VOCABULARY,
};
use bilibi_database::{Context, MutationBoundary, Principal, Result as DbResult};
use bilibi_media::{
    AttachmentSubject, Media, NewAsset, Placement, QuarantineQuery, Rules, ScanFacts, ScanFuture,
    ScanState, Scanner, Subject, SubjectAction, SubjectOwner, Upload, Verdict, QUARANTINE_LIST_CAP,
    SUBJECTS,
};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_queue::{Config, Executor};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_postgres::Client;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[path = "support/pdf_text.rs"]
mod pdf_text;

const TICKET: &str = "walkthrough.ticket";
/// The fixture's mail import: a declared principal the ticket owner accepts.
const MAILBOX: &str = "walkthrough-mailbox";
/// Declared too, but the ticket owner never lets it store files.
const IMPORTER: &str = "walkthrough-importer";
inventory::submit! { Contribution::new(VOCABULARY, "walkthrough.media.principals", Provenance { module: "base/media", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[], roles: &[],
    system_principals: &[
        SystemPrincipalDefinition { name: MAILBOX, capabilities: &[] },
        SystemPrincipalDefinition { name: IMPORTER, capabilities: &[] },
    ],
}) }
/// The fixture scanner's `max_bytes`.
const SCAN_LIMIT: usize = 1024 * 1024;
/// The last attempt that asks the scanner (`SCAN_ATTEMPTS` in `src/scan.rs`).
const LAST_SCAN: i32 = 8;
/// Tiny valid 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
/// The EICAR anti-virus test string, kept in two halves so this source file
/// is not itself flagged by a scanner on the developer's machine.
fn eicar() -> Vec<u8> {
    [
        r"X5O!P%@AP[4\PZX54(P^)7CC)7}$",
        "EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*",
    ]
    .concat()
    .into_bytes()
}

/// Fixture scanner, not a production adapter.
struct FixtureScanner {
    down: PathBuf,
    slow: PathBuf,
    stale: PathBuf,
    /// The largest file it was ever sent.
    largest: AtomicUsize,
}
impl FixtureScanner {
    fn new(root: &str) -> Self {
        Self {
            down: flag(root, "down"),
            slow: flag(root, "slow"),
            stale: flag(root, "stale"),
            largest: AtomicUsize::new(0),
        }
    }
}
impl Scanner for FixtureScanner {
    fn name(&self) -> &str {
        "fixture-scanner"
    }
    fn version(&self) -> String {
        "1.0 (walkthrough)".into()
    }
    fn max_bytes(&self) -> Option<u64> {
        Some(SCAN_LIMIT as u64)
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn AsyncRead + Send + Unpin),
        facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async move {
            self.largest
                .fetch_max(facts.size as usize, Ordering::Relaxed);
            if self.down.exists() {
                return Verdict::Unavailable;
            }
            // The signatures this scan started with.
            let stale = self.stale.exists();
            if self.slow.exists() {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            if stale {
                return Verdict::Infected {
                    signature: "Stale-Signature".into(),
                };
            }
            let mut bytes = Vec::new();
            if file.read_to_end(&mut bytes).await.is_err() {
                return Verdict::Unavailable;
            }
            let test = eicar();
            if bytes.windows(test.len()).any(|window| window == test) {
                Verdict::Infected {
                    signature: "Eicar-Test-Signature".into(),
                }
            } else {
                Verdict::Clean
            }
        })
    }
}

/// Fixture owner, as in `attachments-walkthrough`: a ticket is live while its
/// row is open in the scope's tenant. Of the system principals it accepts only
/// the mailbox: the owner, not Media, decides which principal may store.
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
            if scope.principal().is_some_and(|name| name != MAILBOX) {
                return Err(bilibi_database::Error::Forbidden);
            }
            let action = format!("{action:?}").to_lowercase();
            let live = client
                .query_opt(
                    "SELECT 1 FROM walkthrough_tickets WHERE id=$1 AND tenant_id=$2 AND open AND NOT ($3 = ANY(denied))",
                    &[&subject_id, &scope.tenant(), &action],
                )
                .await?;
            live.map(|_| ()).ok_or(bilibi_database::Error::Forbidden)
        })
    }
}
static TICKETS: Tickets = Tickets;
inventory::submit! { Contribution::new(SUBJECTS, TICKET, Provenance { module: "base/media", source: file!(), line: line!() }, &Subject { owner: &TICKETS }) }

fn internal<T>(_: T) -> bilibi_database::Error {
    bilibi_database::Error::Internal
}
fn show(label: &str, result: Result<impl std::fmt::Debug, impl std::fmt::Display>) {
    match result {
        Ok(value) => println!("{label}: ok {value:?}"),
        Err(error) => println!("{label}: refused — {error}"),
    }
}
fn ticket(id: &str) -> AttachmentSubject<'_> {
    AttachmentSubject { kind: TICKET, id }
}
fn upload(name: &str, bytes: &[u8]) -> Upload {
    Upload {
        filename: name.into(),
        bytes: bytes.to_vec(),
    }
}
async fn asset_of(client: &Client, public_id: &str) -> DbResult<i64> {
    Ok(client
        .query_one(
            "SELECT media_asset_id FROM base_media_attachments WHERE public_id=$1",
            &[&public_id],
        )
        .await?
        .get(0))
}
async fn scan_state(client: &Client, id: i64) -> DbResult<String> {
    Ok(client
        .query_one(
            "SELECT scan_state || CASE WHEN bytes_purged_at IS NOT NULL THEN ' (purged)' WHEN purge_requested_at IS NOT NULL THEN ' (purging)' ELSE '' END FROM base_media_assets WHERE id=$1",
            &[&id],
        )
        .await?
        .get(0))
}
/// Wait for the purge job to remove the file's bytes, up to `seconds`.
async fn removed(client: &Client, id: i64, seconds: u64) -> DbResult<String> {
    for _ in 0..seconds * 5 {
        let state = scan_state(client, id).await?;
        if state.ends_with("(purged)") {
            return Ok(state);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    scan_state(client, id).await
}
/// One purge in its own transaction, as a manager's confirmation commits it.
async fn purge(
    media: &Media,
    boundary: &MutationBoundary,
    client: &mut Client,
    scope: &Scope,
    id: i64,
) -> bilibi_media::Result<Value> {
    let name = client
        .query_opt(
            "SELECT original_filename FROM base_media_assets WHERE id=$1",
            &[&id],
        )
        .await
        .ok()
        .flatten()
        .and_then(|row| row.get::<_, Option<String>>(0));
    let scope = scope
        .clone()
        .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(
            name.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Unnamed file"),
        ));
    let mut tx = boundary
        .begin(
            client,
            scope.mutation_context("base.media.quarantine.purge"),
        )
        .await?;
    match media.purge(&mut tx, &scope, id).await {
        Ok(facts) => {
            tx.commit().await?;
            Ok(facts)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}
/// Wait for the executor to decide a pending file, up to `seconds`.
async fn settled(client: &Client, id: i64, seconds: u64) -> DbResult<String> {
    for _ in 0..seconds * 5 {
        let state = scan_state(client, id).await?;
        if state != "pending" {
            return Ok(state);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    scan_state(client, id).await
}
fn executor(pool: &bilibi_database_pool::Pool, services: &Services) -> DbResult<Arc<Executor>> {
    Executor::from_services(
        services,
        pool,
        Config {
            concurrency: 4,
            poll_interval: Duration::from_millis(200),
            ..Config::default()
        },
    )
}

struct Setup {
    services: Arc<Services>,
    root: String,
}
/// Migrate, install the fixture, then install the services (`serve` passes
/// the host's: they bind once per process).
async fn setup(
    pool: &bilibi_database_pool::Pool,
    db: &mut bilibi_database::Db,
    host: Option<Arc<Services>>,
) -> DbResult<Setup> {
    let root =
        std::env::var("BILIBI_MEDIA_DEMO_ROOT").map_err(|_| bilibi_database::Error::Invalid)?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let services = match host {
        Some(services) => services,
        None => {
            let mut services = Services::default();
            services.provide(
                "bootstrap.independent",
                std::sync::Arc::new(pool.independent()),
            )?;
            services.provide(
                "bootstrap.background",
                std::sync::Arc::new(pool.background()),
            )?;
            services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
            services.install(&modules)?;
            Arc::new(services)
        }
    };
    let client = db.get_mut().await?;
    client.batch_execute("CREATE TABLE IF NOT EXISTS walkthrough_tickets(id text NOT NULL, tenant_id bigint NOT NULL, open boolean NOT NULL, denied text[] NOT NULL DEFAULT '{}', PRIMARY KEY(id, tenant_id))").await?;
    client.batch_execute("INSERT INTO walkthrough_tickets(id,tenant_id,open) VALUES('1',1,true),('9',2,true) ON CONFLICT (id,tenant_id) DO UPDATE SET open=excluded.open, denied='{}'").await?;
    // Operator setup. Production never appoints an operator implicitly.
    client.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING", &[]).await?;
    std::fs::create_dir_all(&root).map_err(internal)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(internal)?;
    let setup = Setup { services, root };
    let disks = json!({"local": setup.root});
    setting(&setup, client, "media.disks", disks).await?;
    setting(&setup, client, "media.attachment_disk", json!("local")).await?;
    let policy = json!("when_available");
    setting(&setup, client, "media.scan.policy", policy).await?;
    Ok(setup)
}
async fn actor(setup: &Setup, client: &Client, tenant: i64, user: i64) -> DbResult<Scope> {
    setup
        .services
        .get::<Authentication>("base/tenancy.authentication")?
        .authenticate(client, tenant, user, "walkthrough".into())
        .await
}
/// An operator's global setting, as System Settings saves it.
async fn setting(setup: &Setup, client: &mut Client, key: &str, value: Value) -> DbResult<()> {
    let operator = actor(setup, client, 1, 6).await?;
    let boundary = setup
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = setup.services.get::<Settings>("base/settings.store")?;
    let mut tx = boundary
        .begin(
            client,
            operator.mutation_context("media.walkthrough.configure"),
        )
        .await?;
    settings
        .put(&mut tx, &operator, Target::Global, key, value)
        .await?;
    tx.commit().await
}
async fn on_disk(client: &Client, root: &str, id: i64) -> DbResult<bool> {
    let row = client
        .query_one(
            "SELECT storage_key FROM base_media_assets WHERE id=$1",
            &[&id],
        )
        .await?;
    Ok(PathBuf::from(root).join(row.get::<_, String>(0)).exists())
}
fn flag(root: &str, name: &str) -> PathBuf {
    PathBuf::from(format!("{}-scanner-{name}", root.trim_end_matches('/')))
}
async fn reason_of(client: &Client, id: i64) -> DbResult<Option<String>> {
    Ok(client
        .query_one(
            "SELECT scan_reason FROM base_media_assets WHERE id=$1",
            &[&id],
        )
        .await?
        .get(0))
}
/// Wait until the file's newest scan job has finished attempt `attempt`, up
/// to `seconds`: its state, attempt and failure code.
async fn attempted(
    client: &Client,
    id: i64,
    attempt: i32,
    seconds: u64,
) -> DbResult<(String, i32, Option<String>)> {
    let mut last = (String::new(), 0, None);
    for _ in 0..seconds * 5 {
        let row = client
            .query_one("SELECT state,attempt,failure_code FROM base_queue_jobs WHERE worker_id='base/media-scan' AND args->>'asset_id'=$1 ORDER BY id DESC LIMIT 1", &[&id.to_string()])
            .await?;
        last = (row.get(0), row.get(1), row.get(2));
        if last.1 >= attempt && !matches!(last.0.as_str(), "available" | "executing") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(last)
}
/// Skip Queue's backoff: the file's waiting scan job runs now, as `attempt`
/// when given. Demonstration only.
async fn hurry(client: &Client, id: i64, attempt: Option<i32>) -> DbResult<()> {
    client.execute("UPDATE base_queue_jobs SET attempt=coalesce($2,attempt),available_at=now() WHERE worker_id='base/media-scan' AND state IN ('retryable','scheduled','available') AND args->>'asset_id'=$1", &[&id.to_string(), &attempt]).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> DbResult<()> {
    if std::env::var("BILIBI_DISPOSABLE_MEDIA_DEMO").as_deref() != Ok("yes") {
        return Err(bilibi_database::Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(
        &std::env::var("DATABASE_URL").map_err(|_| bilibi_database::Error::Invalid)?,
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(&pool, db).await,
        Some("pdf-text") => pdf_text::run(&pool, db).await,
        Some("no-scanner") => no_scanner(&pool, db).await,
        None | Some("prepare") => prepare(&pool, db).await,
        Some(_) => Err(bilibi_database::Error::Invalid),
    }
}

async fn serve(pool: &bilibi_database_pool::Pool, db: &mut bilibi_database::Db) -> DbResult<()> {
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:3000".into());
    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let app = bilibi_web::App::new(pool, &origin)?;
    let setup = setup(pool, db, Some(app.services.clone())).await?;
    if std::env::var("BILIBI_SCAN_FIXTURE").as_deref() != Ok("none") {
        let scanner = FixtureScanner::new(&setup.root);
        println!(
            "Fixture scanner bound; touch {} to stop it",
            scanner.down.display()
        );
        app.services
            .get::<Media>("base/media.store")?
            .bind_scanner(Arc::new(scanner))?;
    } else {
        println!("No scanner bound");
    }
    // Prepared files for the page: one infected draft, one clean draft.
    let manager = {
        let client = db.get().await?;
        actor(&setup, client, 1, 1).await?
    };
    let media = app.services.get::<Media>("base/media.store")?;
    for (name, bytes) in [
        ("served-eicar.txt", eicar()),
        ("served-clean.txt", b"A clean note.\n".to_vec()),
    ] {
        show(
            name,
            media
                .upload_attachment(
                    db,
                    &manager,
                    ticket("1"),
                    upload(name, &bytes),
                    Rules::default(),
                )
                .await
                .map(|attachment| attachment.public_id),
        );
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor(pool, &app.services)?.run(stopped));
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(internal)?;
    println!("Bilibi (with the fixture ticket owner) at {origin}");
    let served = axum::serve(listener, bilibi_web::staff_router(app)).await;
    let _ = stop.send(true);
    let _ = running.await;
    served.map_err(internal)
}

async fn no_scanner(
    pool: &bilibi_database_pool::Pool,
    db: &mut bilibi_database::Db,
) -> DbResult<()> {
    let setup = setup(pool, db, None).await?;
    let mut check = bilibi_walkthrough_fixture::checking().await?;
    let client: &mut Client = &mut check;
    let media = setup.services.get::<Media>("base/media.store")?;
    let manager = actor(&setup, client, 1, 1).await?;
    println!("== no scanner, policy when_available");
    let note = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("unscanned.txt", b"Stored without a scanner.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    println!("stored: {}", note.scan_state.as_str());
    let single = media
        .inspect_readable_attachment(client, &manager, &note.public_id)
        .await
        .map_err(internal)?;
    assert_eq!(single.scan_state, ScanState::Unscanned);
    let batch = media
        .inspect_readable_attachments(client, &manager, &[&note.public_id])
        .await;
    assert_eq!(batch.len(), 1);
    assert!(matches!(
        &batch[0],
        Ok(file) if file.public_id == single.public_id && file.scan_state == single.scan_state
    ));
    show(
        "download unscanned",
        media
            .open_attachment(db, &manager, &note.public_id)
            .await
            .map(|file| file.len),
    );
    println!("== no scanner, policy required");
    setting(&setup, client, "media.scan.policy", json!("required")).await?;
    assert!(matches!(
        media
            .inspect_readable_attachment(client, &manager, &note.public_id)
            .await,
        Err(bilibi_media::Error::NotScanned)
    ));
    let batch = media
        .inspect_readable_attachments(client, &manager, &[&note.public_id])
        .await;
    assert!(matches!(
        batch.as_slice(),
        [Err(bilibi_media::Error::NotScanned)]
    ));
    println!(
        "  ok: single and batch inspection refuse an earlier unscanned attachment under required scanning"
    );
    show(
        "upload",
        media
            .upload_attachment(
                db,
                &manager,
                ticket("1"),
                upload("refused.txt", b"Refused without a scanner.\n"),
                Rules::default(),
            )
            .await
            .map(|attachment| attachment.public_id),
    );
    show(
        "download the earlier unscanned file",
        media
            .open_attachment(db, &manager, &note.public_id)
            .await
            .map(|file| file.len),
    );
    let files = std::fs::read_dir(PathBuf::from(&setup.root).join("tenants/1/attachments"))
        .map(|dir| dir.count())
        .unwrap_or(0);
    println!("attachment files on disk: {files} (the refused upload wrote none)");
    let policy = json!("when_available");
    setting(&setup, client, "media.scan.policy", policy).await?;
    println!("policy back to when_available");

    // Issue 599: with no scanner every file is unscanned, and the list must
    // not count all of them on each render. Rows only, no bytes: the list
    // reads metadata.
    println!("== the quarantine list counts at most {QUARANTINE_LIST_CAP} files");
    let bulk = i32::try_from(QUARANTINE_LIST_CAP + 50).map_err(internal)?;
    client.execute("INSERT INTO base_media_assets(tenant_id,disk,storage_key,original_filename,kind) \
                    SELECT 1,'local','walkthrough/bulk-'||n,'bulk-'||n||'.txt','original' FROM generate_series(1,$1) n", &[&bulk]).await?;
    let admin = actor(&setup, client, 1, 6).await?;
    let unscanned = [ScanState::Unscanned];
    let window = |before, offset| QuarantineQuery {
        states: &unscanned,
        search: "",
        before,
        offset,
        limit: 1_000,
    };
    let first = media
        .quarantine(&*client, &admin, window(None, 0))
        .await
        .map_err(internal)?;
    let past = media
        .quarantine(&*client, &admin, window(None, QUARANTINE_LIST_CAP))
        .await
        .map_err(internal)?;
    let (mut reached, mut before) = (0, None);
    loop {
        let page = media
            .quarantine(&*client, &admin, window(before, 0))
            .await
            .map_err(internal)?;
        let Some(last) = page.files.last() else { break };
        reached += page.files.len();
        before = Some(last.id);
    }
    let searched = media
        .quarantine(
            &*client,
            &admin,
            QuarantineQuery {
                search: "UNSCANNED",
                ..window(None, 0)
            },
        )
        .await
        .map_err(internal)?;
    let stored = usize::try_from(bulk).map_err(internal)? + 1;
    println!(
        "first page: total {} more {}; window at offset {QUARANTINE_LIST_CAP}: {} files; read on by id: {reached} of {stored}; search \"UNSCANNED\": total {} more {}",
        first.total, first.more, past.files.len(), searched.total, searched.more
    );
    if first.total != QUARANTINE_LIST_CAP
        || !first.more
        || !past.files.is_empty()
        || reached != stored
        || (searched.total, searched.more) != (1, false)
    {
        println!(
            "  FAIL the count stops at {QUARANTINE_LIST_CAP} and every file stays reachable by id"
        );
        return Err(bilibi_database::Error::Internal);
    }
    println!("  ok: the count stops at {QUARANTINE_LIST_CAP} and every file stays reachable by id");
    Ok(())
}

async fn prepare(pool: &bilibi_database_pool::Pool, db: &mut bilibi_database::Db) -> DbResult<()> {
    let setup = setup(pool, db, None).await?;
    let mut check = bilibi_walkthrough_fixture::checking().await?;
    let client: &mut Client = &mut check;
    let scanner = Arc::new(FixtureScanner::new(&setup.root));
    for path in [&scanner.down, &scanner.slow, &scanner.stale] {
        let _ = std::fs::remove_file(path);
    }
    let flag = scanner.down.clone();
    let media = setup.services.get::<Media>("base/media.store")?;
    media.bind_scanner(scanner.clone())?;
    show(
        "a second scanner",
        media.bind_scanner(Arc::new(FixtureScanner::new(&setup.root))),
    );
    let manager = actor(&setup, client, 1, 1).await?; // uploads; no quarantine capability
    let admin = actor(&setup, client, 1, 6).await?; // core_admin: quarantine manager
    let other = actor(&setup, client, 2, 5).await?;
    let boundary = setup
        .services
        .get::<MutationBoundary>("base/database.mutations")?;

    println!("== uploads start pending");
    let clean = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("receipt.txt", b"A clean receipt.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let infected = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("invoice.txt", &eicar()),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let logo = media
        .put_upload(
            db,
            &manager,
            "local",
            "walkthrough",
            upload("logo.png", PNG),
            None,
        )
        .await
        .map_err(internal)?;
    let foreign = media
        .upload_attachment(
            db,
            &other,
            ticket("9"),
            upload("foreign.txt", b"Another tenant's file.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    println!(
        "receipt.txt {} | invoice.txt {} | logo.png {}",
        clean.scan_state.as_str(),
        infected.scan_state.as_str(),
        logo.scan_state.as_str()
    );
    let pending = media
        .inspect_attachment(&*client, &manager, &infected.public_id)
        .await
        .map_err(internal)?;
    assert_eq!(pending.scan_state, ScanState::Pending);
    assert!(media
        .inspect_attachment(&*client, &other, &infected.public_id)
        .await
        .is_err());
    println!(
        "owner-scoped inspection sees pending without a quarantine grant; other tenant refused"
    );
    show(
        "download receipt.txt while pending",
        media
            .open_attachment(db, &manager, &clean.public_id)
            .await
            .map(|file| file.len),
    );
    show(
        "stream link for logo.png while pending",
        media.stream_url(&*client, &manager, logo.id).await,
    );

    // Started only now, so no worker can decide a file the checks above read
    // as pending.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor(pool, &setup.services)?.run(stopped));
    println!("== the scanner answers");
    let (clean_id, infected_id) = (
        asset_of(client, &clean.public_id).await?,
        asset_of(client, &infected.public_id).await?,
    );
    println!(
        "receipt.txt {} | invoice.txt {} | logo.png {}",
        settled(client, clean_id, 30).await?,
        settled(client, infected_id, 30).await?,
        settled(client, logo.id, 30).await?
    );
    assert_eq!(
        media
            .inspect_attachment(&*client, &manager, &clean.public_id)
            .await
            .map_err(internal)?
            .scan_state,
        ScanState::Clean
    );
    assert_eq!(
        media
            .inspect_attachment(&*client, &manager, &infected.public_id)
            .await
            .map_err(internal)?
            .scan_state,
        ScanState::Infected
    );
    assert!(matches!(
        media
            .inspect_readable_attachment(client, &manager, &infected.public_id)
            .await,
        Err(bilibi_media::Error::Quarantined)
    ));
    client
        .execute(
            "UPDATE walkthrough_tickets SET denied=array_append(denied,'inspect') WHERE tenant_id=1 AND id='1'",
            &[],
        )
        .await?;
    assert!(matches!(
        media
            .inspect_attachment(&*client, &manager, &infected.public_id)
            .await,
        Err(bilibi_media::Error::Database(
            bilibi_database::Error::Forbidden
        ))
    ));
    assert!(matches!(
        media
            .inspect_readable_attachment(client, &manager, &clean.public_id)
            .await,
        Err(bilibi_media::Error::Database(
            bilibi_database::Error::Forbidden
        ))
    ));
    let refused_batch = media
        .inspect_readable_attachments(client, &manager, &[&clean.public_id, &infected.public_id])
        .await;
    assert!(refused_batch.iter().all(|result| matches!(
        result,
        Err(bilibi_media::Error::Database(
            bilibi_database::Error::Forbidden
        ))
    )));
    client
        .execute(
            "UPDATE walkthrough_tickets SET denied=array_remove(denied,'inspect') WHERE tenant_id=1 AND id='1'",
            &[],
        )
        .await?;
    assert_eq!(
        media
            .inspect_readable_attachment(client, &manager, &clean.public_id)
            .await
            .map_err(internal)?
            .scan_state,
        ScanState::Clean
    );
    let batch = media
        .inspect_readable_attachments(
            client,
            &manager,
            &[
                &clean.public_id,
                &infected.public_id,
                &foreign.public_id,
                "NOT-A-REAL-PUBLIC-ID",
                "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            ],
        )
        .await;
    assert_eq!(batch.len(), 5);
    assert!(matches!(&batch[0], Ok(file) if file.public_id == clean.public_id));
    assert!(matches!(&batch[1], Err(bilibi_media::Error::Quarantined)));
    assert!(matches!(&batch[2], Err(bilibi_media::Error::NotFound)));
    assert!(matches!(&batch[3], Err(bilibi_media::Error::NotFound)));
    assert!(matches!(&batch[4], Err(bilibi_media::Error::NotFound)));
    let foreign_batch = media
        .inspect_readable_attachments(client, &other, &[&clean.public_id, &foreign.public_id])
        .await;
    assert!(matches!(
        foreign_batch.as_slice(),
        [Err(bilibi_media::Error::NotFound), _]
    ));
    println!(
        "owner-scoped inspection follows clean/infected verdicts and live owner refusal; batch inspection keeps tenant isolation and per-file answers"
    );
    show(
        "download receipt.txt",
        media
            .open_attachment(db, &manager, &clean.public_id)
            .await
            .map(|file| file.len),
    );
    show(
        "download invoice.txt",
        media
            .open_attachment(db, &manager, &infected.public_id)
            .await
            .map(|file| file.len),
    );
    show(
        "stream link for logo.png",
        media
            .stream_url(&*client, &manager, logo.id)
            .await
            .map(|url| url.split('?').next().unwrap_or_default().to_owned()),
    );
    for (label, id) in [
        ("submit invoice.txt (infected)", &infected.public_id),
        ("submit receipt.txt (clean)", &clean.public_id),
    ] {
        let mut tx = boundary
            .begin(
                client,
                manager.mutation_context("walkthrough.ticket.submit"),
            )
            .await?;
        let result = media
            .submit_attachments(&mut tx, &manager, ticket("1"), &[id.as_str()])
            .await;
        if result.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        show(label, result.map(|rows| rows[0].state));
    }
    println!("== notices for the quarantined file");
    let notices = client.query("SELECT user_id,title,coalesce(url,''),body FROM notifications WHERE type='media.quarantined' ORDER BY user_id", &[]).await?;
    for row in &notices {
        println!(
            "user {}: {} {} — {}",
            row.get::<_, i64>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3)
        );
    }
    // A file name can be personal data and a notice is never erased, so the
    // notice names the file by id and the record it is attached to (#702).
    let named = format!("File {infected_id}, attached to {TICKET} 1,");
    if notices.is_empty()
        || notices.iter().any(|row| {
            let body: String = row.get(3);
            body.contains("invoice.txt") || !body.starts_with(&named)
        })
    {
        println!("  FAIL every quarantine notice names {named} and never invoice.txt");
        return Err(bilibi_database::Error::Internal);
    }
    println!("  ok: every quarantine notice names {named} and not the file name");

    println!("== quarantine list per tenant");
    let attention = [ScanState::Infected, ScanState::Failed];
    let newest = QuarantineQuery {
        states: &attention,
        search: "",
        before: None,
        offset: 0,
        limit: 100,
    };
    show(
        "tenant 1 quarantine manager",
        media
            .quarantine(&*client, &admin, newest)
            .await
            .map(|page| {
                page.files
                    .iter()
                    .map(|file| (file.id, file.state.as_str(), file.signature.clone()))
                    .collect::<Vec<_>>()
            }),
    );
    show(
        "tenant 1 searching \"INVOICE\"",
        media
            .quarantine(
                &*client,
                &admin,
                QuarantineQuery {
                    search: "INVOICE",
                    ..newest
                },
            )
            .await
            .map(|page| (page.total, page.files.len())),
    );
    show(
        "tenant 1 uploader without the capability",
        media
            .quarantine(&*client, &manager, newest)
            .await
            .map(|page| page.total),
    );
    // Demonstration only: tenant 2's manager is given the view capability.
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,'admin.media.quarantine.view',true) ON CONFLICT DO NOTHING", &[]).await?;
    show(
        "tenant 2 with the view capability",
        media
            .quarantine(&*client, &other, newest)
            .await
            .map(|page| page.total),
    );
    show(
        "tenant 2 reading tenant 1's file",
        media
            .quarantined_file(&*client, &other, infected_id)
            .await
            .map(|file| file.id),
    );

    println!("== a stopped scanner");
    std::fs::write(&flag, b"").map_err(internal)?;
    let stalled = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("statement.txt", b"Uploaded while the scanner is down.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let stalled_id = asset_of(client, &stalled.public_id).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    println!(
        "after the first attempts: {}",
        scan_state(client, stalled_id).await?
    );
    // Skip Queue's backoff (about eight minutes) to the last scan attempt.
    hurry(client, stalled_id, Some(LAST_SCAN - 1)).await?;
    println!(
        "after the last scan attempt: {}",
        settled(client, stalled_id, 15).await?
    );
    println!("reason: {:?}", reason_of(client, stalled_id).await?);
    show(
        "download statement.txt",
        media
            .open_attachment(db, &manager, &stalled.public_id)
            .await
            .map(|file| file.len),
    );

    println!("== the scanner is back: rescan");
    std::fs::remove_file(&flag).map_err(internal)?;
    for (label, scope) in [("as the uploader", &manager), ("as the manager", &admin)] {
        let mut tx = boundary
            .begin(
                client,
                scope.mutation_context("base.media.quarantine.rescan"),
            )
            .await?;
        let result = media.rescan(&mut tx, scope, stalled_id).await;
        if result.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        show(label, result.map(|facts| facts["scan_state"].clone()));
    }
    println!("statement.txt: {}", settled(client, stalled_id, 30).await?);
    show(
        "download statement.txt",
        media
            .open_attachment(db, &manager, &stalled.public_id)
            .await
            .map(|file| file.len),
    );

    println!("== a rescan while an older scan is still running");
    // The first scan starts with stale signatures and calls the file
    // infected; the signatures update and a manager rescans before it ends.
    std::fs::write(&scanner.slow, b"").map_err(internal)?;
    std::fs::write(&scanner.stale, b"").map_err(internal)?;
    let report = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("report.txt", b"A clean report.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let report_id = asset_of(client, &report.public_id).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    std::fs::remove_file(&scanner.stale).map_err(internal)?;
    let mut tx = boundary
        .begin(
            client,
            admin.mutation_context("base.media.quarantine.rescan"),
        )
        .await?;
    let result = media.rescan(&mut tx, &admin, report_id).await;
    tx.commit().await?;
    show(
        "rescan while the first scan runs",
        result.map(|facts| facts["scan_state"].clone()),
    );
    println!("report.txt: {}", settled(client, report_id, 30).await?);
    std::fs::remove_file(&scanner.slow).map_err(internal)?;
    // Let the first scan's attempt end too.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for row in client.query("SELECT coalesce(args->>'generation','none'),state,coalesce(failure_code,'') FROM base_queue_jobs WHERE worker_id='base/media-scan' AND args->>'asset_id'=$1 ORDER BY id", &[&report_id.to_string()]).await? {
        println!("job for generation {}: {} {}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2));
    }
    let stale: i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE auditable_type='base/media/asset' AND auditable_id=$1 AND new_values->>'signature'='Stale-Signature'", &[&report_id.to_string()]).await?.get(0);
    println!("verdicts recorded from the stale scan: {stale}");

    println!("== the scanner's size limit reads the stored bytes");
    let over_limit = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("over-scan-limit.txt", &vec![b'a'; SCAN_LIMIT + 1]),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let over_limit_asset = asset_of(client, &over_limit.public_id).await?;
    assert_eq!(settled(client, over_limit_asset, 30).await?, "unscanned");
    assert_eq!(
        media
            .inspect_readable_attachment(client, &manager, &over_limit.public_id)
            .await
            .map_err(internal)?
            .scan_state,
        ScanState::Unscanned
    );
    println!(
        "  ok: inspection allows an attachment above the scanner limit under optional scanning"
    );
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for (name, bytes, declared) in [
        ("understated.txt", vec![b'a'; SCAN_LIMIT + 1], 10_i64),
        (
            "overstated.txt",
            b"Small, declared huge.\n".to_vec(),
            5 << 30,
        ),
    ] {
        // An owner placed these bytes itself and declares their size.
        let key = format!("tenants/1/walkthrough/{suffix}-{name}");
        let path = PathBuf::from(&setup.root).join(&key);
        std::fs::write(&path, &bytes).map_err(internal)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(internal)?;
        let mut tx = boundary
            .begin(client, manager.mutation_context("walkthrough.register"))
            .await?;
        let asset = media
            .register_original(
                &mut tx,
                &manager,
                Placement {
                    disk: "local",
                    key: &key,
                },
                NewAsset {
                    original_filename: Some(name.into()),
                    mime_type: Some("text/plain".into()),
                    file_size: Some(declared),
                    ..NewAsset::default()
                },
            )
            .await
            .map_err(internal)?;
        tx.commit().await?;
        println!(
            "{name}: {} bytes, declared {declared}: {} {:?}",
            bytes.len(),
            settled(client, asset.id, 30).await?,
            reason_of(client, asset.id).await?
        );
    }
    println!(
        "largest file the scanner was sent: {} bytes (it accepts {SCAN_LIMIT})",
        scanner.largest.load(Ordering::Relaxed)
    );

    println!("== a verdict that cannot be recorded");
    // Demonstration only: a trigger refusing ledger.txt's clean verdict
    // stands in for a store, audit or notice error on every scan attempt.
    client.batch_execute("CREATE OR REPLACE FUNCTION walkthrough_refuse_verdict() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.original_filename='ledger.txt' AND NEW.scan_state='clean' THEN RAISE EXCEPTION 'walkthrough: the verdict cannot be stored'; END IF; RETURN NEW; END $$; DROP TRIGGER IF EXISTS walkthrough_refuse_verdict ON base_media_assets; CREATE TRIGGER walkthrough_refuse_verdict BEFORE UPDATE OF scan_state ON base_media_assets FOR EACH ROW EXECUTE FUNCTION walkthrough_refuse_verdict()").await?;
    let ledger = media
        .upload_attachment(
            db,
            &manager,
            ticket("1"),
            upload("ledger.txt", b"A ledger whose verdict cannot be stored.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let ledger_id = asset_of(client, &ledger.public_id).await?;
    let (state, attempt, code) = attempted(client, ledger_id, 1, 15).await?;
    println!(
        "attempt {attempt}: ledger.txt {}; job {state} {code:?}",
        scan_state(client, ledger_id).await?
    );
    hurry(client, ledger_id, Some(LAST_SCAN - 1)).await?;
    let (state, attempt, code) = attempted(client, ledger_id, LAST_SCAN, 15).await?;
    println!(
        "attempt {attempt} (the last scan): ledger.txt {}; job {state} {code:?}",
        scan_state(client, ledger_id).await?
    );
    hurry(client, ledger_id, None).await?;
    let settled_state = settled(client, ledger_id, 15).await?;
    let (state, attempt, code) = attempted(client, ledger_id, LAST_SCAN + 1, 15).await?;
    println!(
        "attempt {attempt}: ledger.txt {settled_state} {:?}; job {state} {code:?}",
        reason_of(client, ledger_id).await?
    );
    client.batch_execute("DROP TRIGGER walkthrough_refuse_verdict ON base_media_assets; DROP FUNCTION walkthrough_refuse_verdict()").await?;
    show(
        "download ledger.txt",
        media
            .open_attachment(db, &manager, &ledger.public_id)
            .await
            .map(|file| file.len),
    );

    println!("== a purge that cannot be recorded");
    // Demonstration only: a trigger refusing the purge's audit row stands in
    // for an audit, queue or commit failure.
    client.batch_execute("CREATE OR REPLACE FUNCTION walkthrough_refuse_purge() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.auditable_type='base/media/asset' AND NEW.new_values->>'purge_requested'='true' AND NEW.old_values->>'purge_requested'='false' THEN RAISE EXCEPTION 'walkthrough: the purge cannot be audited'; END IF; RETURN NEW; END $$; DROP TRIGGER IF EXISTS walkthrough_refuse_purge ON base_audit_mutations; CREATE TRIGGER walkthrough_refuse_purge BEFORE INSERT ON base_audit_mutations FOR EACH ROW EXECUTE FUNCTION walkthrough_refuse_purge()").await?;
    show(
        "purge invoice.txt",
        purge(&media, &boundary, client, &admin, infected_id)
            .await
            .map(|facts| facts["purge_requested"].clone()),
    );
    client.batch_execute("DROP TRIGGER walkthrough_refuse_purge ON base_audit_mutations; DROP FUNCTION walkthrough_refuse_purge()").await?;
    println!(
        "invoice.txt bytes on disk: {}; row: {}",
        on_disk(client, &setup.root, infected_id).await?,
        scan_state(client, infected_id).await?
    );

    println!("== purge the quarantined file");
    show(
        "purge",
        purge(&media, &boundary, client, &admin, infected_id)
            .await
            .map(|facts| (facts["purge_requested"].clone(), facts["purged"].clone())),
    );
    println!(
        "invoice.txt once the purge job ran: {}; bytes on disk: {}",
        removed(client, infected_id, 15).await?,
        on_disk(client, &setup.root, infected_id).await?
    );
    for row in client.query("SELECT state,attempt FROM base_queue_jobs WHERE worker_id='base/media-purge' AND args->>'asset_id'=$1 ORDER BY id", &[&infected_id.to_string()]).await? {
        println!("purge job: {} after attempt {}", row.get::<_, String>(0), row.get::<_, i32>(1));
    }
    show(
        "purge again",
        purge(&media, &boundary, client, &admin, infected_id)
            .await
            .map(|facts| facts["purged"].clone()),
    );
    let mut tx = boundary
        .begin(
            client,
            admin.mutation_context("base.media.quarantine.rescan"),
        )
        .await?;
    show(
        "rescan the purged file",
        media.rescan(&mut tx, &admin, infected_id).await,
    );
    tx.rollback().await?;
    let mut tx = boundary
        .begin(
            client,
            admin.mutation_context("base.media.quarantine.purge"),
        )
        .await?;
    show(
        "purge a clean file",
        media.purge(&mut tx, &admin, clean_id).await,
    );
    tx.rollback().await?;

    println!("== a tenant that denies the scanner");
    // Demonstration only: what `Grants::set_system(.., Some(false))` stores.
    client.execute("INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed) VALUES(2,'media-scanner','media.file.scan',false) ON CONFLICT (tenant_id,principal,capability) DO UPDATE SET is_allowed=false", &[]).await?;
    let denied = media
        .upload_attachment(
            db,
            &other,
            ticket("9"),
            upload("other.txt", b"Tenant two's file.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let denied_id = asset_of(client, &denied.public_id).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let job: (String, Option<String>) = client
        .query_one("SELECT state,failure_code FROM base_queue_jobs WHERE worker_id='base/media-scan' AND args->>'asset_id'=$1 ORDER BY id DESC LIMIT 1", &[&denied_id.to_string()])
        .await
        .map(|row| (row.get(0), row.get(1)))?;
    println!(
        "tenant 2 file: {}; its job: {} {:?}",
        scan_state(client, denied_id).await?,
        job.0,
        job.1
    );
    client
        .execute(
            "DELETE FROM authz_system_grants WHERE tenant_id=2 AND principal='media-scanner'",
            &[],
        )
        .await?;

    system_principal(&setup, &media, &boundary, db, client).await?;
    println!("== audit evidence");
    for row in client.query("SELECT auditable_id,actor_type,coalesce(system_principal,actor_id::text),new_values->>'scan_state',coalesce(new_values->>'signature',''),coalesce(new_values->>'reason',''),CASE WHEN new_values->>'purged'='true' THEN 'bytes removed' WHEN new_values->>'purge_requested'='true' THEN 'purge requested' ELSE '' END FROM base_audit_mutations WHERE auditable_type='base/media/asset' AND new_values ? 'scanner' ORDER BY id", &[]).await? {
        println!("asset {} by {} {}: {} {} {} {}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2), row.get::<_, Option<String>>(3).unwrap_or_default(), row.get::<_, String>(4), row.get::<_, String>(5), row.get::<_, String>(6));
    }
    let leaks: i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE auditable_type='base/media/asset' AND new_values ? 'scanner' AND (new_values::text LIKE '%.txt%' OR new_values::text LIKE '%tenants/%')", &[]).await?.get(0);
    println!("verdict rows naming a filename or storage key: {leaks}");
    println!("== for the running app");
    println!("receipt={} (clean, submitted)", clean.public_id);
    println!("invoice={} (quarantined, purged)", infected.public_id);
    println!("statement={} (clean after rescan)", stalled.public_id);
    println!(
        "report={} (clean, the stale scan overtaken)",
        report.public_id
    );
    println!("ledger={} (failed: scan_error)", ledger.public_id);
    let _ = stop.send(true);
    let _ = running.await;
    Ok(())
}

/// Who stored the attachment, as its row and its asset's row record it.
async fn recorded(client: &Client, public_id: &str) -> DbResult<String> {
    let row = client
        .query_one(
            "SELECT a.uploaded_by_type,a.uploaded_by_id,a.uploaded_by_principal,s.created_by_id,s.created_by_principal FROM base_media_attachments a JOIN base_media_assets s ON s.id=a.media_asset_id WHERE a.public_id=$1",
            &[&public_id],
        )
        .await?;
    Ok(format!(
        "uploaded_by_type={} uploaded_by_id={:?} uploaded_by_principal={:?}; asset created_by_id={:?} created_by_principal={:?}",
        row.get::<_, String>(0),
        row.get::<_, Option<i64>>(1),
        row.get::<_, Option<String>>(2),
        row.get::<_, Option<i64>>(3),
        row.get::<_, Option<String>>(4)
    ))
}
/// The sealed scope a worker runs a system principal's job under.
async fn seal(
    setup: &Setup,
    client: &Client,
    tenant: i64,
    principal: Option<&str>,
) -> DbResult<Scope> {
    let system = SystemScope::rehydrate(client, tenant, principal).await?;
    setup
        .services
        .get::<Authentication>("base/tenancy.authentication")?
        .for_system(client, &system)
        .await
}

/// A module's background job stores the files it receives (issue 434): the
/// mailbox principal, sealed by `for_system`, through the same calls and checks
/// as a person's upload.
async fn system_principal(
    setup: &Setup,
    media: &Media,
    boundary: &MutationBoundary,
    db: &mut bilibi_database::Db,
    client: &mut Client,
) -> DbResult<()> {
    println!("== a declared system principal stores attachments");
    for name in ["down", "slow", "stale"] {
        let _ = std::fs::remove_file(flag(&setup.root, name));
    }
    let mailbox = seal(setup, client, 1, Some(MAILBOX)).await?;
    let importer = seal(setup, client, 1, Some(IMPORTER)).await?;
    let mailbox_two = seal(setup, client, 2, Some(MAILBOX)).await?;
    show(
        "seal an undeclared principal through for_system",
        seal(setup, client, 1, Some("walkthrough-stranger"))
            .await
            .map(|scope| scope.user_name),
    );
    show(
        "seal an anonymous system scope",
        seal(setup, client, 1, None)
            .await
            .map(|scope| scope.user_name),
    );
    // A worker that skips Authz and seals an undeclared name directly still
    // stores nothing: Media checks the declaration itself.
    let stranger = setup
        .services
        .get::<Authentication>("base/tenancy.authentication")?
        .for_principal(&*client, 1, "walkthrough-stranger")
        .await?;
    let manager = actor(setup, client, 1, 1).await?;
    let other = actor(setup, client, 2, 5).await?;
    let admin = actor(setup, client, 1, 6).await?;

    let mail = media
        .upload_attachment(
            db,
            &mailbox,
            ticket("1"),
            upload("mail-receipt.txt", b"A receipt that arrived by mail.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    println!(
        "mailbox stores mail-receipt.txt: {}",
        mail.scan_state.as_str()
    );
    println!("{}", recorded(client, &mail.public_id).await?);
    println!("returned uploader: {:?}", mail.uploaded_by);
    show(
        "manager downloads it while pending",
        media
            .open_attachment(db, &manager, &mail.public_id)
            .await
            .map(|file| file.len),
    );
    let mail_id = asset_of(client, &mail.public_id).await?;
    println!("scanner: {}", settled(client, mail_id, 30).await?);
    show(
        "manager downloads it through the ticket owner",
        media
            .open_attachment(db, &manager, &mail.public_id)
            .await
            .map(|file| (file.filename.clone(), file.len)),
    );
    show(
        "tenant 2 user asks for it",
        media
            .open_attachment(db, &other, &mail.public_id)
            .await
            .map(|file| file.len),
    );

    println!("== the principal gets no more trust than a person");
    let rows = "SELECT count(*) FROM base_media_attachments";
    let before: i64 = client.query_one(rows, &[]).await?.get(0);
    let html = b"<html><body><script>alert(1)</script></body></html>";
    for (label, scope, name, bytes) in [
        ("active content (html)", &mailbox, "mail.html", &html[..]),
        (
            "declared principal the owner does not accept",
            &importer,
            "import.txt",
            b"Imported.\n",
        ),
        (
            "undeclared principal sealed directly",
            &stranger,
            "stray.txt",
            b"Stray.\n",
        ),
        (
            "tenant 2's mailbox to tenant 1's ticket",
            &mailbox_two,
            "cross.txt",
            b"Cross tenant.\n",
        ),
    ] {
        show(
            label,
            media
                .upload_attachment(
                    db,
                    scope,
                    ticket("1"),
                    upload(name, bytes),
                    Rules::default(),
                )
                .await
                .map(|attachment| attachment.public_id),
        );
    }
    show(
        "owner rule: only PDF",
        media
            .upload_attachment(
                db,
                &mailbox,
                ticket("1"),
                upload("mail.txt", b"Plain text.\n"),
                Rules {
                    max_bytes: None,
                    allowed_mime_types: Some(vec!["application/pdf".into()]),
                },
            )
            .await
            .map(|attachment| attachment.public_id),
    );
    show(
        "a public asset (a person's only)",
        media
            .put_upload(
                db,
                &mailbox,
                "local",
                "walkthrough",
                upload("logo.png", PNG),
                None,
            )
            .await
            .map(|asset| asset.id),
    );
    let after: i64 = client.query_one(rows, &[]).await?.get(0);
    println!("attachment rows {before}→{after}");

    println!("== an infected file the principal stored");
    let mark: i64 = client
        .query_one("SELECT coalesce(max(id),0) FROM notifications", &[])
        .await?
        .get(0);
    let infected = media
        .upload_attachment(
            db,
            &mailbox,
            ticket("1"),
            upload("mail-invoice.txt", &eicar()),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    let infected_id = asset_of(client, &infected.public_id).await?;
    println!("scanner: {}", settled(client, infected_id, 30).await?);
    show(
        "manager downloads it",
        media
            .open_attachment(db, &manager, &infected.public_id)
            .await
            .map(|file| file.len),
    );
    for row in client
        .query(
            "SELECT n.user_id,u.name,n.title,coalesce(n.url,'') FROM notifications n JOIN users u ON u.id=n.user_id AND u.tenant_id=n.tenant_id WHERE n.type='media.quarantined' AND n.id>$1 ORDER BY n.user_id",
            &[&mark],
        )
        .await?
    {
        println!(
            "told user {} ({}): {} {}",
            row.get::<_, i64>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3)
        );
    }
    show(
        "quarantine list names the principal",
        media
            .quarantined_file(&*client, &admin, infected_id)
            .await
            .map(|file| (file.uploaded_by_id, file.uploaded_by_principal)),
    );

    println!("== submit and discard as the principal");
    let impersonated = Context {
        impersonator: Some(Principal::user(4)),
        ..manager.mutation_context("walkthrough.mail.submit")
    };
    for (label, context, scope, id) in [
        (
            "submit the infected file",
            mailbox.mutation_context("walkthrough.mail.submit"),
            &mailbox,
            &infected.public_id,
        ),
        (
            "submit under the importer's scope",
            importer.mutation_context("walkthrough.mail.submit"),
            &importer,
            &mail.public_id,
        ),
        (
            "submit as an impersonated user",
            impersonated,
            &manager,
            &mail.public_id,
        ),
        (
            "submit with a user's context on the mailbox scope",
            manager.mutation_context("walkthrough.mail.submit"),
            &mailbox,
            &mail.public_id,
        ),
        (
            "submit the clean file",
            mailbox.mutation_context("walkthrough.mail.submit"),
            &mailbox,
            &mail.public_id,
        ),
    ] {
        let mut tx = boundary.begin(client, context).await?;
        let result = media
            .submit_attachments(&mut tx, scope, ticket("1"), &[id.as_str()])
            .await;
        if result.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        show(
            label,
            result.map(|rows| (rows[0].state, rows[0].uploaded_by.clone())),
        );
    }
    let scratch = media
        .upload_attachment(
            db,
            &mailbox,
            ticket("1"),
            upload("mail-scratch.txt", b"A duplicate the import drops.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    for (label, scope) in [
        ("manager discards the mailbox's draft", &manager),
        ("importer principal discards it", &importer),
        ("tenant 2's mailbox discards it", &mailbox_two),
        ("mailbox discards it", &mailbox),
        ("mailbox discards it again", &mailbox),
    ] {
        show(
            label,
            media.discard_draft(db, scope, &scratch.public_id).await,
        );
    }

    println!("== cleanup treats the principal's abandoned draft like a person's");
    let abandoned = media
        .upload_attachment(
            db,
            &mailbox,
            ticket("1"),
            upload("mail-abandoned.txt", b"Never submitted.\n"),
            Rules::default(),
        )
        .await
        .map_err(internal)?;
    // Demonstration only: backdating bypasses the immutability trigger, which a
    // disposable superuser session may do and the application never does.
    client
        .batch_execute("SET session_replication_role = replica")
        .await?;
    client
        .execute(
            "UPDATE base_media_attachments SET created_at=now()-interval '3 days' WHERE public_id=$1",
            &[&abandoned.public_id],
        )
        .await?;
    client
        .batch_execute("SET session_replication_role = DEFAULT")
        .await?;
    show(
        "cleanup_drafts(tenant 1, 1 day)",
        media
            .cleanup_drafts(db, 1, Duration::from_secs(86_400))
            .await
            .map(|report| report.removed),
    );
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM base_media_attachments WHERE public_id=$1",
            &[&abandoned.public_id],
        )
        .await?
        .get(0);
    println!("abandoned draft rows left: {left}");
    for row in client.query("SELECT event,actor_type,system_principal,count(*) FROM base_audit_mutations WHERE auditable_type='base/media/attachment' AND system_principal LIKE 'walkthrough-%' GROUP BY 1,2,3 ORDER BY 1", &[]).await? {
        println!("audit: {} by {} {} x{}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2), row.get::<_, i64>(3));
    }
    println!(
        "mail_receipt={} (stored by the mailbox, clean, submitted)",
        mail.public_id
    );
    println!(
        "mail_invoice={} (stored by the mailbox, quarantined)",
        infected.public_id
    );
    Ok(())
}
