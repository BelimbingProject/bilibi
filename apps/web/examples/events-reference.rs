//! Running specimen of events (`base/events`), separate from product
//! code. The reference publisher (`fixtures/containers/event_publisher`) and
//! subscriber (`fixtures/containers/event_subscriber`) are Domain containers
//! that are never mounted in the Platform and never name each other. On a
//! fresh disposable DATABASE_URL, migrated and seeded first (`bilibi-web
//! migrate`, then `BILIBI_ENV=development bilibi-web seed-production`: the
//! Dev instance role keeps grant changes from asking for a second factor
//! nobody enrolled), run the four compositions in this order:
//!
//! ```text
//! cargo run -p bilibi-web --example events-reference                 # 1. nothing mounted
//! cp -r fixtures/containers/event_publisher apps/domains/ && python3 scripts/discover-modules.py
//! cargo run -p bilibi-web --example events-reference                 # 2. publisher only
//! cp -r fixtures/containers/event_subscriber apps/domains/ && python3 scripts/discover-modules.py
//! cargo run -p bilibi-web --example events-reference                 # 3. both
//! rm -r apps/domains/event_publisher && python3 scripts/discover-modules.py
//! cargo run -p bilibi-web --example events-reference                 # 4. subscriber only
//! rm -r apps/domains/event_subscriber && python3 scripts/discover-modules.py && git checkout -- Cargo.lock
//! ```
//!
//! Every composition boots, and every one prints the boot refusals of a
//! subscriber in its publisher's own container and of a malformed event name.
//! Unmounted, the publisher's command is unknown, and the Events page's
//! read is checked on rows written for a subscriber no build mounts (issue
//! 547): a failed check ends the run with an error. With the publisher alone,
//! a receipt records an event with no deliveries. With both, the subscriber
//! is new: the earlier receipt is not delivered to it; a receipt from a
//! supplier it has not onboarded is refused and retried while the return of
//! that receipt waits behind it; once the supplier exists both are delivered
//! in order; receiving a receipt again records nothing; a replay from the
//! first event delivers the earlier receipt and a second replay finds nothing
//! pending. With the subscriber alone, nothing is recorded or delivered.
//!
//! The example drives the publisher through its queue worker ID and reads
//! the subscriber's copy table to show its effects; it names neither crate.
use bilibi_authz::{grants::Grants, SystemScope};
use bilibi_base::events::{
    Event, Events, On, Subscribe, Subscriber, SubscriberFuture, SERVICE, SUBSCRIBERS,
};
use bilibi_base::queue::{Config, Executor, Queue};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{
    Catalog, Consumer, Contribution, Layer, Module, Provenance, Services,
};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const RECEIVED: &str = "event_publisher/receiving.goods_received";
const COMMAND: &str = "event_publisher/receiving-command";
const SUBSCRIBER: &str = "event_subscriber/payables.receipts";

/// Never registered: the payload of the two boot refusals below.
struct Nothing;
impl Subscribe for Nothing {
    fn handle<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a SystemScope,
        _: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
static SAME_CONTAINER: Module = Module {
    id: "event_publisher/audit_trail",
    layer: Layer::Domains,
    dependencies: &["base/events"],
    migrations: &[],
    services: &[],
};
static SAME_CONTAINER_SUBSCRIBER: Contribution = Contribution::new(
    SUBSCRIBERS,
    "event_publisher/audit_trail.receipts",
    Provenance {
        module: "event_publisher/audit_trail",
        source: file!(),
        line: line!(),
    },
    &Subscriber {
        events: &[On {
            event: RECEIVED,
            versions: &[1],
        }],
        handler: &Nothing,
    },
);
static MALFORMED: Module = Module {
    id: "event_subscriber/typo",
    layer: Layer::Domains,
    dependencies: &["base/events"],
    migrations: &[],
    services: &[],
};
static MALFORMED_SUBSCRIBER: Contribution = Contribution::new(
    SUBSCRIBERS,
    "event_subscriber/typo.receipts",
    Provenance {
        module: "event_subscriber/typo",
        source: file!(),
        line: line!(),
    },
    &Subscriber {
        events: &[On {
            event: "goods_received",
            versions: &[1],
        }],
        handler: &Nothing,
    },
);

/// Boot builds the catalog from these contributions; show what it refuses.
fn boot_refusals(modules: &[&'static Module]) {
    for (module, contribution) in [
        (&SAME_CONTAINER, &SAME_CONTAINER_SUBSCRIBER),
        (&MALFORMED, &MALFORMED_SUBSCRIBER),
    ] {
        let mut with = modules.to_vec();
        with.push(module);
        let built = Catalog::build(
            &with,
            inventory::iter::<Consumer>.into_iter().collect(),
            inventory::iter::<Contribution>
                .into_iter()
                .chain([contribution])
                .collect(),
        );
        match built {
            Ok(_) => println!("boot accepted {} (unexpected)", contribution.id),
            Err(error) => println!("boot refuses: {error}"),
        }
    }
}

struct Proof {
    boundary: Arc<MutationBoundary>,
    queue: Arc<Queue>,
    events: Arc<Events>,
    admin: Scope,
}
impl Proof {
    /// Enqueues one publisher command as the admin, as a page or import would.
    async fn command(&self, db: &mut Db, args: Value) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, self.admin.mutation_context("events.reference"))
            .await?;
        self.queue
            .enqueue_for(&mut tx, &self.admin, COMMAND, args)
            .await?;
        tx.commit().await
    }
    async fn receive(
        &self,
        db: &mut Db,
        receipt: &str,
        supplier: &str,
        quantity: &str,
    ) -> Result<()> {
        println!("receive {receipt} from {supplier}");
        self.command(db, json!({"action": "receive", "receipt": receipt, "supplier": supplier, "quantity": quantity}))
            .await
    }
    async fn give_back(&self, db: &mut Db, receipt: &str) -> Result<()> {
        println!("return {receipt}");
        self.command(db, json!({"action": "return", "receipt": receipt}))
            .await
    }
    /// Waits for the publisher's commands to finish.
    async fn commands_done(&self, db: &mut Db) -> Result<()> {
        self.until(db, "publisher commands", async |db: &mut Db| {
            let open: i64 = db.get().await?.query_one(
                "SELECT count(*) FROM base_queue_jobs WHERE worker_id=$1 AND state NOT IN ('completed','cancelled','discarded')",
                &[&COMMAND],
            ).await?.get(0);
            Ok(open == 0)
        }).await
    }
    async fn until(
        &self,
        db: &mut Db,
        what: &str,
        mut done: impl AsyncFnMut(&mut Db) -> Result<bool>,
    ) -> Result<()> {
        for _ in 0..600 {
            if done(db).await? {
                return Ok(());
            }
            // The workers need the connections while the walkthrough waits.
            db.release();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("timed out waiting for {what}");
        Err(Error::Internal)
    }
    async fn state(&self, db: &Db, heading: &str) -> Result<()> {
        let client = db.get().await?;
        let recorded: i64 = client
            .query_one("SELECT count(*) FROM base_events WHERE tenant_id=1", &[])
            .await?
            .get(0);
        println!("-- {heading}: {recorded} event(s) recorded in tenant 1");
        for d in self
            .events
            .deliveries(&**client, &self.admin, 1, false, 500)
            .await?
        {
            println!(
                "   event {} {} v{} {} -> {}{}: attempts {}, {}",
                d.event_id,
                d.name,
                d.version,
                d.subject,
                d.subscriber,
                if d.mounted { "" } else { " (unmounted)" },
                d.attempts,
                match (&d.delivered_at, &d.last_error) {
                    (Some(_), _) => "delivered".to_owned(),
                    (None, Some(error)) => format!("pending, last failure {error}"),
                    (None, None) => "pending".to_owned(),
                }
            );
        }
        Ok(())
    }
    /// The Events page's read (`subscriber_states`) over rows written
    /// directly, since no publisher is mounted: three events for a subscriber
    /// this build does not mount, two delivered and one failing. The rows are
    /// removed again, so the later compositions start as before.
    async fn operator_reads(&self, db: &mut Db) -> Result<()> {
        const GONE: &str = "walkthrough/gone.receipts";
        let client = db.get_mut().await?;
        client.execute(
            "INSERT INTO base_events(tenant_id,publisher,name,version,subject,event_key,payload,trace_id) \
             SELECT 1,'walkthrough/gone','walkthrough/gone.noted',1,'note:1','noted:'||n,'{}'::jsonb,'walkthrough' FROM generate_series(1,3) n",
            &[],
        ).await?;
        let ids: Vec<i64> = client
            .query(
                "SELECT id FROM base_events WHERE tenant_id=1 AND publisher='walkthrough/gone' ORDER BY id",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        client.execute(
            "INSERT INTO base_events_deliveries(event_id,subscriber,attempts,last_error,failed_at,delivered_at) VALUES \
             ($1,$4,1,NULL,NULL,clock_timestamp()),($2,$4,1,NULL,NULL,clock_timestamp()),($3,$4,2,'subscriber_refused',clock_timestamp(),NULL)",
            &[&ids[0], &ids[1], &ids[2], &GONE],
        ).await?;
        let states = self.events.subscriber_states(client, &self.admin).await?;
        let gone = states.iter().find(|state| state.subscriber == GONE);
        let read = gone.is_some_and(|state| {
            !state.mounted
                && state.pending == 1
                && state.failing == 1
                && state.first_pending == Some(ids[2])
                && state.last_error.as_deref() == Some("subscriber_refused")
                && state
                    .last_delivered
                    .is_some_and(|last| last.event_id == ids[1])
                && state.missed == 0
                && !state.missed_more
        });
        println!(
            "{} unmounted subscriber with two receipts and one failing delivery: {:?}",
            if read { "ok   " } else { "FAIL " },
            gone.map(|state| (
                state.pending,
                state.failing,
                state.first_pending,
                state.last_delivered.map(|last| last.event_id)
            ))
        );
        client
            .execute(
                "DELETE FROM base_events_deliveries WHERE subscriber=$1 AND delivered_at IS NULL",
                &[&GONE],
            )
            .await?;
        let states = self.events.subscriber_states(client, &self.admin).await?;
        let dropped = states.iter().all(|state| state.subscriber != GONE);
        println!(
            "{} with nothing pending, the unmounted subscriber is no longer listed",
            if dropped { "ok   " } else { "FAIL " }
        );
        client
            .execute(
                "DELETE FROM base_events_deliveries WHERE subscriber=$1",
                &[&GONE],
            )
            .await?;
        client
            .execute(
                "DELETE FROM base_events WHERE tenant_id=1 AND publisher='walkthrough/gone'",
                &[],
            )
            .await?;
        if read && dropped {
            Ok(())
        } else {
            Err(Error::Internal)
        }
    }
    async fn copy(&self, db: &Db) -> Result<()> {
        let client = db.get().await?;
        for row in client.query("SELECT receipt_number,supplier,quantity::text,returned_event IS NOT NULL FROM event_subscriber_receipts WHERE tenant_id=1 ORDER BY receipt_number", &[]).await? {
            println!(
                "   subscriber's copy: {} from {} quantity {} returned {}",
                row.get::<_, String>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
                row.get::<_, bool>(3)
            );
        }
        Ok(())
    }
    async fn pending(db: &mut Db) -> Result<i64> {
        let client = db.get().await?;
        Ok(client
            .query_one(
                "SELECT count(*) FROM base_events_deliveries WHERE subscriber=$1 AND delivered_at IS NULL",
                &[&SUBSCRIBER],
            )
            .await?
            .get(0))
    }
    async fn onboard(&self, db: &Db, supplier: &str) -> Result<()> {
        println!("subscriber onboards supplier {supplier}");
        db.get().await?.execute(
            "INSERT INTO event_subscriber_suppliers(tenant_id,code) VALUES(1,$1) ON CONFLICT DO NOTHING",
            &[&supplier],
        ).await?;
        Ok(())
    }
    async fn replay(&self, db: &mut Db) -> Result<()> {
        let replay = self
            .events
            .replay(
                db,
                &self.admin,
                SUBSCRIBER,
                bilibi_base::events::ReplayFrom::Event(1),
                1000,
            )
            .await?;
        println!("replay {SUBSCRIBER} from event 1: {replay:?}");
        self.until(db, "replayed deliveries", async |db: &mut Db| {
            Ok(Self::pending(db).await? == 0)
        })
        .await
    }
}

#[tokio::main]
async fn main() -> Result<()> {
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
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let grants = services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let events = services.get::<Events>(SERVICE)?;

    println!("mounted Domain modules: {:?}", bilibi_domains::MODULES);
    println!(
        "mounted event types: {:?}",
        events.event_types().collect::<Vec<_>>()
    );
    println!(
        "mounted subscribers: {:?}",
        events.subscribers().collect::<Vec<_>>()
    );
    boot_refusals(&modules);

    let client = db.get().await?;
    let admin = services
        .get::<Authentication>("base/tenancy.authentication")?
        .authenticate(&**client, 1, 4, "events".into())
        .await?;
    let allowed = events.delivery_allowed(&**client, &admin).await?;
    println!("domain-events delivery allowed by default: {allowed}");
    if !allowed {
        return Err(Error::Forbidden);
    }
    db.release();
    let proof = Proof {
        boundary: services.get("base/database.mutations")?,
        queue: services.get("base/queue.store")?,
        events: events.clone(),
        admin,
    };

    let executor = Executor::from_services(
        &services,
        &pool,
        Config {
            concurrency: 4,
            poll_interval: Duration::from_millis(100),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(60),
        },
    )?;
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(shutdown));

    let publisher = events.event_types().any(|name| name == RECEIVED);
    let subscriber = events.subscribers().any(|key| key == SUBSCRIBER);
    let result = match (publisher, subscriber) {
        (false, _) => {
            println!(
                "publisher command while unmounted: {:?}",
                proof.receive(db, "GRN-0001", "ACME", "12.5").await
            );
            proof
                .state(
                    db,
                    "no publisher mounted: nothing new is recorded or delivered",
                )
                .await?;
            proof.operator_reads(db).await
        }
        (true, false) => {
            proof.receive(db, "GRN-0001", "ACME", "12.5").await?;
            proof.commands_done(db).await?;
            proof.state(db, "recorded with no subscriber mounted").await
        }
        (true, true) => both(db, &proof).await,
    };
    let _ = stop.send(true);
    let _ = worker.await;
    result
}

async fn both(db: &mut Db, proof: &Proof) -> Result<()> {
    proof
        .state(
            db,
            "the subscriber is new: earlier events are not its deliveries",
        )
        .await?;
    proof.onboard(db, "ACME").await?;
    proof.receive(db, "GRN-0002", "GLOBEX", "3").await?;
    // Publisher commands run concurrently; the receipt must exist before its return.
    proof.commands_done(db).await?;
    proof.give_back(db, "GRN-0002").await?;
    proof.receive(db, "GRN-0003", "ACME", "7").await?;
    // Exercise receiving an existing receipt, not two concurrent inserts.
    proof.commands_done(db).await?;
    proof.receive(db, "GRN-0003", "ACME", "7").await?;
    proof.commands_done(db).await?;
    let recorded: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_events WHERE tenant_id=1 AND event_key='received:GRN-0003'",
            &[],
        )
        .await?
        .get(0);
    println!("GRN-0003 received twice: {recorded} event recorded under its key");
    // GRN-0003 is delivered; GRN-0002's receipt is refused at least once.
    proof
        .until(db, "the first refusal", async |db: &mut Db| {
            let client = db.get().await?;
            let failed: i64 = client.query_one(
                "SELECT count(*) FROM base_events_deliveries WHERE subscriber=$1 AND last_error IS NOT NULL AND delivered_at IS NULL",
                &[&SUBSCRIBER],
            ).await?.get(0);
            db.release();
            Ok(failed > 0 && Proof::pending(db).await? == 2)
        })
        .await?;
    proof
        .state(
            db,
            "GLOBEX is unknown: its receipt retries and its return waits behind it",
        )
        .await?;
    proof.copy(db).await?;
    proof.onboard(db, "GLOBEX").await?;
    proof
        .until(db, "the retry", async |db: &mut Db| {
            Ok(Proof::pending(db).await? == 0)
        })
        .await?;
    proof
        .state(db, "after the retry, receipt then return, in order")
        .await?;
    proof.copy(db).await?;
    proof.replay(db).await?;
    proof
        .state(db, "the replay delivered GRN-0001 to the new subscriber")
        .await?;
    proof.copy(db).await?;
    proof.replay(db).await?;
    proof.copy(db).await
}
