//! Durable occurrence claims, forbid-overlap leases and run history. The claim
//! itself lives in `Schedule::claim` (lib.rs) because it joins the Queue insert
//! in one audited transaction; this module owns the lifecycle SQL around it.
use crate::Registered;
use bilibi_database::Result;
use bilibi_queue::{self as store, State};
use jiff::Timestamp;
use std::{collections::BTreeMap, time::SystemTime};
use tokio_postgres::GenericClient;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trigger {
    Scheduled,
    Manual,
}
impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "scheduled" => Some(Self::Scheduled),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}
/// Why a claim was not made. All of these are expected outcomes, not failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// A scheduled instant no longer matches the job's time.
    Stale,
    /// It deletes for good and no person has decided it may.
    Waiting,
    Disabled,
    Suppressed,
    /// This exact intended instant was already claimed, by any process, ever.
    AlreadyClaimed,
    /// A forbid-overlap definition still holds its lease for an earlier
    /// occurrence, or (a tenant administrator's Run now) a manual run of the
    /// same task is still unfinished in that tenant.
    Overlap,
}
impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stale => "stale",
            Self::Waiting => "waiting",
            Self::Disabled => "disabled",
            Self::Suppressed => "suppressed",
            Self::AlreadyClaimed => "already_claimed",
            Self::Overlap => "overlap",
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::Waiting => "Press Enable or set a keep time first.",
            Self::Disabled => "Enable this definition before queuing it.",
            Self::Suppressed => "Resume this task before queuing it.",
            Self::Stale => "The job time changed, so it runs at the next due time.",
            Self::Overlap => "This task already has an active occurrence.",
            Self::AlreadyClaimed => "Schedule state is unavailable; no action was confirmed.",
        }
    }
}
/// Who asked for a manual run; carried on the run row, never looked up later.
#[derive(Clone, Debug)]
pub struct TriggeredBy {
    pub user_id: i64,
    pub name: Option<String>,
}

/// Redacted history row; no arguments ever cross this type.
#[derive(Clone, Debug)]
pub struct Run {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub expression: Option<String>,
    pub trigger: Trigger,
    pub triggered_by_user_id: Option<i64>,
    pub triggered_by_name: Option<String>,
    pub status: String,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub runtime_ms: Option<i32>,
    pub output_excerpt: Option<String>,
    pub occurrence_id: Option<i64>,
    pub job_id: Option<i64>,
    pub attempt: Option<i32>,
    /// The tenant the run happened in; `None` for an installation run.
    pub tenant_id: Option<i64>,
}
impl Run {
    /// Why a run failed or was skipped, in words with the way to fix it.
    /// `None` for a run that succeeded or still runs.
    pub fn reason(&self) -> Option<String> {
        if matches!(self.status.as_str(), "succeeded" | "running") {
            return None;
        }
        let code = self.output_excerpt.as_deref()?;
        Some(match code {
            "actor_refused" => "Allow this job in Automation access.".into(),
            "schedule_disabled" => "Disabled before it ran.".into(),
            "schedule_waiting" | "waiting" => "Press Enable or set a keep time.".into(),
            "schedule_suppressed" => "Paused before it ran.".into(),
            "schedule_changed" => "The job changed before it ran.".into(),
            "schedule_removed" => "This job is no longer installed.".into(),
            "tenant_suspended" => "Reactivate the tenant to run it.".into(),
            "not_granted" => "Grant cron jobs in Automation access.".into(),
            "overlap" => "The earlier run was still going.".into(),
            "abandoned" => "The worker stopped before it finished.".into(),
            "linked_job_missing" | "job_ended" | "lease_expired" => {
                "The job ended without a result.".into()
            }
            "worker_timed_out" => "The job took too long.".into(),
            other => format!("The job reported: {}.", other.replace('_', " ")),
        })
    }
}

/// PostgreSQL keeps microseconds; a claim must store exactly what its job
/// metadata says so execution can find the row by equality.
pub fn micros(at: Timestamp) -> Timestamp {
    Timestamp::new(at.as_second(), (at.subsec_nanosecond() / 1000) * 1000).unwrap_or(at)
}
pub(crate) fn to_pg(at: Timestamp) -> SystemTime {
    SystemTime::from(at)
}
pub(crate) fn from_pg(at: SystemTime) -> Timestamp {
    Timestamp::try_from(at).unwrap_or(Timestamp::UNIX_EPOCH)
}

pub const RECONCILE_BATCH: i64 = 300;
/// Batches one reconcile pass reads at most. A pass walks the unfinished rows
/// oldest first, past the ones whose job is still alive, so a long backlog of
/// waiting runs cannot keep a later run whose job ended from settling (#558).
pub const RECONCILE_PAGES: usize = 40;

/// Settles unfinished occurrences whose Queue job already reached a terminal
/// state (or vanished): `completed` is `succeeded`, anything else terminal is
/// `failed`, and the forbid-overlap lease is released. Runs before every claim
/// for the same key and on every poll, so a cancelled, discarded or pruned job
/// cannot hold a lease forever, and the attempt rows they left `running`
/// (`reconcile_runs`). Returns how many rows were settled.
pub async fn reconcile(client: &impl GenericClient, key: Option<&str>) -> Result<usize> {
    Ok(reconcile_occurrences(client, key).await?
        + reconcile_tenant_runs(client, key, None).await?
        + reconcile_runs(client, key).await?)
}
/// Attempt rows left `running` that nothing is running any more: the wrapper
/// that records an attempt's end died with its process or could not write,
/// and either a later attempt of the same job began (Queue only retries a job
/// whose earlier attempt ended) or the occurrence, or for a tenant's run that
/// tenant's run row, already settled from the job. Each becomes `failed` with
/// `abandoned`, so the board's latest run and its history never show running
/// for ever. Runs after the two settlements above, so an attempt whose job
/// just ended is found in the same pass.
async fn reconcile_runs(client: &impl GenericClient, key: Option<&str>) -> Result<usize> {
    Ok(client
        .execute(
            "UPDATE base_schedule_runs r SET status='failed',finished_at=clock_timestamp(),output_excerpt='abandoned',updated_at=clock_timestamp() \
             WHERE r.status='running' AND ($1::text IS NULL OR r.key=$1) AND ( \
               EXISTS (SELECT 1 FROM base_schedule_runs n WHERE n.job_id=r.job_id AND n.attempt>r.attempt) \
               OR (r.tenant_id IS NULL AND EXISTS (SELECT 1 FROM base_schedule_occurrences o WHERE o.id=r.occurrence_id AND o.finished_at IS NOT NULL)) \
               OR (r.tenant_id IS NOT NULL AND EXISTS (SELECT 1 FROM base_schedule_tenant_runs t WHERE t.occurrence_id=r.occurrence_id AND t.tenant_id=r.tenant_id AND t.finished_at IS NOT NULL)))",
            &[&key],
        )
        .await? as usize)
}
async fn reconcile_occurrences(client: &impl GenericClient, key: Option<&str>) -> Result<usize> {
    let mut settled = 0;
    let mut after: Option<(std::time::SystemTime, i64)> = None;
    for _ in 0..RECONCILE_PAGES {
        let rows = client
            .query(
                "SELECT id,tenant_id,job_id,claimed_at FROM base_schedule_occurrences WHERE finished_at IS NULL AND job_id IS NOT NULL AND ($1::text IS NULL OR key=$1) \
                 AND ($3::timestamptz IS NULL OR (claimed_at,id)>($3,$4)) ORDER BY claimed_at,id LIMIT $2",
                &[&key, &RECONCILE_BATCH, &after.map(|(at, _)| at), &after.map_or(0, |(_, id)| id)],
            )
            .await?;
        let full = rows.len() as i64 == RECONCILE_BATCH;
        after = rows.last().map(|row| (row.get(3), row.get(0)));
        settled += settle_occurrences(client, rows).await?;
        if !full {
            break;
        }
    }
    Ok(settled)
}
async fn settle_occurrences(
    client: &impl GenericClient,
    rows: Vec<tokio_postgres::Row>,
) -> Result<usize> {
    let mut by_tenant: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new();
    for row in rows {
        by_tenant
            .entry(row.get(1))
            .or_default()
            .push((row.get(0), row.get(2)));
    }
    let mut settled = 0;
    for (tenant, pairs) in by_tenant {
        let ids: Vec<i64> = pairs.iter().map(|(_, job)| *job).collect();
        let states: BTreeMap<i64, store::JobStatus> = store::states(client, tenant, &ids)
            .await?
            .into_iter()
            .map(|job| (job.id, job))
            .collect();
        for (occurrence, job) in pairs {
            let code = match states.get(&job) {
                Some(status) if status.state == State::Completed => None,
                Some(status) if status.state.terminal() => Some(failure_code(status)),
                Some(_) => continue,
                None => Some("linked_job_missing".into()),
            };
            let outcome = if code.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            if finish(client, occurrence, outcome).await? {
                settled += 1;
                if let Some(code) = code {
                    record_refused(client, occurrence, None, &code).await?;
                }
            }
        }
    }
    Ok(settled)
}
/// The same settling for per-tenant runs: a run whose job reached a terminal
/// state without the owner's wrapper recording it (`actor_refused` after a
/// revoked grant or a suspended tenant, a discarded final attempt) becomes
/// `failed` with the Queue's bounded failure code, and a vanished job becomes
/// `failed` with `linked_job_missing`; a completed job is `succeeded`. Either
/// way the tenant's overlap lease is released. Never creates a replacement job.
pub async fn reconcile_tenant_runs(
    client: &impl GenericClient,
    key: Option<&str>,
    tenant: Option<i64>,
) -> Result<usize> {
    let mut settled = 0;
    let mut after: Option<(std::time::SystemTime, i64)> = None;
    for _ in 0..RECONCILE_PAGES {
        let rows = client
            .query(
                "SELECT id,tenant_id,job_id,created_at,occurrence_id FROM base_schedule_tenant_runs WHERE finished_at IS NULL AND ($1::text IS NULL OR key=$1) AND ($2::bigint IS NULL OR tenant_id=$2) \
                 AND ($4::timestamptz IS NULL OR (created_at,id)>($4,$5)) ORDER BY created_at,id LIMIT $3",
                &[&key, &tenant, &RECONCILE_BATCH, &after.map(|(at, _)| at), &after.map_or(0, |(_, id)| id)],
            )
            .await?;
        let full = rows.len() as i64 == RECONCILE_BATCH;
        after = rows.last().map(|row| (row.get(3), row.get(0)));
        settled += settle_tenant_runs(client, rows).await?;
        if !full {
            break;
        }
    }
    Ok(settled)
}
async fn settle_tenant_runs(
    client: &impl GenericClient,
    rows: Vec<tokio_postgres::Row>,
) -> Result<usize> {
    let mut by_tenant: BTreeMap<i64, Vec<(i64, i64, i64)>> = BTreeMap::new();
    for row in rows {
        by_tenant
            .entry(row.get(1))
            .or_default()
            .push((row.get(0), row.get(2), row.get(4)));
    }
    let mut settled = 0;
    for (tenant, runs) in by_tenant {
        let ids: Vec<i64> = runs.iter().map(|(_, job, _)| *job).collect();
        let states: BTreeMap<i64, store::JobStatus> = store::states(client, tenant, &ids)
            .await?
            .into_iter()
            .map(|job| (job.id, job))
            .collect();
        for (run, job, occurrence) in runs {
            let (status, code) = match states.get(&job) {
                Some(status) if status.state == State::Completed => ("succeeded", None),
                Some(status) if status.state.terminal() => ("failed", Some(failure_code(status))),
                Some(_) => continue,
                None => ("failed", Some("linked_job_missing".into())),
            };
            let changed = client
                .execute(
                    "UPDATE base_schedule_tenant_runs SET status=$2,code=$3,finished_at=clock_timestamp(),overlap_key=NULL WHERE id=$1 AND finished_at IS NULL",
                    &[&run, &status, &code],
                )
                .await?;
            settled += changed as usize;
            if let (1, Some(code)) = (changed, code) {
                record_refused(client, occurrence, Some(tenant), &code).await?;
            }
        }
    }
    Ok(settled)
}
fn failure_code(status: &store::JobStatus) -> String {
    status
        .failure_code
        .clone()
        .unwrap_or_else(|| "job_ended".into())
}
/// A run that ended before any attempt recorded itself (the job was refused,
/// or the definition may no longer start) still shows in the history with its
/// reason. A run that has an attempt row keeps that row alone.
pub(crate) async fn record_refused(
    client: &impl GenericClient,
    occurrence: i64,
    tenant: Option<i64>,
    code: &str,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO base_schedule_runs(key,name,trigger,status,started_at,finished_at,runtime_ms,output_excerpt,occurrence_id,tenant_id) \
             SELECT o.key,COALESCE((SELECT p.name FROM base_schedule_runs p WHERE p.key=o.key ORDER BY p.started_at DESC LIMIT 1),o.key), \
                    o.trigger,'failed',o.claimed_at,clock_timestamp(),0,$3,o.id,$2 \
             FROM base_schedule_occurrences o WHERE o.id=$1 \
               AND ($2::bigint IS NOT NULL OR NOT EXISTS (SELECT 1 FROM base_schedule_tenant_runs t WHERE t.occurrence_id=o.id AND t.job_id=o.job_id)) \
               AND NOT EXISTS (SELECT 1 FROM base_schedule_runs r WHERE r.occurrence_id=o.id AND r.tenant_id IS NOT DISTINCT FROM $2)",
            &[&occurrence, &tenant, &code],
        )
        .await?;
    Ok(())
}
pub(crate) async fn finish(client: &impl GenericClient, id: i64, state: &str) -> Result<bool> {
    Ok(client
        .execute(
            "UPDATE base_schedule_occurrences SET state=$2,finished_at=clock_timestamp(),overlap_key=NULL WHERE id=$1 AND finished_at IS NULL",
            &[&id, &state],
        )
        .await?
        == 1)
}
/// The scheduler's watermark: the latest intended instant ever claimed per key.
pub async fn latest_scheduled(
    client: &impl GenericClient,
    keys: &[&str],
) -> Result<BTreeMap<String, Timestamp>> {
    Ok(client
        .query(
            // One index probe per key (`base_schedule_occurrences_latest_scheduled`),
            // not an aggregate over every occurrence ever claimed (#558).
            "SELECT k,(SELECT intended_at FROM base_schedule_occurrences WHERE trigger='scheduled' AND key=k ORDER BY intended_at DESC LIMIT 1) \
             FROM unnest($1::text[]) k",
            &[&keys],
        )
        .await?
        .into_iter()
        .filter_map(|row| {
            row.get::<_, Option<_>>(1)
                .map(|at| (row.get(0), from_pg(at)))
        })
        .collect())
}

/// An occurrence refused for overlap is history too. One `skipped` row per
/// intended instant: polling retries the same instant every interval while the
/// earlier run is still going, and that is not a new event each time.
pub async fn record_skipped(
    client: &impl GenericClient,
    item: &Registered,
    intended_at: Timestamp,
    trigger: Trigger,
    triggered_by: Option<&TriggeredBy>,
) -> Result<bool> {
    let expression = if trigger == Trigger::Scheduled {
        let row = client
            .query_opt(
                "SELECT * FROM base_schedule_timings WHERE key=$1",
                &[&item.key()],
            )
            .await?;
        Some(crate::timing::Timing::from_row(item, row.as_ref())?.expression)
    } else {
        None
    };
    Ok(client.execute(
        "INSERT INTO base_schedule_runs(key,name,expression,trigger,triggered_by_user_id,triggered_by_name,status,started_at,finished_at,runtime_ms,output_excerpt) \
         SELECT $1::text,$2::text,$3::text,$4::text,$5::bigint,$6::text,'skipped',$7::timestamptz,clock_timestamp(),0,'overlap' \
         WHERE NOT EXISTS (SELECT 1 FROM base_schedule_runs WHERE key=$1::text AND trigger=$4::text AND status='skipped' AND started_at=$7::timestamptz)",
        &[&item.key(), &item.definition().task_name, &expression, &trigger.as_str(), &triggered_by.map(|t| t.user_id), &triggered_by.and_then(|t| t.name.as_deref()), &to_pg(intended_at)],
    ).await? == 1)
}
pub(crate) async fn runs(
    client: &impl GenericClient,
    key: Option<&str>,
    limit: i64,
) -> Result<Vec<Run>> {
    Ok(client
        .query(
            "SELECT id,key,name,expression,trigger,triggered_by_user_id,triggered_by_name,status,started_at,finished_at,runtime_ms,output_excerpt,occurrence_id,job_id,attempt,tenant_id \
             FROM base_schedule_runs WHERE ($1::text IS NULL OR key=$1) ORDER BY started_at DESC,id DESC LIMIT $2",
            &[&key, &limit],
        )
        .await?
        .into_iter()
        .map(|row| Run {
            id: row.get(0),
            key: row.get(1),
            name: row.get(2),
            expression: row.get(3),
            trigger: Trigger::parse(row.get(4)).unwrap_or(Trigger::Scheduled),
            triggered_by_user_id: row.get(5),
            triggered_by_name: row.get(6),
            status: row.get(7),
            started_at: from_pg(row.get(8)),
            finished_at: row.get::<_, Option<SystemTime>>(9).map(from_pg),
            runtime_ms: row.get(10),
            output_excerpt: row.get(11),
            occurrence_id: row.get(12),
            job_id: row.get(13),
            attempt: row.get(14),
            tenant_id: row.get(15),
        })
        .collect())
}
