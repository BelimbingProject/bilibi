//! Private running worker/owner specimen, not a unit-test harness.
//! Modes let an operator exercise actual process death, retries and revocation,
//! and (SP1) a job that runs as a named system principal with a sealed scope.
use bilibi_authz::{
    authorize_proof,
    grants::{Direct, Grants},
    CapabilityDefinition, Reach, SystemPrincipalDefinition, SystemScope, VocabularyContribution,
    VOCABULARY,
};
use bilibi_base::{
    party_ids::OrganisationId,
    settings::{Definition, Editor, ScopeKind, Setting, Settings, Target, ValueType, DEFINITIONS},
    step_up::StepUp,
};
use bilibi_database::{Change, Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_queue::{
    self as store, Config, Execution, Executor, Handler, HandlerBinding, HandlerFuture,
    HandlerService, Identity, Outcome, Queue, Worker, HANDLERS, WORKERS,
};
use bilibi_tenancy::Authentication;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();

/// The specimen's named system principal, declared for the binding's
/// capability and for the company secret's principal read capability.
/// `grant` saves its tenant grants explicitly.
const PRINCIPAL: &str = "queue-specimen";
const SECRET_READ: &str = "companies.secret.read";
const SECRET_EDIT: &str = "companies.secret.edit";
/// An encrypted company setting only the granted principal may read.
const SECRET_KEY: &str = "queue.specimen.secret";
/// An existing-style definition that falls back to its editor capability.
const LEGACY_SECRET_KEY: &str = "queue.specimen.legacy-secret";
/// The fixture company the specimen reads its secret for.
const COMPANY: i64 = 1;
inventory::submit! { Contribution::new(VOCABULARY, "queue.execution-walkthrough", Provenance { module: "base/queue", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[],
    capabilities: &[CapabilityDefinition::tenant(SECRET_READ), CapabilityDefinition::tenant(SECRET_EDIT)],
    roles: &[],
    system_principals: &[SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &["companies.update", SECRET_READ] }],
}) }
inventory::submit! { Contribution::new(DEFINITIONS, SECRET_KEY, Provenance { module: "base/queue", source: file!(), line: line!() }, &Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Company], default: || Value::Null, nullable: true, encrypted: true,
    minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Queue specimen", label: "Specimen company secret", help: "A private walkthrough value, stored encrypted.", capability: Some(SECRET_EDIT), reveal_duration_ms: 5_000 }),
}.principal_read(SECRET_READ)) }
inventory::submit! { Contribution::new(DEFINITIONS, LEGACY_SECRET_KEY, Provenance { module: "base/queue", source: file!(), line: line!() }, &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Company], default: || Value::Null, nullable: true, encrypted: true,
    minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Queue specimen", label: "Legacy specimen secret", help: "An existing-style private walkthrough value.", capability: Some(SECRET_READ), reveal_duration_ms: 5_000 }),
})) }

fn allowlist(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    if object.len() != 1
        || !object.get("mode").and_then(Value::as_str).is_some_and(|s| {
            matches!(
                s,
                "complete"
                    | "restart"
                    | "retry"
                    | "discard"
                    | "cancel"
                    | "panic"
                    | "invalid"
                    | "heartbeat"
                    | "slow-fence"
                    | "timeout"
                    | "late-write"
                    | "fenced-write"
                    | "company-write"
                    | "secret"
                    | "next"
                    | "queued"
            )
        })
    {
        return Err(Error::Invalid);
    }
    Ok(args)
}
// The fixture's accounts sign in through Core User's verifier, which the
// linked Platform binds; this executable binds none of its own.
struct Specimen {
    companies: Arc<bilibi_core::company::CompanyService>,
    settings: Arc<Settings>,
    queue: Arc<Queue>,
    authentication: Arc<Authentication>,
    boundary: Arc<MutationBoundary>,
}
impl Handler for Specimen {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let mode = args["mode"].as_str().unwrap_or("invalid");
            println!(
                "handling job={} attempt={} mode={mode}",
                execution.job_id, execution.attempt
            );
            match mode {
                "retry" if execution.attempt == 1 => return Outcome::Retry("specimen_retry"),
                "discard" => return Outcome::Retry("specimen_failed"),
                "cancel" => return Outcome::Cancel("specimen_cancel"),
                "invalid" => return Outcome::Retry("not a safe code"),
                "panic" if execution.attempt == 1 => panic!("private specimen panic"),
                "restart" if execution.attempt == 1 => {
                    tokio::time::sleep(Duration::from_secs(60)).await
                }
                "heartbeat" => tokio::time::sleep(Duration::from_secs(8)).await,
                "timeout" => tokio::time::sleep(Duration::from_secs(60)).await,
                "late-write" => tokio::time::sleep(Duration::from_secs(5)).await,
                "fenced-write" => tokio::time::sleep(Duration::from_millis(700)).await,
                "secret" => {
                    if let Some(outcome) = self.read_secret(db, execution).await {
                        return outcome;
                    }
                }
                "next" => return self.next(db, execution).await,
                "queued" => return Outcome::Completed,
                _ => {}
            }
            let result = self.effect(db, execution, mode).await;
            match result {
                Ok(()) => Outcome::Completed,
                Err(Error::Unauthorized | Error::Forbidden) => {
                    Outcome::Cancel("owner_actor_refused")
                }
                Err(Error::Conflict) => {
                    println!("fenced owner write refused job={}", execution.job_id);
                    Outcome::Cancel("owner_lease_refused")
                }
                Err(_) => Outcome::Retry("owner_unavailable"),
            }
        })
    }
}
impl Specimen {
    /// Queues user 5's job in tenant 2 from a tenant 1 execution: allowed for
    /// a system principal's execution only.
    async fn next(&self, db: &mut Db, execution: &Execution) -> Outcome {
        let Ok(client) = db.get_mut().await else {
            return Outcome::Retry("owner_unavailable");
        };
        let Ok(recipient) = self
            .authentication
            .authenticate_job(&**client, 2, 5, None)
            .await
        else {
            return Outcome::Cancel("next_recipient_refused");
        };
        let Ok(mut tx) = self
            .boundary
            .begin(client, recipient.mutation_context("queue.specimen.next"))
            .await
        else {
            return Outcome::Retry("owner_unavailable");
        };
        let queued = self
            .queue
            .enqueue_next(
                &mut tx,
                execution,
                &recipient,
                "queue/execution-walkthrough",
                json!({"mode":"queued"}),
            )
            .await;
        match (execution.identity(), queued) {
            (Identity::System(_), Ok(_)) if tx.commit().await.is_ok() => Outcome::Completed,
            (Identity::User(_), Err(Error::Forbidden)) => Outcome::Completed,
            _ => Outcome::Cancel("next_unexpected"),
        }
    }
    /// SP1: the company secret through the attempt's sealed scope. Settings
    /// hands a principal the plaintext only with the definition's principal
    /// read capability granted; the value itself is never printed. `None`
    /// lets the effect run.
    async fn read_secret(&self, db: &Db, execution: &Execution) -> Option<Outcome> {
        let Some(scope) = execution.scope() else {
            return Some(Outcome::Cancel("scope_missing"));
        };
        println!(
            "running as principal={:?} user={} name={:?} actor_kind={}",
            scope.principal(),
            scope.user(),
            scope.user_name,
            scope.mutation_context("queue.specimen.probe").actor.kind
        );
        let Ok(client) = db.get().await else {
            return Some(Outcome::Retry("owner_unavailable"));
        };
        let Ok(company) = OrganisationId::new(COMPANY) else {
            return Some(Outcome::Cancel("company_invalid"));
        };
        // A granted principal reaches every live company of its tenant
        // (`authorize_target` asks it for no tenant-wide key); the archived
        // check is the same as for an account.
        let target =
            bilibi_core::company::authorize_target(&**client, scope, COMPANY, "companies.update")
                .await;
        let writable =
            bilibi_core::company::require_writable(&**client, scope, COMPANY, false).await;
        println!("company target: {target:?} writable: {writable:?}");
        match self
            .settings
            .get(&**client, scope, Target::Company(company), SECRET_KEY)
            .await
        {
            Ok(resolved) => {
                let value = resolved.value.as_str();
                println!(
                    "secret read: decrypted={} chars={}",
                    resolved.encrypted && value.is_some(),
                    value.map_or(0, |s| s.chars().count())
                );
                let legacy = self
                    .settings
                    .get(
                        &**client,
                        scope,
                        Target::Company(company),
                        LEGACY_SECRET_KEY,
                    )
                    .await;
                match legacy {
                    Ok(legacy) if legacy.encrypted && legacy.value.is_string() => {
                        println!("legacy editor-capability fallback read: decrypted=true");
                    }
                    Err(Error::Forbidden) => {
                        println!("legacy editor-capability fallback read refused: Forbidden");
                        return Some(Outcome::Cancel("legacy_secret_refused"));
                    }
                    _ => return Some(Outcome::Retry("owner_unavailable")),
                }
                None
            }
            Err(Error::Forbidden) => {
                println!("secret read refused: Forbidden");
                Some(Outcome::Cancel("secret_refused"))
            }
            Err(error) => {
                println!("secret read failed: {error:?}");
                Some(Outcome::Retry("owner_unavailable"))
            }
        }
    }
    async fn effect(&self, db: &mut Db, execution: &Execution, mode: &str) -> Result<()> {
        if mode == "company-write" {
            return self.company_effect(db, execution).await;
        }
        let client = db.get_mut().await?;
        let mut tx = execution.begin(client, "queue.specimen.effect").await?;
        if mode == "slow-fence" {
            // The owner's transaction holds the job row for longer than two
            // heartbeats (a lock wait, a slow database) yet inside the lease:
            // the renewal waits behind it and the attempt must survive.
            let millis = std::env::var("QUEUE_DEMO_HOLD")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2500);
            println!("fence held open for {millis} ms job={}", execution.job_id);
            tokio::time::sleep(Duration::from_millis(millis)).await;
        }
        let id = execution.job_id;
        // The job ID is a durable owner idempotency key. Duplicate delivery
        // returns the existing effect rather than applying it again.
        tx.mutate(move |sql|Box::pin(async move {
            let inserted = sql.execute("INSERT INTO queue_execution_effects(job_id) VALUES($1) ON CONFLICT DO NOTHING", &[&id]).await?;
            Ok(((),vec![Change {kind:"queue.specimen.effect".into(),id,old:Value::Null,new:json!({"applied":inserted == 1})}]))
        })).await?;
        tx.commit().await
    }

    async fn company_effect(&self, db: &mut Db, execution: &Execution) -> Result<()> {
        let scope = execution.scope().ok_or(Error::Forbidden)?;
        // The job's own transaction carries its fence (ADR 38): the owner's
        // company checks and effect run inside it, on the job's one unit.
        let mut tx = execution
            .begin(db.get_mut().await?, "queue.specimen.company-effect")
            .await?;
        println!("company write fence acquired job={}", execution.job_id);
        bilibi_core::company::authorize_work_target(tx.sql(), scope, COMPANY, "companies.update")
            .await?;
        bilibi_core::company::require_writable(tx.sql(), scope, COMPANY, true)
            .await
            .map_err(|error| match error {
                bilibi_core::company::WriteError::Access(error) => error,
                _ => Error::Forbidden,
            })?;
        println!("company write guard acquired job={}", execution.job_id);
        let (id, company) = (execution.job_id, COMPANY);
        tx.mutate(move |sql| Box::pin(async move {
            let inserted = sql.execute("INSERT INTO queue_company_effects(job_id,company_id) VALUES($1,$2) ON CONFLICT DO NOTHING", &[&id,&company]).await?;
            Ok(((),vec![Change {kind:"queue.specimen.company-effect".into(),id,old:Value::Null,new:json!({"company":company,"applied":inserted == 1})}]))
        })).await?;
        tx.commit().await?;
        self.companies
            .assign_primary_company(db, scope, COMPANY, true)
            .await
            .map_err(|error| match error {
                bilibi_core::company::WriteError::Access(error) => error,
                _ => Error::Forbidden,
            })?;
        println!(
            "company primary assigned after the fenced effect job={}",
            execution.job_id
        );
        let read_client = db.get().await?;
        let (name, code) = {
            let row = read_client
                .query_one(
                    "SELECT name,code FROM companies WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &COMPANY],
                )
                .await?;
            (row.get::<_, String>(0), row.get::<_, String>(1))
        };
        let current = async |db: &Db, tenant: i64| {
            Ok::<i64, Error>(
                db.get()
                    .await?
                    .query_one(
                        "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &COMPANY],
                    )
                    .await?
                    .get(0),
            )
        };
        let edit = |field: &str, value: String, version: i64| bilibi_core::company::Edit {
            id: COMPANY,
            field: field.into(),
            value,
            version,
        };
        let version = current(db, scope.tenant()).await?;
        self.companies
            .save_as(db, scope, &edit("name", name, version))
            .await?;
        println!(
            "company field saved after the fenced effect job={}",
            execution.job_id
        );
        let version = current(db, scope.tenant()).await?;
        self.companies
            .save_as(db, scope, &edit("code", code.clone(), version))
            .await?;
        println!(
            "company unchanged code saved after the fenced effect job={}",
            execution.job_id
        );
        let version = current(db, scope.tenant()).await?;
        match self
            .companies
            .save_as(db, scope, &edit("code", format!("{code}-changed"), version))
            .await
        {
            Err(Error::Refused(message)) => println!(
                "company code change refused after the fenced effect job={} message={message}",
                execution.job_id
            ),
            _ => return Err(Error::Internal),
        }
        Ok(())
    }
}
inventory::submit! { Contribution::new(WORKERS,"queue/execution-walkthrough",Provenance {module:"base/queue",source:file!(),line:line!()},&Worker {max_attempts:3,validate:allowlist}) }
inventory::submit! { Contribution::new(HANDLERS,"queue/execution-walkthrough",Provenance {module:"base/queue",source:file!(),line:line!()},&HandlerBinding {service:"base/queue.specimen",capability:"companies.update"}) }

async fn shutdown_log(services: &Services, pool: &bilibi_database_pool::Pool) -> Result<()> {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let capture = seen.clone();
    bilibi_module_registry::install_log_sink(move |event| {
        if matches!(event.level, bilibi_module_registry::LogLevel::Error) {
            capture
                .lock()
                .expect("log sink")
                .push(event.template.to_owned());
        }
    });
    let executor = Executor::from_services(
        services,
        pool,
        Config {
            concurrency: 1,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 3,
            max_runtime: Duration::from_secs(5),
        },
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor.run(stopped));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)??;
    let templates = seen.lock().expect("log sink");
    if templates
        .iter()
        .any(|template| template.contains("loop ended"))
    {
        eprintln!("shutdown logged a loop failure: {templates:?}");
        return Err(Error::Internal);
    }
    println!("queue shutdown left the loop log quiet");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_QUEUE_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid);
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let mut services = Services::default();
    let modules = bilibi_module_registry::discover()?;
    let prepare = std::env::args().nth(1).as_deref() == Some("prepare");
    if prepare {
        bilibi_database::migrate(db, &modules).await?;
    }
    bilibi_walkthrough_fixture::install(db).await?;
    if prepare {
        // The fixture's manager (user 1) enqueues as the user; its grant-all
        // administrator (user 4, admin@example.test) grants the principal and
        // stores the company secret.
        db.get().await?.batch_execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'companies.update',true) ON CONFLICT DO NOTHING").await?;
        println!("private prerequisite-only host prepared");
        return Ok(());
    }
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
        .get::<StepUp>(bilibi_base::step_up::SERVICE)?
        .set_enforced(false);
    let settings = services.get::<Settings>("base/settings.store")?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let queue = services.get::<Queue>("base/queue.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    services.provide(
        "base/queue.specimen",
        Arc::new(HandlerService(Arc::new(Specimen {
            companies: services
                .get::<bilibi_core::company::CompanyService>(bilibi_core::company::SERVICE)?,
            settings: settings.clone(),
            queue: queue.clone(),
            authentication: authentication.clone(),
            boundary: boundary.clone(),
        }))),
    )?;
    let command = std::env::args().nth(1).unwrap_or_else(|| "inspect".into());
    let grants = services.get::<Grants>("base/authz.grants")?;
    let client = db.get_mut().await?;
    client.batch_execute("CREATE TABLE IF NOT EXISTS queue_execution_effects(job_id bigint PRIMARY KEY, applied_at timestamptz NOT NULL DEFAULT now()); CREATE TABLE IF NOT EXISTS queue_company_effects(job_id bigint PRIMARY KEY, company_id bigint NOT NULL, applied_at timestamptz NOT NULL DEFAULT now())").await?;
    if command == "worker" {
        db.release();
        let config = Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(100),
            lease_seconds: std::env::var("QUEUE_DEMO_LEASE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3),
            max_runtime: Duration::from_secs(
                std::env::var("QUEUE_DEMO_RUNTIME")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(90),
            ),
        };
        let executor = Executor::from_services(&services, &pool, config)?;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let mut running = tokio::spawn(executor.run(stopped));
        println!("private worker pid={}", std::process::id());
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            ended = &mut running => {
                // The pages of a real process would keep serving here.
                println!("executor stopped on its own: {ended:?}");
                return Err(Error::Internal);
            }
        }
        let _ = stop.send(true);
        return running.await.map_err(|_| Error::Internal)?;
    }
    if command == "shutdown-log" {
        db.release();
        return shutdown_log(&services, &pool).await;
    }
    if command == "next-proof" {
        let admin = authentication
            .authenticate(&**client, 1, 4, String::new())
            .await?;
        let user = authentication
            .authenticate(&**client, 1, 1, String::new())
            .await?;
        db.release();
        grants
            .set_system(db, &admin, PRINCIPAL, "companies.update", Some(true))
            .await?;
        let client = db.get_mut().await?;
        let system = SystemScope::rehydrate(&**client, 1, Some(PRINCIPAL)).await?;
        let mut tx = boundary
            .begin(client, system.mutation_context("queue.specimen.next"))
            .await?;
        let by_system = queue
            .enqueue_system(
                &mut tx,
                &system,
                "queue/execution-walkthrough",
                json!({"mode":"next"}),
            )
            .await?
            .id();
        tx.commit().await?;
        let mut tx = boundary
            .begin(client, user.mutation_context("queue.specimen.next"))
            .await?;
        let by_user = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"next"}),
            )
            .await?
            .id();
        tx.commit().await?;
        db.release();
        let executor = Executor::from_services(
            &services,
            &pool,
            Config {
                concurrency: 1,
                poll_interval: Duration::from_millis(100),
                lease_seconds: 30,
                max_runtime: Duration::from_secs(15),
            },
        )?;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(executor.run(stopped));
        let mut states = Vec::new();
        for _ in 0..100 {
            let client = db.get().await?;
            states = vec![
                store::lookup(&**client, 1, by_system).await?.state,
                store::lookup(&**client, 1, by_user).await?.state,
            ];
            if states.iter().all(|state| state.terminal()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = stop.send(true);
        running.await.map_err(|_| Error::Internal)??;
        let queued: Vec<(i64, i64, Option<i64>)> = db
            .get()
            .await?
            .query(
                "SELECT tenant_id,actor_id,ai_connection_id FROM base_queue_jobs WHERE worker_id='queue/execution-walkthrough' AND args->>'mode'='queued'",
                &[],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        println!(
            "system and user executions: {states:?}; jobs they queued in tenant 2: {queued:?}"
        );
        if states != [store::State::Completed; 2] || queued != [(2, 5, None)] {
            return Err(Error::Internal);
        }
        println!("only the system execution queued another tenant's job, with no AI connection");
        return Ok(());
    }
    if command == "audit-proof" {
        let user = authentication
            .authenticate(&**client, 1, 1, String::new())
            .await?;
        let system = SystemScope::rehydrate(&**client, 1, Some(PRINCIPAL)).await?;
        // Ensure the principal has no grants so `refused_job` fails in prepare.
        let mut tx = boundary
            .begin(
                client,
                user.mutation_context("queue.specimen.audit-enqueue"),
            )
            .await?;
        let completed_job = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"complete"}),
            )
            .await?
            .id();
        let discard_job = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"discard"}),
            )
            .await?
            .id();
        let expired_retryable = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"complete"}),
            )
            .await?
            .id();
        let expired_discarded = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"complete"}),
            )
            .await?
            .id();
        tx.commit().await?;
        let mut tx = boundary
            .begin(
                client,
                system.mutation_context("queue.specimen.audit-enqueue-system"),
            )
            .await?;
        let refused_job = queue
            .enqueue_system(
                &mut tx,
                &system,
                "queue/execution-walkthrough",
                json!({"mode":"complete"}),
            )
            .await?
            .id();
        tx.commit().await?;
        // Simulate two crashed workers whose leases already expired.
        client
            .execute(
                "UPDATE base_queue_jobs SET state='executing',attempt=1,lease_token='expired-retryable',lease_expires_at=now()-interval '10 seconds' WHERE id=$1",
                &[&expired_retryable],
            )
            .await?;
        client
            .execute(
                "UPDATE base_queue_jobs SET state='executing',attempt=3,lease_token='expired-discarded',lease_expires_at=now()-interval '10 seconds' WHERE id=$1",
                &[&expired_discarded],
            )
            .await?;
        db.release();
        let executor = Executor::from_services(
            &services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(100),
                lease_seconds: 3,
                max_runtime: Duration::from_secs(20),
            },
        )?;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(executor.clone().run(stopped));
        let tracked = [
            completed_job,
            refused_job,
            discard_job,
            expired_retryable,
            expired_discarded,
        ];
        for _ in 0..200 {
            let states = store::states(&**db.get().await?, 1, &tracked).await?;
            if states.len() == tracked.len() && states.iter().all(|job| job.state.terminal()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = stop.send(true);
        running.await.map_err(|_| Error::Internal)??;
        async fn fetch_finished(
            db: &Db,
            id: i64,
        ) -> Result<Vec<(String, i64, Option<String>, Value)>> {
            let rows = db
                .get()
                .await?
                .query(
                    "SELECT actor_type,actor_id,system_principal,payload FROM base_audit_actions WHERE tenant_id=1 AND event='queue.job.finished' AND (payload->>'job_id')::bigint=$1 ORDER BY id",
                    &[&id],
                )
                .await?;
            Ok(rows
                .into_iter()
                .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
                .collect())
        }
        let no_args = |payload: &Value| {
            payload.get("mode").is_none()
                && payload.get("args").is_none()
                && payload.get("arguments").is_none()
        };
        let completed_rows = fetch_finished(db, completed_job).await?;
        println!("completed job={completed_job} audit rows: {completed_rows:?}");
        if completed_rows.len() != 1
            || completed_rows[0].0 != "user"
            || completed_rows[0].1 != 1
            || completed_rows[0].2.is_some()
            || completed_rows[0].3["worker_id"] != "queue/execution-walkthrough"
            || completed_rows[0].3["attempt"] != 1
            || completed_rows[0].3["state"] != "completed"
            || completed_rows[0].3["result"] != "succeeded"
            || completed_rows[0].3.get("failure_code").is_some()
            || !no_args(&completed_rows[0].3)
        {
            return Err(Error::Internal);
        }
        let refused_rows = fetch_finished(db, refused_job).await?;
        println!("refused job={refused_job} audit rows: {refused_rows:?}");
        if refused_rows.len() != 1
            || refused_rows[0].0 != "system"
            || refused_rows[0].1 != 0
            || refused_rows[0].2.as_deref() != Some("queue")
            || refused_rows[0].3["attempt"] != 1
            || refused_rows[0].3["state"] != "cancelled"
            || refused_rows[0].3["result"] != "refused"
            || refused_rows[0].3["failure_code"] != "actor_refused"
            || !no_args(&refused_rows[0].3)
        {
            return Err(Error::Internal);
        }
        let discard_rows = fetch_finished(db, discard_job).await?;
        println!("discard job={discard_job} audit rows: {discard_rows:?}");
        if discard_rows.len() != 3
            || discard_rows[0].0 != "user"
            || discard_rows[0].3["attempt"] != 1
            || discard_rows[0].3["state"] != "retryable"
            || discard_rows[0].3["failure_code"] != "specimen_failed"
            || discard_rows[1].3["attempt"] != 2
            || discard_rows[1].3["state"] != "retryable"
            || discard_rows[2].3["attempt"] != 3
            || discard_rows[2].3["state"] != "discarded"
            || discard_rows[2].3["result"] != "failed"
            || discard_rows[2].3["failure_code"] != "specimen_failed"
            || !discard_rows.iter().all(|row| no_args(&row.3))
        {
            return Err(Error::Internal);
        }
        let exp_retry_rows = fetch_finished(db, expired_retryable).await?;
        println!("expired retryable job={expired_retryable} audit rows: {exp_retry_rows:?}");
        if exp_retry_rows.len() != 2
            || exp_retry_rows[0].0 != "system"
            || exp_retry_rows[0].1 != 0
            || exp_retry_rows[0].2.as_deref() != Some("queue")
            || exp_retry_rows[0].3["attempt"] != 1
            || exp_retry_rows[0].3["state"] != "retryable"
            || exp_retry_rows[0].3["result"] != "failed"
            || exp_retry_rows[0].3["failure_code"] != "lease_expired"
            || !no_args(&exp_retry_rows[0].3)
            || exp_retry_rows[1].0 != "user"
            || exp_retry_rows[1].3["attempt"] != 2
            || exp_retry_rows[1].3["state"] != "completed"
        {
            return Err(Error::Internal);
        }
        let exp_disc_rows = fetch_finished(db, expired_discarded).await?;
        println!("expired discarded job={expired_discarded} audit rows: {exp_disc_rows:?}");
        if exp_disc_rows.len() != 1
            || exp_disc_rows[0].0 != "system"
            || exp_disc_rows[0].1 != 0
            || exp_disc_rows[0].2.as_deref() != Some("queue")
            || exp_disc_rows[0].3["attempt"] != 3
            || exp_disc_rows[0].3["state"] != "discarded"
            || exp_disc_rows[0].3["result"] != "failed"
            || exp_disc_rows[0].3["failure_code"] != "lease_expired"
            || !no_args(&exp_disc_rows[0].3)
        {
            return Err(Error::Internal);
        }
        // Claim and heartbeat write zero audit rows while the job executes.
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                user.mutation_context("queue.specimen.audit-heartbeat"),
            )
            .await?;
        let heartbeat_job = queue
            .enqueue_for(
                &mut tx,
                &user,
                "queue/execution-walkthrough",
                json!({"mode":"heartbeat"}),
            )
            .await?
            .id();
        tx.commit().await?;
        let before_heartbeat: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1",
                &[],
            )
            .await?
            .get(0);
        db.release();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(executor.run(stopped));
        let mut renewed = false;
        for _ in 0..70 {
            let is_renewed: bool = db
                .get()
                .await?
                .query_one(
                    "SELECT state='executing' AND lease_expires_at > attempted_at + interval '4 seconds' FROM base_queue_jobs WHERE id=$1",
                    &[&heartbeat_job],
                )
                .await?
                .get(0);
            if is_renewed {
                renewed = true;
                let during_heartbeat: i64 = db
                    .get()
                    .await?
                    .query_one(
                        "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1",
                        &[],
                    )
                    .await?
                    .get(0);
                println!(
                    "claim+heartbeat audit delta={}",
                    during_heartbeat - before_heartbeat
                );
                if during_heartbeat != before_heartbeat {
                    let _ = stop.send(true);
                    let _ = running.await;
                    return Err(Error::Internal);
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !renewed {
            let _ = stop.send(true);
            let _ = running.await;
            return Err(Error::Internal);
        }
        for _ in 0..100 {
            if store::lookup(&**db.get().await?, 1, heartbeat_job)
                .await?
                .state
                .terminal()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = stop.send(true);
        running.await.map_err(|_| Error::Internal)??;
        let hb_rows = fetch_finished(db, heartbeat_job).await?;
        if hb_rows.len() != 1 || hb_rows[0].3["state"] != "completed" {
            return Err(Error::Internal);
        }
        println!("queue audit proof passed.");
        return Ok(());
    }
    if command == "inspect" {
        let rows = client.query("SELECT j.id,j.tenant_id,j.state,j.attempt,j.failure_code,j.actor_kind,j.system_principal,count(e.job_id)::bigint AS effects,(SELECT count(*) FROM queue_company_effects c WHERE c.job_id=j.id)::bigint AS company_effects FROM base_queue_jobs j LEFT JOIN queue_execution_effects e ON e.job_id=j.id WHERE j.worker_id='queue/execution-walkthrough' GROUP BY j.id ORDER BY j.id",&[]).await?;
        for row in rows {
            let state = store::lookup(&**client, row.get("tenant_id"), row.get("id")).await?;
            println!(
                "job={} state={:?} terminal={} attempt={} code={:?} actor={} principal={:?} effects={} company_effects={}",
                state.id,
                state.state,
                state.state.terminal(),
                state.attempt,
                state.failure_code,
                row.get::<_, String>("actor_kind"),
                row.get::<_, Option<String>>("system_principal"),
                row.get::<_, i64>("effects"),
                row.get::<_, i64>("company_effects")
            );
        }
        // The effects' audit rows: a system job's name its principal (SP1).
        let audits = client.query("SELECT auditable_id,actor_type,actor_id,system_principal,event FROM base_audit_mutations WHERE auditable_type='queue.specimen.effect' ORDER BY id",&[]).await?;
        for row in audits {
            println!(
                "audit effect job={} actor_type={} actor_id={} system_principal={:?} event={}",
                row.get::<_, String>("auditable_id"),
                row.get::<_, String>("actor_type"),
                row.get::<_, i64>("actor_id"),
                row.get::<_, Option<String>>("system_principal"),
                row.get::<_, String>("event")
            );
        }
        return Ok(());
    }
    if matches!(command.as_str(), "enqueue-system" | "enqueue-delayed") {
        // SP1: the specimen job as the declared principal, the way a scheduler
        // or a connector's poll enqueues unattended work.
        let mode = std::env::args().nth(2).unwrap_or_else(|| "secret".into());
        let system = SystemScope::rehydrate(&**client, 1, Some(PRINCIPAL)).await?;
        let mut tx = boundary
            .begin(
                client,
                system.mutation_context("queue.specimen.enqueue-system"),
            )
            .await?;
        let job = if command == "enqueue-delayed" {
            let seconds = std::env::args()
                .nth(3)
                .map(|value| value.parse::<u64>().map_err(|_| Error::Invalid))
                .transpose()?
                .unwrap_or(60);
            let at = std::time::SystemTime::now()
                .checked_add(std::time::Duration::from_secs(seconds))
                .ok_or(Error::Invalid)?;
            queue
                .enqueue_system_at_within(
                    &mut tx,
                    &system,
                    "queue/execution-walkthrough",
                    json!({"mode":mode}),
                    at,
                )
                .await?
        } else {
            queue
                .enqueue_system(
                    &mut tx,
                    &system,
                    "queue/execution-walkthrough",
                    json!({"mode":mode}),
                )
                .await?
        };
        tx.commit().await?;
        println!(
            "enqueued job={} mode={mode} principal={PRINCIPAL}",
            job.id()
        );
        return Ok(());
    }
    if matches!(
        command.as_str(),
        "grant" | "revoke" | "revoke-secret" | "store-secret" | "prove-human"
    ) {
        // The fixture administrator acts; `set_system` is the same audited
        // write the Authz system-principal screen makes.
        let admin = authentication
            .authenticate(&**client, 1, 4, String::new())
            .await?;
        if command == "store-secret" {
            // Stored encrypted; the worker later proves it can read it
            // without this process or the worker printing the value.
            let company = OrganisationId::new(COMPANY).map_err(|_| Error::Invalid)?;
            let mut tx = boundary
                .begin(
                    client,
                    admin.mutation_context("queue.specimen.store-secret"),
                )
                .await?;
            settings
                .put(
                    &mut tx,
                    &admin,
                    Target::Company(company),
                    SECRET_KEY,
                    json!("specimen-secret-not-for-printing"),
                )
                .await?;
            settings
                .put(
                    &mut tx,
                    &admin,
                    Target::Company(company),
                    LEGACY_SECRET_KEY,
                    json!("legacy-specimen-secret-not-for-printing"),
                )
                .await?;
            tx.commit().await?;
            println!(
                "stored {SECRET_KEY} and {LEGACY_SECRET_KEY} for company {COMPANY} (encrypted)"
            );
            return Ok(());
        }
        // Grants owns its connection, so release the authentication read
        // before asking it to open one.
        db.release();
        match command.as_str() {
            "grant" => {
                for key in ["companies.update", SECRET_READ] {
                    grants
                        .set_system(db, &admin, PRINCIPAL, key, Some(true))
                        .await?;
                }
                println!("granted {PRINCIPAL}: companies.update, {SECRET_READ}");
            }
            "revoke-secret" => {
                grants
                    .set_system(db, &admin, PRINCIPAL, SECRET_READ, Some(false))
                    .await?;
                println!("revoked {PRINCIPAL}: {SECRET_READ}");
            }
            "revoke" => {
                for key in ["companies.update", SECRET_READ] {
                    grants
                        .set_system(db, &admin, PRINCIPAL, key, Some(false))
                        .await?;
                }
                println!("revoked {PRINCIPAL}: companies.update, {SECRET_READ}");
            }
            "prove-human" => {
                grants
                    .set_direct(db, &admin, 1, SECRET_READ, Some(Direct::Allow(Reach::All)))
                    .await?;
                let client = db.get().await?;
                let human = authentication
                    .authenticate(&**client, 1, 1, "walkthrough".into())
                    .await?;
                authorize_proof(&**client, &human, SECRET_READ).await?;
                let editor_capability = settings
                    .definitions()
                    .lookup(SECRET_KEY)?
                    .setting
                    .definition()
                    .and_then(|definition| definition.editor.as_ref())
                    .and_then(|editor| editor.capability)
                    .ok_or(Error::Internal)?;
                if editor_capability != SECRET_EDIT
                    || !matches!(
                        authorize_proof(&**client, &human, editor_capability).await,
                        Err(Error::Forbidden)
                    )
                {
                    return Err(Error::Internal);
                }
                println!(
                    "human read-only grant: {SECRET_READ}=allowed editor={editor_capability}=Forbidden"
                );
            }
            _ => return Err(Error::Invalid),
        }
        return Ok(());
    }
    let user = std::env::var("QUEUE_DEMO_USER")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let actor = authentication
        .authenticate(&**client, 1, user, String::new())
        .await?;
    bilibi_authz::authorize_key(&**client, &actor, "companies.update").await?;
    let mut tx = boundary
        .begin(
            client,
            actor.mutation_context(format!("queue.specimen.{command}")),
        )
        .await?;
    match command.as_str() {
        "enqueue" | "heartbeat-proof" => {
            let mode = if command == "heartbeat-proof" {
                "heartbeat".into()
            } else {
                std::env::args().nth(2).unwrap_or_else(|| "complete".into())
            };
            let job = queue
                .enqueue_for(
                    &mut tx,
                    &actor,
                    "queue/execution-walkthrough",
                    json!({"mode":mode}),
                )
                .await?;
            tx.commit().await?;
            println!("enqueued job={} mode={mode} user={user}", job.id());
            if command == "heartbeat-proof" {
                db.release();
                pool.resize(1);
                let executor = Executor::from_services(
                    &services,
                    &pool,
                    Config {
                        concurrency: 1,
                        poll_interval: Duration::from_millis(100),
                        lease_seconds: 3,
                        max_runtime: Duration::from_secs(15),
                    },
                )?;
                let (stop, stopped) = tokio::sync::watch::channel(false);
                let running = tokio::spawn(executor.run(stopped));
                let observer = pool.clone();
                let id = job.id();
                let observed = tokio::spawn(async move {
                    tokio::time::timeout(Duration::from_secs(7), async move {
                        loop {
                            let unit = observer.open();
                            let client = unit.get().await.map_err(Error::from)?;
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
                });
                let observed = observed.await.map_err(|_| Error::Internal)?;
                let _ = stop.send(true);
                running.await.map_err(|_| Error::Internal)??;
                observed?;
                println!("one-slot heartbeat and concurrent read succeeded");
            }
        }
        "cancel" | "retry" => {
            let id = std::env::args()
                .nth(2)
                .and_then(|s| s.parse().ok())
                .ok_or(Error::Invalid)?;
            let state = if command == "cancel" {
                store::cancel_for(&mut tx, &actor, id).await?
            } else {
                store::retry_for(&mut tx, &actor, id).await?
            };
            tx.commit().await?;
            println!("{command} job={id} state={state:?}");
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}
