//! Live 1-slot pool slow-work proofs for Artifacts storage I/O and owner locking
//! (#1027). Uses a real PostgreSQL 18 1-slot pool (`PoolLimits { size: 1, .. }`)
//! and a dedicated Tokio runtime with `max_blocking_threads(1)` so blocking
//! filesystem work pauses deterministically with zero production test hooks.
use bilibi_artifacts::{Artifacts, Error, Operation, Owner, Reference};
use bilibi_database::MutationTransaction;
use bilibi_database_pool::{pool_with, Pool, PoolLimits};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofFuture, Scope};
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ensure(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(format!("slow-work proof failed: {message}").into())
    }
}

struct WorkerRuntime(Option<tokio::runtime::Runtime>);

impl WorkerRuntime {
    fn new() -> Result<Self> {
        Ok(Self(Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(1)
                .enable_all()
                .build()?,
        )))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.as_ref().expect("worker runtime").handle().clone()
    }

    fn shutdown_timeout(mut self, timeout: Duration) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(timeout);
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
/// any `spawn_blocking` storage operation on that runtime pauses deterministically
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

/// Owner whose authorization depends on a mutable `walkthrough_artifact_tickets`
/// row and locks it `FOR SHARE` in `lock_for` before `base_artifacts` locks.
struct LockedTickets {
    create_authz: AtomicUsize,
    read_authz: AtomicUsize,
    purge_authz: AtomicUsize,
    lock_for_calls: AtomicUsize,
    /// When set, the next `lock_for(Create)` after reservation arms this pause
    /// on the worker runtime so `stage_write` pauses right after `reserve` commits.
    pause_after_reserve: Mutex<Option<tokio::runtime::Handle>>,
    held_pause: Mutex<Option<BlockingPause>>,
    arm_pause_on_reserve: AtomicBool,
}

impl LockedTickets {
    fn new() -> Self {
        Self {
            create_authz: AtomicUsize::new(0),
            read_authz: AtomicUsize::new(0),
            purge_authz: AtomicUsize::new(0),
            lock_for_calls: AtomicUsize::new(0),
            pause_after_reserve: Mutex::new(None),
            held_pause: Mutex::new(None),
            arm_pause_on_reserve: AtomicBool::new(false),
        }
    }

    fn arm_pause_after_reserve(&self, handle: tokio::runtime::Handle) {
        *self.pause_after_reserve.lock().expect("lock") = Some(handle);
        self.arm_pause_on_reserve.store(true, Ordering::SeqCst);
    }

    fn take_pause(&self) -> Option<BlockingPause> {
        self.held_pause.lock().expect("lock").take()
    }
}

impl Owner for LockedTickets {
    fn owner_id(&self) -> &'static str {
        "walkthrough.slow_work"
    }

    fn lock_for<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
        scope: &'a Scope,
        company: OrganisationId,
        operation: Operation,
        references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            self.lock_for_calls.fetch_add(1, Ordering::SeqCst);
            let mut subjects: Vec<String> = references.iter().map(|r| r.subject.clone()).collect();
            subjects.sort_unstable();
            subjects.dedup();
            if !subjects.is_empty() {
                tx.sql()
                    .query(
                        "SELECT 1 FROM walkthrough_artifact_tickets WHERE subject=ANY($1) AND tenant_id=$2 AND company_id=$3 ORDER BY subject FOR SHARE",
                        &[&subjects, &scope.tenant(), &company.get()],
                    )
                    .await?;
            }
            if operation == Operation::Create
                && self.arm_pause_on_reserve.swap(false, Ordering::SeqCst)
            {
                if let Some(handle) = self.pause_after_reserve.lock().expect("lock").take() {
                    let pause = BlockingPause::acquire(&handle);
                    *self.held_pause.lock().expect("lock") = Some(pause);
                }
            }
            Ok(())
        })
    }

    fn authorize<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        operation: Operation,
        reference: Option<&'a Reference>,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            if operation == Operation::Create {
                self.create_authz.fetch_add(1, Ordering::SeqCst);
            }
            if operation == Operation::Read {
                self.read_authz.fetch_add(1, Ordering::SeqCst);
            }
            if operation == Operation::Purge {
                self.purge_authz.fetch_add(1, Ordering::SeqCst);
            }
            let subject = reference.map(|r| r.subject.as_str()).unwrap_or("slow-1");
            let row = client
                .query_opt(
                    "SELECT 1 FROM walkthrough_artifact_tickets WHERE subject=$1 AND tenant_id=$2 AND company_id=$3 AND open AND account_id=$4",
                    &[&subject, &scope.tenant(), &company.get(), &scope.user()],
                )
                .await?;
            row.ok_or(bilibi_database::Error::Forbidden)?;
            Ok(())
        })
    }
}

fn reference(subject: &str) -> Reference {
    Reference {
        subject: subject.into(),
        kind: "proof".into(),
    }
}

async fn probe_one_slot_pool(pool: &Pool, label: &str) -> Result<()> {
    let mut probe = pool.open();
    let one: i32 = probe
        .get()
        .await
        .map_err(|e| format!("{label}: 1-slot pool was blocked during slow storage I/O: {e}"))?
        .query_one("SELECT 1", &[])
        .await?
        .get(0);
    probe.release();
    ensure(one == 1, label)
}

async fn wait_some<T, F, Fut>(label: &str, mut predicate: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>>>,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(value) = predicate().await? {
            return Ok(value);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Err(format!("timed out waiting for {label}").into())
}

async fn wait_until<F, Fut>(label: &str, mut predicate: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    wait_some(label, || {
        let fut = predicate();
        async move { Ok(fut.await?.then_some(())) }
    })
    .await
}

fn has_staging_files_for(root: &str, id: &str) -> Result<bool> {
    let prefix = format!(".staging-{id}-");
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn run(
    database_url: &str,
    store: Arc<Artifacts>,
    actor: Scope,
    company: OrganisationId,
    root: &str,
) -> Result<()> {
    println!("== slow-work proofs on 1-slot pool");
    // Normalize localhost -> 127.0.0.1 so tokio-postgres never invokes blocking
    // DNS lookup on the 1-blocking-thread worker runtime.
    let url = database_url.replace("@localhost:", "@127.0.0.1:");
    let pool = pool_with(
        &url,
        PoolLimits {
            size: 1,
            wait: Duration::from_secs(2),
            independent: 2,
        },
    )?;
    // Warm the single pooled connection and seed our mutable ticket rows.
    {
        let mut setup = pool.open();
        setup
            .get()
            .await?
            .batch_execute(
                "INSERT INTO walkthrough_artifact_tickets(subject,tenant_id,company_id,account_id,open) \
                 VALUES ('slow-1',1,1,1,true),('slow-2',1,1,1,true),('slow-3',1,1,1,true),('slow-4',1,1,1,true) \
                 ON CONFLICT(subject) DO UPDATE SET open=true;",
            )
            .await?;
        setup.release();
    }

    let worker_rt = WorkerRuntime::new()?;
    let worker_handle = worker_rt.handle();
    let owner = Arc::new(LockedTickets::new());

    // 1. put() releases the 1-slot pool during prepare_and_hash.
    let doc_id = {
        owner.create_authz.store(0, Ordering::SeqCst);
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, actor_c, owner_c, pool_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .put(
                    &mut db,
                    reference("slow-1"),
                    b"off-connection write",
                    "text/plain",
                )
                .await
        });
        wait_until("put to enter prepare_and_hash and release slot", || async {
            Ok(owner.create_authz.load(Ordering::SeqCst) >= 1 && pool.status().available == 1)
        })
        .await?;
        probe_one_slot_pool(&pool, "unrelated query during put prepare_and_hash").await?;
        pause.release();
        let meta = task.await??;
        println!(
            "1. put off-connection prepare_and_hash + publish: ok {}",
            meta.id
        );
        meta.id
    };

    // 2. Paused writer in stage_write releases the 1-slot pool AND can NEVER recreate a purged path.
    {
        // Age only this reservation at insert time (without mutating the
        // immutable ledger) so real recover() sees it as stale while paused.
        {
            let mut setup = pool.open();
            setup
                .get()
                .await?
                .batch_execute(
                    "CREATE FUNCTION walkthrough_slow_age() RETURNS trigger LANGUAGE plpgsql AS $$ \
                     BEGIN NEW.created_at=clock_timestamp()-interval '2 hours'; RETURN NEW; END $$; \
                     CREATE TRIGGER walkthrough_slow_age BEFORE INSERT ON base_artifacts \
                     FOR EACH ROW EXECUTE FUNCTION walkthrough_slow_age();",
                )
                .await?;
            setup.release();
        }
        owner.arm_pause_after_reserve(worker_handle.clone());
        let (store_c, actor_c, owner_c, pool_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .put(
                    &mut db,
                    reference("slow-2"),
                    b"do not recreate after purge",
                    "text/plain",
                )
                .await
        });
        let reserved_id: String =
            wait_some("reservation row to commit and slot to release", || async {
                if pool.status().available == 0 {
                    return Ok(None);
                }
                let mut check = pool.open();
                let row = check
                    .get()
                    .await?
                    .query_opt(
                        "SELECT public_id FROM base_artifacts WHERE owner_id='walkthrough.slow_work' AND subject='slow-2' AND ready_at IS NULL AND deleted_at IS NULL",
                        &[],
                    )
                    .await?;
                check.release();
                Ok(row.map(|row| row.get(0)))
            })
            .await?;
        {
            let mut drop_trig = pool.open();
            drop_trig
                .get()
                .await?
                .batch_execute(
                    "DROP TRIGGER walkthrough_slow_age ON base_artifacts; DROP FUNCTION walkthrough_slow_age();",
                )
                .await?;
            drop_trig.release();
        }
        probe_one_slot_pool(&pool, "unrelated query during put stage_write").await?;

        // Run real recover() to completion on the SAME 1-slot pool.
        {
            let mut rec_db = pool.open();
            let report = store
                .for_owner(&actor, company, owner.as_ref())
                .recover(&mut rec_db, 100)
                .await?;
            rec_db.release();
            ensure(
                report.purged.contains(&reserved_id),
                &format!("recover purged the paused reservation: got {report:?}"),
            )?;
        }
        // Release stage_write: writer must refuse publication and NEVER recreate `<root>/<id>`.
        owner
            .take_pause()
            .ok_or("expected pause held after reserve")?
            .release();
        let outcome = task.await?;
        ensure(
            matches!(outcome, Err(Error::NotFound)),
            "paused writer after purge must refuse with NotFound",
        )?;
        ensure(
            !Path::new(root).join(&reserved_id).exists(),
            "paused writer must never recreate a purged path",
        )?;
        ensure(
            !has_staging_files_for(root, &reserved_id)?,
            "refused writer must remove its staging file",
        )?;
        println!(
            "2. paused writer vs concurrent recover purge: refused NotFound, bytes_present=false, no staging leftovers"
        );
    }

    // 3. Paused read() releases the 1-slot pool AND concurrent revocation returns NO stale bytes.
    {
        owner.read_authz.store(0, Ordering::SeqCst);
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, actor_c, owner_c, pool_c, id_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
            doc_id.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .read(&mut db, &id_c)
                .await
        });
        wait_until("read to finish phase-1 check and release slot", || async {
            Ok(owner.read_authz.load(Ordering::SeqCst) >= 1 && pool.status().available == 1)
        })
        .await?;
        probe_one_slot_pool(&pool, "unrelated query during read disk/digest").await?;
        // Revoke permission while bytes are paused on disk!
        {
            let mut rev = pool.open();
            rev.get()
                .await?
                .execute(
                    "UPDATE walkthrough_artifact_tickets SET open=false WHERE subject='slow-1'",
                    &[],
                )
                .await?;
            rev.release();
        }
        pause.release();
        let outcome = task.await?;
        ensure(
            matches!(
                outcome,
                Err(Error::Database(bilibi_database::Error::Forbidden))
            ),
            "read revoked during disk I/O must return Forbidden with no stale bytes",
        )?;
        let reads: i64 = {
            let mut check = pool.open();
            let count: i64 = check
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM base_audit_actions WHERE event='artifacts.read' AND payload->>'artifact_id'=$1",
                    &[&doc_id],
                )
                .await?
                .get(0);
            check
                .get()
                .await?
                .execute(
                    "UPDATE walkthrough_artifact_tickets SET open=true WHERE subject='slow-1'",
                    &[],
                )
                .await?;
            check.release();
            count
        };
        ensure(
            reads == 0,
            "refused read must commit zero artifacts.read audit rows",
        )?;
        println!("3. paused read + concurrent revocation: refused Forbidden, 0 read audits");
    }

    // 4. Owner::lock_for serializes mutable owner state changes BEFORE artifact row lock on publish.
    {
        owner.arm_pause_after_reserve(worker_handle.clone());
        let (store_c, actor_c, owner_c, pool_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .put(
                    &mut db,
                    reference("slow-3"),
                    b"owner state race",
                    "text/plain",
                )
                .await
        });
        let racing_id: String =
            wait_some("slow-3 reservation to commit and release slot", || async {
                if pool.status().available == 0 {
                    return Ok(None);
                }
                let mut check = pool.open();
                let row = check
                    .get()
                    .await?
                    .query_opt(
                        "SELECT public_id FROM base_artifacts WHERE owner_id='walkthrough.slow_work' AND subject='slow-3' AND ready_at IS NULL",
                        &[],
                    )
                    .await?;
                check.release();
                Ok(row.map(|row| row.get(0)))
            })
            .await?;
        // Hold FOR UPDATE on the mutable owner row on an independent connection
        // while the writer enters publish -> Owner::lock_for blocks BEFORE locking base_artifacts!
        let mut blocker = bilibi_walkthrough_fixture::checking().await?;
        let tx = blocker.transaction().await?;
        tx.query_one(
            "SELECT 1 FROM walkthrough_artifact_tickets WHERE subject='slow-3' FOR UPDATE",
            &[],
        )
        .await?;
        let locks_before = owner.lock_for_calls.load(Ordering::SeqCst);
        owner
            .take_pause()
            .ok_or("expected pause held for slow-3")?
            .release();
        wait_until("publish tx to enter lock_for", || async {
            Ok(owner.lock_for_calls.load(Ordering::SeqCst) > locks_before)
        })
        .await?;
        // While publish is blocked on walkthrough_artifact_tickets FOR SHARE, verify base_artifacts is NOT locked!
        let artifact_unlocked = tx
            .query_opt(
                "SELECT 1 FROM base_artifacts WHERE public_id=$1 FOR UPDATE NOWAIT",
                &[&racing_id],
            )
            .await?
            .is_some();
        ensure(
            artifact_unlocked,
            "Owner::lock_for must lock owner records before base_artifacts rows",
        )?;
        // Flip owner state to closed and commit -> publish must refuse!
        tx.execute(
            "UPDATE walkthrough_artifact_tickets SET open=false WHERE subject='slow-3'",
            &[],
        )
        .await?;
        tx.commit().await?;
        let outcome = task.await?;
        ensure(
            matches!(
                outcome,
                Err(Error::Database(bilibi_database::Error::Forbidden))
            ),
            "publish after owner state flipped under lock_for must refuse with Forbidden",
        )?;
        ensure(
            !Path::new(root).join(&racing_id).exists(),
            "refused publish must never link bytes at final path",
        )?;
        println!("4. Owner::lock_for publish serialization (owner lock before artifact lock): ok");
    }

    // 5. delete() releases the 1-slot pool during storage::delete + sync.
    {
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, actor_c, owner_c, pool_c, id_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
            doc_id.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .delete(&mut db, &id_c)
                .await
        });
        wait_until("delete tombstone to commit and release slot", || async {
            if pool.status().available == 0 {
                return Ok(false);
            }
            let mut check = pool.open();
            let deleted: bool = check
                .get()
                .await?
                .query_one(
                    "SELECT deleted_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
                    &[&doc_id],
                )
                .await?
                .get(0);
            check.release();
            Ok(deleted)
        })
        .await?;
        probe_one_slot_pool(&pool, "unrelated query during delete unlink/sync").await?;
        pause.release();
        task.await??;
        ensure(
            !Path::new(root).join(&doc_id).exists(),
            "delete removed bytes",
        )?;
        println!("5. delete off-connection unlink + sync: ok");
    }

    // 6. sweep_expired() releases the 1-slot pool during storage::delete + sync.
    {
        let swept = {
            let mut db = pool.open();
            let meta = store
                .for_owner(&actor, company, owner.as_ref())
                .put(&mut db, reference("slow-4"), b"sweep me", "text/plain")
                .await?;
            db.get()
                .await?
                .execute(
                    "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond' WHERE public_id=$1",
                    &[&meta.id],
                )
                .await?;
            db.release();
            meta.id
        };
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, owner_c, pool_c) = (Arc::clone(&store), Arc::clone(&owner), pool.clone());
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c.sweep_expired(&mut db, owner_c.as_ref()).await
        });
        wait_until("sweep tombstone to commit and release slot", || async {
            if pool.status().available == 0 {
                return Ok(false);
            }
            let mut check = pool.open();
            let deleted: bool = check
                .get()
                .await?
                .query_one(
                    "SELECT deleted_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
                    &[&swept],
                )
                .await?
                .get(0);
            check.release();
            Ok(deleted)
        })
        .await?;
        probe_one_slot_pool(&pool, "unrelated query during sweep_expired unlink/sync").await?;
        pause.release();
        let report = task.await??;
        ensure(
            report.purged.contains(&swept),
            "sweep_expired purged expired document",
        )?;
        ensure(
            !Path::new(root).join(&swept).exists(),
            "sweep removed bytes",
        )?;
        println!("6. sweep_expired off-connection unlink + sync: ok");
    }

    // 7. resolve_purge() releases the 1-slot pool during storage::absent.
    {
        let held_id = {
            let mut db = pool.open();
            let meta = store
                .for_owner(&actor, company, owner.as_ref())
                .put(&mut db, reference("slow-4"), b"resolve me", "text/plain")
                .await?;
            db.get()
                .await?
                .execute(
                    "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond', purge_attempts=3, purge_held_at=clock_timestamp(), purge_last_error='storage' WHERE public_id=$1",
                    &[&meta.id],
                )
                .await?;
            db.release();
            std::fs::remove_file(Path::new(root).join(&meta.id))?;
            meta.id
        };
        owner.purge_authz.store(0, Ordering::SeqCst);
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, actor_c, owner_c, pool_c, id_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
            held_id.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .resolve_purge(&mut db, &id_c)
                .await
        });
        wait_until(
            "resolve_purge to finish phase-1 check and release slot",
            || async {
                Ok(owner.purge_authz.load(Ordering::SeqCst) >= 1 && pool.status().available == 1)
            },
        )
        .await?;
        probe_one_slot_pool(&pool, "unrelated query during resolve_purge absent check").await?;
        pause.release();
        task.await??;
        let purged: bool = {
            let mut check = pool.open();
            let done: bool = check
                .get()
                .await?
                .query_one(
                    "SELECT purged_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
                    &[&held_id],
                )
                .await?
                .get(0);
            check.release();
            done
        };
        ensure(purged, "resolve_purge committed purged_at")?;
        println!("7. resolve_purge off-connection absent check: ok");
    }

    // 8. Owner::lock_for on read serializes mutable owner state changes BEFORE artifact row lock.
    {
        let read_lock_id = {
            let mut db = pool.open();
            let meta = store
                .for_owner(&actor, company, owner.as_ref())
                .put(
                    &mut db,
                    reference("slow-4"),
                    b"read owner lock",
                    "text/plain",
                )
                .await?;
            db.release();
            meta.id
        };
        owner.read_authz.store(0, Ordering::SeqCst);
        let pause = BlockingPause::acquire(&worker_handle);
        let (store_c, actor_c, owner_c, pool_c, id_c) = (
            Arc::clone(&store),
            actor.clone(),
            Arc::clone(&owner),
            pool.clone(),
            read_lock_id.clone(),
        );
        let task = worker_handle.spawn(async move {
            let mut db = pool_c.open();
            store_c
                .for_owner(&actor_c, company, owner_c.as_ref())
                .read(&mut db, &id_c)
                .await
        });
        wait_until("read-lock phase-1 check and slot release", || async {
            Ok(owner.read_authz.load(Ordering::SeqCst) >= 1 && pool.status().available == 1)
        })
        .await?;
        let mut blocker = bilibi_walkthrough_fixture::checking().await?;
        let tx = blocker.transaction().await?;
        tx.query_one(
            "SELECT 1 FROM walkthrough_artifact_tickets WHERE subject='slow-4' FOR UPDATE",
            &[],
        )
        .await?;
        let locks_before = owner.lock_for_calls.load(Ordering::SeqCst);
        pause.release();
        wait_until("final read tx to enter lock_for", || async {
            Ok(owner.lock_for_calls.load(Ordering::SeqCst) > locks_before)
        })
        .await?;
        let artifact_unlocked = tx
            .query_opt(
                "SELECT 1 FROM base_artifacts WHERE public_id=$1 FOR UPDATE NOWAIT",
                &[&read_lock_id],
            )
            .await?
            .is_some();
        ensure(
            artifact_unlocked,
            "Owner::lock_for on read must lock owner records before base_artifacts rows",
        )?;
        tx.execute(
            "UPDATE walkthrough_artifact_tickets SET open=false WHERE subject='slow-4'",
            &[],
        )
        .await?;
        tx.commit().await?;
        let outcome = task.await?;
        ensure(
            matches!(
                outcome,
                Err(Error::Database(bilibi_database::Error::Forbidden))
            ),
            "read after owner state flipped under lock_for must refuse with Forbidden",
        )?;
        let reads: i64 = {
            let mut check = pool.open();
            let count: i64 = check
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM base_audit_actions WHERE event='artifacts.read' AND payload->>'artifact_id'=$1",
                    &[&read_lock_id],
                )
                .await?
                .get(0);
            check.release();
            count
        };
        ensure(
            reads == 0,
            "refused locked read must commit zero read audits",
        )?;
        println!("8. Owner::lock_for read serialization (owner lock before artifact lock): ok");
    }

    // Restore permissions and clean up worker runtime off the async worker.
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    tokio::task::spawn_blocking(move || worker_rt.shutdown_timeout(Duration::from_secs(2))).await?;
    Ok(())
}
