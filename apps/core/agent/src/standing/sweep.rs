//! One tenant sweep. Lock one request at a time and, in one transaction,
//! advance its schedule when a message is queued or record why it could not run.
use super::{AgentAccess, CHAT_VIEW, KIND};
use crate::{
    chat::{Destination, Thread, REASON_TENANT_MOVED},
    tenant_switch,
    working::PROVIDER_CLIENT,
    OAuthError,
};
use bilibi_agent_api::ChatError;
use bilibi_database::{Change, Db, Error, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::Notice;
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, Outcome, Worker, CAPABILITY_POLICIES,
    HANDLERS, WORKERS,
};
use bilibi_schedule::{
    worker, Definition, Frequency, LocalPlan, Misfire, Overlap, Reach, Schedule, DEFINITIONS,
    EXECUTE, TENANT_POLICY,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{sync::Arc, time::SystemTime};

pub(crate) const SERVICE: &str = "core/agent.standing_requests";
const WORKER: &str = "core/agent-standing-requests";
macro_rules! source {
    () => {
        Provenance {
            module: "core/agent",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! {
    Contribution::new(
        WORKERS,
        WORKER,
        source!(),
        &Worker {
            max_attempts: 5,
            validate: |args| {
                worker::validate(args, |args| {
                    if args == json!({}) {
                        Ok(args)
                    } else {
                        Err(Error::Invalid)
                    }
                })
            },
        },
    )
}
inventory::submit! {
    Contribution::new(
        HANDLERS,
        WORKER,
        source!(),
        &HandlerBinding {
            service: SERVICE,
            capability: EXECUTE,
        },
    )
}
inventory::submit! {
    Contribution::new(CAPABILITY_POLICIES, WORKER, source!(), &TENANT_POLICY)
}
inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        SERVICE,
        source!(),
        &Definition {
            name: "Saved AI requests",
            expression: "* * * * *",
            timezone: "Etc/UTC",
            task_name: "Send due requests to AI Chat",
            worker: WORKER,
            args: || json!({}),
            overlap: Overlap::Forbid,
            misfire: Misfire::Coalesce,
            reach: Reach::EachTenant,
            owner_route: None,
        },
    )
}

pub(crate) struct Sweep {
    pub schedule: Arc<Schedule>,
    pub access: Arc<AgentAccess>,
}
impl Handler for Sweep {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            match self.run(db, execution).await {
                Ok(()) => Outcome::Completed,
                Err(_) => Outcome::Retry("standing_request_unavailable"),
            }
        }))
    }
}

impl Sweep {
    async fn run(&self, db: &mut Db, job: &Execution) -> Result<()> {
        let tenant = job.tenant();
        let client = db.get().await?;
        let hours = self
            .access
            .settings
            .get_tenant(&**client, tenant, "agent_chat.standing_missed_hours")
            .await?
            .as_i64()
            .unwrap_or(4) as i32;
        // Skip blocked retries before LIMIT so other requests still get a turn.
        // The send checks capacity again under the connection lock.
        let limit = self.access.chat_queue_limit(&**client, tenant).await?;
        let rows = client
            .query(
                "SELECT r.id,r.user_id,r.company_id FROM core_agent_standing_requests r
             JOIN core_agent_connections c ON c.id=r.connection_id
             LEFT JOIN core_agent_chat_messages m ON m.tenant_id=r.tenant_id AND m.id=r.message_id
             WHERE r.tenant_id=$1 AND NOT r.paused AND r.deleted_at IS NULL AND
             ((COALESCE(r.retry_at,r.next_run_at)<=now()
                 AND (r.last_result IS DISTINCT FROM 'queue_full' OR
                     (SELECT count(*) FROM core_agent_chat_messages q
                      WHERE q.tenant_id=r.tenant_id AND q.connection_id=r.connection_id
                        AND q.direction='staff' AND q.status IN ('queued','delivered') AND q.erased_at IS NULL)<$4))
                OR ((r.last_result='away' OR (r.last_result='queued' AND m.status='not_delivered'
                        AND m.delivered_at IS NULL AND m.failure_reason=$3))
                    AND COALESCE(c.acting_tenant_id,c.tenant_id)=r.tenant_id
                    AND COALESCE(c.acting_user_id,c.user_id)=r.user_id)
                OR (r.uncollected_at IS NOT NULL AND m.delivered_at IS NOT NULL)
                OR (m.status='queued' AND r.missed_at IS NULL AND r.uncollected_at<=now()-make_interval(hours=>$2)
                    AND m.delivered_at IS NULL))
             ORDER BY LEAST(COALESCE(r.retry_at,r.next_run_at), CASE WHEN r.missed_at IS NULL THEN r.uncollected_at + make_interval(hours=>$2) END),r.id LIMIT 100",
                &[&tenant, &hours, &REASON_TENANT_MOVED, &limit],
            )
            .await?;
        let mut failed = false;
        for row in rows {
            if self.one(db, job, &row, hours).await.is_err() {
                failed = true;
            }
        }
        if failed {
            return Err(Error::Internal);
        }
        Ok(())
    }

    async fn one(
        &self,
        db: &mut Db,
        job: &Execution,
        key: &tokio_postgres::Row,
        hours: i32,
    ) -> Result<()> {
        let tenant = job.tenant();
        let id: i64 = key.get(0);
        let user: i64 = key.get(1);
        let company: Option<i64> = key.get(2);
        let client = db.get_mut().await?;
        let access = &self.access;
        let owner = bilibi_schedule::subscription_owner(
            &access.authentication,
            &**client,
            tenant,
            user,
            company,
            CHAT_VIEW,
        )
        .await?;
        let actor = owner
            .as_ref()
            .or_else(|| job.scope())
            .ok_or(Error::Unauthorized)?;
        let mut tx = access
            .mutations
            .begin(
                client,
                actor.mutation_context("agent_chat.standing_request.run"),
            )
            .await?;
        access
            .settings
            .lock_tenant_override_shared(tx.sql(), tenant, tenant_switch::TENANT_AI_ENABLED)
            .await?;
        let Some(row) = tx
            .sql()
            .query_opt("SELECT r.connection_id,r.frequency,r.at_minute,r.weekday,r.monthday,r.timezone,
                    r.request_text,r.conversation_id,r.message_id,r.next_run_at,r.last_result,
                    COALESCE(r.retry_at,r.next_run_at)<=now(),r.missed_at IS NULL AND r.uncollected_at<=now()-make_interval(hours=>$4),
                    m.status,COALESCE(c.display_label,c.agent_id),r.last_run_at,r.uncollected_at,
                    m.delivered_at IS NOT NULL,c.chat_push_url IS NOT NULL AND c.chat_push_secret IS NOT NULL,
                    r.last_result='queued' AND m.status='not_delivered' AND m.delivered_at IS NULL AND m.failure_reason=$5,r.retry_at
             FROM core_agent_standing_requests r
             JOIN core_agent_connections c ON c.id=r.connection_id
             LEFT JOIN core_agent_chat_messages m ON m.id=r.message_id AND m.tenant_id=r.tenant_id
             WHERE r.tenant_id=$1 AND r.user_id=$2 AND r.id=$3 AND NOT r.paused AND r.deleted_at IS NULL
             FOR UPDATE OF r SKIP LOCKED", &[&tenant, &user, &id, &hours, &REASON_TENANT_MOVED])
            .await?
        else {
            return tx.rollback().await;
        };
        let conn: i64 = row.get(0);
        let plan = LocalPlan {
            frequency: Frequency::from_key(row.get(1)).ok_or(Error::Invalid)?,
            at_minute: row.get(2),
            weekday: row.get(3),
            monthday: row.get(4),
        };
        let zone: String = row.get(5);
        let words: String = row.get(6);
        let mut conversation: Option<String> = row.get(7);
        let mut message: Option<String> = row.get(8);
        let due: SystemTime = row.get(9);
        let last: Option<String> = row.get(10);
        let run: bool = row.get(11);
        let missed: Option<bool> = row.get(12);
        let status: Option<String> = row.get(13);
        let label: String = row.get(14);
        let last_run: Option<SystemTime> = row.get(15);
        let mut uncollected: Option<SystemTime> = row.get(16);
        let collected = row.get::<_, Option<bool>>(17) == Some(true);
        let has_push: bool = row.get(18);
        let waiting = status.as_deref() == Some("queued");
        let alert = waiting && !collected && missed.unwrap_or(false);
        let settle = collected && uncollected.is_some();
        // Returning to the original tenant makes the missed request eligible
        // immediately. Keep its original time and its one reminder.
        let lost = row.get::<_, Option<bool>>(19) == Some(true);
        let mut retry_at: Option<SystemTime> = row.get(20);
        let retry = !run && (lost || last.as_deref() == Some("away")) && last_run.is_some();
        if !run && !alert && !retry && !settle {
            return tx.rollback().await;
        }
        let allowed = owner.is_some()
            && bilibi_schedule::subscription_owner(
                &access.authentication,
                tx.sql(),
                tenant,
                user,
                company,
                CHAT_VIEW,
            )
            .await?
            .is_some()
            && tenant_switch::is_enabled(tx.sql(), &access.settings, tenant).await?;
        let mut paused = !allowed;
        let mut result = last.clone();
        let mut next = due;
        let last_at = if run { Some(due) } else { last_run };
        if !allowed {
            result = Some("access_lost".into());
        } else {
            if alert {
                let when = match plan.weekday {
                    Some(1) => "Monday",
                    Some(2) => "Tuesday",
                    Some(3) => "Wednesday",
                    Some(4) => "Thursday",
                    Some(5) => "Friday",
                    Some(6) => "Saturday",
                    Some(7) => "Sunday",
                    _ => "saved",
                };
                let path = conversation.as_ref().map_or_else(
                    || "/settings/ai-connections".into(),
                    |c| format!("/ai/chat/{c}"),
                );
                access
                    .notices
                    .notify(
                        &mut tx,
                        actor,
                        &[user],
                        &Notice::new(format!("Open {label} to start your {when} request."))
                            .url(path),
                    )
                    .await?;
            }
            if run || retry {
                // A retry of a message lost during a tenant move also keeps its original date.
                next = last_at.unwrap_or(due);
                retry_at = None;
                if !waiting {
                    message = None;
                }
                let connection = access
                    .connection(tx.sql(), conn, true)
                    .await
                    .map_err(|_| Error::Unauthorized)?;
                let here = connection
                    .acting
                    .unwrap_or((connection.tenant, connection.user))
                    == (tenant, user);
                let ready = if !connection.live || connection.enabled_session.is_none() {
                    paused = true;
                    result = Some("connection_off".into());
                    false
                } else if !here {
                    false
                } else {
                    match access.working_for_connection(tx.sql(), &connection).await {
                        Ok(s) if s.tenant() == tenant && s.user() == user => match company {
                            None => true,
                            Some(company) if connection.client_id == PROVIDER_CLIENT => {
                                s.current_company().map(|c| c.get()) == Some(company)
                            }
                            Some(company) => {
                                let company =
                                    OrganisationId::new(company).map_err(|_| Error::Internal)?;
                                match access
                                    .authentication
                                    .choose_work_company(tx.sql(), &s, company)
                                    .await
                                {
                                    Ok(chosen) => {
                                        chosen.current_company() == Some(company)
                                            && chosen.withheld_company().is_none()
                                    }
                                    Err(
                                        Error::Unauthorized | Error::Forbidden | Error::NotFound,
                                    ) => false,
                                    Err(error) => return Err(error),
                                }
                            }
                        },
                        Ok(_) => false,
                        Err(OAuthError::Other(error)) => return Err(error),
                        Err(_) => false,
                    }
                };
                if retry && !here && !paused && !alert && !settle {
                    return tx.rollback().await;
                }
                if !ready && !paused {
                    // A company check can fail even in the right tenant. Try again
                    // at the next scheduled run, without taking a slot on every sweep.
                    result = Some(if here { "company_unavailable" } else { "away" }.into());
                }
                if ready {
                    let target = Destination {
                        connection_id: conn,
                        handle: connection.handle.as_deref().unwrap_or_default(),
                        label: &label,
                    };
                    let date = Timestamp::try_from(next)
                        .map_err(|_| Error::Invalid)?
                        .in_tz(&zone)
                        .map_err(|_| Error::Invalid)?;
                    let local_time = date.strftime("%a, %d %b %Y at %H:%M");
                    let previous = match status.as_deref().or(last.as_deref()) {
                        None => "first run",
                        Some("queued") => "still waiting",
                        Some("delivered" | "read") => "collected",
                        Some("replied") => "answered",
                        Some("expired") => "chat history expired",
                        Some(_) => "not delivered",
                    };
                    let company_name: String = match company {
                        Some(company) => tx
                            .sql()
                            .query_opt(
                                "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                                &[&tenant, &company],
                            )
                            .await?
                            .ok_or(Error::NotFound)?
                            .get(0),
                        None => String::new(),
                    };
                    let place = if company_name.is_empty() {
                        String::new()
                    } else {
                        format!("Company: {company_name}\n")
                    };
                    let body = format!(
                        "{words}\n{place}{local_time} ({zone}) · Last run: {previous}\n\
                         Prepare a review for me. Never send or pay. If nothing needs doing, say so."
                    );
                    if waiting {
                        // Coalesce missed ticks into the same chat and push delivery id.
                        let current = message.clone();
                        let (seq, undispatched) = tx
                        .mutate(move |sql| {
                            Box::pin(async move {
                                let row = sql
                                    .query_opt(
                                        "UPDATE core_agent_chat_messages SET body=$4, failure_reason=NULL
                                     WHERE tenant_id=$1 AND user_id=$2 AND id=$3 AND scheduled
                                     AND status='queued' AND erased_at IS NULL
                                     RETURNING seq, push_dispatched_at IS NULL",
                                        &[&tenant, &user, &current, &body],
                                    )
                                    .await?
                                    .ok_or(Error::Conflict)?;
                                let seq: i64 = row.get(0);
                                Ok((
                                    (seq, row.get::<_, bool>(1)),
                                    vec![Change {
                                        kind: "agent_chat_message".into(),
                                        id: seq,
                                        old: json!({"status":"queued"}),
                                        new: json!({"status":"queued","rescheduled":true}),
                                    }],
                                ))
                            })
                        })
                        .await?;
                        if has_push && undispatched {
                            access
                                .queue
                                .enqueue_next(
                                    &mut tx,
                                    job,
                                    actor,
                                    crate::chat_push::PUSH_WORKER,
                                    json!({ "message_seq": seq }),
                                )
                                .await?;
                        }
                        result = Some("queued".into());
                    } else {
                        let thread = conversation
                            .as_deref()
                            .map_or(Thread::New(&words), Thread::Existing);
                        match access
                            .insert_staff_message(&mut tx, actor, thread, target, &body, Some(job))
                            .await
                        {
                            Ok(m) => {
                                conversation = Some(m.conversation_id);
                                message = Some(m.id);
                                result = Some("queued".into());
                            }
                            Err(ChatError::Backend(error)) => return Err(error),
                            Err(ChatError::Invalid { .. }) => {
                                paused = true;
                                result = Some("conversation_limit".into());
                            }
                            Err(ChatError::Refusal(r)) if r.code == "queue_full" => {
                                // An earlier request in this batch may have taken the last slot.
                                if last.as_deref() == Some("queue_full") {
                                    return tx.rollback().await;
                                }
                                result = Some("queue_full".into());
                            }
                            Err(_) => return Err(Error::Conflict),
                        }
                    }
                }
            }
        }
        let reset = collected || (run && last.as_deref() == Some("queued") && !waiting && !lost);
        if reset {
            uncollected = None;
        }
        if (run || retry) && !paused {
            // Only a queued message consumes the occurrence. Keep the next
            // company or tenant check separate from the pending due time.
            let now = Timestamp::now();
            let following = || {
                bilibi_schedule::next_run(now, &plan, &zone)
                    .map(SystemTime::from)
                    .ok_or(Error::Invalid)
            };
            match result.as_deref() {
                Some("queued") => {
                    next = following()?;
                    uncollected = uncollected.or_else(|| Some(SystemTime::from(now)));
                }
                Some("company_unavailable" | "away") => retry_at = Some(following()?),
                _ => (),
            }
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE core_agent_standing_requests SET next_run_at=$3,last_run_at=$4,last_result=$5,conversation_id=$6,message_id=$7,paused=$8,
                uncollected_at=$9,missed_at=CASE WHEN $10 THEN NULL WHEN $11 THEN now() ELSE missed_at END,
                retry_at=$12,version=version+CASE WHEN paused<>$8 THEN 1 ELSE 0 END WHERE tenant_id=$1 AND id=$2",
                    &[
                        &tenant,
                        &id,
                        &next,
                        &last_at,
                        &result,
                        &conversation,
                        &message,
                        &paused,
                        &uncollected,
                        &reset,
                        &alert,
                        &retry_at,
                    ],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: KIND.into(),
                        id,
                        old: json!({"result":last}),
                        new: json!({"result":result,"paused":paused,"alert":alert}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await
    }
}
