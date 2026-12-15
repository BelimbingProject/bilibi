//! Running proof of migration `base-events-007-default-delivery-upgrade`
//! (`base/events`, issue #1487), separate from product code. Needs
//! `BILIBI_DISPOSABLE_EVENTS_DEMO=yes` and a fresh disposable `DATABASE_URL`:
//!
//! ```text
//! BILIBI_DISPOSABLE_EVENTS_DEMO=yes cargo run -p bilibi-web --example events-default-delivery-upgrade
//! ```
//!
//! Arranges three tenants in the pre-upgrade state (never granted with a
//! pending backlog, granted-then-withdrawn via `Grants::set_system(..., None)`,
//! and granted-withdrawn-regranted), runs `bilibi_database::migrate` to apply
//! `007-default-delivery-upgrade.sql`, and proves against the running Queue
//! executor that:
//! - prior withdrawals become explicit denies (`is_allowed = false`) and stay
//!   blocked after the upgrade;
//! - pre-upgrade pending deliveries on previously ungranted tenants stay held
//!   (`held_at IS NOT NULL`) while new events on the same subject flow normally;
//! - an explicit operator replay releases and delivers held rows while skipping
//!   already-delivered new events;
//! - `subscriber_states` reports `held`, `failing`, and `last_error` through
//!   the bounded `LIMIT 1` lookup.
use bilibi_authz::{grants::Grants, SystemScope};
use bilibi_base::events::{
    Event, EventType, Events, NewEvent, On, ReplayFrom, Subscribe, Subscriber, SubscriberFuture,
    DELIVER, EVENTS, PRINCIPAL, SERVICE, SUBSCRIBERS,
};
use bilibi_base::queue::{Config, Executor};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const NOTED: &str = "core/user.upgrade_noted";
const SUBSCRIBER: &str = "base/authz_agent.upgrade_notes";
static RECEIVED: Mutex<Vec<(i64, String)>> = Mutex::new(Vec::new());

struct Notes;
impl Subscribe for Notes {
    fn handle<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move {
            if event.payload["refuse"] == json!(true) {
                return Err(Error::Conflict);
            }
            RECEIVED
                .lock()
                .expect("received lock")
                .push((event.tenant, event.key.clone()));
            Ok(Vec::new())
        })
    }
}
inventory::submit! { Contribution::new(EVENTS, NOTED, Provenance { module: "core/user", source: file!(), line: line!() }, &EventType { version: 1 }) }
inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "base/authz_agent", source: file!(), line: line!() }, &Subscriber {
    events: &[On { event: NOTED, versions: &[1] }],
    handler: &Notes,
}) }

struct Proof {
    boundary: Arc<MutationBoundary>,
    events: Arc<Events>,
    failures: u32,
}
impl Proof {
    fn check(&mut self, label: &str, ok: bool, detail: String) {
        if !ok {
            self.failures += 1;
        }
        println!("{} {label}: {detail}", if ok { "ok   " } else { "FAIL " });
    }

    async fn record(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: &str,
        key: &str,
        refuse: bool,
    ) -> Result<i64> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("events.upgrade.walkthrough"))
            .await?;
        let recorded = self
            .events
            .record(
                &mut tx,
                NewEvent {
                    name: NOTED,
                    subject,
                    key,
                    payload: json!({"refuse": refuse}),
                },
            )
            .await?;
        tx.commit().await?;
        Ok(recorded.id())
    }

    async fn insert_pre_upgrade_pending(
        &self,
        db: &Db,
        tenant: i64,
        subject: &str,
        key: &str,
    ) -> Result<i64> {
        let client = db.get().await?;
        let id: i64 = client
            .query_one(
                "INSERT INTO base_events(tenant_id,publisher,name,version,subject,event_key,payload,trace_id) \
                 VALUES($1,'core/user',$2,1,$3,$4,'{\"refuse\":false}'::jsonb,'pre-upgrade') RETURNING id",
                &[&tenant, &NOTED, &subject, &key],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO base_events_deliveries(event_id,subscriber) VALUES($1,$2)",
                &[&id, &SUBSCRIBER],
            )
            .await?;
        Ok(id)
    }

    async fn wait_delivered(&self, db: &Db, event_id: i64) -> Result<()> {
        for _ in 0..300 {
            let done: bool = db
                .get()
                .await?
                .query_one(
                    "SELECT delivered_at IS NOT NULL FROM base_events_deliveries WHERE event_id=$1 AND subscriber=$2",
                    &[&event_id, &SUBSCRIBER],
                )
                .await?
                .get(0);
            if done {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Error::Internal)
    }

    async fn wait_error(&self, db: &Db, event_id: i64, expected: &str) -> Result<Option<String>> {
        for _ in 0..300 {
            let code: Option<String> = db
                .get()
                .await?
                .query_one(
                    "SELECT last_error FROM base_events_deliveries WHERE event_id=$1 AND subscriber=$2",
                    &[&event_id, &SUBSCRIBER],
                )
                .await?
                .get(0);
            if code.as_deref() == Some(expected) {
                return Ok(code);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(db
            .get()
            .await?
            .query_one(
                "SELECT last_error FROM base_events_deliveries WHERE event_id=$1 AND subscriber=$2",
                &[&event_id, &SUBSCRIBER],
            )
            .await?
            .get(0))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_EVENTS_DEMO").as_deref() != Ok("yes") {
        eprintln!("refusing: set BILIBI_DISPOSABLE_EVENTS_DEMO=yes and a disposable DATABASE_URL");
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    bilibi_domains::link();
    bilibi_extensions::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_web::verify_composition(db).await?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    // Add tenant 3 and assign reconciled admin roles in tenants 2 and 3.
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "INSERT INTO tenants(id,name) VALUES(3,'Granted Workspace') ON CONFLICT DO NOTHING; \
                 INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
                  VALUES(8,'staff','admin@granted.example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',3) \
                  ON CONFLICT DO NOTHING; \
                 INSERT INTO users(id,tenant_id,identity_id,name) VALUES(8,3,8,'Granted Admin') ON CONFLICT DO NOTHING;",
            )
            .await?;
    }
    db.release();

    let mut services = Services::default();
    services.provide("bootstrap.independent", Arc::new(pool.independent()))?;
    services.provide("bootstrap.background", Arc::new(pool.background()))?;
    services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
    services.install(&modules)?;
    let grants = services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) \
                  SELECT r.tenant_id, CASE r.tenant_id WHEN 2 THEN 5 ELSE 8 END, r.id \
                  FROM roles r WHERE r.tenant_id IN (2,3) AND r.code='admin' \
                  ON CONFLICT DO NOTHING;",
            )
            .await?;
    }
    db.release();

    let auth = services.get::<Authentication>("base/tenancy.authentication")?;
    let (admin1, admin2, admin3) = {
        let client = db.get().await?;
        (
            auth.authenticate(&**client, 1, 4, "upgrade".into()).await?,
            auth.authenticate(&**client, 2, 5, "upgrade".into()).await?,
            auth.authenticate(&**client, 3, 8, "upgrade".into()).await?,
        )
    };
    db.release();

    let events = services.get::<Events>(SERVICE)?;
    let mut proof = Proof {
        boundary: services.get("base/database.mutations")?,
        events: events.clone(),
        failures: 0,
    };

    // Rewind 007 so we arrange exact pre-upgrade state across all 3 tenants,
    // then run the real migration through `bilibi_database::migrate`.
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "DROP INDEX base_events_failing; \
                 ALTER TABLE base_events_deliveries DROP COLUMN held_at; \
                 DELETE FROM bilibi_migrations WHERE version='base-events-007-default-delivery-upgrade';",
            )
            .await?;
    }
    db.release();

    // Tenant 1: never granted, holds two pre-upgrade pending deliveries on `order:10`.
    let old1 = proof
        .insert_pre_upgrade_pending(db, 1, "order:10", "old-1")
        .await?;
    let old2 = proof
        .insert_pre_upgrade_pending(db, 1, "order:10", "old-2")
        .await?;
    db.release();

    // Tenant 2: granted then withdrew on main (`set_system(..., None)` deletes the row).
    grants
        .set_system(db, &admin2, PRINCIPAL, DELIVER, Some(true))
        .await?;
    grants
        .set_system(db, &admin2, PRINCIPAL, DELIVER, None)
        .await?;
    let t2_old = proof
        .insert_pre_upgrade_pending(db, 2, "order:20", "t2-old-1")
        .await?;
    db.release();

    // Tenant 3: granted, withdrew, then re-granted (`is_allowed = true`).
    grants
        .set_system(db, &admin3, PRINCIPAL, DELIVER, Some(true))
        .await?;
    grants
        .set_system(db, &admin3, PRINCIPAL, DELIVER, None)
        .await?;
    grants
        .set_system(db, &admin3, PRINCIPAL, DELIVER, Some(true))
        .await?;
    let t3_old = proof
        .insert_pre_upgrade_pending(db, 3, "order:30", "t3-old-1")
        .await?;
    db.release();

    // Apply `007-default-delivery-upgrade.sql` through the real migration runner.
    bilibi_database::migrate(db, &modules).await?;

    // Check Blocker 1: withdrawal preserved as explicit deny; never-granted allowed; re-granted allowed.
    {
        let client = db.get().await?;
        let t1_row: Option<bool> = client
            .query_opt(
                "SELECT is_allowed FROM authz_system_grants WHERE tenant_id=1 AND principal=$1 AND capability=$2",
                &[&PRINCIPAL, &DELIVER],
            )
            .await?
            .map(|r| r.get(0));
        let t2_row: Option<bool> = client
            .query_opt(
                "SELECT is_allowed FROM authz_system_grants WHERE tenant_id=2 AND principal=$1 AND capability=$2",
                &[&PRINCIPAL, &DELIVER],
            )
            .await?
            .map(|r| r.get(0));
        let t3_row: Option<bool> = client
            .query_opt(
                "SELECT is_allowed FROM authz_system_grants WHERE tenant_id=3 AND principal=$1 AND capability=$2",
                &[&PRINCIPAL, &DELIVER],
            )
            .await?
            .map(|r| r.get(0));
        let t1_allowed = events.delivery_allowed(&**client, &admin1).await?;
        let t2_allowed = events.delivery_allowed(&**client, &admin2).await?;
        let t3_allowed = events.delivery_allowed(&**client, &admin3).await?;
        proof.check(
            "prior withdrawal becomes explicit deny (is_allowed=false)",
            t2_row == Some(false) && !t2_allowed,
            format!("row={t2_row:?}, delivery_allowed={t2_allowed}"),
        );
        proof.check(
            "never-granted tenant gets standing grant with no grant row",
            t1_row.is_none() && t1_allowed,
            format!("row={t1_row:?}, delivery_allowed={t1_allowed}"),
        );
        proof.check(
            "re-granted tenant keeps explicit allow grant",
            t3_row == Some(true) && t3_allowed,
            format!("row={t3_row:?}, delivery_allowed={t3_allowed}"),
        );

        let held_flags: Vec<(i64, bool)> = client
            .query(
                "SELECT event_id, held_at IS NOT NULL FROM base_events_deliveries WHERE event_id=ANY($1) ORDER BY event_id",
                &[&vec![old1, old2, t2_old, t3_old]],
            )
            .await?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        proof.check(
            "pre-upgrade pending deliveries are held for ungranted/withdrawn tenants and unheld for granted tenant",
            held_flags == vec![(old1, true), (old2, true), (t2_old, true), (t3_old, false)],
            format!("{held_flags:?}"),
        );
    }
    db.release();

    // Check subscriber_states before live traffic.
    {
        let client = db.get_mut().await?;
        let states = events.subscriber_states(client, &admin1).await?;
        let state = states
            .iter()
            .find(|s| s.subscriber == SUBSCRIBER)
            .ok_or(Error::NotFound)?;
        proof.check(
            "subscriber_states surfaces pre-upgrade held deliveries",
            state.pending == 2
                && state.held == 2
                && state.failing == 0
                && state.first_pending == Some(old1)
                && state.last_error.is_none(),
            format!(
                "pending={} held={} failing={} first_pending={:?} last_error={:?}",
                state.pending, state.held, state.failing, state.first_pending, state.last_error
            ),
        );
    }
    db.release();

    // Start Queue executor to prove live delivery behavior.
    let executor = Executor::from_services(
        &services,
        &pool,
        Config {
            concurrency: 4,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(60),
        },
    )?;
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(shutdown));

    let live_result: Result<()> = async {
        // Blocker 2: a new event on the SAME subject `order:10` flows normally
        // without draining `#old1` or `#old2`.
        let new1 = proof.record(db, &admin1, "order:10", "new-1", false).await?;
        proof.wait_delivered(db, new1).await?;
        let received_after_new = RECEIVED.lock().expect("received lock").clone();
        let old_still_held: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_events_deliveries WHERE event_id=ANY($1) AND delivered_at IS NULL AND held_at IS NOT NULL",
                &[&vec![old1, old2]],
            )
            .await?
            .get(0);
        proof.check(
            "new event on same subject delivers normally while pre-upgrade backlog stays held",
            received_after_new == vec![(1, "new-1".to_owned())] && old_still_held == 2,
            format!("received={received_after_new:?}, old_still_held={old_still_held}"),
        );
        db.release();

        // Operator explicitly replays from `old1`: delivers `old1` and `old2`
        // in order, skips already-delivered `new1`.
        let replay = events
            .replay(db, &admin1, SUBSCRIBER, ReplayFrom::Event(old1), 1000)
            .await?;
        proof.wait_delivered(db, old1).await?;
        proof.wait_delivered(db, old2).await?;
        let received_after_replay = RECEIVED.lock().expect("received lock").clone();
        let new1_attempts: i32 = db
            .get()
            .await?
            .query_one(
                "SELECT attempts FROM base_events_deliveries WHERE event_id=$1 AND subscriber=$2",
                &[&new1, &SUBSCRIBER],
            )
            .await?
            .get(0);
        db.release();
        let state_after_replay = {
            let client = db.get_mut().await?;
            events
                .subscriber_states(client, &admin1)
                .await?
                .into_iter()
                .find(|s| s.subscriber == SUBSCRIBER)
                .ok_or(Error::NotFound)?
        };
        db.release();
        proof.check(
            "explicit replay releases and delivers held backlog in order without redelivering new1",
            replay.pending == 2
                && received_after_replay
                    == vec![
                        (1, "new-1".to_owned()),
                        (1, "old-1".to_owned()),
                        (1, "old-2".to_owned()),
                    ]
                && new1_attempts == 1
                && state_after_replay.pending == 0
                && state_after_replay.held == 0,
            format!(
                "replay={replay:?}, received={received_after_replay:?}, new1_attempts={new1_attempts}, pending={} held={}",
                state_after_replay.pending, state_after_replay.held
            ),
        );

        // Tenant 2 (withdrawn): new event is refused with `actor_refused` and
        // its pre-upgrade held delivery remains untouched.
        let t2_new = proof
            .record(db, &admin2, "order:20", "t2-new-1", false)
            .await?;
        let t2_err = proof.wait_error(db, t2_new, "actor_refused").await?;
        let t2_old_state: (bool, Option<String>) = {
            let row = db
                .get()
                .await?
                .query_one(
                    "SELECT held_at IS NOT NULL, last_error FROM base_events_deliveries WHERE event_id=$1 AND subscriber=$2",
                    &[&t2_old, &SUBSCRIBER],
                )
                .await?;
            (row.get(0), row.get(1))
        };
        db.release();
        let t2_state = {
            let client = db.get_mut().await?;
            events
                .subscriber_states(client, &admin2)
                .await?
                .into_iter()
                .find(|s| s.subscriber == SUBSCRIBER)
                .ok_or(Error::NotFound)?
        };
        db.release();
        proof.check(
            "withdrawn tenant stays blocked with actor_refused and its held row stays untouched",
            t2_err.as_deref() == Some("actor_refused")
                && t2_old_state == (true, None)
                && t2_state.pending == 2
                && t2_state.held == 1
                && t2_state.failing == 1
                && t2_state.last_error.as_deref() == Some("actor_refused"),
            format!(
                "t2_err={t2_err:?}, t2_old={t2_old_state:?}, pending={} held={} failing={} last_error={:?}",
                t2_state.pending, t2_state.held, t2_state.failing, t2_state.last_error
            ),
        );

        // Non-blocking 1: failing event on tenant 1 surfaces via LIMIT 1 lookup.
        let failing = proof
            .record(db, &admin1, "order:11", "fail-1", true)
            .await?;
        let fail_err = proof
            .wait_error(db, failing, "subscriber_conflict")
            .await?;
        db.release();
        let fail_state = {
            let client = db.get_mut().await?;
            events
                .subscriber_states(client, &admin1)
                .await?
                .into_iter()
                .find(|s| s.subscriber == SUBSCRIBER)
                .ok_or(Error::NotFound)?
        };
        db.release();
        proof.check(
            "failing delivery surfaces last_error via bounded LIMIT 1 lookup",
            fail_err.as_deref() == Some("subscriber_conflict")
                && fail_state.failing == 1
                && fail_state.last_error.as_deref() == Some("subscriber_conflict"),
            format!(
                "fail_err={fail_err:?}, failing={} last_error={:?}",
                fail_state.failing, fail_state.last_error
            ),
        );
        Ok(())
    }
    .await;

    let _ = stop.send(true);
    let _ = worker.await;
    live_result?;

    if proof.failures > 0 {
        println!("{} check(s) failed", proof.failures);
        return Err(Error::Internal);
    }
    Ok(())
}
