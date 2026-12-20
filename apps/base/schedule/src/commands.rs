//! Operator schedule commands (enable/disable, pause/resume, manual
//! run-now, and occurrence claims). Both the standalone facade methods and the
//! `*_in` variants for `base/agent_api` reviewed transactions share one path.
use crate::{
    definition::Overlap,
    lock,
    occurrence::{self, Refusal, Trigger, TriggeredBy},
    worker, Claimed, Eligibility, Enqueuer, Reach, Schedule, EXECUTE, MANAGE, PRINCIPAL,
    RESERVED_ARGUMENT,
};
use bilibi_authz::{authorize_operator, SystemScope};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use tokio_postgres::{Client, GenericClient};

impl Schedule {
    /// Enables or disables a definition inside a caller's transaction. An
    /// installed job is enabled until a person disables it (ADR 47), and the
    /// choice survives updates. Returns whether anything changed.
    pub async fn set_enabled_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        enabled: bool,
    ) -> Result<bool> {
        authorize_operator(tx.sql(), scope, MANAGE).await?;
        let _ = self.definitions.get(key).ok_or(Error::NotFound)?;
        lock(tx.sql(), key).await?;
        let key = key.to_owned();
        let chosen: Option<bool> = tx
            .sql()
            .query_opt(
                "SELECT enabled FROM base_schedule_choices WHERE key=$1",
                &[&key],
            )
            .await?
            .map(|row| row.get(0));
        // Without a choice a job runs, unless it still waits for a person.
        // Decide with the caller's own tenant, as the board does: a keep period
        // saved by another tenant does not count, an installation-wide one does.
        let was = match chosen {
            Some(was) => was,
            None => self.decided(tx.sql(), &key, Some(scope.tenant())).await?,
        };
        // Disabling a waiting job is still recorded, so that saving its keep
        // period later does not start it.
        if chosen == Some(enabled) || (chosen.is_none() && enabled && was) {
            return Ok(false);
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = sql
                    .query_one(
                        "INSERT INTO base_schedule_choices(key,enabled) VALUES($1,$2) \
                         ON CONFLICT (key) DO UPDATE SET enabled=$2,chosen_at=now() RETURNING id",
                        &[&key, &enabled],
                    )
                    .await?
                    .get(0);
                Ok((
                    true,
                    vec![Change {
                        kind: "base/schedule.review".into(),
                        id,
                        old: json!({"key": key, "enabled": was}),
                        new: json!({"key": key, "enabled": enabled}),
                    }],
                ))
            })
        })
        .await
    }

    /// Enables or disables a definition. Returns whether anything changed.
    pub async fn set_enabled(
        &self,
        client: &mut Client,
        scope: &Scope,
        key: &str,
        enabled: bool,
    ) -> Result<bool> {
        authorize_operator(&*client, scope, MANAGE).await?;
        let _ = self.definitions.get(key).ok_or(Error::NotFound)?;
        let action = if enabled {
            "schedule.task.enabled"
        } else {
            "schedule.task.disabled"
        };
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context(action))
            .await?;
        if !self.set_enabled_in(&mut tx, scope, key, enabled).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Pauses a definition inside a caller's transaction. Returns whether anything changed.
    pub async fn suppress_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
    ) -> Result<bool> {
        self.set_suppressed_in(tx, scope, key, true).await
    }

    /// Resumes a definition inside a caller's transaction. Returns whether anything changed.
    pub async fn resume_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
    ) -> Result<bool> {
        self.set_suppressed_in(tx, scope, key, false).await
    }

    async fn set_suppressed_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        suppressed: bool,
    ) -> Result<bool> {
        authorize_operator(tx.sql(), scope, MANAGE).await?;
        self.definitions.get(key).ok_or(Error::NotFound)?;
        lock(tx.sql(), key).await?;
        let present = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM base_schedule_suppressions WHERE key=$1",
                &[&key],
            )
            .await?
            .is_some();
        // A repeat command changes nothing, so it records nothing.
        if present == suppressed {
            return Ok(false);
        }
        let key = key.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = if suppressed {
                    sql.query_one(
                        "INSERT INTO base_schedule_suppressions(key) VALUES($1) RETURNING id",
                        &[&key],
                    )
                    .await?
                    .get(0)
                } else {
                    sql.query_one(
                        "DELETE FROM base_schedule_suppressions WHERE key=$1 RETURNING id",
                        &[&key],
                    )
                    .await?
                    .get(0)
                };
                Ok((
                    (),
                    vec![Change {
                        kind: "base/schedule.suppression".into(),
                        id,
                        old: json!({"key": key, "suppressed": !suppressed}),
                        new: json!({"key": key, "suppressed": suppressed}),
                    }],
                ))
            })
        })
        .await?;
        Ok(true)
    }

    /// Pauses a definition (a row means paused). Returns whether anything changed.
    pub async fn suppress(&self, client: &mut Client, scope: &Scope, key: &str) -> Result<bool> {
        self.set_suppressed(client, scope, key, true).await
    }
    /// Resumes a definition (deleting the row means resumed).
    pub async fn resume(&self, client: &mut Client, scope: &Scope, key: &str) -> Result<bool> {
        self.set_suppressed(client, scope, key, false).await
    }
    async fn set_suppressed(
        &self,
        client: &mut Client,
        scope: &Scope,
        key: &str,
        suppressed: bool,
    ) -> Result<bool> {
        authorize_operator(&*client, scope, MANAGE).await?;
        self.definitions.get(key).ok_or(Error::NotFound)?;
        let action = if suppressed {
            "schedule.task.paused"
        } else {
            "schedule.task.resumed"
        };
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context(action))
            .await?;
        let changed = self
            .set_suppressed_in(&mut tx, scope, key, suppressed)
            .await?;
        if !changed {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Whether a forbid-overlap installation definition currently has an active
    /// non-terminal occurrence (for preview checks before commit).
    pub async fn has_active_overlap(&self, client: &impl GenericClient, key: &str) -> Result<bool> {
        let item = self.definitions.get(key).ok_or(Error::NotFound)?;
        if item.definition.reach == Reach::EachTenant || item.definition.overlap != Overlap::Forbid
        {
            return Ok(false);
        }
        let overlap_key = format!("scheduler:{key}");
        let limit = occurrence::RECONCILE_BATCH * occurrence::RECONCILE_PAGES as i64;
        let rows = client
            .query(
                "SELECT tenant_id, job_id, reconcile_order FROM (\
                 SELECT tenant_id, job_id, overlap_key, \
                 CASE WHEN job_id IS NULL THEN NULL ELSE row_number() OVER (PARTITION BY (job_id IS NOT NULL) ORDER BY claimed_at, id) END AS reconcile_order \
                 FROM base_schedule_occurrences WHERE finished_at IS NULL AND key=$2\
                 ) occ WHERE overlap_key=$1",
                &[&overlap_key, &key],
            )
            .await?;
        for row in rows {
            let tenant: i64 = row.get(0);
            let Some(job_id) = row.get::<_, Option<i64>>(1) else {
                return Ok(true);
            };
            if row
                .get::<_, Option<i64>>(2)
                .is_none_or(|order| order > limit)
            {
                return Ok(true);
            }
            let states = bilibi_queue::states(client, tenant, &[job_id]).await?;
            if states.first().is_some_and(|job| !job.state.terminal()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The scheduler's claim for the occurrence at `intended_at`. See [`claim`].
    pub async fn claim_scheduled(
        &self,
        client: &mut Client,
        scheduler: &SystemScope,
        key: &str,
        intended_at: Timestamp,
    ) -> Result<std::result::Result<Claimed, Refusal>> {
        self.claim(
            client,
            Enqueuer::Scheduler(scheduler),
            key,
            intended_at,
            Trigger::Scheduled,
            None,
        )
        .await
    }

    /// Operator run-now inside a caller's transaction: one manual occurrence at `now`.
    pub async fn run_now_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        now: Timestamp,
    ) -> Result<std::result::Result<Claimed, Refusal>> {
        authorize_operator(tx.sql(), scope, EXECUTE).await?;
        let _ = self.definitions.get(key).ok_or(Error::NotFound)?;
        let name = scope.user_name.trim();
        let triggered_by = TriggeredBy {
            user_id: scope.user(),
            name: (!name.is_empty()).then(|| name.chars().take(255).collect()),
        };
        self.claim_in(
            tx,
            Enqueuer::Operator(scope),
            key,
            now,
            Trigger::Manual,
            Some(&triggered_by),
        )
        .await
    }

    /// Operator run-now: one manual occurrence at `now`, queued as the
    /// `scheduler` principal (never executed inline) and audited as the
    /// operator, `schedule.run.queued`. It goes
    /// through the same disable, suppression, overlap and claim path as the
    /// scheduler; an overlap refusal is recorded as a skipped run naming who asked.
    pub async fn run_now(
        &self,
        client: &mut Client,
        scope: &Scope,
        key: &str,
        now: Timestamp,
    ) -> Result<std::result::Result<Claimed, Refusal>> {
        authorize_operator(&*client, scope, EXECUTE).await?;
        let _ = self.definitions.get(key).ok_or(Error::NotFound)?;
        let name = scope.user_name.trim();
        let triggered_by = TriggeredBy {
            user_id: scope.user(),
            name: (!name.is_empty()).then(|| name.chars().take(255).collect()),
        };
        let claim = self
            .claim(
                client,
                Enqueuer::Operator(scope),
                key,
                now,
                Trigger::Manual,
                Some(&triggered_by),
            )
            .await?;
        if claim == Err(Refusal::Overlap) {
            if let Err(error) = self.record_manual_overlap(&*client, scope, key, now).await {
                bilibi_module_registry::server_log!(
                    Error,
                    "schedule overlap history recording unavailable: key={key} {error}"
                );
            }
        }
        Ok(claim)
    }

    /// Records a refused manual overlap as best-effort run history.
    pub async fn record_manual_overlap(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
        now: Timestamp,
    ) -> Result<()> {
        authorize_operator(client, scope, EXECUTE).await?;
        let item = self.definitions.get(key).ok_or(Error::NotFound)?;
        let name = scope.user_name.trim();
        let triggered_by = TriggeredBy {
            user_id: scope.user(),
            name: (!name.is_empty()).then(|| name.chars().take(255).collect()),
        };
        occurrence::record_skipped(
            client,
            item,
            occurrence::micros(now),
            Trigger::Manual,
            Some(&triggered_by),
        )
        .await
        .map(|_| ())
    }

    async fn claim(
        &self,
        client: &mut Client,
        by: Enqueuer<'_>,
        key: &str,
        intended_at: Timestamp,
        trigger: Trigger,
        triggered_by: Option<&TriggeredBy>,
    ) -> Result<std::result::Result<Claimed, Refusal>> {
        let _ = self.definitions.get(key).ok_or(Error::NotFound)?;
        let context = match by {
            Enqueuer::Scheduler(scope) => scope.mutation_context("schedule.occurrence.claimed"),
            Enqueuer::Operator(scope) => scope.mutation_context("schedule.run.queued"),
        };
        let mut tx = self.boundary.begin(client, context).await?;
        let outcome = self
            .claim_in(&mut tx, by, key, intended_at, trigger, triggered_by)
            .await?;
        match outcome {
            Ok(claimed) => {
                tx.commit().await?;
                Ok(Ok(claimed))
            }
            Err(refusal) => {
                tx.rollback().await?;
                Ok(Err(refusal))
            }
        }
    }

    /// Occurrence row, job and audit evidence commit or roll back together
    /// under the per-key lock, after reconciling this key's unfinished
    /// occurrences from Queue's terminal state. Refusals write nothing.
    async fn claim_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        by: Enqueuer<'_>,
        key: &str,
        intended_at: Timestamp,
        trigger: Trigger,
        triggered_by: Option<&TriggeredBy>,
    ) -> Result<std::result::Result<Claimed, Refusal>> {
        let item = self.definitions.get(key).ok_or(Error::NotFound)?;
        let intended_at = occurrence::micros(intended_at);
        let tenant = match by {
            Enqueuer::Scheduler(scope) => scope.tenant(),
            Enqueuer::Operator(scope) => scope.tenant(),
        };
        lock(tx.sql(), key).await?;
        let refusal = match self.eligibility(tx.sql(), key, None).await? {
            Eligibility::Eligible => None,
            Eligibility::Waiting => Some(Refusal::Waiting),
            Eligibility::Disabled => Some(Refusal::Disabled),
            Eligibility::Suppressed => Some(Refusal::Suppressed),
        };
        if let Some(refusal) = refusal {
            return Ok(Err(refusal));
        }
        let timing = self.timing(tx.sql(), key).await?;
        if trigger == Trigger::Scheduled
            && timing.previous(intended_at).map_err(|_| Error::Invalid)? != Some(intended_at)
        {
            return Ok(Err(Refusal::Stale));
        }
        occurrence::reconcile(tx.sql(), Some(key)).await?;
        let at = occurrence::to_pg(intended_at);
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM base_schedule_occurrences WHERE key=$1 AND intended_at=$2 AND trigger=$3",
                &[&key, &at, &trigger.as_str()],
            )
            .await?
            .is_some()
        {
            return Ok(Err(Refusal::AlreadyClaimed));
        }
        // Each-tenant overlap is per tenant (`base_schedule_tenant_runs`); the
        // occurrence itself is just the fan-out and never holds a lease.
        let each_tenant = item.definition.reach == Reach::EachTenant;
        let overlap_key = (item.definition.overlap == Overlap::Forbid && !each_tenant)
            .then(|| format!("scheduler:{key}"));
        if let Some(overlap_key) = &overlap_key {
            if tx
                .sql()
                .query_opt(
                    "SELECT 1 FROM base_schedule_occurrences WHERE overlap_key=$1 AND finished_at IS NULL",
                    &[overlap_key],
                )
                .await?
                .is_some()
            {
                return Ok(Err(Refusal::Overlap));
            }
        }
        let metadata = worker::Metadata {
            key: key.into(),
            name: item.definition.task_name.into(),
            expression: (trigger == Trigger::Scheduled).then(|| timing.expression.clone()),
            fingerprint: timing.version.clone(),
            intended_at,
            trigger,
            triggered_by_user_id: triggered_by.map(|t| t.user_id),
            triggered_by_name: triggered_by.and_then(|t| t.name.clone()),
        };
        let mut args = if each_tenant {
            json!({})
        } else {
            item.args.clone()
        };
        args[RESERVED_ARGUMENT] = metadata.to_json();
        let worker = if each_tenant {
            crate::fan_out::WORKER
        } else {
            item.definition.worker
        };
        let job = match by {
            Enqueuer::Scheduler(scope) => {
                self.queue.enqueue_system(tx, scope, worker, args).await?
            }
            // The operator asked, but the work is the scheduler's, as at its
            // scheduled time: a sweep reaches other tenants, and each tenant has
            // consented to the principal, not to the operator.
            Enqueuer::Operator(scope) => {
                let scheduler =
                    SystemScope::rehydrate(tx.sql(), scope.tenant(), Some(PRINCIPAL)).await?;
                self.queue
                    .enqueue_system_within(tx, &scheduler, worker, args)
                    .await?
            }
        };
        let key = key.to_owned();
        let occurrence_id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let id: i64 = sql
                        .query_one(
                            "INSERT INTO base_schedule_occurrences(key,intended_at,trigger,overlap_key,state,tenant_id,job_id) VALUES($1,$2,$3,$4,'queued',$5,$6) RETURNING id",
                            &[&key, &at, &trigger.as_str(), &overlap_key, &tenant, &job.id()],
                        )
                        .await?
                        .get(0);
                    Ok((
                        id,
                        vec![Change {
                            kind: "base/schedule.occurrence".into(),
                            id,
                            old: Value::Null,
                            new: json!({"key": key, "intended_at": intended_at.to_string(), "trigger": trigger.as_str(), "job_id": job.id(), "overlap_key": overlap_key}),
                        }],
                    ))
                })
            })
            .await?;
        Ok(Ok(Claimed {
            occurrence_id,
            job,
            intended_at,
            trigger,
        }))
    }
}
