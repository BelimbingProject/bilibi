//! Live 1-slot pool slow-work proofs for Media uploads, downloads, streams and
//! deletions (#1027). Uses a real PostgreSQL 1-slot pool (`PoolLimits { size: 1, .. }`)
//! and a dedicated Tokio runtime with `max_blocking_threads(1)` so `tokio::fs`
//! storage work pauses deterministically with zero production test hooks.
use bilibi_database::Result as DbResult;
use bilibi_database_pool::{pool_with, Pool, PoolLimits};
use bilibi_media::{
    AttachmentSubject, Derivative, Error, Media, Placement, Rules, Signer, Subject, SubjectAction,
    SubjectOwner, Upload, SUBJECTS,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SLOW_SUBJECT: &str = "walkthrough.slow_ticket";

fn ensure(condition: bool, message: &str) -> DbResult<()> {
    if condition {
        Ok(())
    } else {
        eprintln!("FAIL: slow-work proof failed: {message}");
        Err(bilibi_database::Error::Invalid)
    }
}

struct WorkerRuntime(Option<tokio::runtime::Runtime>);

impl WorkerRuntime {
    fn new() -> DbResult<Self> {
        Ok(Self(Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(1)
                .enable_all()
                .build()
                .map_err(|_| bilibi_database::Error::Internal)?,
        )))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.as_ref().expect("worker runtime").handle().clone()
    }

    async fn shutdown(mut self, timeout: Duration) {
        if let Some(rt) = self.0.take() {
            let _ = tokio::task::spawn_blocking(move || rt.shutdown_timeout(timeout)).await;
        }
    }
}

impl Drop for WorkerRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

/// Holds the single blocking thread of a `max_blocking_threads(1)` runtime so
/// any `tokio::fs` storage operation on that runtime pauses deterministically
/// until `release()` is called.
struct BlockingPause {
    release: Option<mpsc::Sender<()>>,
    done: Option<mpsc::Receiver<()>>,
}

impl BlockingPause {
    fn acquire(rt: &tokio::runtime::Handle) -> Self {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        rt.spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            let _ = done_tx.send(());
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocking thread entered pause");
        Self {
            release: Some(release_tx),
            done: Some(done_rx),
        }
    }

    fn release(mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.done.take() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

impl Drop for BlockingPause {
    fn drop(&mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
    }
}

struct SlowTickets {
    allow_upload: AtomicBool,
    allow_download: AtomicBool,
    allow_discard: AtomicBool,
    upload_calls: AtomicUsize,
    download_calls: AtomicUsize,
}

impl SlowTickets {
    const fn new() -> Self {
        Self {
            allow_upload: AtomicBool::new(true),
            allow_download: AtomicBool::new(true),
            allow_discard: AtomicBool::new(true),
            upload_calls: AtomicUsize::new(0),
            download_calls: AtomicUsize::new(0),
        }
    }
}

impl SubjectOwner for SlowTickets {
    fn authorize<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            if scope.tenant() != 1 || subject_id != "1" {
                return Err(bilibi_database::Error::Forbidden);
            }
            let allowed = match action {
                SubjectAction::Upload => {
                    self.upload_calls.fetch_add(1, Ordering::SeqCst);
                    self.allow_upload.load(Ordering::SeqCst)
                }
                SubjectAction::Download => {
                    self.download_calls.fetch_add(1, Ordering::SeqCst);
                    self.allow_download.load(Ordering::SeqCst)
                }
                SubjectAction::Discard => self.allow_discard.load(Ordering::SeqCst),
                _ => false,
            };
            if allowed {
                Ok(())
            } else {
                Err(bilibi_database::Error::Forbidden)
            }
        })
    }
}

static SLOW_TICKETS: SlowTickets = SlowTickets::new();
inventory::submit! { Contribution::new(
    SUBJECTS,
    SLOW_SUBJECT,
    Provenance { module: "base/media", source: file!(), line: line!() },
    &Subject { owner: &SLOW_TICKETS }
) }

fn slow_ticket(id: &str) -> AttachmentSubject<'_> {
    AttachmentSubject {
        kind: SLOW_SUBJECT,
        id,
    }
}

fn one_slot_pool() -> DbResult<Pool> {
    // Use an IP literal so PostgreSQL connection setup never hits DNS on the
    // 1-blocking-thread worker runtime.
    let url = std::env::var("DATABASE_URL")
        .map_err(|_| bilibi_database::Error::Invalid)?
        .replace("@localhost", "@127.0.0.1")
        .replace("//localhost", "//127.0.0.1");
    pool_with(
        &url,
        PoolLimits {
            size: 1,
            wait: Duration::from_secs(2),
            independent: 2,
        },
    )
}

async fn unrelated_query(pool: &Pool) -> DbResult<()> {
    let mut unit = pool.open();
    let one: i32 = unit.get().await?.query_one("SELECT 1", &[]).await?.get(0);
    unit.release();
    ensure(one == 1, "unrelated query returned 1")
}

async fn wait_counter(counter: &AtomicUsize, target: usize, label: &str) -> DbResult<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while counter.load(Ordering::SeqCst) < target {
        ensure(Instant::now() < deadline, label)?;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

fn count_files(dir: &Path) -> usize {
    let mut found = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                Ok(_) => found += 1,
                Err(_) => {}
            }
        }
    }
    found
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub async fn run(media: Arc<Media>, actor: Scope, root: &str, png: &[u8]) -> DbResult<()> {
    println!("== slow-work proofs on a 1-slot pool (#1027)");
    let pool = one_slot_pool()?;
    // Warm the single pooled connection before pausing the worker's blocking thread.
    unrelated_query(&pool).await?;

    let worker = WorkerRuntime::new()?;
    let handle = worker.handle();

    // 1. put_upload releases the 1-slot pool while paused in storage::write.
    {
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let bytes = png.to_vec();
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w
                .put_upload(
                    &mut db,
                    &actor_w,
                    "local",
                    "slow-proof",
                    Upload {
                        filename: "upload-proof.png".into(),
                        bytes,
                    },
                    None,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        unrelated_query(&pool).await?;
        ensure(!task.is_finished(), "put_upload paused in storage write")?;
        pause.release();
        let uploaded = task
            .await
            .map_err(|_| bilibi_database::Error::Internal)?
            .map_err(|_| bilibi_database::Error::Internal)?;
        println!(
            "  ok: put_upload released 1-slot pool during storage write (asset {})",
            uploaded.id
        );

        // 2. put_derivative_bytes releases the 1-slot pool AND concurrent parent
        //    deletion refuses registration and cleans up orphaned derivative bytes.
        let deriv_key = format!("tenants/1/slow-proof/deriv-{}.png", uploaded.id);
        let deriv_path = Path::new(root).join(&deriv_key);
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let key_w = deriv_key.clone();
        let bytes = png.to_vec();
        let parent_id = uploaded.id;
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w
                .put_derivative_bytes(
                    &mut db,
                    &actor_w,
                    Derivative {
                        parent_id,
                        kind: "thumbnail",
                    },
                    Placement {
                        disk: "local",
                        key: &key_w,
                    },
                    bytes,
                    None,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        unrelated_query(&pool).await?;
        // Delete the parent on the 1-slot pool while derivative write is paused.
        let mut del_db = pool.open();
        media
            .delete_asset(&mut del_db, &actor, parent_id)
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        del_db.release();
        ensure(
            !task.is_finished(),
            "put_derivative_bytes passed preflight and paused in storage write",
        )?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(result, Err(Error::NotFound)),
            "put_derivative_bytes refused deleted parent",
        )?;
        ensure(
            !deriv_path.exists(),
            "orphaned derivative bytes deleted after registration refusal",
        )?;
        println!(
            "  ok: put_derivative_bytes released 1-slot pool, refused concurrently deleted parent, and cleaned up bytes"
        );
    }

    // 3. upload_attachment releases the 1-slot pool AND concurrent owner Upload
    //    revocation before registration refuses and deletes orphaned bytes.
    {
        SLOW_TICKETS.allow_upload.store(true, Ordering::SeqCst);
        SLOW_TICKETS.upload_calls.store(0, Ordering::SeqCst);
        let attachments_dir = Path::new(root).join("tenants/1/attachments");
        let files_before = count_files(&attachments_dir);
        let rows_before: i64 = {
            let mut db = pool.open();
            let count = db
                .get()
                .await?
                .query_one("SELECT count(*) FROM base_media_attachments", &[])
                .await?
                .get(0);
            db.release();
            count
        };
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w
                .upload_attachment(
                    &mut db,
                    &actor_w,
                    slow_ticket("1"),
                    Upload {
                        filename: "revoked-upload.txt".into(),
                        bytes: b"Revoked before registration.\n".to_vec(),
                    },
                    Rules::default(),
                )
                .await
        });
        wait_counter(
            &SLOW_TICKETS.upload_calls,
            1,
            "upload_attachment preflight owner check",
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(120)).await;
        unrelated_query(&pool).await?;
        SLOW_TICKETS.allow_upload.store(false, Ordering::SeqCst);
        ensure(
            !task.is_finished(),
            "upload_attachment paused in storage write",
        )?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(
                result,
                Err(Error::Database(bilibi_database::Error::Forbidden))
            ),
            "upload_attachment refused after live owner revocation",
        )?;
        ensure(
            SLOW_TICKETS.upload_calls.load(Ordering::SeqCst) == 2,
            "upload_attachment rechecked owner inside registering tx",
        )?;
        let rows_after: i64 = {
            let mut db = pool.open();
            let count = db
                .get()
                .await?
                .query_one("SELECT count(*) FROM base_media_attachments", &[])
                .await?
                .get(0);
            db.release();
            count
        };
        ensure(
            rows_after == rows_before,
            "revoked upload left zero attachment rows",
        )?;
        ensure(
            count_files(&attachments_dir) == files_before,
            "revoked upload deleted orphaned attachment bytes",
        )?;
        SLOW_TICKETS.allow_upload.store(true, Ordering::SeqCst);
        println!(
            "  ok: upload_attachment released 1-slot pool, rechecked owner live on registration, and cleaned up bytes"
        );
    }

    // 4 & 5. open_signed_asset releases the 1-slot pool during storage::open,
    //    refuses concurrent quarantine AND token expiry without leaking stream slots.
    {
        let mut db = pool.open();
        let clean_asset = media
            .put_upload(
                &mut db,
                &actor,
                "local",
                "slow-proof",
                Upload {
                    filename: "stream-clean.png".into(),
                    bytes: png.to_vec(),
                },
                None,
            )
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        let race_asset = media
            .put_upload(
                &mut db,
                &actor,
                "local",
                "slow-proof",
                Upload {
                    filename: "stream-race.png".into(),
                    bytes: png.to_vec(),
                },
                None,
            )
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        let clean_link = media
            .stream_url(&**db.get().await?, &actor, clean_asset.id)
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        let race_link = media
            .stream_url(&**db.get().await?, &actor, race_asset.id)
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        db.release();
        let clean_token = clean_link.split("token=").nth(1).unwrap_or("").to_string();
        let race_token = race_link.split("token=").nth(1).unwrap_or("").to_string();

        // 4a. Concurrent quarantine during open_signed_asset.
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let tok_w = race_token.clone();
        let race_id = race_asset.id;
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w.open_signed_asset(&mut db, race_id, &tok_w).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        {
            let mut qdb = pool.open();
            qdb.get()
                .await?
                .execute(
                    "UPDATE base_media_assets SET scan_state='infected' WHERE id=$1",
                    &[&race_id],
                )
                .await?;
            qdb.release();
        }
        ensure(
            !task.is_finished(),
            "open_signed_asset paused in storage::open",
        )?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(result, Err(Error::Quarantined)),
            "open_signed_asset refused concurrently quarantined asset",
        )?;

        // 4b. Concurrent token expiry during open_signed_asset.
        let signer = Signer::from_hex(std::env::var("BILIBI_MEDIA_SIGNING_KEY").ok().as_deref());
        let exp = now_unix() + 1;
        let short_token = signer
            .sign(clean_asset.id, 1, exp)
            .map_err(|_| bilibi_database::Error::Internal)?;
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let tok_w = short_token.clone();
        let clean_id = clean_asset.id;
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w.open_signed_asset(&mut db, clean_id, &tok_w).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        while now_unix() <= exp {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ensure(
            !task.is_finished(),
            "open_signed_asset still paused across token expiry",
        )?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(result, Err(Error::ExpiredToken)),
            "open_signed_asset refused token that expired during storage open",
        )?;

        // Verify all 64 stream permits are still available (none leaked).
        let mut open = Vec::new();
        let mut sdb = pool.open();
        for _ in 0..64 {
            open.push(
                media
                    .open_signed_asset(&mut sdb, clean_asset.id, &clean_token)
                    .await
                    .map_err(|_| bilibi_database::Error::Internal)?,
            );
        }
        let extra = media
            .open_signed_asset(&mut sdb, clean_asset.id, &clean_token)
            .await;
        sdb.release();
        ensure(
            matches!(extra, Err(Error::Busy)),
            "65th stream still Busy after failed opens",
        )?;
        drop(open);
        println!(
            "  ok: open_signed_asset released 1-slot pool, refused concurrent quarantine & token expiry, and leaked zero stream permits"
        );

        // 6. read_signed_asset releases the 1-slot pool while waiting for a load
        //    permit (4 active + 5th waiting) AND refuses concurrent quarantine.
        let pause = BlockingPause::acquire(&handle);
        let mut active = Vec::new();
        for _ in 0..4 {
            let pool_w = pool.clone();
            let media_w = media.clone();
            let tok_w = clean_token.clone();
            active.push(handle.spawn(async move {
                let mut db = pool_w.open();
                media_w.read_signed_asset(&mut db, clean_id, &tok_w).await
            }));
        }
        // Give the 4 worker tasks time to pass Phase 1 and acquire all 4 load permits.
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Spawn a 5th buffered download on the unblocked main runtime: it passes
        // Phase 1 on the 1-slot pool, releases the checkout, and waits on loads.acquire().
        let pool_m = pool.clone();
        let media_m = media.clone();
        let tok_m = clean_token.clone();
        let waiter = tokio::spawn(async move {
            let mut db = pool_m.open();
            media_m.read_signed_asset(&mut db, clean_id, &tok_m).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        ensure(
            !waiter.is_finished(),
            "5th read_signed_asset waiting on load permit",
        )?;
        unrelated_query(&pool).await?;
        pause.release();
        for task in active {
            let file = task
                .await
                .map_err(|_| bilibi_database::Error::Internal)?
                .map_err(|_| bilibi_database::Error::Internal)?;
            ensure(file.bytes == png, "active read_signed_asset returned png")?;
        }
        let waited = waiter
            .await
            .map_err(|_| bilibi_database::Error::Internal)?
            .map_err(|_| bilibi_database::Error::Internal)?;
        ensure(waited.bytes == png, "5th read_signed_asset returned png")?;

        // Concurrent quarantine during read_signed_asset returns no stale bytes.
        let mut rdb = pool.open();
        let read_race = media
            .put_upload(
                &mut rdb,
                &actor,
                "local",
                "slow-proof",
                Upload {
                    filename: "read-race.png".into(),
                    bytes: png.to_vec(),
                },
                None,
            )
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        let read_link = media
            .stream_url(&**rdb.get().await?, &actor, read_race.id)
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        rdb.release();
        let read_tok = read_link.split("token=").nth(1).unwrap_or("").to_string();
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let tok_w = read_tok.clone();
        let read_race_id = read_race.id;
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w
                .read_signed_asset(&mut db, read_race_id, &tok_w)
                .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        {
            let mut qdb = pool.open();
            qdb.get()
                .await?
                .execute(
                    "UPDATE base_media_assets SET scan_state='infected' WHERE id=$1",
                    &[&read_race_id],
                )
                .await?;
            qdb.release();
        }
        ensure(
            !task.is_finished(),
            "read_signed_asset paused in storage read",
        )?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(result, Err(Error::Quarantined)),
            "read_signed_asset refused concurrently quarantined asset",
        )?;
        println!(
            "  ok: read_signed_asset released 1-slot pool while waiting for a load permit and refused concurrent quarantine"
        );
    }

    // 7. open_attachment and download_attachment release the 1-slot pool AND
    //    concurrent owner Download revocation returns Forbidden, audits refusal
    //    (zero downloaded rows), and leaks no bytes/stream.
    let draft = {
        let mut db = pool.open();
        let att = media
            .upload_attachment(
                &mut db,
                &actor,
                slow_ticket("1"),
                Upload {
                    filename: "slow-att.txt".into(),
                    bytes: b"Private slow-work attachment.\n".to_vec(),
                },
                Rules::default(),
            )
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        db.release();
        att
    };
    for (label, buffered) in [("open_attachment", false), ("download_attachment", true)] {
        SLOW_TICKETS.allow_download.store(true, Ordering::SeqCst);
        SLOW_TICKETS.download_calls.store(0, Ordering::SeqCst);
        let mark: i64 = {
            let mut db = pool.open();
            let id = db
                .get()
                .await?
                .query_one("SELECT coalesce(max(id),0) FROM base_audit_actions", &[])
                .await?
                .get(0);
            db.release();
            id
        };
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let pub_id = draft.public_id.clone();
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            if buffered {
                media_w
                    .download_attachment(&mut db, &actor_w, &pub_id)
                    .await
                    .map(|_| ())
            } else {
                media_w
                    .open_attachment(&mut db, &actor_w, &pub_id)
                    .await
                    .map(|_| ())
            }
        });
        wait_counter(
            &SLOW_TICKETS.download_calls,
            1,
            "attachment preflight Download check",
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        SLOW_TICKETS.allow_download.store(false, Ordering::SeqCst);
        ensure(!task.is_finished(), "attachment open/read paused on disk")?;
        pause.release();
        let result = task.await.map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            matches!(
                result,
                Err(Error::Database(bilibi_database::Error::Forbidden))
            ),
            "attachment open/read refused after live Download revocation",
        )?;
        ensure(
            SLOW_TICKETS.download_calls.load(Ordering::SeqCst) == 2,
            "attachment open/read rechecked owner before delivery",
        )?;
        let (delivered, refused): (i64, i64) = {
            let mut db = pool.open();
            let row = db
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FILTER (WHERE event='media.attachment.downloaded'), \
                     count(*) FILTER (WHERE event='media.attachment.download_refused') \
                     FROM base_audit_actions WHERE tenant_id=1 AND id>$1",
                    &[&mark],
                )
                .await?;
            db.release();
            (row.get(0), row.get(1))
        };
        ensure(
            delivered == 0 && refused == 1,
            "revoked attachment recorded 1 refusal and 0 deliveries",
        )?;
        SLOW_TICKETS.allow_download.store(true, Ordering::SeqCst);
        println!(
            "  ok: {label} released 1-slot pool, refused revoked Download live, and audited refusal only"
        );
    }

    // 8. delete_asset and discard_draft release the 1-slot pool during storage::delete.
    {
        let mut db = pool.open();
        let disposable = media
            .put_upload(
                &mut db,
                &actor,
                "local",
                "slow-proof",
                Upload {
                    filename: "delete-proof.txt".into(),
                    bytes: b"To delete off-connection.\n".to_vec(),
                },
                None,
            )
            .await
            .map_err(|_| bilibi_database::Error::Internal)?;
        let disp_key: String = db
            .get()
            .await?
            .query_one(
                "SELECT storage_key FROM base_media_assets WHERE id=$1",
                &[&disposable.id],
            )
            .await?
            .get(0);
        db.release();
        let disp_path = Path::new(root).join(&disp_key);
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let disp_id = disposable.id;
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w.delete_asset(&mut db, &actor_w, disp_id).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        ensure(
            !task.is_finished(),
            "delete_asset paused in storage::delete",
        )?;
        pause.release();
        task.await
            .map_err(|_| bilibi_database::Error::Internal)?
            .map_err(|_| bilibi_database::Error::Internal)?;
        ensure(!disp_path.exists(), "delete_asset removed bytes on resume")?;

        let draft_key: String = {
            let mut db = pool.open();
            let key = db
                .get()
                .await?
                .query_one(
                    "SELECT s.storage_key FROM base_media_attachments a JOIN base_media_assets s ON s.id=a.media_asset_id WHERE a.public_id=$1",
                    &[&draft.public_id],
                )
                .await?
                .get(0);
            db.release();
            key
        };
        let draft_path = Path::new(root).join(&draft_key);
        let pause = BlockingPause::acquire(&handle);
        let pool_w = pool.clone();
        let media_w = media.clone();
        let actor_w = actor.clone();
        let pub_id = draft.public_id.clone();
        let task = handle.spawn(async move {
            let mut db = pool_w.open();
            media_w.discard_draft(&mut db, &actor_w, &pub_id).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        unrelated_query(&pool).await?;
        ensure(
            !task.is_finished(),
            "discard_draft paused in storage::delete",
        )?;
        pause.release();
        task.await
            .map_err(|_| bilibi_database::Error::Internal)?
            .map_err(|_| bilibi_database::Error::Internal)?;
        ensure(
            !draft_path.exists(),
            "discard_draft removed bytes on resume",
        )?;
        println!(
            "  ok: delete_asset and discard_draft released 1-slot pool during storage::delete"
        );
    }

    worker.shutdown(Duration::from_secs(5)).await;
    Ok(())
}
