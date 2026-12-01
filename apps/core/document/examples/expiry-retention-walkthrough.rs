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
use bilibi_database::Db;
use bilibi_datetime::TIMEZONE_KEY;
use bilibi_document::{
    Documents, Draft, Filter, MergeSource, Patch, RevisionInput, ScanStatus, Source, Upload,
    WriteError, RETENTION_DAYS, RETENTION_FROM_EXPIRY, SERVICE,
};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{Config, Executor};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use jiff::{civil::Date, Span, Timestamp, Zoned};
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
    fn scan<'a>(&'a self, _bytes: &'a [u8], _facts: ScanFacts<'a>) -> ScanFuture<'a> {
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
                 JOIN base_artifacts a ON a.public_id = r.artifact_id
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
                 JOIN base_artifacts a ON a.public_id = r.artifact_id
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

fn expected_epoch(expires_on: Date, days: i64, zone: &str) -> Result<i64> {
    let end_date = expires_on.checked_add(Span::new().days(days + 1))?;
    let instant = end_date.at(0, 0, 0, 0).in_tz(zone)?.timestamp();
    Ok(instant.as_second())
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
          INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM u ON CONFLICT DO NOTHING",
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
    let exp_10 = today.checked_add(Span::new().days(10))?;
    let exp_60 = today.checked_add(Span::new().days(60))?;
    let exp_5 = today.checked_add(Span::new().days(5))?;
    let exp_past = today.checked_sub(Span::new().days(60))?;

    // 1. Document with future expires_on uses (expires_on + 30 days + 1 day) at 00:00 in company TZ.
    let art1 = h.upload_clean(db, &pool, "one.txt", "doc one").await?;
    let doc1 = h
        .create_file_doc(db, "Expiry-anchored doc", art1, Some(exp_10))
        .await?;
    let (r1, e1) = h.latest_retention(db, doc1.id).await?;
    let want_10 = expected_epoch(exp_10, 30, zone)?;
    h.check(
        r1 == Some(want_10) && e1.is_none(),
        "future expires_on sets retain_until to expires_on + 30d in company TZ",
    );

    // 2. Extending expires_on to +60d extends retain_until and writes retention_extended ledger event.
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
                    expires_on: Some(Some(exp_60)),
                    ..Patch::default()
                },
            )
            .await
            .map_err(|e| format!("extend expires_on: {e:?}"))?;
        tx.commit().await?;
        d
    };
    let (r1_ext, _) = h.latest_retention(db, doc1.id).await?;
    let want_60 = expected_epoch(exp_60, 30, zone)?;
    h.check(
        r1_ext == Some(want_60),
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
        let d = h
            .documents
            .update(
                &mut tx,
                &h.scope,
                doc1.id,
                doc1_ext.version,
                &Patch {
                    expires_on: Some(Some(exp_5)),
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
        r1_after_clear == Some(want_60) && doc1_clr.expires_on.is_none(),
        "lowering or clearing expires_on leaves existing irreversible retain_until intact",
    );

    // 4. Document without expires_on uses attachment + 30d, then extends when later given exp_60.
    let before_attach = Timestamp::now().as_second();
    let art2 = h.upload_clean(db, &pool, "two.txt", "doc two").await?;
    let doc2 = h
        .create_file_doc(db, "Unexpired fallback doc", art2, None)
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
                    expires_on: Some(Some(exp_60)),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        d
    };
    let (r2_later, _) = h.latest_retention(db, doc2.id).await?;
    h.check(
        r2_later == Some(want_60),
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
                    artifact_id: Some(art2_r2),
                    change_log: "second revision".into(),
                    ..RevisionInput::default()
                },
            )
            .await?;
        tx.commit().await?;
    }
    let rev_retentions = h.revision_retentions(db, doc2.id).await?;
    h.check(
        rev_retentions == vec![(1, Some(want_60)), (2, Some(want_60))],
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
    let doc_pending = h
        .create_file_doc(
            db,
            "Pending scan doc",
            art_pending.artifact_id,
            Some(exp_10),
        )
        .await?;
    let exp_90 = today.checked_add(Span::new().days(90))?;
    let want_90 = expected_epoch(exp_90, 30, zone)?;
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
                &Patch {
                    expires_on: Some(Some(exp_90)),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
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
        let status: String = db
            .get()
            .await?
            .query_one(
                "SELECT scan_status FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2",
                &[&h.scope.tenant(), &doc_pending.id],
            )
            .await?
            .get(0);
        if status == "clean" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true)?;
    worker.await??;
    let (r_settled, _) = h.latest_retention(db, doc_pending.id).await?;
    h.check(
        r_settled == Some(want_90),
        "pending scan settled via Executor applies document's updated expires_on",
    );

    // 7. Merge extends moved clean source revision to survivor's expiry-anchored retain_until.
    let exp_120 = today.checked_add(Span::new().days(120))?;
    let want_120 = expected_epoch(exp_120, 30, zone)?;
    let art_surv = h.upload_clean(db, &pool, "surv.txt", "survivor").await?;
    let doc_surv = h
        .create_file_doc(db, "Merge survivor", art_surv, Some(exp_120))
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
                h.scope.mutation_context("core.document.proof.ret30"),
            )
            .await?;
        settings
            .put(
                &mut tx2,
                &h.scope,
                Target::Tenant,
                RETENTION_DAYS,
                json!(30),
            )
            .await?;
        tx2.commit().await?;
        src
    };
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
        merged_retentions == vec![(1, Some(want_120)), (2, Some(want_120))],
        "merging extends moved clean source revision to survivor's expiry-anchored retain_until",
    );

    // 8. Already-past expiry-anchored window attaches via keep_in (no future retain_until, no expires_at).
    let art_past = h
        .upload_clean(db, &pool, "past.txt", "already expired")
        .await?;
    let doc_past = h
        .create_file_doc(db, "Past-expiry doc", art_past, Some(exp_past))
        .await?;
    let (r_past, e_past) = h.latest_retention(db, doc_past.id).await?;
    h.check(
        r_past.is_none() && e_past.is_none(),
        "already-elapsed expiry retention keeps artifact via keep_in without temporary expiry or future lock",
    );

    // 9. Active retained doc refuses deletion; aging makes it Retention due (manual delete only, never auto-purged).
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
            .delete(&mut tx, &h.scope, doc2_ext.id, doc2_ext.version + 1)
            .await
    };
    h.check(
        matches!(refused_del, Err(WriteError::Retained)),
        "active expiry-retained document refuses deletion with Retained",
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
             WHERE r.tenant_id=$1 AND r.document_id=$2 AND a.public_id=r.artifact_id",
            &[&h.scope.tenant(), &doc2.id],
        )
        .await?;
        tx.batch_execute(
            "ALTER TABLE base_artifacts ENABLE TRIGGER base_artifacts_retention_guard",
        )
        .await?;
        tx.commit().await?;
    }
    let due = h
        .documents
        .list(
            db,
            &h.scope,
            &Filter {
                retention_due: true,
                page: 1,
                page_size: 50,
                ..Filter::default()
            },
        )
        .await?;
    h.check(
        due.entries.iter().any(|d| d.id == doc2.id)
            && !due.entries.iter().any(|d| d.id == doc_surv.id),
        "aged document appears in Show > Retention due without automatic purge",
    );
    {
        let client = db.get_mut().await?;
        let mut tx = h
            .app
            .mutations
            .begin(
                client,
                h.scope.mutation_context("core.document.proof.delok"),
            )
            .await?;
        h.documents
            .delete(&mut tx, &h.scope, doc2.id, doc2_ext.version + 1)
            .await?;
        tx.commit().await?;
    }
    let gone = h.documents.get(db, &h.scope, doc2.id).await;
    let due_after = h
        .documents
        .list(
            db,
            &h.scope,
            &Filter {
                retention_due: true,
                page: 1,
                page_size: 50,
                ..Filter::default()
            },
        )
        .await?;
    h.check(
        matches!(
            gone,
            Err(bilibi_database::Error::Forbidden | bilibi_database::Error::NotFound)
        ) && !due_after.entries.iter().any(|d| d.id == doc2.id),
        "manual-review deletion removes the due document from view and Retention due",
    );

    if h.failures > 0 {
        return Err(format!("{} checks failed", h.failures).into());
    }
    println!("all checks passed");
    Ok(())
}
