//! Tokio execution edge. DB leases provide at-least-once delivery, not exactly-once
//! effects. Handlers must use owner idempotency and reauthorize owner operations.
use crate::{arguments, audit, claim_failures::ClaimFailures, store, Queue};
use bilibi_audit::Attribution;
use bilibi_authz::{SystemAuthentication, SystemScope};
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_database_pool::Pool;
use bilibi_module_registry::{Catalog, Consumer, Entry, RegistryError, Services};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::watch, task::JoinSet};

pub const HANDLERS: &str = "base/queue.handlers";
/// Contributed by the worker's owner, entry id = the worker id. See [`CapabilityPolicy`].
pub const CAPABILITY_POLICIES: &str = "base/queue.capability-policies";
pub const OBSERVERS: &str = "base/queue.observers";
pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Outcome> + Send + 'a>>;
/// Owner services implement this bridge and contribute a matching HandlerBinding.
/// A retry/cancel code must be lowercase [a-z][a-z0-9_]{0,63}; error payloads,
/// panic messages, SQL and business args are never persisted in queue failures.
///
/// `db` is this attempt's unit of work (ADR 38): every read and transaction of
/// the job runs on it, and the executor drops it when the attempt ends.
/// Release it (`Db::release`) before a slow wait outside the database.
pub trait Handler: Send + Sync {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a>;
}
pub struct HandlerService(pub Arc<dyn Handler>);
#[derive(Clone, Copy)]
pub struct HandlerBinding {
    pub service: &'static str,
    /// Rechecked on each attempt and inside Execution::begin. Owners still guard
    /// target-specific effects; this gate alone does not prove a target.
    pub capability: &'static str,
}
/// A worker that also runs in tenants other than the platform operator's
/// names, per actor kind, the one capability each attempt there is decided on.
/// The binding's `capability` keeps deciding in the operator tenant for both
/// kinds of actor, so a tenant-audience key is never tried in the operator
/// tenant and no key is ever tried as an alternative to another: the attempt
/// derives exactly one key from the job's actor kind and the live tenant
/// classification (`bilibi_authz::in_operator_tenant`), never from arguments.
/// Without a policy the binding's `capability` decides everywhere, as before.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapabilityPolicy {
    /// A named system principal's attempt in any other tenant.
    pub tenant_system: &'static str,
    /// A user's attempt in any other tenant.
    pub tenant_user: &'static str,
}
fn validate_policies(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let policy = entry.get::<CapabilityPolicy>()?;
        if [policy.tenant_system, policy.tenant_user]
            .iter()
            .any(|key| key.is_empty() || key.len() > 200)
        {
            return Err(RegistryError::Contribution(format!(
                "invalid capability policy {}",
                entry.id
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<CapabilityPolicy>(CAPABILITY_POLICIES,"base/queue",validate_policies) }

#[derive(Clone, Debug)]
pub enum Outcome {
    Completed,
    Retry(&'static str),
    Cancel(&'static str),
}
fn valid_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}
fn validate_bindings(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let binding = entry.get::<HandlerBinding>()?;
        if !binding
            .service
            .starts_with(&format!("{}.", entry.provenance.module))
            || binding.capability.is_empty()
            || binding.capability.len() > 200
        {
            return Err(RegistryError::Contribution(format!(
                "invalid handler binding {}",
                entry.id
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<HandlerBinding>(HANDLERS,"base/queue",validate_bindings) }

/// What an observer may know about one attempt: stable facts only, never
/// arguments, actor or tenant.
#[derive(Clone, Debug)]
pub struct JobFacts {
    pub worker_id: String,
    pub attempt: i32,
    pub max_attempts: i32,
}
/// Wraps one whole attempt (actor rehydration, authorization and the owner's
/// handler) to measure it. An observer must never delay, alter or fail the work:
/// it returns the same outcome it was handed. If the attempt is dropped (lease
/// timeout, shutdown) the wrapped future is dropped with it.
pub trait Observer: Send + Sync {
    fn observe<'a>(&'a self, job: JobFacts, work: HandlerFuture<'a>) -> HandlerFuture<'a>;
}
pub struct ObserverService(pub Arc<dyn Observer>);
/// Contributed to `OBSERVERS` by a module that measures jobs (Perf). Its `service`
/// must belong to that module and resolve to `ObserverService`.
#[derive(Clone, Copy)]
pub struct ObserverBinding {
    pub service: &'static str,
}
fn validate_observers(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let binding = entry.get::<ObserverBinding>()?;
        if !binding
            .service
            .starts_with(&format!("{}.", entry.provenance.module))
        {
            return Err(RegistryError::Contribution(format!(
                "invalid observer binding {}",
                entry.id
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<ObserverBinding>(OBSERVERS,"base/queue",validate_observers) }

/// Contributed by a worker's owner, entry id = the worker id: what that owner
/// does when one of its jobs ends without finishing. See [`EndingBinding`].
pub const ENDINGS: &str = "base/queue.endings";
/// A job that ended without finishing, as its owner's [`Ending`] hears of it:
/// how it ended and its arguments (references, validated again), never its
/// actor or lease.
#[derive(Clone, Debug)]
pub struct Ended {
    pub job_id: i64,
    pub worker_id: String,
    /// `Cancelled` (its actor was refused, its arguments or the handler
    /// cancelled it, or an owner cancelled it) or `Discarded` (out of attempts).
    pub state: store::State,
    /// The bounded code the job ended with, such as `actor_refused`.
    pub failure_code: Option<String>,
    pub args: Value,
}
pub type EndingFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
/// The owner's way out for a record that waits on a job. Queue calls it once
/// per ended job, in `tx`, which it commits together with marking the job
/// told: either both happen or neither, and a failure is tried again later.
/// Move the waiting record to its named state through the owner's normal
/// path with `scope` (the binding's principal in the job's tenant). Return
/// `Ok` when nothing waits on this job any more (the record moved on, or is
/// gone): the call is level-triggered, not a command.
pub trait Ending: Send + Sync {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a>;
}
pub struct EndingService(pub Arc<dyn Ending>);
/// How a worker's owner is told that a job ended without finishing. The
/// owner's `service` resolves to [`EndingService`]. Queue seals the scope of
/// `principal`, a system principal the same module declares, in the job's
/// tenant and decides `capability` (inside that principal's declaration) in
/// the same transaction before calling it. The principal holds its declared
/// keys unless the tenant denies one (ADR 47).
#[derive(Clone, Copy)]
pub struct EndingBinding {
    pub service: &'static str,
    pub principal: &'static str,
    pub capability: &'static str,
}
fn validate_endings(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let binding = entry.get::<EndingBinding>()?;
        if !binding
            .service
            .starts_with(&format!("{}.", entry.provenance.module))
            || [binding.principal, binding.capability]
                .iter()
                .any(|key| key.is_empty() || key.len() > 200)
        {
            return Err(RegistryError::Contribution(format!(
                "invalid ending binding {}",
                entry.id
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<EndingBinding>(ENDINGS,"base/queue",validate_endings) }
struct BoundEnding {
    service: Arc<EndingService>,
    principal: &'static str,
    capability: &'static str,
}
/// Ended jobs told per poll and process; the rest wait for the next poll.
const ENDING_BATCH: i64 = 100;
/// The most one owner's ending hook may take. It is one short transaction, so
/// a stalled owner costs the endings behind it this, not a whole attempt.
const ENDING_BOUND: Duration = Duration::from_secs(60);

/// Who the job runs as, re-proven on every attempt and again in `begin`.
#[derive(Clone, Debug)]
pub enum Identity {
    /// The user who enqueued the job, with the same party facets as then.
    /// Boxed: a sealed scope is far larger than a system identity.
    User(Box<Scope>),
    /// A named system principal, declared in Authz with a durable tenant grant.
    System(SystemScope),
}
#[derive(Clone)]
pub struct Execution {
    pub job_id: i64,
    pub attempt: i32,
    pub max_attempts: i32,
    identity: Identity,
    /// The sealed scope this attempt runs under: the user's, or the system
    /// principal's (`Authentication::for_system`, SP1), built per attempt.
    scope: Box<Scope>,
    ai_connection: Option<i64>,
    token: String,
    trace: String,
    capability: &'static str,
    authentication: Arc<Authentication>,
    boundary: Arc<MutationBoundary>,
}
impl Execution {
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
    /// The originating AI connection ID when this job (or an ancestor slice)
    /// was queued through AI Connect.
    pub fn ai_connection(&self) -> Option<i64> {
        self.ai_connection
    }
    /// The sealed scope to hand owner facades: the user behind a
    /// user-enqueued job, or the named system principal of a system job
    /// (SP1), re-sealed on every attempt. `Some` for both kinds; the
    /// `Option` is kept for the owners written when a system job had none.
    pub fn scope(&self) -> Option<&Scope> {
        Some(&self.scope)
    }
    pub fn tenant(&self) -> i64 {
        match &self.identity {
            Identity::User(scope) => scope.tenant(),
            Identity::System(scope) => scope.tenant(),
        }
    }
    /// Fences a business transaction against expired/replaced/cancelled claims.
    /// The queue row remains locked until owner commit/rollback, serializing it
    /// with cancellation and recovery. Reauthorize target-specific operations
    /// inside this transaction too. Keep it short; never hold it over external IO.
    /// An external effect still requires the owner's durable idempotency key.
    pub async fn begin<'a>(
        &self,
        client: &'a mut tokio_postgres::Client,
        action: impl Into<String>,
    ) -> Result<MutationTransaction<'a>> {
        let mut context = match &self.identity {
            Identity::User(scope) => scope.mutation_context(action),
            Identity::System(scope) => scope.mutation_context(action),
        };
        context.trace_id = self.trace.clone();
        let tx = self.boundary.begin(client, context).await?;
        self.fence(tx.sql()).await?;
        Ok(tx)
    }

    /// The fence [`Execution::begin`] takes, inside a transaction the owner
    /// opened itself (a write in another tenant, with that tenant's own
    /// context): the job's row stays locked until it ends, and the job's
    /// identity and capability are proven again. `Error::Conflict` when the
    /// claim was cancelled, expired or replaced: stop, telling nobody more.
    pub async fn fence(&self, sql: &tokio_postgres::Transaction<'_>) -> Result<()> {
        let alive = sql.query_opt("SELECT id FROM base_queue_jobs WHERE id=$1 AND tenant_id=$2 AND state='executing' AND lease_token=$3 AND lease_expires_at>clock_timestamp() FOR UPDATE", &[&self.job_id,&self.tenant(),&self.token]).await?.is_some();
        if !alive {
            return Err(Error::Conflict);
        }
        match &self.identity {
            Identity::User(captured) => {
                let scope = self
                    .authentication
                    .authenticate_job(
                        sql,
                        captured.tenant(),
                        captured.user(),
                        captured.current_company().map(|id| id.get()),
                    )
                    .await?;
                if !same_actor(&scope, captured) {
                    return Err(Error::Unauthorized);
                }
                bilibi_authz::authorize_key(sql, &scope, self.capability).await?;
            }
            Identity::System(captured) => {
                let scope =
                    SystemScope::rehydrate(sql, captured.tenant(), captured.principal()).await?;
                bilibi_authz::authorize_system(sql, &scope, self.capability).await?;
            }
        }
        Ok(())
    }

    pub async fn defer_until(
        &self,
        tx: &MutationTransaction<'_>,
        run_at: std::time::SystemTime,
    ) -> Result<()> {
        let tenant = self.tenant();
        if tx.context().tenant != tenant {
            return Err(Error::Forbidden);
        }
        let updated = tx
            .sql()
            .execute(
                "UPDATE base_queue_jobs SET state='scheduled',attempt=attempt-1,available_at=$4,
                    updated_at=clock_timestamp(),lease_token=NULL,lease_expires_at=NULL
                WHERE tenant_id=$1 AND id=$2 AND state='executing' AND lease_token=$3 AND lease_expires_at>clock_timestamp()",
                &[&tenant, &self.job_id, &self.token, &run_at],
            )
            .await?;
        if updated == 0 {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}
fn same_actor(a: &Scope, b: &Scope) -> bool {
    a.tenant() == b.tenant()
        && a.user() == b.user()
        && a.current_company() == b.current_company()
        && a.actor().person() == b.actor().person()
        && a.actor().organisation() == b.actor().organisation()
        && a.actor().affiliation() == b.actor().affiliation()
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub concurrency: usize,
    pub poll_interval: Duration,
    pub lease_seconds: i32,
    pub max_runtime: Duration,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            concurrency: 10,
            poll_interval: Duration::from_secs(1),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(900),
        }
    }
}
impl Config {
    fn validate(self) -> Result<Self> {
        if !(1..=64).contains(&self.concurrency)
            || !(3..=3600).contains(&self.lease_seconds)
            || self.poll_interval < Duration::from_millis(10)
            || self.poll_interval > Duration::from_secs(60)
            || self.max_runtime.is_zero()
            || self.max_runtime > Duration::from_secs(86400)
        {
            return Err(Error::Invalid);
        }
        Ok(self)
    }
}
struct BoundHandler {
    service: Arc<HandlerService>,
    capability: &'static str,
    policy: Option<CapabilityPolicy>,
}
impl BoundHandler {
    /// The one key this attempt is decided on. A tenant that is not the
    /// operator's uses the policy's key for the job's actor kind.
    async fn capability_for(
        &self,
        client: &impl tokio_postgres::GenericClient,
        tenant: i64,
        system: bool,
    ) -> Result<&'static str> {
        let Some(policy) = self.policy else {
            return Ok(self.capability);
        };
        if bilibi_authz::in_operator_tenant(client, tenant).await? {
            return Ok(self.capability);
        }
        Ok(if system {
            policy.tenant_system
        } else {
            policy.tenant_user
        })
    }
}
/// The loops one executor runs: the job slots and the endings teller.
#[derive(Clone, Copy, Debug)]
enum Loop {
    Slot,
    Endings,
}
impl Loop {
    fn label(self) -> &'static str {
        match self {
            Self::Slot => "slot",
            Self::Endings => "endings",
        }
    }
}

/// Why a loop task ended, when it did not simply return.
fn loop_end(
    ended: std::result::Result<(tokio::task::Id, Result<()>), tokio::task::JoinError>,
) -> (tokio::task::Id, Option<String>) {
    match ended {
        Ok((id, Ok(()))) => (id, None),
        Ok((id, Err(error))) => (id, Some(error.to_string())),
        Err(error) => {
            let id = error.id();
            (id, Some(join_cause(error)))
        }
    }
}

fn join_cause(error: tokio::task::JoinError) -> String {
    if error.is_cancelled() {
        return "cancelled".to_owned();
    }
    let Ok(payload) = error.try_into_panic() else {
        return "ended".to_owned();
    };
    let text = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    let Some(line) = text.and_then(|text| text.lines().next()) else {
        return "panicked".to_owned();
    };
    let line = bilibi_module_registry::log_detail(line);
    if line.is_empty() {
        "panicked".to_owned()
    } else {
        format!("panicked: {line}")
    }
}
pub struct Executor {
    /// The host's pool: one unit per claim, attempt, heartbeat and ending.
    pool: Pool,
    queue: Arc<Queue>,
    authentication: Arc<Authentication>,
    boundary: Arc<MutationBoundary>,
    handlers: BTreeMap<&'static str, BoundHandler>,
    observers: Vec<Arc<ObserverService>>,
    endings: BTreeMap<&'static str, BoundEnding>,
    config: Config,
    claim_failures: ClaimFailures,
    /// Held by the idle slot that watches the queue.
    watching: tokio::sync::Mutex<()>,
}
impl Executor {
    /// Call after Services::install: owners are upstream of Queue and bind their
    /// handler services during boot. Missing/foreign bindings fail before work.
    pub fn from_services(services: &Services, pool: &Pool, config: Config) -> Result<Arc<Self>> {
        let queue = services.get::<Queue>("base/queue.store")?;
        let catalog: &Catalog = services.catalog()?;
        let mut handlers = BTreeMap::new();
        for entry in catalog.entries::<HandlerBinding>(HANDLERS)? {
            let worker = queue.workers().get(entry.id)?;
            if worker.module != entry.provenance.module {
                return Err(Error::Invalid);
            }
            let binding = entry.get::<HandlerBinding>()?;
            if !bilibi_authz::vocabulary()?
                .capabilities
                .contains_key(binding.capability)
            {
                return Err(Error::Invalid);
            }
            handlers.insert(
                entry.id,
                BoundHandler {
                    service: services.get(binding.service)?,
                    capability: binding.capability,
                    policy: None,
                },
            );
        }
        for entry in catalog.entries::<CapabilityPolicy>(CAPABILITY_POLICIES)? {
            let policy = *entry.get::<CapabilityPolicy>()?;
            let worker = queue.workers().get(entry.id)?;
            let capabilities = &bilibi_authz::vocabulary()?.capabilities;
            if worker.module != entry.provenance.module
                || !capabilities.contains_key(policy.tenant_system)
                || !capabilities.contains_key(policy.tenant_user)
            {
                return Err(Error::Invalid);
            }
            handlers.get_mut(entry.id).ok_or(Error::Invalid)?.policy = Some(policy);
        }
        if queue.workers().iter().any(|w| !handlers.contains_key(w.id)) {
            return Err(Error::Invalid);
        }
        let observers = catalog
            .entries::<ObserverBinding>(OBSERVERS)?
            .iter()
            .map(|entry| services.get(entry.get::<ObserverBinding>()?.service))
            .collect::<bilibi_module_registry::Result<_>>()?;
        let mut endings = BTreeMap::new();
        for entry in catalog.entries::<EndingBinding>(ENDINGS)? {
            let binding = *entry.get::<EndingBinding>()?;
            let worker = queue.workers().get(entry.id)?;
            let vocabulary = bilibi_authz::vocabulary()?;
            // The owner's own principal, deciding a key it declared: a module
            // can never record its way out as another module's principal.
            if worker.module != entry.provenance.module
                || vocabulary.principal_module(binding.principal) != Some(entry.provenance.module)
                || !vocabulary.capabilities.contains_key(binding.capability)
                || !vocabulary
                    .system_principals
                    .get(binding.principal)
                    .is_some_and(|declared| declared.capabilities.contains(&binding.capability))
            {
                return Err(Error::Invalid);
            }
            endings.insert(
                entry.id,
                BoundEnding {
                    service: services.get(binding.service)?,
                    principal: binding.principal,
                    capability: binding.capability,
                },
            );
        }
        Ok(Arc::new(Self {
            pool: pool.clone(),
            queue,
            authentication: services.get("base/tenancy.authentication")?,
            boundary: services.get("base/database.mutations")?,
            handlers,
            observers,
            endings,
            config: config.validate()?,
            claim_failures: ClaimFailures::default(),
            watching: tokio::sync::Mutex::default(),
        }))
    }
    /// One loop per slot, bounded by config; each app process runs independently.
    /// Stopping drops in-flight handlers (transactions roll back). Their leases
    /// remain durable and are recovered by a subsequent worker process.
    /// A slot (or the endings loop) that ends while the process still runs, by
    /// a panic or an unexpected return, is started again after a poll interval:
    /// the pages keep serving, so a silently idle executor would go unnoticed.
    /// Shutdown is not that failure. The loop returns as soon as it sees the
    /// watch, which is often before this select takes the shutdown branch, so
    /// that return is not logged and the loop is not started again.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let mut slots = JoinSet::new();
        let mut running = BTreeMap::new();
        for _ in 0..self.config.concurrency {
            self.start(&mut slots, &mut running, Loop::Slot, &shutdown, false);
        }
        self.start(&mut slots, &mut running, Loop::Endings, &shutdown, false);
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                change = shutdown.changed() => { if change.is_err() || *shutdown.borrow() { break; } }
                ended = slots.join_next_with_id() => {
                    let Some(ended) = ended else { break };
                    let (id, cause) = loop_end(ended);
                    let Some(which) = running.remove(&id) else { continue };
                    if *shutdown.borrow() {
                        continue;
                    }
                    let cause = cause.unwrap_or_else(|| "returned without an error".to_owned());
                    let cause = bilibi_module_registry::log_detail(&cause);
                    let cause = if cause.is_empty() {
                        "unknown".to_owned()
                    } else {
                        cause
                    };
                    let detail = format!("{}: {cause}", which.label());
                    bilibi_module_registry::server_log!(
                        Error,
                        "queue loop ended; restarting it" =>
                        "queue loop ended; restarting it: {detail}",
                        detail: detail.clone(),
                        detail = detail.as_str()
                    );
                    self.start(&mut slots, &mut running, which, &shutdown, true);
                }
            }
        }
        slots.abort_all();
        while slots.join_next().await.is_some() {}
        Ok(())
    }
    fn start(
        self: &Arc<Self>,
        slots: &mut JoinSet<Result<()>>,
        running: &mut BTreeMap<tokio::task::Id, Loop>,
        which: Loop,
        shutdown: &watch::Receiver<bool>,
        delayed: bool,
    ) {
        let executor = self.clone();
        let mut stop = shutdown.clone();
        let handle = slots.spawn(async move {
            if delayed {
                tokio::select! {
                    _ = tokio::time::sleep(executor.config.poll_interval) => {}
                    _ = stop.changed() => { return Ok(()); }
                }
            }
            match which {
                Loop::Slot => executor.slot(stop).await,
                Loop::Endings => executor.endings(stop).await,
            }
        });
        running.insert(handle.id(), which);
    }
    async fn slot(self: Arc<Self>, mut stop: watch::Receiver<bool>) -> Result<()> {
        while !*stop.borrow() {
            // More jobs may be waiting after the last one: claim at once. A
            // job that failed backs off in the database (its `available_at`),
            // so this never claims it again early.
            let claim = match self.claim().await {
                Some(claim) => claim,
                None => match self.watch_for_work(&mut stop).await {
                    Some(claim) => claim,
                    None => return Ok(()),
                },
            };
            if self.execute(claim).await.is_err() {
                bilibi_module_registry::server_log!(
                    Error,
                    "queue execution infrastructure unavailable"
                );
                tokio::select! {
                    _ = tokio::time::sleep(self.config.poll_interval) => {}
                    _ = stop.changed() => { return Ok(()); }
                }
            }
        }
        Ok(())
    }
    /// Infrastructure errors do not expose SQL/args or terminate the whole
    /// executor; abandoned claims are reconciled by DB lease recovery.
    async fn claim(&self) -> Option<store::Claim> {
        // The claim's own unit, returned before the attempt opens its own.
        let claimed = store::claim(
            &mut self.pool.open(),
            self.config.lease_seconds,
            self.queue.workers().ai_hold_workers(),
            self.queue.workers().ai_cancel_workers(),
        )
        .await;
        match claimed {
            Ok(claim) => {
                self.claim_failures.record_recovery();
                claim
            }
            Err(error) => {
                self.claim_failures.record_failure(error.diagnostic_class());
                None
            }
        }
    }
    /// Waits for a job and claims it; `None` on shutdown. Only one of the idle
    /// slots watches the queue, for all of them. When it finds a job the next
    /// one takes the watch and looks at once, so a burst fills every slot.
    async fn watch_for_work(&self, stop: &mut watch::Receiver<bool>) -> Option<store::Claim> {
        let _watching = tokio::select! {
            watching = self.watching.lock() => watching,
            _ = stop.changed() => return None,
        };
        loop {
            let next = store::next_due(&self.pool.open()).await;
            let mut wait = self.config.poll_interval;
            match next {
                Ok(Some(due)) if due.is_zero() => {
                    // Due but not claimed: its group is busy, or another
                    // process has it. Look again after a poll interval.
                    if let Some(claim) = self.claim().await {
                        return Some(claim);
                    }
                }
                Ok(next) => {
                    self.claim_failures.record_recovery();
                    wait = next.map_or(wait, |due| due.min(wait));
                }
                Err(error) => self.claim_failures.record_failure(error.diagnostic_class()),
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = store::WAITING.notified() => {}
                _ = stop.changed() => return None,
            }
        }
    }
    /// Tells owners about their jobs that ended without finishing, one
    /// transaction per job. Level-triggered: a cancelled or discarded job of a
    /// worker with an [`Ending`] is due until told, so a crash between ending
    /// and telling only delays it. Several processes skip each other's rows.
    async fn endings(self: Arc<Self>, mut stop: watch::Receiver<bool>) -> Result<()> {
        let workers: Vec<String> = self.endings.keys().map(|id| (*id).to_owned()).collect();
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            if !workers.is_empty() {
                // Bound first: a unit in the scrutinee would live through
                // the arms, beside the units they open.
                let due = store::due_endings(&self.pool.open(), &workers, ENDING_BATCH).await;
                match due {
                    Ok(due) => {
                        // A full batch may leave more waiting: take the next
                        // at once, but only when every job in it was told; a
                        // row another process holds, or a failure that could
                        // not be recorded, would come straight back.
                        let mut more = due.len() as i64 == ENDING_BATCH;
                        for (id, tenant, worker) in due {
                            if *stop.borrow() {
                                return Ok(());
                            }
                            // Its own task and deadline: an owner's panic or
                            // stall fails this ending, never the executor.
                            let executor = self.clone();
                            let told = tokio::spawn(async move {
                                tokio::time::timeout(
                                    executor.config.max_runtime.min(ENDING_BOUND),
                                    executor.tell(id, tenant, &worker),
                                )
                                .await
                            })
                            .await;
                            match told {
                                Ok(Ok(Ok(true))) => {}
                                Ok(Ok(Ok(false))) => more = false,
                                _ => {
                                    more = false;
                                    bilibi_module_registry::server_log!(
                                        Error,
                                        "error: queue ending hook failed"
                                    );
                                    if store::ending_failed(&self.pool.open(), id).await.is_err() {
                                        bilibi_module_registry::server_log!(
                                            Error,
                                            "queue could not record an ending failure"
                                        );
                                    }
                                }
                            }
                        }
                        if more {
                            continue;
                        }
                    }
                    Err(_) => bilibi_module_registry::server_log!(
                        Error,
                        "queue could not read pending endings"
                    ),
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(self.config.poll_interval) => {}
                _ = stop.changed() => { return Ok(()); }
            }
        }
    }
    /// One ended job: the principal's scope, its capability, the owner's
    /// hook and the told mark, in one audited transaction attributed to the
    /// principal. A job already told, retried or taken by another process
    /// is left alone: `false`, as nothing was told.
    async fn tell(&self, id: i64, tenant: i64, worker_id: &str) -> Result<bool> {
        let bound = self.endings.get(worker_id).ok_or(Error::Invalid)?;
        let worker = self.queue.workers().get(worker_id)?;
        let mut db = self.pool.open();
        let client = db.get_mut().await?;
        let system = SystemScope::rehydrate(&**client, tenant, Some(bound.principal)).await?;
        if system.principal() != Some(bound.principal) {
            return Err(Error::Unauthorized);
        }
        let scope = self.authentication.for_system(&**client, &system).await?;
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("queue.job.ended"))
            .await?;
        let Some(row) = tx.sql().query_opt("SELECT worker_module,state,failure_code,args FROM base_queue_jobs WHERE id=$1 AND tenant_id=$2 AND worker_id=$3 AND state IN ('cancelled','discarded') AND ending IS NULL FOR UPDATE SKIP LOCKED", &[&id,&tenant,&worker.id]).await? else {
            return tx.rollback().await.map(|()| false);
        };
        if row.get::<_, &str>(0) != worker.module {
            return Err(Error::Invalid);
        }
        bilibi_authz::authorize_system(tx.sql(), &system, bound.capability).await?;
        let args: Value = row.get(3);
        arguments::validate(&args)?;
        let args = (worker.definition.validate)(args)?;
        arguments::validate(&args)?;
        let state: String = row.get(1);
        let ended = Ended {
            job_id: id,
            worker_id: worker.id.to_owned(),
            state: store::State::parse(&state)?,
            failure_code: row.get(2),
            args,
        };
        bound.service.0.ended(&mut tx, &scope, &ended).await?;
        tx.mutate(move |sql| Box::pin(async move {
            sql.execute("UPDATE base_queue_jobs SET ending='told',updated_at=clock_timestamp() WHERE id=$1 AND tenant_id=$2", &[&id,&tenant]).await?;
            Ok(((), vec![bilibi_database::Change {kind:"base/queue.job".into(),id,old:serde_json::json!({"state":state,"ending":null}),new:serde_json::json!({"state":state,"ending":"told"})}]))
        })).await?;
        tx.commit().await.map(|()| true)
    }
    async fn prepare(
        &self,
        db: &Db,
        claim: &store::Claim,
        resolved: &OnceLock<Attribution>,
    ) -> Result<(Execution, Arc<HandlerService>, Value)> {
        let row = &claim.row;
        let worker = self.queue.workers().get(row.get("worker_id"))?;
        if worker.module != row.get::<_, &str>("worker_module") {
            return Err(Error::Invalid);
        }
        let bound = self.handlers.get(worker.id).ok_or(Error::Invalid)?;
        let client = db.get().await?;
        let (identity, scope, capability) = match row.get::<_, &str>("actor_kind") {
            "user" => {
                let scope = self
                    .authentication
                    .authenticate_job(
                        &**client,
                        row.get("tenant_id"),
                        row.get("actor_id"),
                        row.get("work_company_id"),
                    )
                    .await?;
                // Captured identity facets must still be current. Never substitute a new
                // organisation or affiliation simply because the account changed.
                if scope.actor().person().map(|id| id.get())
                    != row.get::<_, Option<i64>>("person_id")
                    || scope.actor().organisation().map(|id| id.get())
                        != row.get::<_, Option<i64>>("organisation_id")
                    || scope.actor().affiliation().map(|id| id.get())
                        != row.get::<_, Option<i64>>("affiliation_id")
                {
                    return Err(Error::Unauthorized);
                }
                let capability = bound
                    .capability_for(&**client, scope.tenant(), false)
                    .await?;
                bilibi_authz::authorize_key(&**client, &scope, capability).await?;
                let scope = scope.in_job();
                let sealed = Box::new(scope.clone());
                (Identity::User(Box::new(scope)), sealed, capability)
            }
            "system" => {
                // Declaration and durable grant are read live; a principal whose
                // declaration was removed, or a tenant no longer active, is refused.
                let principal: Option<String> = row.get("system_principal");
                let scope =
                    SystemScope::rehydrate(&**client, row.get("tenant_id"), principal.as_deref())
                        .await?;
                if scope.principal().is_none() {
                    return Err(Error::Unauthorized);
                }
                let capability = bound
                    .capability_for(&**client, scope.tenant(), true)
                    .await?;
                bilibi_authz::authorize_system(&**client, &scope, capability).await?;
                // The principal's sealed scope for this attempt (SP1): owner
                // facades decide on it by the principal's name.
                let sealed = Box::new(self.authentication.for_system(&**client, &scope).await?);
                (Identity::System(scope), sealed, capability)
            }
            _ => return Err(Error::Invalid),
        };
        let _ = resolved.set(audit::from_scope(&scope, row.get("trace_id")));
        let args: Value = row.get("args");
        arguments::validate(&args)?;
        let args = (worker.definition.validate)(args)?;
        arguments::validate(&args)?;
        Ok((
            Execution {
                job_id: row.get("id"),
                attempt: row.get("attempt"),
                max_attempts: row.get("max_attempts"),
                identity,
                scope,
                ai_connection: row.get("ai_connection_id"),
                token: claim.token.clone(),
                trace: row.get("trace_id"),
                capability,
                authentication: self.authentication.clone(),
                boundary: self.boundary.clone(),
            },
            bound.service.clone(),
            args,
        ))
    }
    async fn execute(self: &Arc<Self>, claim: store::Claim) -> Result<()> {
        let id = claim.row.get("id");
        let tenant_id: i64 = claim.row.get("tenant_id");
        let worker_id: String = claim.row.get("worker_id");
        let trace_id: String = claim.row.get("trace_id");
        let attempt: i32 = claim.row.get("attempt");
        let max: i32 = claim.row.get("max_attempts");
        let token = claim.token.clone();
        // Preparation runs in a child too: validator panics and slow verifiers
        // are isolated, bounded, and heartbeat-protected just like owner code.
        let resolved = Arc::new(OnceLock::new());
        let executor = self.clone();
        let resolved_in_child = resolved.clone();
        let facts = JobFacts {
            worker_id: worker_id.clone(),
            attempt,
            max_attempts: max,
        };
        let mut child = JoinSet::new();
        child.spawn(async move {
            // The attempt's unit of work, opened in its own task and dropped
            // with it: preparation and the owner's handler share it.
            let mut db = executor.pool.open();
            let work: HandlerFuture<'_> = Box::pin(async {
                match executor.prepare(&db, &claim, &resolved_in_child).await {
                    Ok((execution, handler, args)) => {
                        db.release();
                        handler.0.perform(&mut db, &execution, args).await
                    }
                    Err(Error::Unauthorized | Error::Forbidden) => Outcome::Cancel("actor_refused"),
                    Err(Error::Invalid | Error::NotFound) => Outcome::Cancel("worker_args_refused"),
                    Err(error) => {
                        let code = error.diagnostic_class();
                        let cause = match &error {
                            Error::Refused(_) | Error::Stale { .. } => code.to_owned(),
                            _ => format!("{error:?}"),
                        };
                        let trace: &str = claim.row.get("trace_id");
                        let trace = if uuid::Uuid::try_parse(trace).is_ok() {
                            trace
                        } else {
                            "unavailable"
                        };
                        let worker = bilibi_module_registry::log_identifier(&facts.worker_id);
                        bilibi_module_registry::server_log!(
                            Error,
                            "queue job preparation failed" =>
                            "error: queue job preparation failed: code={code} worker={worker} job={id} trace={trace}: {cause}",
                            detail: cause,
                            code = code,
                            worker = worker,
                            id = id,
                            trace = trace,
                            cause = cause
                        );
                        Outcome::Retry("prepare_unavailable")
                    }
                }
            });
            executor
                .observers
                .iter()
                .fold(work, |work, observer| {
                    observer.0.observe(facts.clone(), work)
                })
                .await
        });
        let lease = Duration::from_secs(self.config.lease_seconds as u64);
        let beat = lease / 3;
        let mut heartbeat = tokio::time::interval(beat);
        // A renewal that waits (behind the row lock of an owner's fenced
        // transaction, or for a busy pool) must not time out independently:
        // keep it in flight while the attempt runs. Its answer that the lease
        // is gone stops the handler; the attempt deadline still applies.
        let mut beats = JoinSet::new();
        let mut renewed_at = tokio::time::Instant::now();
        let deadline = tokio::time::sleep(self.config.max_runtime);
        tokio::pin!(deadline);
        let outcome = loop {
            tokio::select! {
                result = child.join_next() => break match result {Some(Ok(outcome))=>outcome,_=>Outcome::Retry("worker_panicked")},
                _ = &mut deadline => {
                    bilibi_module_registry::server_log!(Error, "error: a queue job exceeded its time limit");
                    break Outcome::Retry("worker_timed_out")
                },
                _ = heartbeat.tick(), if beats.is_empty() => {
                    let (pool, token, seconds) = (self.pool.clone(), token.clone(), self.config.lease_seconds);
                    let asked = tokio::time::Instant::now();
                    beats.spawn(async move { (asked, store::heartbeat(&pool.open(), id, &token, seconds).await) });
                }
                Some(answer) = beats.join_next() => match answer {
                    Ok((asked, Ok(true))) => renewed_at = asked,
                    Ok((_, Ok(false))) => return Ok(()),
                    // A database error fails one renewal, not the attempt: the
                    // handler keeps running while the next beat still falls
                    // inside the lease it holds, and is dropped before that
                    // lease can run out.
                    _ if renewed_at.elapsed() + beat < lease => {}
                    _ => return Err(Error::Internal),
                },
            }
        };
        child.abort_all();
        while child.join_next().await.is_some() {}
        let (state, code) = match outcome {
            Outcome::Completed => ("completed", None),
            Outcome::Cancel(code) if valid_code(code) => ("cancelled", Some(code)),
            Outcome::Retry(code) if valid_code(code) => (
                if attempt >= max {
                    "discarded"
                } else {
                    "retryable"
                },
                Some(code),
            ),
            _ => {
                bilibi_module_registry::server_log!(
                    Error,
                    "error: a queue job returned an invalid outcome"
                );
                (
                    if attempt >= max {
                        "discarded"
                    } else {
                        "retryable"
                    },
                    Some("invalid_worker_result"),
                )
            }
        };
        let who = match resolved.get() {
            Some(who) => who.clone(),
            None => audit::queue_principal(tenant_id, trace_id)?,
        };
        store::finish(
            &mut self.pool.open(),
            store::Finish {
                id,
                token: &token,
                worker_id: &worker_id,
                attempt,
                state,
                code,
                who: &who,
            },
        )
        .await?;
        Ok(())
    }
}
