//! Durable Base Audit records for job outcomes (`queue.job.finished`).
//! Arguments and secrets never enter this module.
use bilibi_audit::{record_action, Attribution};
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};
use tokio_postgres::GenericClient;

pub(crate) const JOB_FINISHED: &str = "queue.job.finished";
const QUEUE_PRINCIPAL: &str = "queue";

/// Attribution for a job whose actor was re-proven in `prepare`.
pub(crate) fn from_scope(scope: &Scope, trace_id: String) -> Attribution {
    let mut who = Attribution::from_scope(scope);
    who.trace_id = Some(trace_id);
    who
}

/// Attribution when preparation never resolved an actor or the reaper moved an
/// expired lease without a worker: system principal `queue` in the job's tenant.
pub(crate) fn queue_principal(tenant_id: i64, trace_id: String) -> Result<Attribution> {
    let mut who = Attribution::system(Some(QUEUE_PRINCIPAL))?;
    who.tenant = Some(tenant_id);
    who.trace_id = Some(trace_id);
    Ok(who)
}

fn result_word(state: &str) -> &'static str {
    match state {
        "completed" => "succeeded",
        "cancelled" => "refused",
        _ => "failed",
    }
}

/// Records one `queue.job.finished` action row. Never accepts job arguments.
pub(crate) async fn record_finished(
    client: &impl GenericClient,
    who: &Attribution,
    job_id: i64,
    worker_id: &str,
    attempt: i32,
    state: &str,
    failure_code: Option<&str>,
) -> Result<()> {
    let mut payload = Map::new();
    payload.insert("job_id".into(), json!(job_id));
    payload.insert("worker_id".into(), json!(worker_id));
    payload.insert("attempt".into(), json!(attempt));
    payload.insert("state".into(), json!(state));
    payload.insert("result".into(), json!(result_word(state)));
    if let Some(code) = failure_code {
        payload.insert("failure_code".into(), json!(code));
    }
    record_action(
        client,
        who,
        None,
        JOB_FINISHED,
        Value::Object(payload),
        false,
    )
    .await
    .map(|_| ())
}
