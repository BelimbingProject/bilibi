//! Durable insertion and lease-fenced execution. Owners must make effects idempotent.
mod ai_hold;
mod arguments;
mod audit;
mod claim_failures;
mod execution;
mod registry;
mod store;
pub use registry::{
    OnAiTenantOff, RegisteredWorker, TenantFifo, Worker, Workers, AI_TENANT_OFF_POLICIES,
    TENANT_FIFO, WORKERS,
};

use bilibi_authz::SystemScope;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Catalog, Module, Service};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::SystemTime;

/// Stable reference; transport arguments and actor metadata never escape here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobRef {
    id: i64,
}
impl JobRef {
    pub fn id(self) -> i64 {
        self.id
    }
}
pub struct Queue {
    workers: Workers,
}
impl Queue {
    pub fn new(workers: Workers) -> Self {
        Self { workers }
    }
    pub fn workers(&self) -> &Workers {
        &self.workers
    }

    /// Captures identity from a sealed scope, never from args or caller metadata.
    /// Scope and audit context must agree. Caller retains commit/rollback control;
    /// `JobRef` is provisional until that outer transaction commits.
    /// This grants no capability: the owner must authorize its command and Q2
    /// must rehydrate current actor eligibility and reauthorize every execution.
    pub async fn enqueue_for(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        worker_id: &str,
        args: Value,
    ) -> Result<JobRef> {
        self.enqueue_user(
            tx,
            scope,
            worker_id,
            args,
            scope.current_company().map(|id| id.get()),
        )
        .await
    }

    pub async fn enqueue_tenant_wide(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        worker_id: &str,
        args: Value,
    ) -> Result<JobRef> {
        self.enqueue_user(tx, scope, worker_id, args, None).await
    }

    async fn enqueue_user(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        worker_id: &str,
        args: Value,
        company: Option<i64>,
    ) -> Result<JobRef> {
        // A job's next slice must keep its `ai_connection_id`; only
        // [`Queue::enqueue_next`] does, so a handler may not start one with
        // this method by mistake.
        if scope.channel() == bilibi_tenancy::Channel::Job {
            return Err(Error::Refused(
                "A job's next slice uses enqueue_next, not enqueue_for.".into(),
            ));
        }
        if scope.principal().is_some()
            || tx.context().tenant != scope.tenant()
            || tx.context().actor.kind != "user"
            || tx.context().actor.id != scope.user().to_string()
            || tx.context().impersonator.is_some()
        {
            return Err(Error::Forbidden);
        }
        let actor = Actor::User {
            user: scope.user(),
            person: scope.actor().person().map(|id| id.get()),
            organisation: scope.actor().organisation().map(|id| id.get()),
            affiliation: scope.actor().affiliation().map(|id| id.get()),
            company,
            ai_connection: scope.agent().map(|agent| agent.connection()),
        };
        self.insert(tx, scope.tenant(), actor, worker_id, args, None)
            .await
    }
    /// Enqueues a continuation job from inside a running [`Execution`],
    /// preserving the originating `ai_connection_id` so slice 2+ of AI-started
    /// work stays subject to the tenant's AI Connect switch and to its
    /// connection being revoked or switched off.
    ///
    /// `scope` is the person the job runs as, in the execution's tenant. Only a
    /// system principal's execution (an installation-wide sweep) may queue it in
    /// another tenant.
    pub async fn enqueue_next(
        &self,
        tx: &mut MutationTransaction<'_>,
        execution: &Execution,
        scope: &Scope,
        worker_id: &str,
        args: Value,
    ) -> Result<JobRef> {
        let foreign = execution.tenant() != scope.tenant();
        if scope.principal().is_some()
            || (foreign && !matches!(execution.identity(), Identity::System(_)))
            || tx.context().tenant != scope.tenant()
            || tx.context().actor.kind != "user"
            || tx.context().actor.id != scope.user().to_string()
            || tx.context().impersonator.is_some()
        {
            return Err(Error::Forbidden);
        }
        let actor = Actor::User {
            user: scope.user(),
            person: scope.actor().person().map(|id| id.get()),
            organisation: scope.actor().organisation().map(|id| id.get()),
            affiliation: scope.actor().affiliation().map(|id| id.get()),
            company: scope.current_company().map(|id| id.get()),
            // An AI connection belongs to its tenant, so it never follows a job
            // into another one (a system execution carries none anyway).
            ai_connection: execution
                .ai_connection()
                .filter(|_| !foreign)
                .or_else(|| scope.agent().map(|agent| agent.connection())),
        };
        self.insert(tx, scope.tenant(), actor, worker_id, args, None)
            .await
    }
    /// Records the tenant AI-off hold marker and applies each worker's
    /// [`OnAiTenantOff`] policy to every non-executing AI-queued job in
    /// `scope.tenant()`, inside the caller's audited transaction.
    pub async fn hold_ai_for_tenant(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        reason: &str,
    ) -> Result<AiSwitchOffOutcome> {
        ai_hold::hold_ai_for_tenant(&self.workers, tx, scope, reason).await
    }
    /// Stops what the AI `connections` started when their owner revokes them
    /// or switches them off: records a hold marker for each and applies each
    /// worker's [`OnAiTenantOff`] policy to every non-executing job they
    /// queued, in every tenant they worked in. Call it inside the write that
    /// ends the connections and return its changes from that write. The
    /// connections' owner module is the only caller: it has already decided
    /// who may end them.
    pub async fn hold_ai_for_connections_in(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        connections: &[i64],
        why: AiConnectionEnd,
    ) -> Result<(AiSwitchOffOutcome, Vec<Change>)> {
        ai_hold::hold_ai_for_connections_in(&self.workers, sql, connections, why).await
    }
    /// Clears the hold markers of connections their owner switched back on.
    /// Already-held jobs stay `held` until resumed or cancelled in the browser.
    pub async fn clear_ai_hold_for_connections_in(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        connections: &[i64],
    ) -> Result<()> {
        ai_hold::clear_ai_hold_for_connections_in(sql, connections).await
    }
    /// Clears the tenant AI-off hold marker when AI Connect turns back on.
    /// Already-held jobs stay `held` until resumed or cancelled in the browser.
    pub async fn clear_ai_hold_for_tenant(
        &self,
        tx: &MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        ai_hold::clear_ai_hold_for_tenant(tx, scope).await
    }
    /// Enqueue by a named system principal (a scheduler or maintenance edge),
    /// never a browser. The audit context must already name that principal in
    /// the same tenant, and the principal must be declared in Authz. Execution
    /// re-proves the live tenant, declaration and durable grant on every attempt.
    pub async fn enqueue_system(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &SystemScope,
        worker_id: &str,
        args: Value,
    ) -> Result<JobRef> {
        let principal = scope.principal().ok_or(Error::Forbidden)?;
        if tx.context().tenant != scope.tenant()
            || tx.context().actor.kind != "system"
            || tx.context().actor.id != principal
            || tx.context().impersonator.is_some()
            || !bilibi_authz::vocabulary()?
                .system_principals
                .contains_key(principal)
        {
            return Err(Error::Forbidden);
        }
        let actor = Actor::System(principal.to_owned());
        self.insert(tx, scope.tenant(), actor, worker_id, args, None)
            .await
    }
    /// Enqueue, inside another actor's transaction, a job that runs as a named
    /// system principal: a Platform delivery edge (Base Events) whose work is
    /// not that actor's command. The job and its audit row commit with the
    /// owner's writes and stay attributed to the transaction's actor and any
    /// impersonator. The job executes only as the principal, which re-proves
    /// its live declaration and durable tenant grant on every attempt, so it
    /// gains nothing the principal is not already granted in that tenant.
    pub async fn enqueue_system_within(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &SystemScope,
        worker_id: &str,
        args: Value,
    ) -> Result<JobRef> {
        self.enqueue_system_within_at(tx, scope, worker_id, args, None)
            .await
    }
    /// Enqueues a principal's job for an instant, in the caller's transaction.
    /// Uses the same declaration and tenant checks as `enqueue_system_within`.
    /// The job cannot be claimed before `available_at`. Past instants run now.
    pub async fn enqueue_system_at_within(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &SystemScope,
        worker_id: &str,
        args: Value,
        available_at: SystemTime,
    ) -> Result<JobRef> {
        self.enqueue_system_within_at(tx, scope, worker_id, args, Some(available_at))
            .await
    }
    async fn enqueue_system_within_at(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &SystemScope,
        worker_id: &str,
        args: Value,
        available_at: Option<SystemTime>,
    ) -> Result<JobRef> {
        let principal = scope.principal().ok_or(Error::Forbidden)?;
        if tx.context().tenant != scope.tenant()
            || !bilibi_authz::vocabulary()?
                .system_principals
                .contains_key(principal)
        {
            return Err(Error::Forbidden);
        }
        self.insert(
            tx,
            scope.tenant(),
            Actor::System(principal.to_owned()),
            worker_id,
            args,
            available_at,
        )
        .await
    }
    /// One retention pass: deletes jobs that finished more than `keep_days`
    /// days before `now` and returns how many. Zero keeps everything. A
    /// cancelled or discarded job whose owner has an [`Ending`] and was not
    /// told yet is kept. Housekeeping over transport state, called by the
    /// `base/schedule.queue-retention` task: no Audit row per deleted job, and
    /// no authority of its own, so the caller decides who may run it.
    pub async fn prune(
        &self,
        client: &impl tokio_postgres::GenericClient,
        keep_days: i64,
        now: SystemTime,
    ) -> Result<u64> {
        if keep_days == 0 {
            return Ok(0);
        }
        if !(1..=3650).contains(&keep_days) {
            return Err(Error::Invalid);
        }
        let cutoff = now - std::time::Duration::from_secs(keep_days as u64 * 86_400);
        store::prune(client, self.workers.told(), cutoff).await
    }
    async fn insert(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        actor: Actor,
        worker_id: &str,
        args: Value,
        available_at: Option<SystemTime>,
    ) -> Result<JobRef> {
        let worker = self.workers.get(worker_id)?;
        arguments::validate(&args)?;
        let args = (worker.definition.validate)(args)?;
        arguments::validate(&args)?;
        let trace = tx.context().trace_id.clone();
        let fifo_key = self.workers.tenant_fifo(worker_id, &args)?;
        if let Some(group) = fifo_key {
            let key = format!("base/queue.tenant-fifo:{worker_id}:{tenant}:{group}");
            tx.sql()
                .execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                    &[&key],
                )
                .await?;
        }
        let ai_conn = match &actor {
            Actor::User { ai_connection, .. } => *ai_connection,
            Actor::System(_) => None,
        };
        let ai_policy = self.workers.ai_policy(worker.id);
        let ai_off_reason = match ai_conn {
            Some(connection) if ai_policy != OnAiTenantOff::Finish => {
                ai_hold::reason_at_insert(tx.sql(), tenant, connection).await?
            }
            _ => None,
        };
        store::wake_on_commit(tx);
        tx.mutate(move |sql|Box::pin(async move {
            let (kind, actor_id, principal, person, organisation, affiliation, company, ai_connection) = match &actor {
                Actor::User { user, person, organisation, affiliation, company, ai_connection } => ("user", *user, None, *person, *organisation, *affiliation, *company, *ai_connection),
                Actor::System(principal) => ("system", 0, Some(principal.as_str()), None, None, None, None, None),
            };
            let (id, state, extra) = match (ai_off_reason.as_deref(), ai_policy) {
                (Some(reason), OnAiTenantOff::Hold) => {
                    let row = sql.query_one(
                        "INSERT INTO base_queue_jobs(tenant_id,worker_id,worker_module,args,actor_kind,actor_id,system_principal,person_id,organisation_id,affiliation_id,trace_id,max_attempts,work_company_id,available_at,state,held_at,hold_reason,fifo_key,ai_connection_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,COALESCE($14,clock_timestamp()),'held',clock_timestamp(),$17,$15,$16) RETURNING id,state",
                        &[&tenant,&worker.id,&worker.module,&args,&kind,&actor_id,&principal,&person,&organisation,&affiliation,&trace,&worker.definition.max_attempts,&company,&available_at,&fifo_key,&ai_connection,&reason],
                    ).await?;
                    (row.get("id"), row.get::<_, String>("state"), Some(("hold_reason", reason.to_owned())))
                }
                (Some(reason), OnAiTenantOff::Cancel) => {
                    let row = sql.query_one(
                        "INSERT INTO base_queue_jobs(tenant_id,worker_id,worker_module,args,actor_kind,actor_id,system_principal,person_id,organisation_id,affiliation_id,trace_id,max_attempts,work_company_id,available_at,state,cancelled_at,failure_code,fifo_key,ai_connection_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,COALESCE($14,clock_timestamp()),'cancelled',clock_timestamp(),$17,$15,$16) RETURNING id,state",
                        &[&tenant,&worker.id,&worker.module,&args,&kind,&actor_id,&principal,&person,&organisation,&affiliation,&trace,&worker.definition.max_attempts,&company,&available_at,&fifo_key,&ai_connection,&reason],
                    ).await?;
                    (row.get("id"), row.get::<_, String>("state"), Some(("failure_code", reason.to_owned())))
                }
                _ => {
                    let row = sql.query_one(
                        "INSERT INTO base_queue_jobs(tenant_id,worker_id,worker_module,args,actor_kind,actor_id,system_principal,person_id,organisation_id,affiliation_id,trace_id,max_attempts,work_company_id,available_at,state,fifo_key,ai_connection_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,COALESCE($14,clock_timestamp()),CASE WHEN $14::timestamptz > clock_timestamp() THEN 'scheduled' ELSE 'available' END,$15,$16) RETURNING id,state",
                        &[&tenant,&worker.id,&worker.module,&args,&kind,&actor_id,&principal,&person,&organisation,&affiliation,&trace,&worker.definition.max_attempts,&company,&available_at,&fifo_key,&ai_connection],
                    ).await?;
                    (row.get("id"), row.get::<_, String>("state"), None)
                }
            };
            // No args, names, email or credential material enters audit evidence.
            let mut new_ev = json!({"worker":worker.id,"state":state,"actor_kind":kind,"actor_id":actor_id,"system_principal":principal,"ai_connection_id":ai_connection,"max_attempts":worker.definition.max_attempts});
            if let Some((k, v)) = extra {
                new_ev[k] = json!(v);
            }
            let change = Change {kind:"base/queue.job".into(),id,old:Value::Null,new:new_ev};
            Ok((JobRef{id},vec![change]))
        })).await
    }
}
enum Actor {
    User {
        user: i64,
        person: Option<i64>,
        organisation: Option<i64>,
        affiliation: Option<i64>,
        company: Option<i64>,
        ai_connection: Option<i64>,
    },
    System(String),
}
inventory::submit! {
    Module {id:"base/queue",layer:bilibi_module_registry::Layer::Base,
        dependencies:&["base/module_registry","base/database","base/audit","base/tenancy","base/authz"],
        migrations:&[("base-queue-001",include_str!("../migrations/001-queue.sql")),("base-queue-002",include_str!("../migrations/002-queue-system-actor.sql")),("base-queue-003-work-company",include_str!("../migrations/003-work-company.sql")),("base-queue-004-job-endings",include_str!("../migrations/004-job-endings.sql")),("base-queue-005-status-counts",include_str!("../migrations/005-status-counts.sql")),("base-queue-006-tenant-fifo",include_str!("../migrations/006-tenant-fifo.sql")),("base-queue-007-ai-connection-hold",include_str!("../migrations/007-ai-connection-hold.sql")),("base-queue-008-ai-hold-policy",include_str!("../migrations/008-ai-hold-policy.sql")),("base-queue-009-ai-connection-holds",include_str!("../migrations/009-ai-connection-holds.sql"))],
        services:&[Service {id:"base/queue.store",factory:|_| {
            let catalog = Catalog::discover(&bilibi_module_registry::discover()?)?;
            Ok(Arc::new(Queue::new(Workers::from_catalog(&catalog)?)))
        }}],
    }
}

pub use ai_hold::{AiConnectionEnd, AiSwitchOffOutcome};
pub use arguments::validate as validate_arguments;
pub use execution::{
    CapabilityPolicy, Config, Ended, Ending, EndingBinding, EndingFuture, EndingService, Execution,
    Executor, Handler, HandlerBinding, HandlerFuture, HandlerService, Identity, JobFacts, Observer,
    ObserverBinding, ObserverService, Outcome, CAPABILITY_POLICIES, ENDINGS, HANDLERS, OBSERVERS,
};
pub use store::{
    cancel_for, health_status, lookup, overdue, resume_for, retry_for, runs_as, states, user_actor,
    JobStatus, State,
};
pub const SERVICE: &str = "base/queue.store";
