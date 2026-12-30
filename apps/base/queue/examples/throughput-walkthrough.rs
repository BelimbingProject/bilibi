//! Manual running-service walkthrough of the executor's claim loop (#542): a
//! slot goes straight to the next waiting job after one ran, waits a poll
//! interval only when nothing was claimed, and a failing job still waits its
//! backoff; the endings loop, after a full batch, tells the next at once.
//! One slot and the default one-second poll interval, so the numbers
//! are the loop's own: before the fix a slot slept a full interval after every
//! job and ran about one job a second. Explicit disposable DB only. The checks
//! fail the executable when the observed state breaks the contract.
use bilibi_authz::{grants::Grants, SystemPrincipalDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::Db;
use bilibi_database::{Error, MutationBoundary, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_queue::{
    Config, Ended, Ending, EndingBinding, EndingFuture, EndingService, Execution, Executor,
    Handler, HandlerBinding, HandlerFuture, HandlerService, Outcome, Queue, Worker, ENDINGS,
    HANDLERS, WORKERS,
};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();

const WORKER: &str = "queue/throughput";
/// Jobs the quick run enqueues. At one job a second they would take 30 s.
const JOBS: i64 = 30;
/// How long a slow job runs.
const SLOW: Duration = Duration::from_secs(1);
/// The system principal the ending hook runs as.
const PRINCIPAL: &str = "queue-throughput";
/// Cancelled jobs whose owner is told: more than one batch of 100.
const ENDED: i64 = 250;

fn allowed(args: Value) -> Result<Value> {
    let mode = args
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("mode"))
        .and_then(Value::as_str);
    if matches!(mode, Some("quick" | "fail" | "cancel" | "slow")) {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}
inventory::submit! { Contribution::new(WORKERS, WORKER, Provenance { module: "base/queue", source: file!(), line: line!() }, &Worker { max_attempts: 3, validate: allowed }) }
inventory::submit! { Contribution::new(VOCABULARY, "queue.throughput-walkthrough", Provenance { module: "base/queue", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[], roles: &[],
    system_principals: &[SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &["companies.update"] }],
}) }
inventory::submit! { Contribution::new(ENDINGS, WORKER, Provenance { module: "base/queue", source: file!(), line: line!() }, &EndingBinding { service: "base/queue.throughput_ended", principal: PRINCIPAL, capability: "companies.update" }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, Provenance { module: "base/queue", source: file!(), line: line!() }, &HandlerBinding { service: "base/queue.throughput", capability: "companies.update" }) }

/// Finishes at once, or fails with a retryable code.
struct Quick;
impl Handler for Quick {
    fn perform<'a>(&'a self, _db: &'a mut Db, _: &'a Execution, args: Value) -> HandlerFuture<'a> {
        Box::pin(async move {
            match args["mode"].as_str() {
                Some("fail") => Outcome::Retry("walkthrough_failure"),
                Some("slow") => {
                    tokio::time::sleep(SLOW).await;
                    Outcome::Completed
                }
                _ => Outcome::Completed,
            }
        })
    }
}

/// The owner's hook: nothing waits on these jobs, so each is simply told.
struct Told;
impl Ending for Told {
    fn ended<'a>(
        &'a self,
        _: &'a mut MutationTransaction<'_>,
        _: &'a Scope,
        _: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

/// A job's state and attempt.
async fn state(client: &tokio_postgres::Client, job: i64) -> Result<(String, i32)> {
    let row = client
        .query_one(
            "SELECT state,attempt FROM base_queue_jobs WHERE id=$1",
            &[&job],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

fn check(label: &str, ok: bool) -> Result<()> {
    println!("{} {label}", if ok { "ok  " } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_QUEUE_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get().await?.batch_execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'companies.update',true) ON CONFLICT DO NOTHING").await?;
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
    // This fixture binary enrols no authenticator (README of base/step_up).
    services
        .get::<bilibi_base::step_up::StepUp>(bilibi_base::step_up::SERVICE)?
        .set_enforced(false);
    services.provide(
        "base/queue.throughput",
        Arc::new(HandlerService(Arc::new(Quick))),
    )?;
    services.provide(
        "base/queue.throughput_ended",
        Arc::new(EndingService(Arc::new(Told))),
    )?;
    let queue = services.get::<Queue>("base/queue.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let actor = authentication
        .authenticate(&**client, 1, 1, String::new())
        .await?;

    println!("== {JOBS} quick jobs, one slot, a one-second poll interval");
    let mut tx = boundary
        .begin(
            &mut client,
            actor.mutation_context("queue.throughput.enqueue"),
        )
        .await?;
    for _ in 0..JOBS {
        queue
            .enqueue_for(&mut tx, &actor, WORKER, json!({"mode":"quick"}))
            .await?;
    }
    tx.commit().await?;
    let executor = Executor::from_services(
        &services,
        &pool,
        Config {
            concurrency: 1,
            poll_interval: Duration::from_secs(1),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(30),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let started = Instant::now();
    let running = tokio::spawn(executor.run(stopped));
    let mut done = 0_i64;
    while started.elapsed() < Duration::from_secs(60) {
        done = client
            .query_one(
                "SELECT count(*) FROM base_queue_jobs WHERE worker_id=$1 AND state='completed'",
                &[&WORKER],
            )
            .await?
            .get(0);
        if done == JOBS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let took = started.elapsed();
    println!("{done} of {JOBS} jobs completed in {took:.2?}");
    check(
        "every job completes, each exactly once",
        done == JOBS
            && client
                .query_one(
                    "SELECT count(*) FROM base_queue_jobs WHERE worker_id=$1 AND attempt<>1",
                    &[&WORKER],
                )
                .await?
                .get::<_, i64>(0)
                == 0,
    )?;
    check(
        "a slot goes straight to the next waiting job: the batch takes a fifth of the time one job a second would",
        took < Duration::from_secs((JOBS / 5) as u64),
    )?;

    println!("== an empty queue is polled, not spun on");
    // Count the slot's UPDATE statements even when they affect no rows.
    // A sequence is visible immediately, without waiting for database statistics.
    client
        .batch_execute(
            "CREATE SEQUENCE queue_walkthrough_idle_updates;
             CREATE FUNCTION queue_walkthrough_count_update() RETURNS trigger
             LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM nextval('queue_walkthrough_idle_updates');
                 RETURN NULL;
             END;
             $$;
             CREATE TRIGGER queue_walkthrough_count_update
             AFTER UPDATE ON base_queue_jobs FOR EACH STATEMENT
             EXECUTE FUNCTION queue_walkthrough_count_update();",
        )
        .await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let updates: i64 = client
        .query_one(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM queue_walkthrough_idle_updates",
            &[],
        )
        .await?
        .get(0);
    println!("{updates} queue updates in 3 idle seconds");
    check(
        "idle, a slot only looks: it opens no claim until there is something to claim",
        updates == 0,
    )?;
    client
        .batch_execute("DROP TRIGGER queue_walkthrough_count_update ON base_queue_jobs")
        .await?;

    println!("== a failing job still waits its backoff");
    let mut tx = boundary
        .begin(
            &mut client,
            actor.mutation_context("queue.throughput.enqueue"),
        )
        .await?;
    let failing = queue
        .enqueue_for(&mut tx, &actor, WORKER, json!({"mode":"fail"}))
        .await?
        .id();
    tx.commit().await?;
    // Wait for its first attempt (an idle slot polls once a second), then
    // look again inside its two-second backoff.
    let mut first = state(&client, failing).await?;
    for _ in 0..100 {
        if first.1 >= 1 && first.0 != "executing" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        first = state(&client, failing).await?;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (again, attempt) = state(&client, failing).await?;
    println!(
        "after its first attempt: {}, attempt {}; a second later: {again}, attempt {attempt}",
        first.0, first.1
    );
    check(
        "it ran once and is retryable: not claimed again before its backoff ends",
        first == ("retryable".to_owned(), 1) && again == "retryable" && attempt == 1,
    )?;
    let mut last = (again, attempt);
    for _ in 0..200 {
        last = state(&client, failing).await?;
        if last.0 == "discarded" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("at the end: {}, attempt {}", last.0, last.1);
    check(
        "retries still run, and the job is discarded after its third attempt",
        last == ("discarded".to_owned(), 3),
    )?;

    let _ = stop.send(true);
    let _ = running.await;

    println!("== more ended jobs than one batch are told without waiting a poll");
    // The fixture administrator grants the hook's principal its capability.
    let admin = authentication
        .authenticate(&**client, 1, 4, String::new())
        .await?;
    services
        .get::<Grants>("base/authz.grants")?
        .set_system(db, &admin, PRINCIPAL, "companies.update", Some(true))
        .await?;
    // No executor runs: enqueue and cancel them through the owner command.
    let mut tx = boundary
        .begin(
            &mut client,
            actor.mutation_context("queue.throughput.enqueue"),
        )
        .await?;
    for _ in 0..ENDED {
        let job = queue
            .enqueue_for(&mut tx, &actor, WORKER, json!({"mode":"cancel"}))
            .await?
            .id();
        bilibi_queue::cancel_for(&mut tx, &actor, job).await?;
    }
    tx.commit().await?;
    let untold = "SELECT count(*) FROM base_queue_jobs WHERE worker_id=$1 AND args->>'mode'='cancel' AND ending IS DISTINCT FROM 'told'";
    let waiting: i64 = client.query_one(untold, &[&WORKER]).await?.get(0);
    // A ten-second poll: before, three batches took two full polls.
    let poll = Duration::from_secs(10);
    let executor = Executor::from_services(
        &services,
        &pool,
        Config {
            concurrency: 1,
            poll_interval: poll,
            lease_seconds: 30,
            max_runtime: Duration::from_secs(30),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let started = Instant::now();
    let running = tokio::spawn(executor.run(stopped));
    let mut left = waiting;
    while started.elapsed() < Duration::from_secs(60) && left > 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        left = client.query_one(untold, &[&WORKER]).await?.get(0);
    }
    let took = started.elapsed();
    let _ = stop.send(true);
    let _ = running.await;
    println!(
        "{} of {waiting} ended jobs told in {took:.2?}",
        waiting - left
    );
    check(
        "every ended job is told, in less than one poll interval",
        waiting >= ENDED && left == 0 && took < poll,
    )?;

    println!("== ten idle slots and a five-second poll: a job does not wait for the poll");
    let executor = Executor::from_services(
        &services,
        &pool,
        Config {
            concurrency: 10,
            poll_interval: Duration::from_secs(5),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(30),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor.run(stopped));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut enqueued = async |mode: &str, count: usize, delay: f64| -> Result<Duration> {
        let mut tx = boundary
            .begin(
                &mut client,
                actor.mutation_context("queue.throughput.enqueue"),
            )
            .await?;
        let mut jobs = Vec::new();
        for _ in 0..count {
            jobs.push(
                queue
                    .enqueue_for(&mut tx, &actor, WORKER, json!({"mode":mode}))
                    .await?
                    .id(),
            );
        }
        tx.sql()
            .execute(
                "UPDATE base_queue_jobs SET available_at=clock_timestamp()+make_interval(secs=>$2) WHERE id=ANY($1)",
                &[&jobs, &delay],
            )
            .await?;
        tx.commit().await?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(20) {
            let left: i64 = client
                .query_one(
                    "SELECT count(*) FROM base_queue_jobs WHERE id=ANY($1) AND state<>'completed'",
                    &[&jobs],
                )
                .await?
                .get(0);
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(started.elapsed())
    };
    let one = enqueued("quick", 1, 0.0).await?;
    println!("one job finished {one:.2?} after its commit");
    check(
        "a committed job wakes the watching slot",
        one < Duration::from_secs(1),
    )?;
    let burst = enqueued("slow", 10, 0.0).await?;
    println!("ten one-second jobs finished in {burst:.2?}");
    check(
        "each slot that takes a job passes the watch on, so ten jobs run together",
        burst < SLOW * 3,
    )?;
    let later = enqueued("quick", 1, 2.0).await?;
    println!("a job due in two seconds finished after {later:.2?}");
    check(
        "a waiting job runs when it is due, not before and not a poll later",
        (Duration::from_millis(1900)..Duration::from_secs(3)).contains(&later),
    )?;
    let _ = stop.send(true);
    let _ = running.await;
    println!("Throughput walkthrough passed.");
    Ok(())
}
