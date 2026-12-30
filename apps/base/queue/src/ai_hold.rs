//! AI holds: what Queue does to the jobs an AI connection started once that
//! AI may no longer work. A marker per tenant (AI Connect turned off) and per
//! connection (revoked or switched off) is read where a job is inserted and
//! where it is claimed, so continuation slices, retries, deferrals and
//! expired leases stop too. Each worker's [`OnAiTenantOff`] policy decides
//! whether its job is held, cancelled or left to finish.
use crate::{
    registry::{OnAiTenantOff, Workers},
    store::actor_matches,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::json;
use tokio_postgres::{Row, Transaction};

/// The jobs one switch-off, revocation or tenant shutoff held and cancelled.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AiSwitchOffOutcome {
    pub held: Vec<i64>,
    pub cancelled: Vec<i64>,
}

/// Why an AI connection's jobs stop. Its code is the stopped job's
/// `hold_reason` (held) or `failure_code` (cancelled), as the tenant shutoff's
/// is `ai_tenant_off`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiConnectionEnd {
    /// The connection was revoked: it never works again.
    Revoked,
    /// Its owner switched it off, and may switch it on again.
    SwitchedOff,
}
impl AiConnectionEnd {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Revoked => "ai_connection_revoked",
            Self::SwitchedOff => "ai_connection_off",
        }
    }
}

fn valid_reason(reason: &str) -> bool {
    let bytes = reason.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

/// Serializes writing a marker (exclusive) with inserting a job that reads it
/// (shared), so a job is never inserted past a marker being written.
async fn lock(sql: &Transaction<'_>, key: &str, exclusive: bool) -> Result<()> {
    let statement = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
    };
    sql.execute(statement, &[&key]).await?;
    Ok(())
}
fn tenant_key(tenant: i64) -> String {
    format!("base/queue.ai-hold:{tenant}")
}
fn connection_key(connection: i64) -> String {
    format!("base/queue.ai-connection-hold:{connection}")
}

/// The reason a job `connection` is about to queue in `tenant` must not run:
/// the tenant's marker first, then the connection's. `None` lets it run.
pub(crate) async fn reason_at_insert(
    sql: &Transaction<'_>,
    tenant: i64,
    connection: i64,
) -> Result<Option<String>> {
    lock(sql, &tenant_key(tenant), false).await?;
    lock(sql, &connection_key(connection), false).await?;
    Ok(sql
        .query_one(
            "SELECT COALESCE(
                (SELECT hold_reason FROM base_queue_ai_tenant_holds WHERE tenant_id = $1),
                (SELECT hold_reason FROM base_queue_ai_connection_holds WHERE ai_connection_id = $2)
             )",
            &[&tenant, &connection],
        )
        .await?
        .get(0))
}

/// One waiting AI-started job a marker applies to.
struct Target {
    tenant: i64,
    id: i64,
    state: String,
    worker: String,
    connection: i64,
}
fn targets(rows: Vec<Row>) -> Vec<Target> {
    rows.into_iter()
        .map(|row| Target {
            tenant: row.get("tenant_id"),
            id: row.get("id"),
            state: row.get("state"),
            worker: row.get("worker_id"),
            connection: row.get("ai_connection_id"),
        })
        .collect()
}
/// Splits the jobs by their worker's policy into those to hold and those to
/// cancel; a `Finish` worker's job is left alone.
fn by_policy(workers: &Workers, targets: Vec<Target>) -> (Vec<Target>, Vec<Target>) {
    let mut hold = Vec::new();
    let mut cancel = Vec::new();
    for target in targets {
        match workers.ai_policy(&target.worker) {
            OnAiTenantOff::Hold => hold.push(target),
            OnAiTenantOff::Cancel => cancel.push(target),
            OnAiTenantOff::Finish => {}
        }
    }
    (hold, cancel)
}
fn keys(targets: &[Target]) -> (Vec<i64>, Vec<i64>) {
    targets
        .iter()
        .map(|target| (target.tenant, target.id))
        .unzip()
}
/// Holds and cancels the locked jobs and returns one `base/queue.job` audit
/// change per job, for the caller's audited transaction.
async fn transition(
    sql: &Transaction<'_>,
    hold: Vec<Target>,
    cancel: Vec<Target>,
    reason: &str,
) -> Result<(AiSwitchOffOutcome, Vec<Change>)> {
    let mut changes = Vec::with_capacity(hold.len() + cancel.len());
    let mut outcome = AiSwitchOffOutcome::default();
    if !hold.is_empty() {
        let (tenants, ids) = keys(&hold);
        sql.execute(
            "UPDATE base_queue_jobs j
             SET state = 'held',
                 held_at = clock_timestamp(),
                 hold_reason = $1,
                 updated_at = clock_timestamp()
             FROM unnest($2::bigint[], $3::bigint[]) AS t(tenant_id, id)
             WHERE j.tenant_id = t.tenant_id AND j.id = t.id",
            &[&reason, &tenants, &ids],
        )
        .await?;
        for job in hold {
            changes.push(Change {
                kind: "base/queue.job".into(),
                id: job.id,
                old: json!({"state": job.state}),
                new: json!({"state": "held", "hold_reason": reason, "worker": job.worker, "ai_connection_id": job.connection}),
            });
        }
        outcome.held = ids;
    }
    if !cancel.is_empty() {
        let (tenants, ids) = keys(&cancel);
        sql.execute(
            "UPDATE base_queue_jobs j
             SET state = 'cancelled',
                 cancelled_at = clock_timestamp(),
                 failure_code = $1,
                 held_at = NULL,
                 hold_reason = NULL,
                 lease_token = NULL,
                 lease_expires_at = NULL,
                 updated_at = clock_timestamp()
             FROM unnest($2::bigint[], $3::bigint[]) AS t(tenant_id, id)
             WHERE j.tenant_id = t.tenant_id AND j.id = t.id",
            &[&reason, &tenants, &ids],
        )
        .await?;
        for job in cancel {
            changes.push(Change {
                kind: "base/queue.job".into(),
                id: job.id,
                old: json!({"state": job.state}),
                new: json!({"state": "cancelled", "failure_code": reason, "worker": job.worker, "ai_connection_id": job.connection}),
            });
        }
        outcome.cancelled = ids;
    }
    Ok((outcome, changes))
}

/// Records the tenant AI-off hold marker and applies each worker's
/// [`OnAiTenantOff`] policy to every non-executing AI-queued job
/// (`available`, `scheduled`, `retryable`) in `scope.tenant()`, inside the
/// caller's audited transaction. Running jobs (`executing`) finish their
/// current attempt; continuation slices, retries, deferrals and expired
/// leases follow the worker's policy while the tenant hold marker is present.
pub(crate) async fn hold_ai_for_tenant(
    workers: &Workers,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    reason: &str,
) -> Result<AiSwitchOffOutcome> {
    if !valid_reason(reason) {
        return Err(Error::Invalid);
    }
    if !actor_matches(tx, scope) {
        return Err(Error::Forbidden);
    }
    let tenant = scope.tenant();
    lock(tx.sql(), &tenant_key(tenant), true).await?;
    tx.sql()
        .execute(
            "INSERT INTO base_queue_ai_tenant_holds (tenant_id, hold_reason, held_at)
             VALUES ($1, $2, clock_timestamp())
             ON CONFLICT (tenant_id) DO UPDATE
             SET hold_reason = EXCLUDED.hold_reason, held_at = EXCLUDED.held_at",
            &[&tenant, &reason],
        )
        .await?;
    let waiting = targets(
        tx.sql()
            .query(
                "SELECT tenant_id, id, state, worker_id, ai_connection_id
                 FROM base_queue_jobs
                 WHERE tenant_id = $1
                   AND ai_connection_id IS NOT NULL
                   AND state IN ('available', 'scheduled', 'retryable')
                 ORDER BY id
                 FOR UPDATE",
                &[&tenant],
            )
            .await?,
    );
    let (hold, cancel) = by_policy(workers, waiting);
    if hold.is_empty() && cancel.is_empty() {
        return Ok(AiSwitchOffOutcome::default());
    }
    let reason = reason.to_owned();
    tx.mutate(move |sql| Box::pin(async move { transition(sql, hold, cancel, &reason).await }))
        .await
}

/// Clears the tenant AI-off hold marker when AI Connect turns back on.
/// Already-held jobs stay `held` until resumed or cancelled in the browser.
pub(crate) async fn clear_ai_hold_for_tenant(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
) -> Result<()> {
    if !actor_matches(tx, scope) {
        return Err(Error::Forbidden);
    }
    let tenant = scope.tenant();
    lock(tx.sql(), &tenant_key(tenant), true).await?;
    tx.sql()
        .execute(
            "DELETE FROM base_queue_ai_tenant_holds WHERE tenant_id = $1",
            &[&tenant],
        )
        .await?;
    Ok(())
}

/// Records a hold marker for each connection and applies each worker's
/// [`OnAiTenantOff`] policy to every non-executing job those connections
/// queued, in every tenant they worked in. Runs inside the caller's write and
/// returns the audit changes for it. Running jobs finish their current
/// attempt; what follows them stops while the marker is present.
pub(crate) async fn hold_ai_for_connections_in(
    workers: &Workers,
    sql: &Transaction<'_>,
    connections: &[i64],
    why: AiConnectionEnd,
) -> Result<(AiSwitchOffOutcome, Vec<Change>)> {
    if connections.iter().any(|id| *id <= 0) {
        return Err(Error::Invalid);
    }
    let reason = why.code();
    // One order for every caller, so two writers never wait on each other.
    let mut connections = connections.to_vec();
    connections.sort_unstable();
    connections.dedup();
    if connections.is_empty() {
        return Ok(Default::default());
    }
    for connection in &connections {
        lock(sql, &connection_key(*connection), true).await?;
    }
    sql.execute(
        "INSERT INTO base_queue_ai_connection_holds (ai_connection_id, hold_reason, held_at)
         SELECT c.id, $2::text, clock_timestamp() FROM unnest($1::bigint[]) AS c(id)
         ON CONFLICT (ai_connection_id) DO UPDATE
         SET hold_reason = EXCLUDED.hold_reason, held_at = EXCLUDED.held_at",
        &[&connections, &reason],
    )
    .await?;
    let waiting = targets(
        sql.query(
            "SELECT tenant_id, id, state, worker_id, ai_connection_id
             FROM base_queue_jobs
             WHERE ai_connection_id IS NOT NULL
               AND ai_connection_id = ANY($1)
               AND state IN ('available', 'scheduled', 'retryable')
             ORDER BY id
             FOR UPDATE",
            &[&connections],
        )
        .await?,
    );
    let (hold, cancel) = by_policy(workers, waiting);
    transition(sql, hold, cancel, reason).await
}

/// Clears the markers of connections that were switched back on.
/// Already-held jobs stay `held` until resumed or cancelled in the browser.
pub(crate) async fn clear_ai_hold_for_connections_in(
    sql: &Transaction<'_>,
    connections: &[i64],
) -> Result<()> {
    let mut connections = connections.to_vec();
    connections.sort_unstable();
    connections.dedup();
    for connection in &connections {
        lock(sql, &connection_key(*connection), true).await?;
    }
    sql.execute(
        "DELETE FROM base_queue_ai_connection_holds WHERE ai_connection_id = ANY($1)",
        &[&connections],
    )
    .await?;
    Ok(())
}

/// Applies the present markers to waiting AI-started jobs before a claim, so
/// a retry, a deferral or a lease reaped beside a switch-off transaction is
/// never claimed past its marker. Transport state: no user audit row.
pub(crate) async fn enforce(
    tx: &Transaction<'_>,
    hold_workers: &[String],
    cancel_workers: &[String],
) -> Result<()> {
    tx.execute(
        "WITH ai_off AS (
            SELECT j.id,
                   CASE
                       WHEN j.worker_id = ANY($1) THEN 'held'
                       WHEN j.worker_id = ANY($2) THEN 'cancelled'
                   END AS next_state,
                   COALESCE(t.hold_reason, c.hold_reason) AS hold_reason
            FROM base_queue_jobs j
            LEFT JOIN base_queue_ai_tenant_holds t ON t.tenant_id = j.tenant_id
            LEFT JOIN base_queue_ai_connection_holds c ON c.ai_connection_id = j.ai_connection_id
            WHERE j.ai_connection_id IS NOT NULL
              AND j.state IN ('available', 'scheduled', 'retryable')
              AND (j.worker_id = ANY($1) OR j.worker_id = ANY($2))
              AND (t.tenant_id IS NOT NULL OR c.ai_connection_id IS NOT NULL)
            ORDER BY j.id
            FOR UPDATE OF j SKIP LOCKED
            LIMIT 100
        )
        UPDATE base_queue_jobs j
        SET state = a.next_state,
            held_at = CASE WHEN a.next_state = 'held' THEN clock_timestamp() ELSE NULL END,
            hold_reason = CASE WHEN a.next_state = 'held' THEN a.hold_reason ELSE NULL END,
            cancelled_at = CASE WHEN a.next_state = 'cancelled' THEN clock_timestamp() ELSE NULL END,
            failure_code = CASE WHEN a.next_state = 'cancelled' THEN a.hold_reason ELSE j.failure_code END,
            updated_at = clock_timestamp()
        FROM ai_off a WHERE j.id = a.id",
        &[&hold_workers, &cancel_workers],
    )
    .await?;
    Ok(())
}
