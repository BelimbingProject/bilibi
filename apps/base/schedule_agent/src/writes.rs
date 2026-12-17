//! Safe-write operation handlers for `base/schedule_agent`.
use crate::Bound;
use bilibi_agent_api::{invalid, text_field, OperationClient, OperationFuture, WriteHandler};
use bilibi_authz::{authorize_key, authorize_operator, in_operator_tenant, SystemScope};
use bilibi_database::{Error, MutationTransaction};
use bilibi_schedule::{
    keep_days, set_keep_days_in, Eligibility, Reach, Refusal, Registered, ReviewState, Task,
    KEEP_DAYS_MAX, KEEP_DAYS_MIN, MANAGE, PRINCIPAL, TENANT_RUN,
};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

pub(crate) enum Write {
    Enable,
    Disable,
    Pause,
    Resume,
    RunNow,
    TenantRunNow,
    SetTime,
    ResetTime,
    SetRetention,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/system/schedule"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let facts = if let Some(tx) = client.transaction() {
                preview(self, bound, tx, scope, input).await?
            } else {
                let sql = client.sql_client().await?;
                preview(self, bound, sql, scope, input).await?
            };
            Ok(facts.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let facts = commit(self, bound, tx, scope, input).await?;
            Ok(facts.into())
        })
    }
}

fn required_key(input: &Value) -> bilibi_agent_api::Result<String> {
    let key = text_field(input, "key");
    if key.is_empty() {
        return Err(invalid("key", "must name a scheduled task"));
    }
    Ok(key)
}

fn definition<'a>(bound: &'a Bound, key: &str) -> bilibi_agent_api::Result<&'a Registered> {
    bound
        .schedule
        .definition(key)
        .ok_or(bilibi_agent_api::Error::NotFound)
}

fn required_fingerprint(input: &Value) -> bilibi_agent_api::Result<&str> {
    input
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid("fingerprint", "must be the fingerprint from task.list"))
}

async fn find_task(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    key: &str,
) -> bilibi_agent_api::Result<Task> {
    bound
        .schedule
        .tasks(client, scope, Timestamp::now())
        .await?
        .into_iter()
        .find(|task| task.key == key)
        .ok_or(bilibi_agent_api::Error::NotFound)
}

fn review_label(review: ReviewState) -> &'static str {
    match review {
        ReviewState::Unreviewed => "unreviewed",
        ReviewState::Enabled => "enabled",
        ReviewState::Disabled => "disabled",
    }
}

fn check_eligibility(eligibility: Eligibility) -> bilibi_agent_api::Result<()> {
    match eligibility {
        Eligibility::Eligible => Ok(()),
        Eligibility::Unreviewed => Err(invalid("key", Refusal::Unreviewed.message())),
        Eligibility::Disabled => Err(invalid("key", Refusal::Disabled.message())),
        Eligibility::Suppressed => Err(invalid("key", Refusal::Suppressed.message())),
    }
}

fn map_time_preview_error(error: Error, key: &str, bound: &Bound) -> bilibi_agent_api::Error {
    match error {
        Error::Invalid => {
            if !bound.schedule.is_fixed_time(key) {
                invalid(
                    "key",
                    "Only fixed daily, weekly, or monthly schedules can change time.",
                )
            } else {
                invalid(
                    "time",
                    "Time must be HH:MM and timezone must be a valid IANA time zone.",
                )
            }
        }
        other => other.into(),
    }
}

async fn preview(
    write: &Write,
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    match write {
        Write::Enable => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let current_fingerprint = item.fingerprint();
            if required_fingerprint(input)? != current_fingerprint {
                return Err(bilibi_agent_api::record_changed(current_fingerprint));
            }
            let task = find_task(bound, client, scope, &key).await?;
            let mut facts = json!({
                "summary": format!("Enable scheduled task “{}” ({})", task.name, task.key),
                "key": task.key,
                "name": task.name,
                "fingerprint": task.fingerprint,
                "expression": task.clock_expression,
                "timezone": task.clock_timezone,
                "execution_principal": task.execution_principal,
                "execution_capabilities": task.execution_capabilities,
                "current_review": review_label(task.review),
                "review": "enabled",
                "paused": task.suppressed,
            });
            if !task.execution_capabilities.is_empty() {
                facts["automation_access_note"] = json!(format!(
                    "Runs as “{}”, limited to: {}. Permissions must be granted separately in Automation access.",
                    task.execution_principal,
                    task.execution_capabilities.join(", ")
                ));
            }
            Ok(facts)
        }
        Write::Disable => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let _ = definition(bound, &key)?;
            let task = find_task(bound, client, scope, &key).await?;
            Ok(json!({
                "summary": format!("Disable scheduled task “{}” ({})", task.name, task.key),
                "key": task.key,
                "name": task.name,
                "current_review": review_label(task.review),
                "review": "disabled",
                "paused": task.suppressed,
            }))
        }
        Write::Pause => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let _ = definition(bound, &key)?;
            let task = find_task(bound, client, scope, &key).await?;
            Ok(json!({
                "summary": format!("Pause scheduled task “{}” ({})", task.name, task.key),
                "key": task.key,
                "name": task.name,
                "currently_paused": task.suppressed,
                "paused": true,
                "changed": !task.suppressed,
            }))
        }
        Write::Resume => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let _ = definition(bound, &key)?;
            let task = find_task(bound, client, scope, &key).await?;
            Ok(json!({
                "summary": format!("Resume scheduled task “{}” ({})", task.name, task.key),
                "key": task.key,
                "name": task.name,
                "currently_paused": task.suppressed,
                "paused": false,
                "changed": task.suppressed,
            }))
        }
        Write::RunNow => {
            authorize_operator(client, scope, bilibi_schedule::EXECUTE).await?;
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            check_eligibility(bound.schedule.eligibility(client, &key).await?)?;
            let active_overlap = bound.schedule.has_active_overlap(client, &key).await?;
            let fans_out = item.definition().reach == Reach::EachTenant;
            if fans_out {
                SystemScope::rehydrate(client, scope.tenant(), Some(PRINCIPAL)).await?;
            }
            let mut facts = json!({
                "active_overlap": active_overlap,
                "summary": format!("Queue one manual run of “{}” ({})", item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "reach": item.definition().reach.as_str(),
                "fans_out": fans_out,
                "execution_principal": item.execution_principal(),
            });
            if active_overlap {
                facts["warning"] = json!(Refusal::Overlap.message());
            }
            Ok(facts)
        }
        Write::TenantRunNow => {
            authorize_key(client, scope, TENANT_RUN).await?;
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            if item.definition().reach != Reach::EachTenant {
                return Err(bilibi_agent_api::Error::NotFound);
            }
            if in_operator_tenant(client, scope.tenant()).await? {
                return Err(Error::Forbidden.into());
            }
            check_eligibility(bound.schedule.eligibility(client, &key).await?)?;
            let active_overlap = bound
                .schedule
                .has_active_tenant_overlap(client, &key, scope.tenant())
                .await?;
            let mut facts = json!({
                "active_overlap": active_overlap,
                "summary": format!("Queue one manual run of “{}” ({}) for this tenant", item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "tenant_id": scope.tenant(),
            });
            if active_overlap {
                facts["warning"] = json!(Refusal::Overlap.message());
            }
            Ok(facts)
        }
        Write::SetTime => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let version = text_field(input, "version");
            let time = text_field(input, "time");
            let timezone = text_field(input, "timezone");
            let preview = bound
                .schedule
                .preview_set_time(client, &key, &version, &time, &timezone, Timestamp::now())
                .await
                .map_err(|error| map_time_preview_error(error, &key, bound))?;
            Ok(json!({
                "summary": format!("Set schedule time for “{}” to {} ({})", item.definition().name, preview.expression, preview.timezone),
                "key": item.key(),
                "name": item.definition().name,
                "current_expression": preview.current_expression,
                "current_timezone": preview.current_timezone,
                "expression": preview.expression,
                "timezone": preview.timezone,
                "changed": preview.changed,
            }))
        }
        Write::ResetTime => {
            authorize_operator(client, scope, MANAGE).await?;
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let version = text_field(input, "version");
            let preview = bound
                .schedule
                .preview_reset_time(client, &key, &version)
                .await
                .map_err(|error| map_time_preview_error(error, &key, bound))?;
            Ok(json!({
                "summary": format!("Reset schedule time for “{}” to code default ({}, {})", item.definition().name, preview.default_expression, preview.default_timezone),
                "key": item.key(),
                "name": item.definition().name,
                "current_expression": preview.current_expression,
                "current_timezone": preview.current_timezone,
                "expression": preview.default_expression,
                "timezone": preview.default_timezone,
                "changed": preview.changed,
            }))
        }
        Write::SetRetention => {
            authorize_operator(client, scope, MANAGE).await?;
            let days = input["days"]
                .as_i64()
                .filter(|days| (KEEP_DAYS_MIN..=KEEP_DAYS_MAX).contains(days))
                .ok_or_else(|| {
                    invalid(
                        "days",
                        format!("must be an integer from {KEEP_DAYS_MIN} to {KEEP_DAYS_MAX}"),
                    )
                })?;
            let current = keep_days(&bound.settings, client).await?;
            Ok(json!({
                "summary": format!("Set schedule history retention from {current} to {days} days"),
                "days": days,
                "current_days": current,
                "changed": days != current,
            }))
        }
    }
}

async fn commit(
    write: &Write,
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    match write {
        Write::Enable | Write::Disable => {
            let enabled = matches!(write, Write::Enable);
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let expected = if enabled {
                Some(required_fingerprint(input)?)
            } else {
                None
            };
            bound
                .schedule
                .review_in(tx, scope, &key, enabled, expected)
                .await?;
            Ok(json!({
                "summary": format!("{} scheduled task “{}” ({})", if enabled { "Enabled" } else { "Disabled" }, item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "fingerprint": item.fingerprint(),
                "review": if enabled { "enabled" } else { "disabled" },
            }))
        }
        Write::Pause | Write::Resume => {
            let pause = matches!(write, Write::Pause);
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let changed = if pause {
                bound.schedule.suppress_in(tx, scope, &key).await?
            } else {
                bound.schedule.resume_in(tx, scope, &key).await?
            };
            Ok(json!({
                "summary": format!("{} scheduled task “{}” ({})", if pause { "Paused" } else { "Resumed" }, item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "paused": pause,
                "changed": changed,
            }))
        }
        Write::RunNow => {
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let outcome = bound
                .schedule
                .run_now_in(tx, scope, &key, Timestamp::now())
                .await?;
            match outcome {
                Ok(claimed) => Ok(json!({
                    "summary": format!("Queued manual run of “{}” ({})", item.definition().name, item.key()),
                    "key": item.key(),
                    "name": item.definition().name,
                    "occurrence_id": claimed.occurrence_id,
                    "job_id": claimed.job.id(),
                    "intended_at": claimed.intended_at.to_string(),
                    "trigger": claimed.trigger.as_str(),
                })),
                Err(refusal) => Err(invalid("key", refusal.message())),
            }
        }
        Write::TenantRunNow => {
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let outcome = bound
                .schedule
                .run_now_for_tenant_in(tx, scope, &key, Timestamp::now())
                .await?;
            match outcome {
                Ok(claimed) => Ok(json!({
                    "summary": format!("Queued manual run of “{}” ({}) for this tenant", item.definition().name, item.key()),
                    "key": item.key(),
                    "name": item.definition().name,
                    "tenant_id": scope.tenant(),
                    "occurrence_id": claimed.occurrence_id,
                    "job_id": claimed.job.id(),
                    "intended_at": claimed.intended_at.to_string(),
                    "trigger": claimed.trigger.as_str(),
                })),
                Err(refusal) => Err(invalid("key", refusal.message())),
            }
        }
        Write::SetTime => {
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let version = text_field(input, "version");
            let time = text_field(input, "time");
            let timezone = text_field(input, "timezone");
            let changed = bound
                .schedule
                .set_time_in(tx, scope, &key, &version, &time, &timezone)
                .await
                .map_err(|error| map_time_preview_error(error, &key, bound))?;
            Ok(json!({
                "summary": format!("Updated schedule time for “{}” ({})", item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "changed": changed,
            }))
        }
        Write::ResetTime => {
            let key = required_key(input)?;
            let item = definition(bound, &key)?;
            let version = text_field(input, "version");
            let changed = bound
                .schedule
                .reset_time_in(tx, scope, &key, &version)
                .await
                .map_err(|error| map_time_preview_error(error, &key, bound))?;
            Ok(json!({
                "summary": format!("Reset schedule time for “{}” ({}) to code default", item.definition().name, item.key()),
                "key": item.key(),
                "name": item.definition().name,
                "changed": changed,
            }))
        }
        Write::SetRetention => {
            let days = input["days"].as_i64().ok_or(Error::Invalid)?;
            set_keep_days_in(&bound.settings, tx, scope, days).await?;
            Ok(json!({
                "summary": format!("Saved schedule history retention ({days} days)"),
                "days": days,
            }))
        }
    }
}
