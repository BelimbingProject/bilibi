//! Proof of the per-tenant expiry sweep (`core/document.expiry`) and the
//! locked `expired` status contract, on a disposable migrated, fixture-holding,
//! production-seeded database.
//!
//! `BILIBI_DOCUMENT_EXPIRY=disposable DATABASE_URL=… cargo run -p bilibi-document --example expiry-sweep-walkthrough --locked`
use bilibi_authz::grants::Grants;
use bilibi_database::Db;
use bilibi_datetime::TIMEZONE_KEY;
use bilibi_document::{
    Documents, Draft, Patch, Source, ACTIVE, EXPIRED, EXPIRY_SCHEDULE, LIST_STATUS, SERVICE,
};
use bilibi_picklists::{PickLists, ValueUpdate, SERVICE as PICKLISTS_SERVICE};
use bilibi_queue::{Config as QueueConfig, Executor};
use bilibi_schedule::{Reach, Schedule, PRINCIPAL as SCHEDULE_PRINCIPAL, TENANT_RUN};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

macro_rules! write {
    ($db:expr, $app:expr, $scope:expr, $event:expr, |$tx:ident| $body:expr) => {{
        let client = $db.get_mut().await?;
        let mut $tx = $app
            .mutations
            .begin(client, $scope.mutation_context($event))
            .await?;
        let out = $body;
        $tx.commit().await?;
        out
    }};
}

async fn wait_for_occurrence(db: &mut Db, occurrence_id: i64, tenant: i64) -> Result<String> {
    // The queue worker completes the manual run; polling the scheduler here
    // can start an overlapping hourly occurrence and skip this run.
    for _ in 0..150 {
        db.release();
        let row = db
            .get()
            .await?
            .query_opt(
                "SELECT status FROM base_schedule_tenant_runs WHERE occurrence_id = $1 AND tenant_id = $2",
                &[&occurrence_id, &tenant],
            )
            .await?;
        db.release();
        if let Some(row) = row {
            let status: String = row.get(0);
            if !matches!(status.as_str(), "queued" | "running") {
                return Ok(status);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("timed out waiting for occurrence {occurrence_id} in tenant {tenant}").into())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_EXPIRY").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_DOCUMENT_EXPIRY=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    // Give tenant 1 admin desks in companies 1 & 2, and tenant 2 manager a
    // person + desk in company 100 plus document & schedule capabilities.
    db.get().await?.batch_execute(
        "WITH p1 AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'expiry_admin','Expiry Admin','human' WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='admin@example.test' AND u.person_id IS NOT NULL) RETURNING id)
         UPDATE users SET person_id=p1.id FROM p1, user_identities i WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='admin@example.test';
         INSERT INTO user_desks(tenant_id,user_id,company_id)
         SELECT 1,u.id,c FROM users u JOIN user_identities i ON i.id=u.identity_id CROSS JOIN (VALUES(1),(2)) AS cs(c)
         WHERE u.tenant_id=1 AND i.email='admin@example.test' ON CONFLICT DO NOTHING;
         WITH p2 AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 2,'expiry_other_admin','Other Expiry Admin','human' WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=2 AND i.email='manager@other.example.test' AND u.person_id IS NOT NULL) RETURNING id)
         UPDATE users SET person_id=p2.id FROM p2, user_identities i WHERE users.identity_id=i.id AND users.tenant_id=2 AND i.email='manager@other.example.test';
         INSERT INTO user_desks(tenant_id,user_id,company_id)
         SELECT 2,u.id,100 FROM users u JOIN user_identities i ON i.id=u.identity_id
         WHERE u.tenant_id=2 AND i.email='manager@other.example.test' ON CONFLICT DO NOTHING;
         INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING",
    ).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         SELECT 2,u.id,c,true FROM users u JOIN user_identities i ON i.id=u.identity_id
         CROSS JOIN unnest(ARRAY['core.document.view','core.document.manage',$1]) c
         WHERE u.tenant_id=2 AND i.email='manager@other.example.test'
         ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[&TENANT_RUN],
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35565")?;
    let schedule = app.services.get::<Schedule>("base/schedule.store")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let picklists = app.services.get::<PickLists>(PICKLISTS_SERVICE)?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let documents = app.services.get::<Documents>(SERVICE)?;

    // 1. Verify schedule registration and Reach::EachTenant.
    let def = schedule
        .definition(EXPIRY_SCHEDULE)
        .ok_or("core/document.expiry is not registered")?;
    if def.definition().reach != Reach::EachTenant {
        return Err("core/document.expiry must use Reach::EachTenant".into());
    }
    println!("ok   core/document.expiry registered as EachTenant");

    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope: Scope = app.security.guard(db, &login.token).await?;

    // 2. Verify locked `active` and `expired` pick-list values, refuse retiring, and relabel `expired`.
    let values = {
        let client = db.get().await?;
        picklists
            .values(&**client, &scope, LIST_STATUS, false)
            .await?
    };
    db.release();
    let expired_val = values
        .iter()
        .find(|v| v.code == EXPIRED)
        .ok_or("core.document.status is missing 'expired'")?;
    let active_val = values
        .iter()
        .find(|v| v.code == ACTIVE)
        .ok_or("core.document.status is missing 'active'")?;
    if !expired_val.locked || !active_val.locked {
        return Err("active and expired must both be locked".into());
    }
    let retire_err = write!(db, app, scope, "base.picklists.value.retire", |tx| {
        picklists
            .retire(&mut tx, &scope, LIST_STATUS, EXPIRED, expired_val.version)
            .await?
    });
    if retire_err.is_ok() {
        return Err("retiring locked 'expired' status should be refused".into());
    }
    write!(db, app, scope, "base.picklists.value.update", |tx| {
        picklists
            .update(
                &mut tx,
                &scope,
                LIST_STATUS,
                EXPIRED,
                &ValueUpdate {
                    label: "Lapsed".into(),
                    labels: BTreeMap::new(),
                    hint: None,
                    parents: Vec::new(),
                    version: expired_val.version,
                },
            )
            .await?
    })
    .map_err(|errs| format!("picklist update refused: {errs:?}"))?;
    println!("ok   locked active/expired pick-list contract verified and relabeled to Lapsed");

    // 3. Configure company time zones at opposite ends of UTC so the boundary
    // date has already passed in Company 1 (UTC+14) and has not in Company 2 (UTC-11).
    let now = Timestamp::now();
    let east_today = now.in_tz("Pacific/Kiritimati")?.date();
    let west_today = now.in_tz("Pacific/Niue")?.date();
    if east_today <= west_today {
        return Err("expected Pacific/Kiritimati date to be strictly ahead of Pacific/Niue".into());
    }
    let boundary = west_today;
    let yesterday = west_today.yesterday()?;
    let tomorrow = east_today.tomorrow()?;

    let c1 = bilibi_party_ids::OrganisationId::new(1)?;
    let c2 = bilibi_party_ids::OrganisationId::new(2)?;
    write!(db, app, scope, "core.company.timezone", |tx| {
        settings
            .put(
                &mut tx,
                &scope,
                Target::Company(c1),
                TIMEZONE_KEY,
                json!("Pacific/Kiritimati"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &scope,
                Target::Company(c2),
                TIMEZONE_KEY,
                json!("Pacific/Niue"),
            )
            .await?
    });

    app.security
        .sessions
        .choose_company(&**db.get().await?, &scope, Some(1))
        .await?;
    db.release();
    let scope_c1: Scope = app.security.guard(db, &login.token).await?;

    let doc_a = write!(db, app, scope_c1, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope_c1,
            &Draft {
                name: Some("Due in Company 1 (Kiritimati)".into()),
                source: Source::External,
                external_url: Some("https://example.test/doc-a".into()),
                status: Some(ACTIVE.into()),
                expires_on: Some(boundary),
                ..Draft::default()
            },
        )
        .await?);
    let doc_c = write!(db, app, scope_c1, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope_c1,
            &Draft {
                name: Some("Draft past expiry".into()),
                source: Source::External,
                external_url: Some("https://example.test/doc-c".into()),
                status: Some("draft".into()),
                expires_on: Some(yesterday),
                ..Draft::default()
            },
        )
        .await?);
    // A saved expiry date need not have a task. Retry after access returns.
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         VALUES($1,$2,'core.activity.manage',false)
         ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&scope_c1.tenant(), &scope_c1.user()],
        )
        .await?;
    let doc_d = write!(db, app, scope_c1, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope_c1,
            &Draft {
                name: Some("Future expiry".into()),
                source: Source::External,
                external_url: Some("https://example.test/doc-d".into()),
                status: Some(ACTIVE.into()),
                expires_on: Some(tomorrow),
                ..Draft::default()
            },
        )
        .await?);

    let read = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    assert_eq!(
        read["result"]["expiry_reminder"],
        json!({"status":"missing","reason":"no_activity_access"})
    );
    let needs = registry
        .read(
            db,
            &scope_c1,
            "core.document.list",
            &json!({"expiry":"needs_reminder"}),
        )
        .await?;
    assert!(needs["result"]["documents"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == doc_d.id)));
    db.get().await?.execute(
        "UPDATE principal_capabilities SET is_allowed=true WHERE tenant_id=$1 AND user_id=$2 AND capability='core.activity.manage'",
        &[&scope_c1.tenant(), &scope_c1.user()],
    ).await?;
    let retried = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            doc_d.version,
            &Patch {
                expires_on: Some(Some(tomorrow)),
                ..Patch::default()
            }
        )
        .await?);
    let task = retried.expiry_activity_id.ok_or("no task after retry")?;
    // A second retry of the same date must not create a second reminder.
    let retried_again = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            retried.version,
            &Patch {
                expires_on: Some(Some(tomorrow)),
                ..Patch::default()
            }
        )
        .await?);
    assert_eq!(retried_again.expiry_activity_id, Some(task));
    let renamed = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            retried_again.version,
            &Patch {
                name: Some("Future expiry renamed".into()),
                ..Patch::default()
            }
        )
        .await?);
    assert_eq!(renamed.expiry_activity_id, Some(task));
    let read = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    let reminder = &read["result"]["expiry_reminder"];
    assert_eq!(reminder["status"], "open");
    assert_eq!(reminder["activity_id"], task);
    assert_eq!(reminder["assignee_user_id"], scope_c1.user());
    assert!(reminder["due_at"].is_string());
    assert_eq!(reminder["alerts_can_run"], true);

    // Turn off alerts on the task: open with due_at and alerts_can_run=false can both be true.
    let activities = app
        .services
        .get::<bilibi_activity::Activities>(bilibi_activity::SERVICE)?;
    let stored_task = activities.get(db, &scope_c1, task).await?;
    let muted_task = write!(db, app, scope_c1, "core.activity.update", |tx| activities
        .update(
            &mut tx,
            &scope_c1,
            task,
            stored_task.version,
            &bilibi_activity::Patch {
                reminder_minutes: Some(Some(Vec::new())),
                ..bilibi_activity::Patch::default()
            },
        )
        .await?);
    let read_muted = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    assert_eq!(read_muted["result"]["expiry_reminder"]["status"], "open");
    assert_eq!(
        read_muted["result"]["expiry_reminder"]["alerts_can_run"],
        false
    );
    assert!(read_muted["result"]["expiry_reminder"]["due_at"].is_string());

    // Complete the task: status becomes closed, and retrying the same date respects it.
    let _closed_task = write!(db, app, scope_c1, "core.activity.close", |tx| activities
        .close(&mut tx, &scope_c1, task, muted_task.version)
        .await?);
    let read_closed = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    assert_eq!(read_closed["result"]["expiry_reminder"]["status"], "closed");
    let after_closed_retry = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            renamed.version,
            &Patch {
                expires_on: Some(Some(tomorrow)),
                ..Patch::default()
            },
        )
        .await?);
    assert_eq!(after_closed_retry.expiry_activity_id, Some(task));

    // Create a second staff colleague without Activity manage rights to verify
    // Private reminder, rename preservation, Assign cover, date-correction owner
    // preservation, and revocation.
    let colleague_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT u.id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='staff@example.test'",
            &[],
        )
        .await?
        .get(0);
    db.get()
        .await?
        .batch_execute(
            "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'expiry_staff','Sam Staff','human' WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='staff@example.test' AND u.person_id IS NOT NULL) RETURNING id)
             UPDATE users SET person_id=p.id FROM p, user_identities i WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='staff@example.test';",
        )
        .await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,$1,1) ON CONFLICT DO NOTHING",
            &[&colleague_id],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             VALUES(1,$1,'core.document.view',true),(1,$1,'core.document.manage',true),(1,$1,'core.activity.manage',false),(1,$1,'core.activity.view',false)
             ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed",
            &[&colleague_id],
        )
        .await?;
    // Assign cover before sharing must be refused (never silently grant access).
    let refused_cover = documents
        .preview_set_reminder(
            &**db.get().await?,
            &scope_c1,
            doc_d.id,
            after_closed_retry.version,
            Some(colleague_id),
        )
        .await;
    assert!(refused_cover.is_err());
    db.release();
    // Share the document with the colleague (view + manage).
    let shared = write!(db, app, scope_c1, "core.document.share", |tx| documents
        .share(
            &mut tx,
            &scope_c1,
            doc_d.id,
            &bilibi_document::ShareInput {
                user_id: colleague_id,
                can_download: false,
                can_manage: true,
                can_share: false,
                until: None,
                email: false,
            },
        )
        .await?);
    let colleague_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let colleague_scope: Scope = app.security.guard(db, &colleague_login.token).await?;
    // Colleague (a document manager without Activity access) sees Private reminder,
    // and renaming preserves the existing task and owner.
    let colleague_read = registry
        .read(
            db,
            &colleague_scope,
            "core.document.get",
            &json!({"id":doc_d.id}),
        )
        .await?;
    assert_eq!(
        colleague_read["result"]["expiry_reminder"],
        json!({"status":"private"})
    );
    let colleague_renamed = write!(db, app, colleague_scope, "core.document.update", |tx| {
        documents
            .update(
                &mut tx,
                &colleague_scope,
                doc_d.id,
                after_closed_retry.version,
                &Patch {
                    name: Some("Future expiry renamed by colleague".into()),
                    ..Patch::default()
                },
            )
            .await?
    });
    assert_eq!(colleague_renamed.expiry_activity_id, Some(task));
    assert_eq!(colleague_renamed.expiry_user_id, Some(scope_c1.user()));

    // Assign cover to the colleague via core.document.reminder.set.
    let covered = write!(db, app, scope_c1, "core.document.reminder.set", |tx| {
        documents
            .set_reminder(
                &mut tx,
                &scope_c1,
                doc_d.id,
                colleague_renamed.version,
                Some(colleague_id),
            )
            .await?
    });
    let cover_task = covered.expiry_activity_id.ok_or("no cover task")?;
    assert_ne!(cover_task, task);
    assert_eq!(covered.expiry_user_id, Some(colleague_id));
    // Correcting the expiry date preserves the chosen cover owner where eligible.
    let next_week = tomorrow
        .checked_add(jiff::Span::new().days(7))
        .map_err(|_| "next week")?;
    let date_fixed = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            covered.version,
            &Patch {
                expires_on: Some(Some(next_week)),
                ..Patch::default()
            },
        )
        .await?);
    assert_eq!(date_fixed.expiry_user_id, Some(colleague_id));
    assert!(date_fixed.expiry_activity_id.is_some());
    // Revoking the colleague's access drops the task and surfaces the gap in Needs a reminder.
    write!(db, app, scope_c1, "core.document.unshare", |tx| documents
        .unshare(&mut tx, &scope_c1, doc_d.id, shared.grant.id)
        .await?);
    let after_revoke = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    assert_eq!(
        after_revoke["result"]["expiry_reminder"],
        json!({"status":"missing","reason":"access_ended"})
    );
    let needs_after = registry
        .read(
            db,
            &scope_c1,
            "core.document.list",
            &json!({"expiry":"needs_reminder"}),
        )
        .await?;
    assert!(needs_after["result"]["documents"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == doc_d.id)));
    // Clearing the expiry date clears expiry_reminder to null.
    let after_revoke_doc = documents.get(db, &scope_c1, doc_d.id).await?;
    let cleared = write!(db, app, scope_c1, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c1,
            doc_d.id,
            after_revoke_doc.version,
            &Patch {
                expires_on: Some(None),
                ..Patch::default()
            },
        )
        .await?);
    assert!(cleared.expiry_activity_id.is_none());
    let read_cleared = registry
        .read(db, &scope_c1, "core.document.get", &json!({"id":doc_d.id}))
        .await?;
    assert!(read_cleared["result"]["expiry_reminder"].is_null());
    println!("ok   renewal reminders: missing reason, retry idempotency, alerts off, completed, private, cover, revoke, clear");

    // Switch session to Company 2 in tenant 1 to file Doc B there.
    app.security
        .sessions
        .choose_company(&**db.get().await?, &scope_c1, Some(2))
        .await?;
    db.release();
    let scope_c2: Scope = app.security.guard(db, &login.token).await?;
    let doc_b = write!(db, app, scope_c2, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope_c2,
            &Draft {
                name: Some("Not yet due in Company 2 (Niue)".into()),
                source: Source::External,
                external_url: Some("https://example.test/doc-b".into()),
                status: Some(ACTIVE.into()),
                expires_on: Some(boundary),
                ..Draft::default()
            },
        )
        .await?);
    // Restore company 1 on the session.
    app.security
        .sessions
        .choose_company(&**db.get().await?, &scope_c2, Some(1))
        .await?;
    db.release();
    let scope: Scope = app.security.guard(db, &login.token).await?;

    // Create Doc E in tenant 2 (scheduled work withdrawn there).
    let login2 = app
        .user
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope2: Scope = app.security.guard(db, &login2.token).await?;
    app.security
        .sessions
        .choose_company(&**db.get().await?, &scope2, Some(100))
        .await?;
    db.release();
    let scope2: Scope = app.security.guard(db, &login2.token).await?;
    let doc_e = write!(db, app, scope2, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope2,
            &Draft {
                name: Some("Tenant 2 expired doc".into()),
                source: Source::External,
                external_url: Some("https://example.test/doc-e".into()),
                status: Some(ACTIVE.into()),
                expires_on: Some(yesterday),
                ..Draft::default()
            },
        )
        .await?);

    // 4. Tenant 2 withdraws scheduled work (a saved deny); run_now.
    db.get()
        .await?
        .execute(
            "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed) VALUES(2,$1,$2,false)",
            &[&SCHEDULE_PRINCIPAL, &bilibi_schedule::TENANT_WORK],
        )
        .await?;
    db.release();

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            QueueConfig {
                concurrency: 2,
                poll_interval: Duration::from_millis(100),
                ..QueueConfig::default()
            },
        )?
        .run(stopped),
    );

    let sweep_started = Timestamp::now();
    let claim1 = {
        let client = db.get_mut().await?;
        schedule
            .run_now(&mut *client, &scope, EXPIRY_SCHEDULE, Timestamp::now())
            .await?
            .map_err(|r| format!("run_now refused: {}", r.as_str()))?
    };
    db.release();
    let t1_status = wait_for_occurrence(db, claim1.occurrence_id, 1).await?;
    let t2_status = wait_for_occurrence(db, claim1.occurrence_id, 2).await?;
    let sweep_finished = Timestamp::now();
    if t1_status != "succeeded" || t2_status != "not_granted" {
        return Err(format!("unexpected fan-out outcomes: t1={t1_status}, t2={t2_status}").into());
    }

    let after_a = documents.get(db, &scope, doc_a.id).await?;
    let after_b = documents.get(db, &scope, doc_b.id).await?;
    let after_c = documents.get(db, &scope, doc_c.id).await?;
    let after_d = documents.get(db, &scope, doc_d.id).await?;
    let after_e = documents.get(db, &scope2, doc_e.id).await?;
    if after_a.status != EXPIRED || after_a.version != doc_a.version + 1 {
        return Err(format!("Doc A should be expired: {after_a:?}").into());
    }
    let west_before = sweep_started.in_tz("Pacific/Niue")?.date();
    let west_after = sweep_finished.in_tz("Pacific/Niue")?.date();
    if !((after_b.status == ACTIVE && after_b.version == doc_b.version && west_before <= boundary)
        || (after_b.status == EXPIRED
            && after_b.version == doc_b.version + 1
            && west_after > boundary))
    {
        return Err(format!("Doc B has an unexpected status or version: {after_b:?}").into());
    }
    let east_before = sweep_started.in_tz("Pacific/Kiritimati")?.date();
    let east_after = sweep_finished.in_tz("Pacific/Kiritimati")?.date();
    if after_c.status != "draft"
        || !((after_d.status == ACTIVE && east_before <= tomorrow)
            || (after_d.status == EXPIRED && east_after > tomorrow))
        || after_e.status != ACTIVE
    {
        return Err("Doc C/D or withdrawn tenant 2 Doc E changed unexpectedly".into());
    }
    let label = {
        let client = db.get().await?;
        picklists
            .label(&**client, &scope, LIST_STATUS, &after_a.status)
            .await?
            .ok_or("missing label for expired status")?
    };
    db.release();
    if label.text != "Lapsed" || label.retired {
        return Err(format!("expected relabeled 'Lapsed', got {label:?}").into());
    }

    // Verify per-document audit trail for Doc A attributed to System · scheduler.
    let audit_row = db
        .get()
        .await?
        .query_one(
            "SELECT actor_type, actor_id, old_values->>'status', new_values->>'status'
             FROM base_audit_mutations
             WHERE tenant_id = 1 AND auditable_type = 'core.document.document'
               AND auditable_id = $1 AND event = 'updated'
             ORDER BY id DESC LIMIT 1",
            &[&doc_a.id.to_string()],
        )
        .await?;
    if audit_row.get::<_, String>(0) != "system"
        || audit_row.get::<_, Option<String>>(2).as_deref() != Some(ACTIVE)
        || audit_row.get::<_, Option<String>>(3).as_deref() != Some(EXPIRED)
    {
        return Err("missing or mismatched audit mutation on Doc A".into());
    }
    let max_audit_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT coalesce(max(id), 0) FROM base_audit_mutations WHERE tenant_id = 1 AND auditable_type = 'core.document.document'",
            &[],
        )
        .await?
        .get(0);
    println!("ok   first sweep marked Doc A expired (Lapsed), respecting company dates and tenant consent");

    // 5. Idempotent second run writes no new audit row for Doc A.
    let claim2 = {
        let client = db.get_mut().await?;
        schedule
            .run_now(&mut *client, &scope, EXPIRY_SCHEDULE, Timestamp::now())
            .await?
            .map_err(|r| format!("second run_now refused: {}", r.as_str()))?
    };
    db.release();
    let t1_status2 = wait_for_occurrence(db, claim2.occurrence_id, 1).await?;
    if t1_status2 != "succeeded" {
        return Err(format!("second run failed: {t1_status2}").into());
    }
    let new_audits: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id = 1 AND auditable_type = 'core.document.document' AND id > $1 AND auditable_id = $2",
            &[&max_audit_id, &doc_a.id.to_string()],
        )
        .await?
        .get(0);
    if new_audits != 0 {
        return Err(format!("idempotent second run wrote {new_audits} audit row(s)").into());
    }
    println!("ok   second sweep did not expire Doc A again");

    // Renew from the other desk. Yesterday in the filing company stays
    // expired even when the selected company still counts that day as today.
    app.security
        .sessions
        .choose_company(&**db.get().await?, &scope, Some(2))
        .await?;
    db.release();
    let scope_c2 = app.security.guard(db, &login.token).await?;
    let today = Timestamp::now().in_tz("Pacific/Kiritimati")?.date();
    for (doc, date, status, expected) in [
        (&after_a, Some(yesterday), None, EXPIRED),
        (&after_a, Some(boundary), None, EXPIRED),
        (&after_a, Some(today), None, ACTIVE),
        (&after_a, None, None, ACTIVE),
        (&after_a, Some(tomorrow), Some("draft"), "draft"),
        (&after_c, Some(tomorrow), None, "draft"),
    ] {
        let patch = Patch {
            expires_on: Some(date),
            status: status.map(String::from),
            ..Patch::default()
        };
        let client = db.get().await?;
        let (_, preview) = documents
            .preview_update(&**client, &scope_c2, doc.id, doc.version, &patch)
            .await?;
        if preview.status != expected {
            return Err(format!("unexpected renewal preview: {preview:?}").into());
        }
    }
    let renewed = write!(db, app, scope_c2, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope_c2,
            after_a.id,
            after_a.version,
            &Patch {
                expires_on: Some(Some(tomorrow)),
                ..Patch::default()
            },
        )
        .await?);
    if renewed.status != ACTIVE || renewed.expires_on != Some(tomorrow) {
        return Err(format!("renewal did not restore Active: {renewed:?}").into());
    }
    println!("ok   renewing Doc A restored Active using the filing company's day");

    // 6. Simulate missing `expired` pick-list row in tenant 2 and run_now_for_tenant.
    db.get()
        .await?
        .execute(
            "DELETE FROM base_picklist_values WHERE tenant_id = 2 AND list = $1 AND code = $2",
            &[&LIST_STATUS, &EXPIRED],
        )
        .await?;
    let claim_t2 = {
        let client = db.get_mut().await?;
        schedule
            .run_now_for_tenant(&mut *client, &scope2, EXPIRY_SCHEDULE, Timestamp::now())
            .await?
            .map_err(|r| format!("tenant 2 run_now_for_tenant refused: {}", r.as_str()))?
    };
    db.release();
    let t2_manual = wait_for_occurrence(db, claim_t2.occurrence_id, 2).await?;
    if t2_manual != "succeeded" {
        return Err(format!("tenant 2 manual run failed: {t2_manual}").into());
    }
    let after_e2 = documents.get(db, &scope2, doc_e.id).await?;
    if after_e2.status != EXPIRED {
        return Err(
            format!("Doc E should be expired even without picklist row: {after_e2:?}").into(),
        );
    }
    // Editing an unrelated field on Doc E preserves its `expired` status cleanly.
    let updated_e = write!(db, app, scope2, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope2,
            after_e2.id,
            after_e2.version,
            &Patch {
                name: Some("Tenant 2 expired doc (renamed)".into()),
                ..Patch::default()
            },
        )
        .await?);
    if updated_e.status != EXPIRED {
        return Err("updating document lost expired status".into());
    }
    println!("ok   tenant 2 run_now_for_tenant expired Doc E without picklist row and kept status on edit");

    let _ = stop.send(true);
    let _ = worker.await;
    println!("\ncore/document.expiry walkthrough passed");
    Ok(())
}
