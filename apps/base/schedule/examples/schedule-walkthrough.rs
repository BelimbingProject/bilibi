//! Manual walkthrough on a disposable database; no test harness.
//!
//! `dst [key] [instant]` needs no database. It replays the recurrence at
//! controlled clock input (an RFC 3339 instant) so DST gaps and folds can be read
//! directly. Every other mode needs BILIBI_DISPOSABLE_SCHEDULE_DEMO=yes and a
//! disposable PostgreSQL in DATABASE_URL (migrated by `bilibi-web`):
//!
//! * `disable`: installed definitions run; disable, pause, authorization and
//!   audit (Q3).
//! * `prepare`: the operator tenant, with nothing disabled, paused or denied.
//! * `poll [instant]`: one scheduler poll at that clock; prints what it claimed.
//! * `race [instant]`: two separate processes poll the same instant at once.
//! * `coalesce`: a poll hours after the last claim enqueues one occurrence.
//! * `overlap`: a forbid-overlap lease refuses, records a skipped run, and is
//!   released when the job is cancelled.
//! * `each-tenant`: one definition fanned out to every tenant (ADR 17): a
//!   consenting tenant, a withdrawn one, a suspended one and the operator's own;
//!   resume without duplicates, a tenant created later, a slow tenant skipped,
//!   revoked and disabled work cancelled before it starts.
//! * `execute [instant]`: claim, then run the Queue executor so the job goes
//!   through `Schedule::run`; disabling cancels the second job.
//! * `worker`: live scheduler plus executor on the real clock (Ctrl-C stops).
//! * `inspect`: occurrences, run history and job states, redacted.
use bilibi_authz::SystemScope;
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Catalog, Contribution, Provenance, Services};
use bilibi_queue::{
    self as store, Config as ExecutorConfig, Execution, Executor, Handler, HandlerBinding,
    HandlerFuture, HandlerService, Outcome, Queue, Worker, HANDLERS, WORKERS,
};
use bilibi_schedule::{
    recurrence,
    scheduler::{operator_tenant, Config as SchedulerConfig, Poll},
    worker, Definition, Eligibility, Misfire, Overlap, Reach, Refusal, Schedule, Scheduler,
    DEFINITIONS, EXECUTE, PRINCIPAL,
};
use bilibi_tenancy::{Authentication, Scope};
use jiff::{tz::TimeZone, Timestamp};
use serde_json::{json, Value};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// The owner's own arguments: nothing, or how long the work should take.
fn allowlist(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    match (object.len(), object.get("sleep_seconds")) {
        (0, None) => Ok(args),
        (1, Some(seconds)) if seconds.as_u64().is_some_and(|s| s <= 600) => Ok(args),
        _ => Err(Error::Invalid),
    }
}
macro_rules! provenance {
    () => {
        Provenance {
            module: "base/schedule",
            source: file!(),
            line: line!(),
        }
    };
}
const WORKER: &str = "schedule/walkthrough";
inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: 3, validate: |args| worker::validate(args, allowlist) }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: "base/schedule.walkthrough", capability: EXECUTE }) }
macro_rules! definition {
    ($key:literal, $name:literal, $expression:literal, $zone:literal, $overlap:expr, $args:expr) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, provenance!(), &Definition {
            name: $name, expression: $expression, timezone: $zone, task_name: $name, worker: WORKER,
            args: || $args, overlap: $overlap, misfire: Misfire::Coalesce, reach: Reach::Installation, owner_route: None,
        }) }
    };
}
definition!(
    "schedule/walkthrough.fold",
    "Daily 01:30 New York",
    "30 1 * * *",
    "America/New_York",
    Overlap::Forbid,
    json!({})
);
definition!(
    "schedule/walkthrough.gap",
    "Daily 02:30 New York",
    "30 2 * * *",
    "America/New_York",
    Overlap::Forbid,
    json!({})
);
definition!(
    "schedule/walkthrough.hourly",
    "Hourly UTC",
    "0 * * * *",
    "Etc/UTC",
    Overlap::Allow,
    json!({})
);
definition!(
    "schedule/walkthrough.minutely",
    "Every minute",
    "* * * * *",
    "Etc/UTC",
    Overlap::Forbid,
    json!({})
);
definition!(
    "schedule/walkthrough.slow",
    "Every minute, 75 seconds of work",
    "* * * * *",
    "Etc/UTC",
    Overlap::Forbid,
    json!({"sleep_seconds": 75})
);
// The reference each-tenant definition: every minute, forbid overlap, a worker
// that follows the scheduled-worker contract and the tenant capability policy.
const TENANT_WORKER: &str = "schedule/walkthrough-tenant";
const TENANT_KEY: &str = "schedule/walkthrough.each-tenant";
inventory::submit! { Contribution::new(WORKERS, TENANT_WORKER, provenance!(), &Worker { max_attempts: 3, validate: |args| worker::validate(args, allowlist) }) }
inventory::submit! { Contribution::new(HANDLERS, TENANT_WORKER, provenance!(), &HandlerBinding { service: "base/schedule.walkthrough", capability: EXECUTE }) }
inventory::submit! { Contribution::new(bilibi_queue::CAPABILITY_POLICIES, TENANT_WORKER, provenance!(), &bilibi_schedule::TENANT_POLICY) }
inventory::submit! { Contribution::new(DEFINITIONS, TENANT_KEY, provenance!(), &Definition {
    name: "Every minute, in every tenant", expression: "* * * * *", timezone: "Etc/UTC", task_name: "Every minute, in every tenant",
    worker: TENANT_WORKER, args: || json!({}), overlap: Overlap::Forbid, misfire: Misfire::Coalesce, reach: Reach::EachTenant, owner_route: None,
}) }
// #558: an each-tenant definition that allows overlap, for a tenant
// administrator's Run now.
const ALLOW_KEY: &str = "schedule/walkthrough.each-tenant-allow";
inventory::submit! { Contribution::new(DEFINITIONS, ALLOW_KEY, provenance!(), &Definition {
    name: "Every minute, in every tenant, overlap allowed", expression: "* * * * *", timezone: "Etc/UTC", task_name: "Every minute, in every tenant, overlap allowed",
    worker: TENANT_WORKER, args: || json!({}), overlap: Overlap::Allow, misfire: Misfire::Coalesce, reach: Reach::EachTenant, owner_route: None,
}) }
// A keep-period decision, to show it is made per tenant.
const DECIDED_KEY: &str = "schedule/walkthrough.decided";
const KEEP_DAYS: &str = "schedule.walkthrough.keep_days";
inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS, KEEP_DAYS, provenance!(), &bilibi_settings::Setting::Definition(bilibi_settings::Definition {
    value_type: bilibi_settings::ValueType::Integer, scopes: &[bilibi_settings::ScopeKind::Tenant], default: || json!(30), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(3_650.0), validator: None, editor: None,
})) }
inventory::submit! { Contribution::new(bilibi_schedule::DECISIONS, DECIDED_KEY, provenance!(), &bilibi_schedule::Decision {
    deletes: "walkthrough records", periods: &[KEEP_DAYS],
}) }
inventory::submit! { Contribution::new(DEFINITIONS, DECIDED_KEY, provenance!(), &Definition {
    name: "Every minute, waiting for a keep period", expression: "* * * * *", timezone: "Etc/UTC", task_name: "Every minute, waiting for a keep period",
    worker: TENANT_WORKER, args: || json!({}), overlap: Overlap::Allow, misfire: Misfire::Coalesce, reach: Reach::EachTenant, owner_route: None,
}) }
const KEYS: [&str; 8] = [
    TENANT_KEY,
    ALLOW_KEY,
    DECIDED_KEY,
    "schedule/walkthrough.fold",
    "schedule/walkthrough.gap",
    "schedule/walkthrough.hourly",
    "schedule/walkthrough.minutely",
    "schedule/walkthrough.slow",
];

/// The tenant whose each-tenant work takes 75 seconds; 0 means none.
static SLOW_TENANT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// The owner's handler: everything scheduled goes through `Schedule::run`.
struct Walkthrough {
    schedule: OnceLock<Arc<Schedule>>,
    proof: Option<Arc<Proof>>,
}
struct Proof {
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
impl Handler for Walkthrough {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(schedule) = self.schedule.get() else {
                return Outcome::Retry("walkthrough_not_ready");
            };
            let outcome = schedule
                .run(db, execution, args, async move |db, args| {
                    if let Some(proof) = &self.proof {
                        proof.started.notify_one();
                        proof.resume.notified().await;
                        let Ok(client) = db.get().await else {
                            return Outcome::Retry("walkthrough_database_unavailable");
                        };
                        if client.simple_query("SELECT 1").await.is_err() {
                            return Outcome::Retry("walkthrough_database_unavailable");
                        }
                        db.release();
                    }
                    let mut seconds = args["sleep_seconds"].as_u64().unwrap_or(0);
                    // The each-tenant walkthrough makes one tenant slow.
                    if SLOW_TENANT.load(std::sync::atomic::Ordering::Relaxed) == execution.tenant()
                    {
                        seconds = 75;
                    }
                    println!(
                        "  handler job={} attempt={} as {:?} working {seconds}s",
                        execution.job_id,
                        execution.attempt,
                        execution.identity()
                    );
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    Outcome::Completed
                })
                .await;
            println!("  handler job={} -> {outcome:?}", execution.job_id);
            outcome
        })
    }
}

/// A private owner so the walkthrough needs no HTTP host or fixture session.
fn show(zone: &TimeZone, at: Timestamp) -> String {
    format!(
        "{at} ({})",
        at.to_zoned(zone.clone()).strftime("%Y-%m-%d %H:%M %Z")
    )
}
fn replay(schedule: &Schedule, key: &str, now: Timestamp) {
    let item = schedule.definition(key).expect("registered key");
    let zone = item.zone();
    println!("  now      {}", show(zone, now));
    for (label, result) in [
        ("previous", item.previous(now)),
        ("next    ", item.next(now)),
    ] {
        match result {
            Ok(at) => println!("  {label} {}", show(zone, at)),
            Err(error) => println!("  {label} {error}"),
        }
    }
}

fn dst(schedule: &Schedule, args: &[String]) -> Result<()> {
    if let [key, instant] = args {
        replay(schedule, key, instant.parse().map_err(|_| Error::Invalid)?);
        return Ok(());
    }
    let ts = |text: &str| -> Timestamp { text.parse().expect("instant") };
    println!("== Fold: US clocks fall back 2026-11-01 02:00 EDT -> 01:00 EST (06:00Z); 01:30 happens twice");
    for (note, now) in [
        ("before the first 01:30", "2026-11-01T05:29:00Z"),
        ("exactly the first 01:30 (EDT)", "2026-11-01T05:30:00Z"),
        ("between the repeats", "2026-11-01T05:45:00Z"),
        ("exactly the second 01:30 (EST)", "2026-11-01T06:30:00Z"),
        ("after the second", "2026-11-01T06:31:00Z"),
    ] {
        println!("{note}  [schedule/walkthrough.fold]");
        replay(schedule, "schedule/walkthrough.fold", ts(now));
    }
    println!("\n== Gap: US clocks spring forward 2026-03-08 02:00 EST -> 03:00 EDT (07:00Z); 02:30 never happens");
    for (note, now) in [
        ("before the gap", "2026-03-08T06:59:00Z"),
        ("after clocks resume", "2026-03-08T07:00:00Z"),
        ("midday after the skipped day", "2026-03-08T16:00:00Z"),
    ] {
        println!("{note}  [schedule/walkthrough.gap]");
        replay(schedule, "schedule/walkthrough.gap", ts(now));
    }
    println!("\n== Wall-clock resolution of the same minutes");
    let zone = TimeZone::get("America/New_York").map_err(|_| Error::Invalid)?;
    for wall in [
        "2026-11-01T01:30:00",
        "2026-03-08T02:30:00",
        "2026-06-01T02:30:00",
    ] {
        println!(
            "  {wall} => {:?}",
            recurrence::resolve(&zone, wall.parse().expect("wall")).map_err(|_| Error::Invalid)?
        );
    }
    println!("\n== Cron grammar: what a contribution may say");
    for expression in [
        "*/15 9-17 * * mon-fri",
        "0 0 29 2 *",
        "0 0 31 2 *",
        "@daily",
        "0 0 * *",
        "60 * * * *",
        "0 0 L * *",
    ] {
        match bilibi_schedule::cron::Cron::parse(expression) {
            Ok(_) => println!("  {expression:<24} accepted"),
            Err(error) => println!("  {expression:<24} refused: {error}"),
        }
    }
    Ok(())
}

async fn switches(services: &Services, db: &mut bilibi_database::Db) -> Result<()> {
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get_mut().await?;
    client.batch_execute("INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING; DELETE FROM base_schedule_choices; DELETE FROM base_schedule_suppressions").await?;
    let now: Timestamp = "2026-11-01T05:45:00Z".parse().map_err(|_| Error::Invalid)?;
    let fold = "schedule/walkthrough.fold";
    // User 4 is the tenant-1 administrator (operator tenant, grant_all); user 1 is
    // an operator-tenant manager with no schedule grant; user 5 is in tenant 2.
    let admin = authentication
        .authenticate(&**client, 1, 4, String::new())
        .await?;
    let manager = authentication
        .authenticate(&**client, 1, 1, String::new())
        .await?;
    let outsider = authentication
        .authenticate(&**client, 2, 5, String::new())
        .await?;
    let table = |tasks: &[bilibi_schedule::Task]| {
        for task in tasks {
            println!(
                "  {:<28} disabled={} suppressed={} denied={:?} next_due={}",
                task.key,
                task.disabled,
                task.suppressed,
                task.denied,
                task.next_due_at.map_or("-".into(), |at| at.to_string())
            );
        }
    };
    println!("== Every installed definition runs (clock {now})");
    table(&schedule.tasks(&**client, &admin, now).await?);
    assert_eq!(
        schedule.eligibility(&**client, fold, None).await?,
        Eligibility::Eligible
    );

    println!("\n== Authorization: refusals write nothing");
    println!(
        "manager disable -> {:?}",
        schedule
            .set_enabled(client, &manager, fold, false)
            .await
            .map_err(|e| e.to_string())
    );
    println!(
        "outsider list   -> {:?}",
        schedule
            .tasks(&**client, &outsider, now)
            .await
            .map(|t| t.len())
            .map_err(|e| e.to_string())
    );
    println!(
        "unknown key     -> {:?}",
        schedule
            .set_enabled(client, &admin, "no/such.key", false)
            .await
            .map_err(|e| e.to_string())
    );

    println!("\n== Pause and disable are separate choices");
    println!(
        "suppress          -> changed={}",
        schedule.suppress(client, &admin, fold).await?
    );
    println!(
        "suppress again    -> changed={} (no audit row)",
        schedule.suppress(client, &admin, fold).await?
    );
    println!(
        "eligibility(fold) = {:?}",
        schedule.eligibility(&**client, fold, None).await?
    );
    println!(
        "resume            -> changed={}",
        schedule.resume(client, &admin, fold).await?
    );
    println!(
        "disable           -> changed={}",
        schedule.set_enabled(client, &admin, fold, false).await?
    );
    println!(
        "disable again     -> changed={} (no audit row)",
        schedule.set_enabled(client, &admin, fold, false).await?
    );
    // The row holds only the key, so an update that changes the job keeps it.
    assert_eq!(
        schedule.eligibility(&**client, fold, None).await?,
        Eligibility::Disabled
    );
    println!(
        "enable            -> changed={}",
        schedule.set_enabled(client, &admin, fold, true).await?
    );
    assert_eq!(
        schedule.eligibility(&**client, fold, None).await?,
        Eligibility::Eligible
    );

    println!("\n== Evidence");
    for row in client.query("SELECT event,auditable_type,new_values::text FROM base_audit_mutations WHERE auditable_type LIKE 'base/schedule.%' ORDER BY id", &[]).await? {
        println!("  audit mutation {} {} {}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2));
    }
    for row in client
        .query(
            "SELECT event FROM base_audit_actions WHERE event LIKE 'schedule.%' ORDER BY id",
            &[],
        )
        .await?
    {
        println!("  audit action   {}", row.get::<_, String>(0));
    }
    Ok(())
}

async fn admin(services: &Services, db: &Db) -> Result<(Arc<Schedule>, Scope)> {
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get().await?;
    // User 4 is the tenant-1 administrator (grant_all) and tenant 1 the operator.
    let admin = authentication
        .authenticate(&**client, 1, 4, String::new())
        .await?;
    Ok((schedule, admin))
}
/// Each mode starts from no walkthrough state and only the definitions it is
/// about; the others are disabled so their refusals stay out of
/// the picture.
async fn only(services: &Services, db: &mut Db, keys: &[&str]) -> Result<()> {
    let (schedule, admin) = admin(services, db).await?;
    let client = db.get_mut().await?;
    client.batch_execute("DELETE FROM base_schedule_occurrences; DELETE FROM base_schedule_runs; DELETE FROM base_queue_jobs WHERE worker_id IN ('schedule/walkthrough','schedule/walkthrough-tenant','base/schedule-fan-out')").await?;
    for key in KEYS {
        schedule
            .set_enabled(client, &admin, key, keys.contains(&key))
            .await?;
    }
    Ok(())
}
fn show_poll(label: &str, poll: &Poll) {
    println!("{label}: tenant={:?} settled={}", poll.tenant, poll.settled);
    for (key, at, job) in &poll.claimed {
        println!("  claimed  {key} intended_at={at} job={job}");
    }
    let mut ineligible = 0;
    for (key, at, refusal) in &poll.refused {
        match refusal {
            Refusal::Disabled | Refusal::Suppressed => ineligible += 1,
            _ => println!("  refused  {key} intended_at={at} {}", refusal.as_str()),
        }
    }
    if ineligible > 0 {
        println!("  ({ineligible} definitions not enabled for this mode)");
    }
    for (key, reason) in &poll.failed {
        println!("  failed   {key} {reason}");
    }
}
async fn occurrences(db: &Db, key: Option<&str>) -> Result<()> {
    let client = db.get().await?;
    for row in client.query("SELECT id,key,intended_at,trigger,state,job_id,overlap_key,started_at IS NOT NULL,finished_at IS NOT NULL FROM base_schedule_occurrences WHERE $1::text IS NULL OR key=$1 ORDER BY id", &[&key]).await? {
        println!(
            "  occurrence {} {} intended_at={} {} state={} job={:?} lease={:?} started={} finished={}",
            row.get::<_, i64>(0), row.get::<_, String>(1), Timestamp::try_from(row.get::<_, std::time::SystemTime>(2)).unwrap_or(Timestamp::UNIX_EPOCH), row.get::<_, String>(3),
            row.get::<_, String>(4), row.get::<_, Option<i64>>(5), row.get::<_, Option<String>>(6),
            row.get::<_, bool>(7), row.get::<_, bool>(8)
        );
    }
    Ok(())
}
async fn history(schedule: &Schedule, db: &Db, admin: &Scope, key: Option<&str>) -> Result<()> {
    let client = db.get().await?;
    for run in schedule.runs(&**client, admin, key, 50).await? {
        println!(
            "  run {} {} {:?} status={} started_at={} runtime_ms={:?} excerpt={:?} job={:?} attempt={:?} by={:?}/{:?}",
            run.id, run.key, run.trigger, run.status, run.started_at, run.runtime_ms, run.output_excerpt,
            run.job_id, run.attempt, run.triggered_by_user_id, run.triggered_by_name
        );
    }
    Ok(())
}
async fn jobs(db: &Db) -> Result<()> {
    let client = db.get().await?;
    for row in client.query("SELECT id,worker_id,actor_kind,system_principal,actor_id,state,attempt,failure_code FROM base_queue_jobs WHERE worker_id=$1 ORDER BY id", &[&WORKER]).await? {
        println!(
            "  job {} {} actor={}:{} state={} attempt={} failure={:?}",
            row.get::<_, i64>(0), row.get::<_, String>(1), row.get::<_, String>(2),
            row.get::<_, Option<String>>(3).unwrap_or_else(|| row.get::<_, i64>(4).to_string()),
            row.get::<_, String>(5), row.get::<_, i32>(6), row.get::<_, Option<String>>(7)
        );
    }
    Ok(())
}

async fn prepare(db: &Db) -> Result<()> {
    let client = db.get().await?;
    client.batch_execute("INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING; DELETE FROM base_schedule_occurrences; DELETE FROM base_schedule_runs; DELETE FROM base_schedule_suppressions; DELETE FROM base_schedule_choices; DELETE FROM authz_system_grants WHERE principal='scheduler'; DELETE FROM base_queue_jobs WHERE worker_id IN ('schedule/walkthrough','schedule/walkthrough-tenant','base/schedule-fan-out')").await?;
    println!("operator tenant 1; every walkthrough definition runs, and {PRINCIPAL:?} holds {EXECUTE} as installed");
    Ok(())
}
async fn poll(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
    now: Timestamp,
) -> Result<Poll> {
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let scheduler = Scheduler::new(pool, schedule, SchedulerConfig::default())?;
    let report = scheduler.poll(db, now).await?;
    show_poll(
        &format!("poll pid={} now={now}", std::process::id()),
        &report,
    );
    Ok(report)
}
fn race(now: Timestamp) -> Result<()> {
    let exe = std::env::current_exe().map_err(|_| Error::Internal)?;
    println!("== Two app processes poll the same instant {now} at once (minutely only)");
    let children: Vec<_> = (0..2)
        .map(|_| {
            std::process::Command::new(&exe)
                .args(["poll", &now.to_string()])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .map_err(|_| Error::Internal)
        })
        .collect::<Result<_>>()?;
    for child in children {
        let output = child.wait_with_output().map_err(|_| Error::Internal)?;
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    println!("exactly one row, whichever process got there first:");
    Ok(())
}
async fn coalesce(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
) -> Result<()> {
    let key = "schedule/walkthrough.hourly";
    let first: Timestamp = "2026-06-01T09:10:00Z".parse().map_err(|_| Error::Invalid)?;
    let later: Timestamp = "2026-06-01T14:40:00Z".parse().map_err(|_| Error::Invalid)?;
    only(services, db, &[key]).await?;
    println!("== Coalesced misfire for {key} (0 * * * * UTC, overlap allowed)");
    poll(pool, services, db, first).await?;
    println!("-- the app is down for five hours; 10:00, 11:00, 12:00 and 13:00 are missed");
    poll(pool, services, db, later).await?;
    println!("-- a second poll at the same clock claims nothing new");
    poll(pool, services, db, later).await?;
    occurrences(db, Some(key)).await
}
async fn overlap(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
) -> Result<()> {
    let key = "schedule/walkthrough.slow";
    let (schedule, admin) = admin(services, db).await?;
    let first: Timestamp = "2026-06-02T08:00:30Z".parse().map_err(|_| Error::Invalid)?;
    let next: Timestamp = "2026-06-02T08:01:30Z".parse().map_err(|_| Error::Invalid)?;
    only(services, db, &[key]).await?;
    println!("== Forbid overlap for {key}: no executor runs here, so the first job stays queued");
    let report = poll(pool, services, db, first).await?;
    let job = report.claimed.first().map(|c| c.2).ok_or(Error::Internal)?;
    println!(
        "-- next minute: the lease is held, the occurrence is refused and recorded as skipped"
    );
    poll(pool, services, db, next).await?;
    poll(pool, services, db, next).await?;
    let skipped_audits: Vec<(String, i64, Option<String>, Value)> = db
        .get()
        .await?
        .query(
            "SELECT actor_type,actor_id,system_principal,payload FROM base_audit_actions WHERE event='schedule.run.skipped' AND payload->>'key'=$1 ORDER BY id",
            &[&key],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    println!(
        "  schedule.run.skipped audit rows: {}",
        skipped_audits.len()
    );
    if skipped_audits.len() != 1
        || skipped_audits[0].0 != "system"
        || skipped_audits[0].1 != 0
        || skipped_audits[0].2.as_deref() != Some("scheduler")
        || skipped_audits[0].3["key"] != key
        || skipped_audits[0].3["intended_time"] != "2026-06-02T08:01:00Z"
        || skipped_audits[0].3["reason"] != "overlap"
        || skipped_audits[0].3["result"] != "refused"
    {
        return Err(Error::Internal);
    }
    println!("-- the operator cancels job {job} through Queue; the next poll reconciles the lease");
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let mut tx = boundary
        .begin(
            &mut client,
            admin.mutation_context("schedule.walkthrough.cancel"),
        )
        .await?;
    let state = store::cancel_for(&mut tx, &admin, job).await?;
    tx.commit().await?;
    println!("  job {job} -> {state:?}");
    poll(pool, services, db, next).await?;
    occurrences(db, Some(key)).await?;
    history(&schedule, db, &admin, Some(key)).await
}
/// Runs the Queue executor for a few seconds: the walkthrough's private host.
async fn execute_for(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    seconds: u64,
) -> Result<()> {
    let executor = Executor::from_services(
        services,
        pool,
        ExecutorConfig {
            concurrency: 2,
            poll_interval: Duration::from_millis(300),
            lease_seconds: 10,
            max_runtime: Duration::from_secs(60),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(stopped));
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    let _ = stop.send(true);
    worker.await.map_err(|_| Error::Internal)?
}
async fn heartbeat_proof(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
    proof: &Proof,
) -> Result<()> {
    let key = "schedule/walkthrough.minutely";
    let (schedule, admin) = admin(services, db).await?;
    only(services, db, &[key]).await?;
    let claimed = schedule
        .run_now(db.get_mut().await?, &admin, key, Timestamp::now())
        .await?
        .map_err(|_| Error::Internal)?;
    let id = claimed.job.id();
    db.release();
    pool.resize(1);
    let executor = Executor::from_services(
        services,
        pool,
        ExecutorConfig {
            concurrency: 1,
            poll_interval: Duration::from_millis(100),
            lease_seconds: 3,
            max_runtime: Duration::from_secs(15),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(stopped));
    tokio::time::timeout(Duration::from_secs(7), proof.started.notified())
        .await
        .map_err(|_| Error::Internal)?;
    let observer = pool.clone();
    let observed = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(7), async move {
            loop {
                let unit = observer.open();
                let client = unit.get().await?;
                let renewed: bool = client.query_one(
                    "SELECT state='executing' AND lease_expires_at > attempted_at + interval '4 seconds' FROM base_queue_jobs WHERE id=$1",
                    &[&id],
                ).await?.get(0);
                drop(unit);
                if renewed {
                    return Ok::<(), Error>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.map_err(|_| Error::Internal)?
    }).await.map_err(|_| Error::Internal)?;
    proof.resume.notify_one();
    observed?;
    tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let client = db.get().await?;
            let state: String = client
                .query_one("SELECT state FROM base_queue_jobs WHERE id=$1", &[&id])
                .await?
                .get(0);
            db.release();
            if state == "completed" {
                return Ok::<(), Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| Error::Internal)??;
    let _ = stop.send(true);
    worker.await.map_err(|_| Error::Internal)??;
    println!("one-slot scheduled heartbeat, read and completion succeeded");
    Ok(())
}
async fn execute(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
    now: Timestamp,
) -> Result<()> {
    let key = "schedule/walkthrough.minutely";
    let (schedule, admin) = admin(services, db).await?;
    only(services, db, &[key]).await?;
    println!(
        "== Claim at {now}, then execute through the Queue executor as the scheduler principal"
    );
    poll(pool, services, db, now).await?;
    execute_for(pool, services, 3).await?;
    println!("-- run-now by the operator is a manual occurrence, run by the scheduler principal");
    let client = db.get_mut().await?;
    let claimed = schedule
        .run_now(client, &admin, key, now)
        .await?
        .map_err(|_| Error::Internal)?;
    let row = client
        .query_one(
            "SELECT actor_kind,system_principal FROM base_queue_jobs WHERE id=$1",
            &[&claimed.job.id()],
        )
        .await?;
    let (kind, principal): (String, Option<String>) = (row.get(0), row.get(1));
    println!(
        "  run-now claimed job={} {:?} actor={kind}:{principal:?}",
        claimed.job.id(),
        claimed.trigger
    );
    if kind != "system" || principal.as_deref() != Some(PRINCIPAL) {
        return Err(Error::Internal);
    }
    db.release();
    execute_for(pool, services, 3).await?;
    let later: Timestamp = now
        .checked_add(jiff::Span::new().minutes(1))
        .map_err(|_| Error::Invalid)?;
    println!("-- a claim disabled before it starts is cancelled, not run");
    poll(pool, services, db, later).await?;
    let client = db.get_mut().await?;
    schedule.set_enabled(client, &admin, key, false).await?;
    db.release();
    execute_for(pool, services, 3).await?;
    let client = db.get_mut().await?;
    schedule.set_enabled(client, &admin, key, true).await?;
    db.release();
    println!("-- evidence");
    jobs(db).await?;
    occurrences(db, Some(key)).await?;
    history(&schedule, db, &admin, Some(key)).await
}

/// Tenants the each-tenant walkthrough uses, by name; created on first use.
async fn walkthrough_tenant(db: &Db, name: &str, status: &str) -> Result<i64> {
    let client = db.get().await?;
    if let Some(row) = client
        .query_opt("SELECT id FROM tenants WHERE name=$1", &[&name])
        .await?
    {
        client
            .execute(
                "UPDATE tenants SET status=$2, \
                 suspended_at=CASE WHEN $2='suspended' THEN now() END, \
                 suspension_reason=CASE WHEN $2='suspended' THEN 'walkthrough' END WHERE name=$1",
                &[&name, &status],
            )
            .await?;
        return Ok(row.get(0));
    }
    let tenant = bilibi_tenancy::provision_tenant(&**client, name).await?;
    client
        .execute(
            "UPDATE tenants SET status=$2, \
             suspended_at=CASE WHEN $2='suspended' THEN now() END, \
             suspension_reason=CASE WHEN $2='suspended' THEN 'walkthrough' END WHERE id=$1",
            &[&tenant.id, &status],
        )
        .await?;
    Ok(tenant.id)
}
/// A tenant administrator's consent: `Some(false)` withdraws it, `None` returns
/// to the default, which is on. Production does this through
/// `Grants::set_system` as that tenant's administrator; the walkthrough writes
/// the row so it needs no second signed-in person.
async fn consent(db: &Db, tenant: i64, allowed: Option<bool>) -> Result<()> {
    let client = db.get().await?;
    let capability = bilibi_schedule::TENANT_WORK;
    match allowed {
        Some(allowed) => client.execute(
            "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed) VALUES($1,$2,$3,$4) ON CONFLICT (tenant_id,principal,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed",
            &[&tenant, &PRINCIPAL, &capability, &allowed],
        ).await?,
        None => client.execute(
            "DELETE FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3",
            &[&tenant, &PRINCIPAL, &capability],
        ).await?,
    };
    Ok(())
}
async fn tenant_runs(db: &Db) -> Result<()> {
    let client = db.get().await?;
    for row in client.query("SELECT r.id,r.occurrence_id,t.name,r.tenant_id,r.status,r.code,r.job_id,r.started_at IS NOT NULL FROM base_schedule_tenant_runs r JOIN tenants t ON t.id=r.tenant_id WHERE r.key=$1 ORDER BY r.occurrence_id,r.tenant_id", &[&TENANT_KEY]).await? {
        println!(
            "  occurrence {} tenant {} ({}) status={} code={:?} job={:?} started={}",
            row.get::<_, i64>(1), row.get::<_, i64>(3), row.get::<_, String>(2), row.get::<_, String>(4),
            row.get::<_, Option<String>>(5), row.get::<_, Option<i64>>(6), row.get::<_, bool>(7)
        );
    }
    for row in client.query("SELECT tenant_id,state,failure_code FROM base_queue_jobs WHERE worker_id=$1 ORDER BY id", &[&TENANT_WORKER]).await? {
        println!(
            "  job tenant={} state={} failure={:?}",
            row.get::<_, i64>(0), row.get::<_, String>(1), row.get::<_, Option<String>>(2)
        );
    }
    Ok(())
}
/// One executor slot that sleeps `pause` between jobs, so the tenant jobs the
/// fan-out has just queued are still waiting while the walkthrough changes
/// consent, suspends a tenant or disables the definition.
fn slow_executor(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    pause: Duration,
) -> Result<Arc<Executor>> {
    Executor::from_services(
        services,
        pool,
        ExecutorConfig {
            concurrency: 1,
            poll_interval: pause,
            lease_seconds: 30,
            max_runtime: Duration::from_secs(120),
        },
    )
}
async fn each_tenant(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
) -> Result<()> {
    let (schedule, admin) = admin(services, db).await?;
    only(services, db, &[TENANT_KEY]).await?;
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING",
            )
            .await?;
    }
    // The operator tenant consents as installed, and so does every other one.
    let consenting = walkthrough_tenant(db, "Walkthrough consenting", "active").await?;
    let withdrawn = walkthrough_tenant(db, "Walkthrough withdrawn", "active").await?;
    let suspended = walkthrough_tenant(db, "Walkthrough suspended", "active").await?;
    for (tenant, allowed) in [
        (consenting, None),
        (withdrawn, Some(false)),
        (suspended, None),
        (2, Some(false)),
    ] {
        consent(db, tenant, allowed).await?;
    }
    walkthrough_tenant(db, "Walkthrough suspended", "suspended").await?;
    println!("== Tenants: 1 operator, {consenting} consenting, {withdrawn} withdrawn, {suspended} suspended, 2 withdrawn");
    println!("== One occurrence: exactly one job per consenting active tenant");
    let first: Timestamp = "2026-06-03T10:00:30Z".parse().map_err(|_| Error::Invalid)?;
    poll(pool, services, db, first).await?;
    execute_for(pool, services, 4).await?;
    tenant_runs(db).await?;
    println!("-- the fan-out job is delivered again (a crash after partial work): nothing is queued twice");
    {
        let client = db.get().await?;
        client.execute("UPDATE base_queue_jobs SET state='available',attempt=0,available_at=now(),completed_at=NULL WHERE worker_id='base/schedule-fan-out'", &[]).await?;
    }
    execute_for(pool, services, 3).await?;
    tenant_runs(db).await?;

    println!("\n== A tenant created after the fan-out joins the next occurrence, not this one");
    walkthrough_tenant(db, "Walkthrough late", "active").await?;
    let second: Timestamp = "2026-06-03T10:01:30Z".parse().map_err(|_| Error::Invalid)?;
    poll(pool, services, db, second).await?;
    execute_for(pool, services, 4).await?;
    tenant_runs(db).await?;

    println!("\n== Withdrawn consent and a suspended tenant cancel their waiting jobs; disabling cancels the rest");
    let third: Timestamp = "2026-06-03T10:02:30Z".parse().map_err(|_| Error::Invalid)?;
    poll(pool, services, db, third).await?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let slow = tokio::spawn(slow_executor(pool, services, Duration::from_secs(5))?.run(stopped));
    tokio::time::sleep(Duration::from_secs(3)).await;
    consent(db, consenting, Some(false)).await?;
    walkthrough_tenant(db, "Walkthrough late", "suspended").await?;
    let client = db.get_mut().await?;
    schedule
        .set_enabled(client, &admin, TENANT_KEY, false)
        .await?;
    db.release();
    tokio::time::sleep(Duration::from_secs(20)).await;
    let _ = stop.send(true);
    slow.await.map_err(|_| Error::Internal)??;
    println!("-- the next poll settles the cancelled jobs' runs from Queue's state");
    poll(pool, services, db, third).await?;
    tenant_runs(db).await?;

    println!("\n== A slow tenant: its next minute is skipped while the others run");
    let client = db.get_mut().await?;
    schedule
        .set_enabled(client, &admin, TENANT_KEY, true)
        .await?;
    db.release();
    walkthrough_tenant(db, "Walkthrough late", "active").await?;
    consent(db, consenting, None).await?;
    SLOW_TENANT.store(consenting, std::sync::atomic::Ordering::Relaxed);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let executor = Executor::from_services(
        services,
        pool,
        ExecutorConfig {
            concurrency: 4,
            poll_interval: Duration::from_millis(300),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(120),
        },
    )?;
    let running = tokio::spawn(executor.run(stopped));
    for at in ["2026-06-03T10:03:30Z", "2026-06-03T10:04:30Z"] {
        poll(pool, services, db, at.parse().map_err(|_| Error::Invalid)?).await?;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    let _ = stop.send(true);
    running.await.map_err(|_| Error::Internal)??;
    SLOW_TENANT.store(0, std::sync::atomic::Ordering::Relaxed);
    tenant_runs(db).await?;
    Ok(())
}
fn check(label: &str, ok: bool) -> Result<()> {
    println!("{} {label}", if ok { "ok  " } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}
/// #558: a tenant administrator's Run now waits for its manual run to end,
/// even when the definition allows overlap; and reconciliation settles a run
/// whose job is gone although 300 older runs are still waiting.
async fn reconcile(
    pool: &bilibi_database_pool::Pool,
    services: &Services,
    db: &mut Db,
) -> Result<()> {
    prepare(db).await?;
    only(services, db, &[ALLOW_KEY, DECIDED_KEY]).await?;
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    // User 5 administers tenant 2, which is not the operator tenant.
    client.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
        &[&bilibi_schedule::TENANT_RUN],
    ).await?;
    let tenant_admin = authentication
        .authenticate(&**client, 2, 5, String::new())
        .await?;
    println!("== Run now in tenant 2 for {ALLOW_KEY} (overlap allowed), no executor running");
    let first = schedule
        .run_now_for_tenant(&mut client, &tenant_admin, ALLOW_KEY, Timestamp::now())
        .await?;
    let job = match &first {
        Ok(claimed) => claimed.job.id(),
        Err(refusal) => {
            println!("first Run now refused: {}", refusal.as_str());
            return Err(Error::Internal);
        }
    };
    println!("first Run now queued job {job}");
    let second = schedule
        .run_now_for_tenant(&mut client, &tenant_admin, ALLOW_KEY, Timestamp::now())
        .await?;
    check(
        "a second Run now is refused while the first manual run is unfinished",
        second.as_ref().err() == Some(&Refusal::Overlap),
    )?;
    let queued: i64 = client
        .query_one(
            "SELECT count(*) FROM base_queue_jobs WHERE worker_id=$1 AND tenant_id=2",
            &[&TENANT_WORKER],
        )
        .await?
        .get(0);
    check("only one job was queued", queued == 1)?;
    // The job ends without the owner's wrapper recording it (an owner's
    // cancel): the next Run now settles that run and is accepted.
    client.execute("UPDATE base_queue_jobs SET state='cancelled',cancelled_at=now(),failure_code='owner_cancelled' WHERE id=$1", &[&job]).await?;
    let third = schedule
        .run_now_for_tenant(&mut client, &tenant_admin, ALLOW_KEY, Timestamp::now())
        .await?;
    check(
        "once that job has ended, Run now is accepted again",
        third.is_ok(),
    )?;
    let alive = match third {
        Ok(claimed) => claimed.job.id(),
        Err(_) => return Err(Error::Internal),
    };
    // The operator's Run now fans a manual run out to every tenant without
    // this bound, so a tenant can hold two unfinished manual runs of one key.
    // The administrator's Run now must still answer `overlap`, not an error.
    let args: Value = client
        .query_one("SELECT args FROM base_queue_jobs WHERE id=$1", &[&alive])
        .await?
        .get(0);
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let queue = services.get::<Queue>("base/queue.store")?;
    let mut tx = boundary
        .begin(
            &mut client,
            tenant_admin.mutation_context("schedule.walkthrough.second_run"),
        )
        .await?;
    let second_job = queue
        .enqueue_for(&mut tx, &tenant_admin, TENANT_WORKER, args)
        .await?
        .id();
    tx.commit().await?;
    client.execute(
        "WITH o AS (INSERT INTO base_schedule_occurrences(key,intended_at,trigger,state,tenant_id,job_id) VALUES($1,'2026-03-01T00:00:00Z','manual','queued',2,$2) RETURNING id) \
         INSERT INTO base_schedule_tenant_runs(occurrence_id,key,tenant_id,trigger,status,job_id) SELECT id,$1,2,'manual','queued',$2 FROM o",
        &[&ALLOW_KEY, &second_job],
    ).await?;
    let fourth = schedule
        .run_now_for_tenant(&mut client, &tenant_admin, ALLOW_KEY, Timestamp::now())
        .await;
    check(
        "with two manual runs unfinished, Run now still answers overlap",
        matches!(&fourth, Ok(Err(Refusal::Overlap))),
    )?;

    println!("\n== 300 older runs whose job is still waiting, then one whose job is gone");
    client.execute(
        "INSERT INTO base_schedule_occurrences(key,intended_at,trigger,state,tenant_id,job_id,claimed_at) \
         SELECT $1,'2026-01-01T00:00:00Z'::timestamptz+make_interval(mins=>n),'scheduled','queued',2,$2,now()-interval '1 hour' FROM generate_series(1,300) n",
        &[&ALLOW_KEY, &alive],
    ).await?;
    let gone: i64 = client.query_one(
        "INSERT INTO base_schedule_occurrences(key,intended_at,trigger,state,tenant_id,job_id) VALUES($1,'2026-02-01T00:00:00Z','scheduled','queued',2,2147483000) RETURNING id",
        &[&ALLOW_KEY],
    ).await?.get(0);
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    schedule
        .set_enabled(&mut client, &admin(services, db).await?.1, ALLOW_KEY, false)
        .await?;
    drop(client);
    let report = poll(pool, services, db, Timestamp::now()).await?;
    let client = db.get().await?;
    let row = client
        .query_one(
            "SELECT state,finished_at IS NOT NULL FROM base_schedule_occurrences WHERE id=$1",
            &[&gone],
        )
        .await?;
    let (state, finished): (String, bool) = (row.get(0), row.get(1));
    println!(
        "settled {} in one poll; the run whose job is gone: {state}",
        report.settled
    );
    check(
        "the run whose job is gone settles in the same poll, past the 300 waiting ones",
        state == "failed" && finished,
    )?;
    let waiting: i64 = client
        .query_one(
            "SELECT count(*) FROM base_schedule_occurrences WHERE key=$1 AND job_id=$2 AND finished_at IS NULL",
            &[&ALLOW_KEY, &alive],
        )
        .await?
        .get(0);
    check(
        "the runs whose job is still waiting stay unfinished",
        waiting >= 300,
    )?;

    println!("\n== A keep period saved by one tenant does not decide for another");
    let (_, operator) = admin(services, db).await?;
    let client = db.get_mut().await?;
    client
        .execute(
            "DELETE FROM base_schedule_choices WHERE key=$1",
            &[&DECIDED_KEY],
        )
        .await?;
    client
        .execute("DELETE FROM base_settings WHERE key=$1", &[&KEEP_DAYS])
        .await?;
    client
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,1,'tenant',1,'14',false)",
            &[&KEEP_DAYS],
        )
        .await?;
    check(
        "the tenant that saved the keep period decided",
        schedule.decided(&**client, DECIDED_KEY, Some(1)).await?,
    )?;
    check(
        "another tenant has not decided",
        !schedule.decided(&**client, DECIDED_KEY, Some(2)).await?,
    )?;
    check(
        "installation-wide work still sees any tenant's saved period",
        schedule.decided(&**client, DECIDED_KEY, None).await?,
    )?;
    check(
        "the other tenant's eligibility waits",
        schedule
            .eligibility(&**client, DECIDED_KEY, Some(2))
            .await?
            == Eligibility::Waiting,
    )?;
    let refused = schedule
        .run_now_for_tenant(client, &tenant_admin, DECIDED_KEY, Timestamp::now())
        .await?;
    check(
        "the other tenant's Run now waits instead of running",
        refused.err() == Some(Refusal::Waiting),
    )?;
    client
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,2,'tenant',2,'30',false)",
            &[&KEEP_DAYS],
        )
        .await?;
    let accepted = schedule
        .run_now_for_tenant(client, &tenant_admin, DECIDED_KEY, Timestamp::now())
        .await?;
    check(
        "after that tenant saves its own keep period, Run now runs",
        accepted.is_ok(),
    )?;
    println!("\n== The operator's board and Enable agree on the installation's state");
    client
        .execute(
            "DELETE FROM base_settings WHERE key=$1 AND tenant_id=1",
            &[&KEEP_DAYS],
        )
        .await?;
    let board = schedule
        .tasks(&**client, &operator, Timestamp::now())
        .await?;
    check(
        "the board does not show a job another tenant decided as waiting",
        board
            .iter()
            .any(|task| task.key == DECIDED_KEY && task.waits_to_delete.is_none()),
    )?;
    check(
        "Enable changes nothing there",
        !schedule
            .set_enabled(client, &operator, DECIDED_KEY, true)
            .await?,
    )?;
    check(
        "so the operator tenant's own runs still wait for its keep period",
        schedule
            .eligibility(&**client, DECIDED_KEY, Some(1))
            .await?
            == Eligibility::Waiting,
    )?;
    Ok(())
}
/// Manual clock-setting evidence against the real facade, Queue and Audit.
async fn timing(pool: &bilibi_database_pool::Pool, services: &Services, db: &mut Db) -> Result<()> {
    prepare(db).await?;
    let key = "schedule/walkthrough.fold";
    only(services, db, &[key]).await?;
    let (schedule, admin) = admin(services, db).await?;
    let task = |tasks: Vec<bilibi_schedule::Task>| {
        tasks
            .into_iter()
            .find(|task| task.key == key)
            .ok_or(Error::NotFound)
    };
    let client = db.get_mut().await?;
    let original = task(schedule.tasks(&**client, &admin, Timestamp::now()).await?)?;
    println!("== Queued default-time work, then change the clock");
    println!(
        "queued: {:?}",
        schedule
            .run_now(client, &admin, key, Timestamp::now())
            .await?
    );
    schedule
        .set_time(
            client,
            &admin,
            key,
            &original.timing_version,
            "09:30",
            "Asia/Kuala_Lumpur",
        )
        .await?;
    let changed = task(schedule.tasks(&**client, &admin, Timestamp::now()).await?)?;
    println!(
        "saved: {} {} disabled={} overridden={} next={:?}",
        changed.clock_expression,
        changed.clock_timezone,
        changed.disabled,
        changed.time_overridden,
        changed.next_due_at
    );
    println!(
        "stale save: {:?}",
        schedule
            .set_time(
                client,
                &admin,
                key,
                &original.timing_version,
                "10:00",
                "Asia/Kuala_Lumpur"
            )
            .await
    );
    println!(
        "invalid time: {:?}",
        schedule
            .set_time(
                client,
                &admin,
                key,
                &changed.timing_version,
                "24:00",
                "Asia/Kuala_Lumpur"
            )
            .await
    );
    println!(
        "invalid zone: {:?}",
        schedule
            .set_time(
                client,
                &admin,
                key,
                &changed.timing_version,
                "10:00",
                "Not/A_Zone"
            )
            .await
    );
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let manager = authentication
        .authenticate(&**client, 1, 1, String::new())
        .await?;
    println!(
        "non-operator manager edit: {:?}",
        schedule
            .set_time(
                client,
                &manager,
                key,
                &changed.timing_version,
                "10:00",
                "Asia/Kuala_Lumpur"
            )
            .await
    );
    println!(
        "interval edit: {:?}",
        schedule
            .set_time(
                client,
                &admin,
                "schedule/walkthrough.hourly",
                "unused",
                "10:00",
                "Asia/Kuala_Lumpur"
            )
            .await
    );
    db.release();
    execute_for(pool, services, 3).await?;
    jobs(db).await?;
    println!("== Poll before the new time: no catch-up from before the change");
    poll(pool, services, db, Timestamp::now()).await?;
    println!("== Poll at the new next occurrence");
    poll(
        pool,
        services,
        db,
        changed.next_due_at.ok_or(Error::Invalid)?,
    )
    .await?;
    execute_for(pool, services, 3).await?;
    let client = db.get_mut().await?;
    println!("== Save New York 01:30; DST repeats remain two real instants");
    schedule
        .set_time(
            client,
            &admin,
            key,
            &changed.timing_version,
            "01:30",
            "America/New_York",
        )
        .await?;
    for at in [
        "2026-11-01T05:29:00Z",
        "2026-11-01T05:45:00Z",
        "2026-11-01T06:31:00Z",
    ] {
        let current = task(
            schedule
                .tasks(&**client, &admin, at.parse().map_err(|_| Error::Invalid)?)
                .await?,
        )?;
        println!(
            "at {at}: next={:?} saved zone={}",
            current.next_due_at, current.clock_timezone
        );
    }
    let current = task(schedule.tasks(&**client, &admin, Timestamp::now()).await?)?;
    println!(
        "queued before reset: {:?}",
        schedule
            .run_now(client, &admin, key, Timestamp::now())
            .await?
    );
    schedule
        .reset_time(client, &admin, key, &current.timing_version)
        .await?;
    let reset = task(schedule.tasks(&**client, &admin, Timestamp::now()).await?)?;
    println!(
        "reset: {} {} disabled={} overridden={} version_changed={}",
        reset.clock_expression,
        reset.clock_timezone,
        reset.disabled,
        reset.time_overridden,
        reset.timing_version != current.timing_version
    );
    db.release();
    execute_for(pool, services, 3).await?;
    jobs(db).await?;
    let client = db.get_mut().await?;
    println!("== An update that changes the definition drops the custom time, and says so");
    schedule
        .set_time(
            client,
            &admin,
            key,
            &reset.timing_version,
            "09:00",
            "Asia/Kuala_Lumpur",
        )
        .await?;
    client
        .execute(
            "UPDATE base_schedule_timings SET definition_fingerprint=repeat('0',64) WHERE key=$1",
            &[&key],
        )
        .await?;
    let drifted = task(schedule.tasks(&**client, &admin, Timestamp::now()).await?)?;
    println!(
        "new definition: {} {} overridden={} time_dropped={}",
        drifted.clock_expression,
        drifted.clock_timezone,
        drifted.time_overridden,
        drifted.time_dropped
    );
    println!("== Audited settings (actor, old, new)");
    for row in client.query("SELECT actor_type,actor_id,old_values::text,new_values::text FROM base_audit_mutations WHERE auditable_type='base/schedule.timing' ORDER BY id",&[]).await? {
        println!("{} {:?} old={} new={}",row.get::<_,String>(0),row.get::<_,Option<i64>>(1),row.get::<_,String>(2),row.get::<_,String>(3));
    }
    Ok(())
}

async fn live(pool: &bilibi_database_pool::Pool, services: &Services, db: &mut Db) -> Result<()> {
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let executor = Executor::from_services(
        services,
        pool,
        ExecutorConfig {
            concurrency: 2,
            poll_interval: Duration::from_millis(500),
            lease_seconds: 10,
            max_runtime: Duration::from_secs(300),
        },
    )?;
    let scheduler = Scheduler::new(
        pool,
        schedule,
        SchedulerConfig {
            poll_interval: Duration::from_secs(2),
        },
    )?;
    println!(
        "worker pid={} polling every 2s; minutely and slow definitions are live; Ctrl-C stops",
        std::process::id()
    );
    if std::env::var("SCHEDULE_DEMO_KEEP").is_err() {
        only(
            services,
            db,
            &["schedule/walkthrough.minutely", "schedule/walkthrough.slow"],
        )
        .await?;
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(stopped));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                match scheduler.poll(db, Timestamp::now()).await {
                    Ok(report)
                        if report.claimed.is_empty()
                            && report.failed.is_empty()
                            && report.settled == 0
                            && report.refused.iter().all(|(_, _, refusal)| {
                                !matches!(refusal, Refusal::AlreadyClaimed | Refusal::Overlap)
                            }) => {}
                    Ok(report) => show_poll(&format!("poll pid={}", std::process::id()), &report),
                    Err(error) => println!("poll error: {error}"),
                }
            }
        }
    }
    let _ = stop.send(true);
    worker.await.map_err(|_| Error::Internal)??;
    Ok(())
}
async fn inspect(services: &Services, db: &Db) -> Result<()> {
    let (schedule, admin) = admin(services, db).await?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    println!(
        "== operator tenant: {:?}",
        operator_tenant(&**client).await?
    );
    let scheduler = SystemScope::rehydrate(&**client, 1, Some(PRINCIPAL)).await;
    println!(
        "== scheduler principal: {:?}",
        scheduler.map(|s| s.principal().map(str::to_owned))
    );
    println!("== occurrences");
    occurrences(db, None).await?;
    println!("== jobs");
    jobs(db).await?;
    println!("== runs");
    history(&schedule, db, &admin, None).await?;
    println!("== audit actions");
    for row in client.query("SELECT event,actor_type,actor_id,system_principal FROM base_audit_actions WHERE event LIKE 'schedule.%' ORDER BY id DESC LIMIT 12", &[]).await? {
        println!("  {} by {}:{}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, Option<String>>(3).unwrap_or_else(|| row.get::<_, i64>(2).to_string()));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    bilibi_base::link();
    bilibi_core::link();
    let command = std::env::args().nth(1).unwrap_or_else(|| "dst".into());
    let rest: Vec<String> = std::env::args().skip(2).collect();
    let modules = bilibi_module_registry::discover()?;
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://127.0.0.1/unused".into());
    let pool = bilibi_database_pool::pool(&url)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    if command == "dst" {
        // No database: the schedule only needs the catalogs and an unbound boundary.
        let catalog = Catalog::discover(&modules)?;
        let queue = Arc::new(Queue::new(bilibi_queue::Workers::from_catalog(&catalog)?));
        let schedule = Schedule::from_catalog(
            &catalog,
            queue,
            Arc::new(bilibi_tenancy::Tenants::new(Arc::default())),
            Arc::new(MutationBoundary::default()),
        )?;
        return dst(&schedule, &rest);
    }
    if std::env::var("BILIBI_DISPOSABLE_SCHEDULE_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid);
    }
    let instant = |index: usize| -> Result<Timestamp> {
        match rest.get(index) {
            Some(text) => text.parse().map_err(|_| Error::Invalid),
            None => Ok(Timestamp::now()),
        }
    };
    bilibi_database::migrate(db, &modules).await?;
    let proof = (command == "heartbeat-proof").then(|| {
        Arc::new(Proof {
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        })
    });
    let handler = Arc::new(Walkthrough {
        schedule: OnceLock::new(),
        proof: proof.clone(),
    });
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
    services.provide(
        "base/schedule.walkthrough",
        Arc::new(HandlerService(handler.clone())),
    )?;
    services.install(&modules)?;
    let _ = handler
        .schedule
        .set(services.get::<Schedule>("base/schedule.store")?);
    match command.as_str() {
        "disable" => switches(&services, db).await,
        "prepare" => prepare(db).await,
        "timing" => timing(&pool, &services, db).await,
        "poll" => poll(&pool, &services, db, instant(0)?).await.map(|_| ()),
        "race" => {
            only(&services, db, &["schedule/walkthrough.minutely"]).await?;
            race(instant(0)?)?;
            occurrences(db, Some("schedule/walkthrough.minutely")).await
        }
        "coalesce" => coalesce(&pool, &services, db).await,
        "overlap" => overlap(&pool, &services, db).await,
        "execute" => execute(&pool, &services, db, instant(0)?).await,
        "heartbeat-proof" => {
            heartbeat_proof(
                &pool,
                &services,
                db,
                proof.as_deref().ok_or(Error::Internal)?,
            )
            .await
        }
        "each-tenant" => each_tenant(&pool, &services, db).await,
        "reconcile" => reconcile(&pool, &services, db).await,
        "worker" => live(&pool, &services, db).await,
        "inspect" => inspect(&services, db).await,
        _ => Err(Error::Invalid),
    }
}
