//! Disposable walkthrough proving expiry-anchored retention (`core.document.retention_from_expiry`
//! + `core.document.retention_days`) and manual-only deletion of retention-due documents:
//! - Future `expires_on` sets `retain_until` to `(expires_on + days + 1 day) at 00:00:00` in the
//!   filing company's time zone when attaching, promoting (`scan::settle`), or extending.
//! - Documents without `expires_on` fall back to attachment + `days`.
//! - Extending `expires_on` extends existing clean revisions (`retention_extended`), while lowering
//!   or clearing `expires_on` never shortens an existing irreversible Base bound.
//! - Documents whose expiry-anchored window already elapsed keep via `keep_in` without an
//!   unrequested future lock.
//! - Active retained documents refuse deletion; due documents stay unpurged until an authorized
//!   manager deletes them manually from **Show › Retention due**.
//!
//! `BILIBI_DOCUMENT_EXPIRY_RETENTION=disposable BILIBI_DOCUMENT_EXPIRY_RETENTION_ROOT=... DATABASE_URL=...
//! cargo run -p bilibi-document --example expiry-retention-walkthrough --locked`
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_base::{authz::grants::Grants, schedule};
use bilibi_database::Db;
use bilibi_datetime::TIMEZONE_KEY;
use bilibi_document::{
    Documents, Draft, Filter, MergeSource, Patch, Reference, RevisionInput, ScanStatus, Source,
    Upload, WriteError, EXPIRED, RETENTION_DAYS, RETENTION_FROM_EXPIRY, SERVICE,
};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{Config, Executor};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use jiff::{civil::Date, SignedDuration, Timestamp, Zoned};
use serde_json::json;
use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct CleanScanner;
impl Scanner for CleanScanner {
    fn name(&self) -> &str {
        "document-expiry-retention-proof"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn scan<'a>(
        &'a self,
        _file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async { Verdict::Clean })
    }
}

struct Harness {
    app: bilibi_web::App,
    documents: Arc<Documents>,
    scope: Scope,
    failures: usize,
}

impl Harness {
    fn check(&mut self, ok: bool, what: &str) {
        println!("{} {what}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            self.failures += 1;
        }
    }

    async fn upload_clean(
        &self,
        db: &mut Db,
        pool: &bilibi_database_pool::Pool,
        name: &str,
        body: &str,
    ) -> Result<String> {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(
            Executor::from_services(
                &self.app.services,
                pool,
                Config {
                    concurrency: 2,
                    poll_interval: Duration::from_millis(50),
                    ..Config::default()
                },
            )?
            .run(stopped),
        );
        let stored = self
            .documents
            .store_file(
                db,
                &self.scope,
                Upload {
                    file_name: name,
                    bytes: body.as_bytes(),
                },
            )
            .await
            .map_err(|e| format!("store_file {name}: {e:?}"))?;
        stop.send(true)?;
        worker.await??;
        if stored.scan_status != ScanStatus::Clean {
            return Err(format!("{name} was not scanned clean").into());
        }
        Ok(stored.artifact_id)
    }

    async fn create_file_doc(
        &self,
        db: &mut Db,
        name: &str,
        artifact_id: String,
        expires_on: Option<Date>,
    ) -> Result<bilibi_document::Document> {
        let client = db.get_mut().await?;
        let mut tx = self
            .app
            .mutations
            .begin(client, self.scope.mutation_context("core.document.proof"))
            .await?;
        let doc = self
            .documents
            .create(
                &mut tx,
                &self.scope,
                &Draft {
                    name: Some(name.into()),
                    source: Source::Internal,
                    artifact_id: Some(artifact_id),
                    expires_on,
                    ..Draft::default()
                },
            )
            .await
            .map_err(|e| format!("create {name}: {e:?}"))?;
        tx.commit().await?;
        Ok(doc)
    }

    async fn latest_retention(&self, db: &Db, doc_id: i64) -> Result<(Option<i64>, Option<i64>)> {
        let row = db
            .get()
            .await?
            .query_one(
                "SELECT extract(epoch from a.retain_until)::bigint AS retain_epoch,
                        extract(epoch from a.expires_at)::bigint AS expires_epoch
                 FROM core_document_revisions r
                 JOIN base_artifacts a ON a.tenant_id=r.tenant_id AND a.public_id=r.artifact_id
                 WHERE r.tenant_id=$1 AND r.document_id=$2
                 ORDER BY r.revision DESC
                 LIMIT 1",
                &[&self.scope.tenant(), &doc_id],
            )
            .await?;
        Ok((row.get("retain_epoch"), row.get("expires_epoch")))
    }

    async fn revision_retentions(&self, db: &Db, doc_id: i64) -> Result<Vec<(i32, Option<i64>)>> {
        let rows = db
            .get()
            .await?
            .query(
                "SELECT r.revision, extract(epoch from a.retain_until)::bigint AS retain_epoch
                 FROM core_document_revisions r
                 JOIN base_artifacts a ON a.tenant_id=r.tenant_id AND a.public_id=r.artifact_id
                 WHERE r.tenant_id=$1 AND r.document_id=$2
                 ORDER BY r.revision",
                &[&self.scope.tenant(), &doc_id],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("revision"), r.get("retain_epoch")))
            .collect())
    }
}

fn refuses_expiry<T>(result: bilibi_document::WriteResult<T>) -> bool {
    matches!(result, Err(WriteError::Invalid(errors))
        if errors.iter().any(|error| error.field == "expires_on"))
}

async fn poll_past_retention(
    h: &Harness,
    db: &mut Db,
    pool: &bilibi_database_pool::Pool,
    now: Timestamp,
) -> Result<()> {
    const CONTROL: &str = "base/events-retention";
    let schedule = h
        .app
        .services
        .get::<schedule::Schedule>("base/schedule.store")?;
    for item in schedule
        .definitions()
        .filter(|item| item.key() == CONTROL || item.owner() == bilibi_document::MODULE)
    {
        schedule
            .review(db.get_mut().await?, &h.scope, item.key(), true)
            .await?;
    }
    let grants = h.app.services.get::<Grants>("base/authz.grants")?;
    grants
        .set_system(
            db,
            &h.scope,
            schedule::PRINCIPAL,
            schedule::EXECUTE,
            Some(true),
        )
        .await?;
    grants
        .set_system(
            db,
            &h.scope,
            schedule::PRINCIPAL,
            bilibi_tenancy::LIST,
            Some(true),
        )
        .await?;
    let scheduler =
        schedule::Scheduler::new(pool, schedule, schedule::scheduler::Config::default())?;
    let poll = scheduler.poll(db, now).await?;
    if !poll.failed.is_empty() || !poll.claimed.iter().any(|(key, _, _)| key == CONTROL) {
        return Err(format!("scheduler did not claim the control job: {poll:?}").into());
    }
    let jobs: Vec<i64> = poll.claimed.into_iter().map(|(_, _, job)| job).collect();
    for _ in 0..80 {
        let settled: bool = db
            .get()
            .await?
            .query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM base_queue_jobs q WHERE q.tenant_id=$1
               AND (q.id=ANY($2) OR q.id IN (SELECT t.job_id FROM base_schedule_tenant_runs t
                   JOIN base_schedule_occurrences o ON o.id=t.occurrence_id WHERE o.job_id=ANY($2)))
               AND q.state<>'completed')",
                &[&h.scope.tenant(), &jobs],
            )
            .await?
            .get(0);
        if settled {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("scheduled jobs did not complete before deletion".into())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_EXPIRY_RETENTION").as_deref() != Ok("disposable") {
        return Err("use a disposable migrated and seeded database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get().await?.batch_execute(
        "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'expiry_ret_admin','Expiry Retention Admin','human'
            WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id
                WHERE u.tenant_id=1 AND i.email='admin@example.test' AND u.person_id IS NOT NULL) RETURNING id),
          u AS (UPDATE users SET person_id=p.id FROM p,user_identities i
            WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='admin@example.test' RETURNING users.person_id)
          INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM u ON CONFLICT DO NOTHING;
         INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING",
    ).await?;

    let root = std::path::PathBuf::from(std::env::var("BILIBI_DOCUMENT_EXPIRY_RETENTION_ROOT")?);
    for (key, folder) in [
        ("artifacts.storage_root", "artifacts"),
        ("media.disks", "media"),
    ] {
        let path = root.join(folder);
        std::fs::DirBuilder::new().recursive(true).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let value = if key == "media.disks" {
            json!({"local": path})
        } else {
            json!(path)
        };
        db.get()
            .await?
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
                 VALUES($1,0,'global',0,$2,false)
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[&key, &value],
            )
            .await?;
    }

    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:4479")?;
    app.services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(CleanScanner))?;
    let documents = app.services.get::<Documents>(SERVICE)?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope: Scope = app.security.guard(db, &login.token).await?;

    let zone = "Asia/Kuala_Lumpur";
    let c1 = OrganisationId::new(1)?;
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, scope.mutation_context("core.document.proof.setup"))
            .await?;
        settings
            .put(
                &mut tx,
                &scope,
                Target::Company(c1),
                TIMEZONE_KEY,
                json!(zone),
            )
            .await?;
        settings
            .put(&mut tx, &scope, Target::Tenant, RETENTION_DAYS, json!(30))
            .await?;
        settings
            .put(
                &mut tx,
                &scope,
                Target::Tenant,
                RETENTION_FROM_EXPIRY,
                json!(true),
            )
            .await?;
        tx.commit().await?;
    }

    let mut h = Harness {
        app,
        documents,
        scope,
        failures: 0,
    };

    let today = Zoned::now().in_tz(zone)?.date();
    let year = today.year() + 1;
    let early_expiry = Date::new(year, 4, 15)?;
    let extended_expiry = Date::new(year, 6, 30)?;
    let shorter_expiry = Date::new(year, 4, 1)?;
    let past_year = today.year() - 1;
    let exp_past = Date::new(past_year, 10, 31)?;
    let past_end = format!("{past_year}-12-01T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();

    // 1. Document with future expires_on uses (expires_on + 30 days + 1 day) at 00:00 in company TZ.
    let art1 = h.upload_clean(db, &pool, "one.txt", "doc one").await?;
    let doc1 = h
        .create_file_doc(db, "Expiry-anchored doc", art1, Some(early_expiry))
        .await?;
    let (r1, e1) = h.latest_retention(db, doc1.id).await?;
    let early_end = format!("{year}-05-15T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();
    h.check(
        r1 == Some(early_end) && e1.is_none(),
        "future expires_on sets retain_until to expires_on + 30d in company TZ",
    );

    // 2. Moving expires_on to June 30 extends retain_until and writes retention_extended ledger event.
    let doc1_ext = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(client, h.scope.mutation_context("core.document.proof.ext"))
            .await?;
        let d = h
            .documents
            .update(
                &mut tx,
                &h.scope,
                doc1.id,
                doc1.version,
                &Patch {
                    expires_on: Some(Some(extended_expiry)),
                    ..Patch::default()
                },
            )
            .await
            .map_err(|e| format!("extend expires_on: {e:?}"))?;
        tx.commit().await?;
        d
    };
    let (r1_ext, _) = h.latest_retention(db, doc1.id).await?;
    let extended_end = format!("{year}-07-30T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();
    h.check(
        r1_ext == Some(extended_end),
        "extending expires_on extends retain_until to new expiry + 30d",
    );
    let ext_events: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_artifact_retention_events e
             JOIN core_document_revisions r ON r.tenant_id=e.tenant_id
             JOIN base_artifacts a ON a.id=e.artifact_id AND a.public_id=r.artifact_id
             WHERE r.tenant_id=$1 AND r.document_id=$2 AND e.event='retention_extended'",
            &[&h.scope.tenant(), &doc1.id],
        )
        .await?
        .get(0);
    h.check(
        ext_events >= 1,
        "Base records retention_extended event when expires_on extends",
    );

    // 3. Lowering and clearing expires_on succeed without shortening existing irreversible retain_until.
    let doc1_low = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.lower"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &h.scope,
                Target::Tenant,
                RETENTION_DAYS,
                json!(365),
            )
            .await?;
        let d = h
            .documents
            .update(
                &mut tx,
                &h.scope,
                doc1.id,
                doc1_ext.version,
                &Patch {
                    expires_on: Some(Some(shorter_expiry)),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        d
    };
    let doc1_clr = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.clear"),
            )
            .await?;
        settings
            .put(&mut tx, &h.scope, Target::Tenant, RETENTION_DAYS, json!(30))
            .await?;
        let d = h
            .documents
            .update(
                &mut tx,
                &h.scope,
                doc1.id,
                doc1_low.version,
                &Patch {
                    expires_on: Some(None),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        d
    };
    let (r1_after_clear, _) = h.latest_retention(db, doc1.id).await?;
    h.check(
        r1_after_clear == Some(extended_end) && doc1_clr.expires_on.is_none(),
        "lowering or clearing expires_on leaves existing irreversible retain_until intact",
    );

    // 4. Document without expires_on uses attachment + 30d, then extends when later given extended_expiry.
    let before_attach = Timestamp::now().as_second();
    let art2 = h.upload_clean(db, &pool, "two.txt", "doc two").await?;
    let doc2 = h
        .create_file_doc(db, "Unexpired fallback doc", art2.clone(), None)
        .await?;
    let (r2_attach, _) = h.latest_retention(db, doc2.id).await?;
    h.check(
        r2_attach.is_some_and(|t| {
            let expected = before_attach + 30 * 86_400;
            (t - expected).abs() <= 120
        }),
        "document without expires_on falls back to attachment + 30d",
    );
    let doc2_ext = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.setexp"),
            )
            .await?;
        let d = h
            .documents
            .update(
                &mut tx,
                &h.scope,
                doc2.id,
                doc2.version,
                &Patch {
                    expires_on: Some(Some(extended_expiry)),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        d
    };
    let (r2_later, _) = h.latest_retention(db, doc2.id).await?;
    h.check(
        r2_later == Some(extended_end),
        "setting later expires_on extends an initially un-expiring document's revision",
    );

    // 5. Adding a second revision on doc2 captures its current expiry-anchored retain_until.
    let art2_r2 = h
        .upload_clean(db, &pool, "two-v2.txt", "doc two rev 2")
        .await?;
    {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(client, h.scope.mutation_context("core.document.proof.rev2"))
            .await?;
        h.documents
            .add_revision(
                &mut tx,
                &h.scope,
                doc2.id,
                doc2_ext.version,
                &RevisionInput {
                    artifact_id: Some(art2_r2.clone()),
                    change_log: "second revision".into(),
                    ..RevisionInput::default()
                },
            )
            .await?;
        tx.commit().await?;
    }
    let rev_retentions = h.revision_retentions(db, doc2.id).await?;
    h.check(
        rev_retentions == vec![(1, Some(extended_end)), (2, Some(extended_end))],
        "add_revision captures the document's expiry-anchored retain_until",
    );

    // 6. Pending scan settled after expires_on increases uses updated expires_on.
    let art_pending = h
        .documents
        .store_file(
            db,
            &h.scope,
            Upload {
                file_name: "pending.txt",
                bytes: b"pending upload",
            },
        )
        .await?;
    h.check(
        art_pending.scan_status == ScanStatus::Pending,
        "upload without running executor stays Pending before create",
    );
    let beyond_horizon = Date::new(today.year() + 250, 1, 1)?;
    let invalid_create = h
        .documents
        .preview_create(
            &**db.get().await?,
            &h.scope,
            &Draft {
                artifact_id: Some(art_pending.artifact_id.clone()),
                expires_on: Some(beyond_horizon),
                ..Draft::default()
            },
        )
        .await;
    h.check(
        refuses_expiry(invalid_create),
        "filing refuses an out-of-range deadline for a pending upload",
    );
    let doc_pending = h
        .create_file_doc(
            db,
            "Pending scan doc",
            art_pending.artifact_id,
            Some(exp_past),
        )
        .await?;
    let invalid_update = h
        .documents
        .preview_update(
            &**db.get().await?,
            &h.scope,
            doc_pending.id,
            doc_pending.version,
            &Patch {
                expires_on: Some(Some(beyond_horizon)),
                ..Patch::default()
            },
        )
        .await;
    h.check(
        refuses_expiry(invalid_update),
        "extending expiry refuses an out-of-range deadline on a pending-only document",
    );
    let pending_expiry = Date::new(year, 8, 31)?;
    let pending_end = format!("{year}-09-30T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();
    let patch = Patch {
        expires_on: Some(Some(pending_expiry)),
        ..Patch::default()
    };
    let mut tx = h
        .app
        .mutations
        .begin(
            db.get_mut().await?,
            h.scope.mutation_context("core.document.proof.no_desk"),
        )
        .await?;
    let removed = tx.sql().execute(
        "DELETE FROM user_desks d USING users u WHERE d.tenant_id=$1 AND u.tenant_id=d.tenant_id
             AND u.id=$2 AND u.person_id=d.person_id AND d.company_id=$3",
        &[&h.scope.tenant(), &h.scope.user(), &doc_pending.company_id],
    ).await?;
    let preview_refused = h
        .documents
        .preview_update(
            tx.sql(),
            &h.scope,
            doc_pending.id,
            doc_pending.version,
            &patch,
        )
        .await;
    let write_refused = h
        .documents
        .update(
            &mut tx,
            &h.scope,
            doc_pending.id,
            doc_pending.version,
            &patch,
        )
        .await;
    let cleared = Patch {
        expires_on: Some(None),
        ..Patch::default()
    };
    let clear_preview = h
        .documents
        .preview_update(
            tx.sql(),
            &h.scope,
            doc_pending.id,
            doc_pending.version,
            &cleared,
        )
        .await;
    let clear_write = h
        .documents
        .update(
            &mut tx,
            &h.scope,
            doc_pending.id,
            doc_pending.version,
            &cleared,
        )
        .await;
    tx.rollback().await?;
    h.check(
        removed == 1
            && matches!(preview_refused, Err(WriteError::Forbidden))
            && matches!(write_refused, Err(WriteError::Forbidden)),
        "the manage grant alone cannot preview or extend a pending file’s retention without the filing-company desk",
    );
    h.check(
        matches!(clear_preview, Err(WriteError::Forbidden))
            && matches!(clear_write, Err(WriteError::Forbidden)),
        "clearing an elapsed expiry cannot start a pending file’s attachment-based lock without the filing-company desk",
    );
    {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.pendupd"),
            )
            .await?;
        h.documents
            .update(
                &mut tx,
                &h.scope,
                doc_pending.id,
                doc_pending.version,
                &patch,
            )
            .await?;
        tx.commit().await?;
    }
    let file = h
        .documents
        .store_file(
            db,
            &h.scope,
            Upload {
                file_name: "changed-policy.txt",
                bytes: b"pending before a retention policy change",
            },
        )
        .await?;
    let mut tx = h
        .app
        .mutations
        .begin(
            db.get_mut().await?,
            h.scope.mutation_context("core.document.proof.policy0"),
        )
        .await?;
    settings
        .put(&mut tx, &h.scope, Target::Tenant, RETENTION_DAYS, json!(0))
        .await?;
    tx.commit().await?;
    let doc_clamped = h
        .create_file_doc(
            db,
            "Pending before policy change",
            file.artifact_id,
            Some(beyond_horizon),
        )
        .await?;
    let mut tx = h
        .app
        .mutations
        .begin(
            db.get_mut().await?,
            h.scope.mutation_context("core.document.proof.policy30"),
        )
        .await?;
    settings
        .put(&mut tx, &h.scope, Target::Tenant, RETENTION_DAYS, json!(30))
        .await?;
    tx.commit().await?;

    let mut undated = Vec::new();
    for (name, age) in [("delayed.txt", 12_i32), ("elapsed.txt", 40_i32)] {
        let file = h
            .documents
            .store_file(
                db,
                &h.scope,
                Upload {
                    file_name: name,
                    bytes: name.as_bytes(),
                },
            )
            .await?;
        if undated.is_empty() {
            let invalid_revision = h
                .documents
                .preview_revision(
                    &**db.get().await?,
                    &h.scope,
                    doc_clamped.id,
                    doc_clamped.version,
                    &RevisionInput {
                        artifact_id: Some(file.artifact_id.clone()),
                        change_log: "new pending revision".into(),
                        ..RevisionInput::default()
                    },
                )
                .await;
            h.check(refuses_expiry(invalid_revision), "adding a pending revision refuses an out-of-range deadline already on the document");
        }
        let doc = h.create_file_doc(db, name, file.artifact_id, None).await?;
        let attached: i64 = db.get().await?.query_one(
            "UPDATE core_document_revisions SET created_at=date_trunc('second',now()) - $3::integer * interval '1 day'
             WHERE tenant_id=$1 AND document_id=$2 RETURNING extract(epoch FROM created_at)::bigint",
            &[&h.scope.tenant(), &doc.id, &age],
        ).await?.get(0);
        undated.push((doc.id, attached + 30 * 86_400));
    }

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &h.app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(50),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    for _ in 0..80 {
        let clean: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM core_document_revisions WHERE tenant_id=$1 AND document_id=ANY($2) AND scan_status='clean'",
                &[&h.scope.tenant(), &vec![doc_pending.id, undated[0].0, undated[1].0, doc_clamped.id]],
            )
            .await?
            .get(0);
        if clean == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true)?;
    worker.await??;
    let (r_settled, _) = h.latest_retention(db, doc_pending.id).await?;
    h.check(
        r_settled == Some(pending_end),
        "pending scan settled via Executor applies document's updated expires_on",
    );

    let clamped = h
        .documents
        .read_file(db, &h.scope, doc_clamped.id, 1)
        .await?;
    let (bound, _) = h.latest_retention(db, doc_clamped.id).await?;
    let horizon = Timestamp::now().as_second() + 200 * 365 * 86_400;
    h.check(
        clamped.bytes == b"pending before a retention policy change"
            && bound.is_some_and(|bound| (horizon - 30..=horizon + 1).contains(&bound)),
        "scan settlement caps an out-of-range deadline after a policy change and preserves the bytes",
    );
    let (delayed_bound, _) = h.latest_retention(db, undated[0].0).await?;
    h.check(
        delayed_bound == Some(undated[0].1),
        "a delayed scan without an expiry date counts retention from attachment",
    );
    let (elapsed_bound, elapsed_expiry) = h.latest_retention(db, undated[1].0).await?;
    h.check(
        elapsed_bound.is_none() && elapsed_expiry.is_none(),
        "a scan settling after the attachment-based window keeps the file for review",
    );

    // 7. Merge extends moved clean source revision to survivor's expiry-anchored retain_until.
    let survivor_expiry = Date::new(year, 10, 31)?;
    let survivor_end = format!("{year}-11-30T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();
    let moved_end = format!("{year}-12-01T16:00:00Z")
        .parse::<Timestamp>()?
        .as_second();
    let art_surv = h.upload_clean(db, &pool, "surv.txt", "survivor").await?;
    let doc_surv = h
        .create_file_doc(db, "Merge survivor", art_surv, Some(survivor_expiry))
        .await?;
    let art_src = h
        .upload_clean(db, &pool, "src.txt", "source unretained")
        .await?;
    let doc_src = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(client, h.scope.mutation_context("core.document.proof.ret0"))
            .await?;
        settings
            .put(&mut tx, &h.scope, Target::Tenant, RETENTION_DAYS, json!(0))
            .await?;
        tx.commit().await?;
        let src = h
            .create_file_doc(db, "Merge source no retention", art_src, None)
            .await?;
        let client2 = db.get_mut().await?;
        let mut tx2 = h
            .app
            .mutations
            .begin(
                client2,
                h.scope.mutation_context("core.document.proof.ret31"),
            )
            .await?;
        settings
            .put(
                &mut tx2,
                &h.scope,
                Target::Tenant,
                RETENTION_DAYS,
                json!(31),
            )
            .await?;
        tx2.commit().await?;
        src
    };
    let invalid_merge = h
        .documents
        .preview_merge(
            &**db.get().await?,
            &h.scope,
            MergeSource {
                id: doc_clamped.id,
                version: doc_clamped.version,
            },
            &[MergeSource {
                id: doc_src.id,
                version: doc_src.version,
            }],
        )
        .await;
    h.check(
        refuses_expiry(invalid_merge),
        "merge preview refuses an out-of-range deadline for a moved clean file",
    );
    {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.merge"),
            )
            .await?;
        h.documents
            .merge(
                &mut tx,
                &h.scope,
                MergeSource {
                    id: doc_surv.id,
                    version: doc_surv.version,
                },
                &[MergeSource {
                    id: doc_src.id,
                    version: doc_src.version,
                }],
            )
            .await?;
        tx.commit().await?;
    }
    let merged_retentions = h.revision_retentions(db, doc_surv.id).await?;
    h.check(
        merged_retentions == vec![(1, Some(survivor_end)), (2, Some(moved_end))],
        "merging applies 31 days to the moved file and preserves the survivor file’s 30-day bound",
    );

    // 8. Already-past expiry-anchored window attaches via keep_in (no future retain_until, no expires_at).
    let art_past = h
        .upload_clean(db, &pool, "past.txt", "already expired")
        .await?;
    let doc_past = h
        .create_file_doc(db, "Past-expiry doc", art_past.clone(), Some(exp_past))
        .await?;
    let (r_past, e_past) = h.latest_retention(db, doc_past.id).await?;
    h.check(
        r_past.is_none() && e_past.is_none(),
        "already-elapsed expiry retention keeps artifact via keep_in without temporary expiry or future lock",
    );

    // 9. Active retained doc refuses deletion; aging makes it Retention due (manual delete only, never auto-purged).
    let current = h.documents.get(db, &h.scope, doc2.id).await?;
    let refused_del = {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.delref"),
            )
            .await?;
        h.documents
            .delete(&mut tx, &h.scope, current.id, current.version)
            .await
    };
    h.check(
        matches!(refused_del, Err(WriteError::Retained)),
        "active expiry-retained document refuses deletion with Retained",
    );
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &h.app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(50),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(
            "ALTER TABLE base_artifacts DISABLE TRIGGER base_artifacts_retention_guard",
        )
        .await?;
        tx.execute(
            "UPDATE base_artifacts a SET retain_until = clock_timestamp() - interval '1 day'
             FROM core_document_revisions r
             WHERE r.tenant_id=$1 AND r.document_id=$2 AND a.tenant_id=r.tenant_id AND a.public_id=r.artifact_id",
            &[&h.scope.tenant(), &doc2.id],
        )
        .await?;
        tx.batch_execute(
            "ALTER TABLE base_artifacts ENABLE TRIGGER base_artifacts_retention_guard",
        )
        .await?;
        tx.commit().await?;
    }
    let filter = Filter {
        retention_due: true,
        page: 1,
        page_size: 50,
        ..Filter::default()
    };
    let due = h.documents.list(db, &h.scope, &filter).await?;
    let due_epoch = |id| {
        due.retention_due_at
            .get(&id)
            .copied()
            .map(Timestamp::try_from)
            .transpose()
            .map(|time| time.map(|time| time.as_second()))
    };
    h.check(
        due_epoch(doc_past.id)? == Some(past_end)
            && due_epoch(undated[1].0)? == Some(undated[1].1 + 86_400)
            && !due.retention_due_at.contains_key(&undated[0].0),
        "Retention due reports elapsed expiry and attachment windows for files kept without a bound",
    );
    {
        let mut tx = h
            .app
            .mutations
            .begin(
                db.get_mut().await?,
                h.scope.mutation_context("core.document.protect_revision"),
            )
            .await?;
        h.documents
            .protect_revision(
                &mut tx,
                &h.scope,
                undated[1].0,
                1,
                &Reference::new("company", "1"),
                "Preserve the company evidence",
            )
            .await?;
        tx.commit().await?;
    }
    let pages = h
        .app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let scope = h.scope.clone();
    let call = Call {
        scope: &scope,
        credential: &login.token,
        service: "core/document.pages",
        event: "delete",
        contract: "core.document.delete",
    };
    let aged_files = h.revision_retentions(db, doc2.id).await?;
    let clock = Timestamp::now().checked_add(SignedDuration::from_hours(48))?;
    poll_past_retention(&h, db, &pool, clock).await?;
    let due = h.documents.list(db, &h.scope, &filter).await?;
    let intact = h.documents.get(db, &h.scope, doc2.id).await?;
    let first = h.documents.read_file(db, &h.scope, doc2.id, 1).await?;
    let second = h.documents.read_file(db, &h.scope, doc2.id, 2).await?;
    let after_poll = h.revision_retentions(db, doc2.id).await?;
    h.check(
        intact.version == current.version
            && intact.deleting_at.is_none()
            && first.bytes == b"doc two"
            && second.bytes == b"doc two rev 2"
            && after_poll == aged_files,
        "the scheduler and executor leave the due document and its files readable and unchanged",
    );
    let natural = h.documents.get(db, &h.scope, doc_past.id).await?;
    let natural_file = h.documents.read_file(db, &h.scope, doc_past.id, 1).await?;
    let natural_retention = h.latest_retention(db, doc_past.id).await?;
    let deleting_ids = vec![doc2.id, doc_past.id];
    let job_documents: Vec<String> = deleting_ids.iter().map(ToString::to_string).collect();
    let no_delete_queued: bool = db
        .get()
        .await?
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM base_queue_jobs WHERE tenant_id=$1
           AND worker_id='core/document-delete' AND args->>'document'=ANY($2))",
            &[&h.scope.tenant(), &job_documents],
        )
        .await?
        .get(0);
    h.check(
        natural.status == EXPIRED
            && natural.version == doc_past.version + 1
            && natural.deleting_at.is_none()
            && natural_file.bytes == b"already expired"
            && natural_retention == (r_past, e_past)
            && no_delete_queued,
        "the expiry sweep marks the naturally elapsed document expired, keeps its file readable and queues no delete",
    );
    h.check(
        due.retention_due_at.contains_key(&doc2.id)
            && due.retention_due_at.contains_key(&doc_past.id)
            && !due.retention_due_at.contains_key(&undated[1].0)
            && !due.retention_due_at.contains_key(&doc_surv.id),
        "Retention due includes both elapsed documents and excludes pinned and retained documents",
    );
    for document in [current, natural] {
        let input = json!({"id": document.id, "version": document.version});
        pages.preview(db, &call, input.clone()).await?;
        pages.commit(db, &call, input).await?;
    }
    let mut completed = false;
    for _ in 0..80 {
        completed = db.get().await?.query_one(
            "SELECT count(DISTINCT args->>'document')=2 FROM base_queue_jobs WHERE tenant_id=$1
                AND worker_id='core/document-delete' AND args->>'document'=ANY($2) AND state='completed'",
            &[&h.scope.tenant(), &job_documents],
        ).await?.get(0);
        if completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true)?;
    worker.await??;
    let tenant = h.scope.tenant();
    let evidence = db
        .get()
        .await?
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM core_documents WHERE tenant_id=$1 AND id=ANY($2)),
            (SELECT count(*) FROM base_artifacts WHERE tenant_id=$1 AND public_id=ANY($3)
             AND deleted_at IS NOT NULL AND purged_at IS NOT NULL),
            (SELECT count(DISTINCT auditable_id) FROM base_audit_mutations WHERE tenant_id=$1
                AND auditable_type='core.document.document' AND auditable_id=ANY($4)
                AND actor_type='user' AND actor_id=$5 AND event='updated'
                AND (new_values->>'deleting')::boolean)",
            &[
                &tenant,
                &deleting_ids,
                &vec![art2, art2_r2, art_past],
                &job_documents,
                &h.scope.user(),
            ],
        )
        .await?;
    let removed: bool = evidence.get(0);
    let purged: i64 = evidence.get(1);
    let audited: i64 = evidence.get(2);
    let due_after = h.documents.list(db, &h.scope, &filter).await?;
    h.check(
        completed
            && removed
            && purged == 3
            && audited == 2
            && deleting_ids
                .iter()
                .all(|id| !due_after.retention_due_at.contains_key(id)),
        "both confirmations record the manager and finish deleting the documents and their files",
    );

    let mut tx = h
        .app
        .mutations
        .begin(
            db.get_mut().await?,
            h.scope.mutation_context("core.document.proof.expiry_off"),
        )
        .await?;
    settings
        .put(
            &mut tx,
            &h.scope,
            Target::Tenant,
            RETENTION_FROM_EXPIRY,
            json!(false),
        )
        .await?;
    tx.commit().await?;
    let pending = h
        .documents
        .store_file(
            db,
            &h.scope,
            Upload {
                file_name: "clearance-anchor.txt",
                bytes: b"scan clearance anchors retention when expiry mode is off",
            },
        )
        .await?;
    let document = h
        .create_file_doc(
            db,
            "Scan clearance anchor",
            pending.artifact_id,
            Some(exp_past),
        )
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_document_revisions SET created_at=now()-interval '40 days'
         WHERE tenant_id=$1 AND document_id=$2",
            &[&tenant, &document.id],
        )
        .await?;

    let before_clearance = Timestamp::now().as_second();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &h.app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(50),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let mut bound = None;
    for _ in 0..80 {
        bound = db
            .get()
            .await?
            .query_opt(
                "SELECT extract(epoch from a.retain_until)::bigint
             FROM core_document_revisions r JOIN base_artifacts a
                ON a.tenant_id=r.tenant_id AND a.public_id=r.artifact_id
             WHERE r.tenant_id=$1 AND r.document_id=$2",
                &[&tenant, &document.id],
            )
            .await?;
        if bound.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after_clearance = Timestamp::now().as_second() + 1;
    stop.send(true)?;
    worker.await??;
    let retention_days = 31 * 86_400;
    h.check(
        pending.scan_status == ScanStatus::Pending
            && bound.and_then(|row| row.get::<_, Option<i64>>(0)).is_some_and(|bound| {
                (before_clearance..=after_clearance).contains(&(bound - retention_days))
            }),
        "with expiry mode off, a scan that clears after attachment still gives the file a full 31-day lock",
    );

    if h.failures > 0 {
        return Err(format!("{} checks failed", h.failures).into());
    }
    println!("all checks passed");
    Ok(())
}
