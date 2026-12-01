//! Read operation handlers for `base/schedule_agent`.
use crate::Bound;
use bilibi_agent_api::{
    invalid, optional_text_field, text_field, OperationClient, OperationFuture, ReadHandler,
};
use bilibi_database::Error;
use bilibi_schedule::{
    filter_tasks, keep_days, task_status, ReviewState, Run, RunQuery, RunSort, Task, TaskSort,
    TenantFacts, KEEP_DAYS_DEFAULT, KEEP_DAYS_MAX, KEEP_DAYS_MIN,
};
use bilibi_tenancy::Scope;
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use serde_json::{json, Value};
use tokio_postgres::Client;

pub(crate) enum Read {
    Tasks,
    Runs,
    Retention,
    TenantTasks,
    TenantRuns,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let sql = client.sql_client().await?;
            let value = match self {
                Self::Tasks => list_tasks(bound, sql, scope, input, false).await?,
                Self::Runs => list_runs(bound, sql, scope, input, true).await?,
                Self::Retention => read_retention(bound, sql, scope).await?,
                Self::TenantTasks => list_tasks(bound, sql, scope, input, true).await?,
                Self::TenantRuns => list_runs(bound, sql, scope, input, false).await?,
            };
            Ok(value.into())
        })
    }
}

async fn list_tasks(
    bound: &Bound,
    client: &Client,
    scope: &Scope,
    input: &Value,
    tenant_only: bool,
) -> bilibi_agent_api::Result<Value> {
    let now = Timestamp::now();
    let tasks = if tenant_only {
        bound.schedule.tenant_tasks(client, scope, now).await?
    } else {
        bilibi_authz::authorize_key(client, scope, bilibi_schedule::VIEW).await?;
        bound.schedule.tasks(client, scope, now).await?
    };
    let search = text_field(input, "search");
    let status = optional_text_field(input, "status");
    let filtered = filter_tasks(tasks, &search, status.as_deref(), TaskSort::NextDue, false);
    let rows: Vec<Value> = filtered.iter().map(|task| task_json(bound, task)).collect();
    if tenant_only {
        Ok(json!({ "tasks": rows }))
    } else {
        let retention = keep_days(&bound.settings, client).await?;
        Ok(json!({ "tasks": rows, "retention_days": retention }))
    }
}

async fn read_retention(
    bound: &Bound,
    client: &Client,
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    bilibi_authz::authorize_key(client, scope, bilibi_schedule::VIEW).await?;
    let days = keep_days(&bound.settings, client).await?;
    Ok(json!({
        "days": days,
        "default_days": KEEP_DAYS_DEFAULT,
        "min_days": KEEP_DAYS_MIN,
        "max_days": KEEP_DAYS_MAX,
    }))
}

async fn list_runs(
    bound: &Bound,
    client: &Client,
    scope: &Scope,
    input: &Value,
    allow_tenant_filter: bool,
) -> bilibi_agent_api::Result<Value> {
    if allow_tenant_filter {
        bilibi_authz::authorize_key(client, scope, bilibi_schedule::VIEW).await?;
    } else {
        bilibi_authz::authorize_key(client, scope, bilibi_schedule::TENANT_VIEW).await?;
    }
    let timezone = optional_text_field(input, "timezone").unwrap_or_else(|| "UTC".to_owned());
    if !bilibi_datetime::valid_timezone(&timezone) {
        return Err(invalid("timezone", "must be a valid IANA timezone"));
    }
    let zone = TimeZone::get(&timezone).map_err(|_| invalid("timezone", "unknown timezone"))?;
    let start = parse_date(input, "start_date")?;
    let end = parse_date(input, "end_date")?;
    if matches!((start, end), (Some(s), Some(e)) if s > e) {
        return Err(invalid("start_date", "must not be after end_date"));
    }
    let query = RunQuery {
        search: text_field(input, "search"),
        tenant: if allow_tenant_filter {
            input.get("tenant_id").and_then(Value::as_i64)
        } else {
            Some(scope.tenant())
        },
        status: optional_text_field(input, "status"),
        start,
        end,
        zone,
        sort: RunSort::StartedAt,
        descending: true,
        page: input.get("page").and_then(Value::as_u64).unwrap_or(1),
        page_size: input.get("page_size").and_then(Value::as_u64).unwrap_or(25),
    };
    let page = bound.schedule.run_page(client, scope, &query).await?;
    Ok(json!({
        "entries": page.entries.iter().map(run_json).collect::<Vec<_>>(),
        "total": page.total,
        "page": query.page,
        "page_size": query.page_size,
    }))
}

fn parse_date(input: &Value, field: &str) -> bilibi_agent_api::Result<Option<Date>> {
    let Some(raw) = optional_text_field(input, field) else {
        return Ok(None);
    };
    raw.parse::<Date>()
        .map(Some)
        .map_err(|_| invalid(field, "must be a valid YYYY-MM-DD date"))
}

fn task_json(bound: &Bound, task: &Task) -> Value {
    let review = match task.review {
        ReviewState::Unreviewed => "unreviewed",
        ReviewState::Enabled => "enabled",
        ReviewState::Disabled => "disabled",
    };
    let tenants = match &task.tenants {
        None => Value::Null,
        Some(TenantFacts::Counts(c)) => json!({
            "intended_at": c.intended_at.map(|ts| ts.to_string()),
            "queued": c.queued,
            "running": c.running,
            "succeeded": c.succeeded,
            "failed": c.failed,
            "skipped": c.skipped,
            "not_granted": c.not_granted,
        }),
        Some(TenantFacts::Own(own)) => json!({
            "granted": own.granted,
            "latest": own.latest.as_ref().map(|(status, code)| json!({
                "status": status,
                "code": code,
            })),
        }),
    };
    json!({
        "key": task.key,
        "name": task.name,
        "owner": task.owner,
        "task_name": task.task_name,
        "reach": task.reach.as_str(),
        "default_expression": task.expression,
        "default_timezone": task.timezone,
        "expression": task.clock_expression,
        "timezone": task.clock_timezone,
        "time_overridden": task.time_overridden,
        "time_editable": bound.schedule.is_fixed_time(task.key),
        "timing_version": task.timing_version,
        "overlap": task.overlap.as_str(),
        "misfire": task.misfire.as_str(),
        "execution_principal": task.execution_principal,
        "execution_capabilities": task.execution_capabilities,
        "fingerprint": task.fingerprint,
        "review": review,
        "paused": task.suppressed,
        "status": task_status(task),
        "next_due_at": task.next_due_at.map(|ts| ts.to_string()),
        "last_status": task.last_status,
        "last_started_at": task.last_started_at.map(|ts| ts.to_string()),
        "last_runtime_ms": task.last_runtime_ms,
        "tenants": tenants,
    })
}

fn run_json(run: &Run) -> Value {
    json!({
        "id": run.id,
        "key": run.key,
        "name": run.name,
        "expression": run.expression,
        "trigger": run.trigger.as_str(),
        "triggered_by_user_id": run.triggered_by_user_id,
        "triggered_by_name": run.triggered_by_name,
        "status": run.status,
        "started_at": run.started_at.to_string(),
        "finished_at": run.finished_at.map(|ts| ts.to_string()),
        "runtime_ms": run.runtime_ms,
        "tenant_id": run.tenant_id,
    })
}

pub(crate) fn map_page_error(error: bilibi_agent_api::Error) -> Error {
    match error {
        bilibi_agent_api::Error::Backend(error) => error,
        bilibi_agent_api::Error::Forbidden => Error::Forbidden,
        bilibi_agent_api::Error::NotFound => Error::NotFound,
        bilibi_agent_api::Error::InvalidInput(fields) => {
            let message = fields
                .values()
                .flatten()
                .next()
                .cloned()
                .unwrap_or_else(|| "Invalid input.".into());
            Error::Refused(message)
        }
        _ => Error::Internal,
    }
}
