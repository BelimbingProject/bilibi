//! The `base/events-delivery` job: one per recorded event (and per replayed
//! subject), running as `domain-events`. For each mounted subscriber still
//! pending on the event it walks that subscriber's pending events of the same
//! subject in recording order, up to this event, one transaction each: lock
//! the delivery row, run the subscriber, set the receipt, audit, commit. A
//! refusal stops that subscriber's walk (later events of the subject wait) and
//! the job retries with the queue's backoff; other subscribers carry on. Each
//! receipt also moves the subscriber's watermark forward (`watermark`).
use crate::{Event, Events, Subscriber, MONITOR};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_queue::{
    Ended, Ending, EndingFuture, Execution, Handler, HandlerFuture, Identity, Outcome, State,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

pub(crate) struct Delivery {
    pub events: Arc<Events>,
}
impl Handler for Delivery {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args.get("event_id").and_then(Value::as_i64) else {
                return Outcome::Cancel("invalid_event_reference");
            };
            match deliver(db, &self.events, execution, id).await {
                Ok(true) => Outcome::Completed,
                Ok(false) => Outcome::Retry("event_delivery_pending"),
                Err(Error::NotFound) => Outcome::Cancel("event_unavailable"),
                Err(_) => Outcome::Retry("event_store_unavailable"),
            }
        })
    }
}

/// Whether every mounted subscriber now holds a receipt for event `id`.
/// Deliveries to an unmounted subscriber stay pending, for a replay once it
/// is mounted again; they do not hold the job.
async fn deliver(
    db: &mut Db,
    events: &Arc<Events>,
    execution: &Execution,
    id: i64,
) -> Result<bool> {
    let client = db.get().await?;
    // Tenant comes from the job's proven identity, never from the event row.
    let row = client
        .query_opt(
            "SELECT publisher,subject FROM base_events WHERE id=$1 AND tenant_id=$2",
            &[&id, &execution.tenant()],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let (publisher, subject): (String, String) = (row.get(0), row.get(1));
    let pending = pending(client, id).await?;
    db.release();
    for subscriber in pending
        .iter()
        .filter(|key| events.switched_off(key).is_none())
        .filter_map(|key| events.subscribers.get_key_value(key.as_str()))
    {
        walk(db, events, execution, subscriber, &publisher, &subject, id).await?;
    }
    let client = db.get().await?;
    Ok(pending_mounted(events, client, id).await? == 0)
}
async fn pending(client: &tokio_postgres::Client, id: i64) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT subscriber FROM base_events_deliveries WHERE event_id=$1 AND delivered_at IS NULL AND held_at IS NULL ORDER BY subscriber",
            &[&id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}
async fn pending_mounted(
    events: &Events,
    client: &tokio_postgres::Client,
    id: i64,
) -> Result<usize> {
    Ok(pending(client, id)
        .await?
        .iter()
        .filter(|key| events.subscribers.contains_key(key.as_str()))
        .filter(|key| events.switched_off(key).is_none())
        .count())
}

enum Step {
    Delivered,
    Done,
    Refused(i64, &'static str),
}
const PENDING: &str = "SELECT e.id,e.name,e.version,e.event_key,e.payload,e.recorded_at::text,d.attempts,e.cause FROM base_events_deliveries d JOIN base_events e ON e.id=d.event_id WHERE d.subscriber=$1 AND d.delivered_at IS NULL AND d.held_at IS NULL AND e.tenant_id=$2 AND e.publisher=$3 AND e.subject=$4 ORDER BY e.id LIMIT 1";

async fn walk(
    db: &mut Db,
    events: &Arc<Events>,
    execution: &Execution,
    (key, subscriber): (&&'static str, &&'static Subscriber),
    publisher: &str,
    subject: &str,
    target: i64,
) -> Result<()> {
    loop {
        // Catches a panicking subscriber on this unit; dropping this future
        // (lease timeout, shutdown) drops its work and rolls its SQL back.
        let (key, subscriber) = (*key, *subscriber);
        let stepped = db
            .isolated(async |db| {
                next(
                    db, events, execution, key, subscriber, publisher, subject, target,
                )
                .await
            })
            .await;
        let step = match stepped {
            Some(step) => step?,
            None => {
                let client = db.get().await?;
                match client
                    .query_opt(PENDING, &[&key, &execution.tenant(), &publisher, &subject])
                    .await?
                {
                    Some(row) => Step::Refused(row.get(0), "subscriber_panicked"),
                    None => Step::Done,
                }
            }
        };
        match step {
            Step::Delivered => continue,
            Step::Done => return Ok(()),
            Step::Refused(event, code) => {
                let client = db.get().await?;
                client.execute(
                    "UPDATE base_events_deliveries SET attempts=attempts+1,last_error=$3,failed_at=clock_timestamp() WHERE event_id=$1 AND subscriber=$2 AND delivered_at IS NULL",
                    &[&event, &key, &code],
                ).await?;
                return Ok(());
            }
        }
    }
}

/// Delivers the subject's lowest pending event to one subscriber, if it is
/// not past `target`.
async fn next(
    db: &mut Db,
    events: &Events,
    execution: &Execution,
    key: &'static str,
    subscriber: &'static Subscriber,
    publisher: &str,
    subject: &str,
    target: i64,
) -> Result<Step> {
    let Identity::System(scope) = execution.identity() else {
        return Err(Error::Forbidden);
    };
    let scope = scope.clone();
    let client = db.get_mut().await?;
    // `begin` fences the job's lease and re-proves the principal's grant.
    let mut tx = execution
        .begin(client, "events.subscriber.delivered")
        .await?;
    // The row lock serializes a concurrent attempt at the same delivery.
    let locked = format!("{PENDING} FOR UPDATE OF d");
    let Some(row) = tx
        .sql()
        .query_opt(&locked, &[&key, &execution.tenant(), &publisher, &subject])
        .await?
    else {
        tx.rollback().await?;
        return Ok(Step::Done);
    };
    let id: i64 = row.get(0);
    if id > target {
        tx.rollback().await?;
        return Ok(Step::Done);
    }
    let event = Event {
        id,
        tenant: execution.tenant(),
        name: row.get(1),
        version: u16::try_from(row.get::<_, i32>(2)).map_err(|_| Error::Invalid)?,
        key: row.get(3),
        payload: row.get(4),
        recorded_at: row.get(5),
        subject: subject.to_owned(),
        attempt: row.get::<_, i32>(6) + 1,
        cause: row.get(7),
    };
    let reads = subscriber
        .events
        .iter()
        .any(|on| on.event == event.name && on.versions.contains(&event.version));
    if !reads {
        tx.rollback().await?;
        return Ok(Step::Refused(id, "unsupported_event_version"));
    }
    let handler = subscriber.handler;
    let names: Vec<&'static str> = subscriber.events.iter().map(|on| on.event).collect();
    let result = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let mut changes = handler.handle(sql, &scope, &event).await?;
                let handoff = handler.handoff(&event, &changes);
                sql.execute(
                    "UPDATE base_events_deliveries SET attempts=attempts+1,last_error=NULL,delivered_at=clock_timestamp() WHERE event_id=$1 AND subscriber=$2",
                    &[&id, &key],
                )
                .await?;
                // With the receipt: the missed count starts at the watermark.
                crate::watermark::advance(sql, event.tenant, key, &names).await?;
                changes.push(Change {
                    kind: "base/events.delivery".into(),
                    id,
                    old: Value::Null,
                    new: json!({"subscriber": key, "event_key": event.key}),
                });
                Ok((handoff, changes))
            })
        })
        .await;
    let result = match result {
        Ok(Some(handoff)) => hand_off(events, &mut tx, key, handoff).await,
        other => other.map(|_| ()),
    };
    match result {
        Ok(()) => {
            tx.commit().await?;
            Ok(Step::Delivered)
        }
        Err(error) => {
            tx.rollback().await?;
            Ok(Step::Refused(id, code(&error)))
        }
    }
}
/// Enqueues a subscriber's [`Handoff`] in the delivery transaction: its own
/// module's worker, as a named principal, so the job commits with the receipt.
async fn hand_off(
    events: &Events,
    tx: &mut bilibi_database::MutationTransaction<'_>,
    subscriber: &str,
    handoff: crate::Handoff,
) -> Result<()> {
    let module = subscriber.rsplit_once('.').map_or("", |(module, _)| module);
    if events.queue.workers().get(handoff.worker)?.module != module
        || bilibi_authz::vocabulary()?.principal_module(handoff.principal) != Some(module)
    {
        return Err(Error::Forbidden);
    }
    let scope = bilibi_authz::SystemScope::rehydrate(
        tx.sql(),
        tx.context().tenant,
        Some(handoff.principal),
    )
    .await?;
    events
        .queue
        .enqueue_system_within(tx, &scope, handoff.worker, handoff.args)
        .await
        .map(|_| ())
}
/// Bounded failure codes; a subscriber's messages and SQL are never stored.
fn code(error: &Error) -> &'static str {
    match error {
        Error::Unauthorized | Error::Forbidden => "subscriber_forbidden",
        Error::NotFound => "subscriber_not_found",
        Error::Invalid => "subscriber_refused",
        error if error.is_conflict() => "subscriber_conflict",
        _ => "subscriber_unavailable",
    }
}

/// Queue's ending hook for [`crate::WORKER`] (`bilibi_queue::ENDINGS`): when a
/// delivery job is cancelled (for example `actor_refused` while delivery is
/// paused) or discarded after exhausting retries, record the bounded failure
/// code on pending mounted deliveries of that subject up to the job's event so
/// operators and agents see why they stopped instead of silent `0`-attempt rows.
pub(crate) struct DeliveryEnded {
    pub events: Arc<Events>,
}

fn ending_code(job: &Ended) -> &str {
    match job.failure_code.as_deref() {
        Some(code)
            if !code.is_empty()
                && code.len() <= 64
                && code.as_bytes()[0].is_ascii_lowercase()
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
        {
            code
        }
        _ => match job.state {
            State::Cancelled => "delivery_cancelled",
            _ => "delivery_discarded",
        },
    }
}

impl Ending for DeliveryEnded {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            if scope.principal() != Some(MONITOR) {
                return Err(Error::Forbidden);
            }
            let Some(event_id) = job.args["event_id"].as_i64().filter(|id| *id > 0) else {
                return Ok(());
            };
            let tenant = scope.tenant();
            let Some(event_row) = tx
                .sql()
                .query_opt(
                    "SELECT publisher,subject FROM base_events WHERE id=$1 AND tenant_id=$2",
                    &[&event_id, &tenant],
                )
                .await?
            else {
                return Ok(());
            };
            let (publisher, subject): (String, String) = (event_row.get(0), event_row.get(1));
            let mounted: Vec<String> = self
                .events
                .subscribers()
                .filter(|key| self.events.switched_off(key).is_none())
                .map(str::to_owned)
                .collect();
            if mounted.is_empty() {
                return Ok(());
            }
            let failure_code = ending_code(job).to_owned();
            // When retries exhaust with generic `event_delivery_pending`, keep
            // any more specific subscriber failure code already on the row.
            let preserve_existing = failure_code == "event_delivery_pending";
            let waiting = tx
                .sql()
                .query(
                    "SELECT d.event_id,d.subscriber FROM base_events_deliveries d \
                     JOIN base_events e ON e.id=d.event_id \
                     WHERE e.tenant_id=$1 AND e.publisher=$2 AND e.subject=$3 AND e.id<=$4 \
                       AND d.delivered_at IS NULL AND d.held_at IS NULL AND d.subscriber=ANY($5::text[]) \
                       AND ((NOT $6 AND (d.last_error IS DISTINCT FROM $7 OR d.failed_at IS NULL)) \
                            OR ($6 AND (d.last_error IS NULL OR d.failed_at IS NULL))) \
                     ORDER BY d.event_id,d.subscriber FOR UPDATE OF d",
                    &[
                        &tenant,
                        &publisher,
                        &subject,
                        &event_id,
                        &mounted,
                        &preserve_existing,
                        &failure_code,
                    ],
                )
                .await?;
            if waiting.is_empty() {
                return Ok(());
            }
            let targets: Vec<(i64, String)> =
                waiting.iter().map(|row| (row.get(0), row.get(1))).collect();
            let subscribers: Vec<String> = targets
                .iter()
                .map(|(_, sub)| sub.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let job_id = job.job_id;
            let state = match job.state {
                State::Cancelled => "cancelled",
                _ => "discarded",
            };
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let mut updated = 0usize;
                    for (id, subscriber) in &targets {
                        updated += sql
                            .execute(
                                "UPDATE base_events_deliveries \
                                 SET last_error=CASE WHEN $4 THEN COALESCE(last_error,$3) ELSE $3 END, \
                                     failed_at=CASE WHEN $4 AND last_error IS NOT NULL THEN COALESCE(failed_at,clock_timestamp()) ELSE clock_timestamp() END \
                                 WHERE event_id=$1 AND subscriber=$2 AND delivered_at IS NULL AND held_at IS NULL",
                                &[id, subscriber, &failure_code, &preserve_existing],
                            )
                            .await? as usize;
                    }
                    let change = Change {
                        kind: "base/events.delivery_ended".into(),
                        id: event_id,
                        old: Value::Null,
                        new: json!({
                            "job_id": job_id,
                            "state": state,
                            "code": failure_code,
                            "deliveries": updated,
                            "subscribers": subscribers,
                        }),
                    };
                    Ok(((), vec![change]))
                })
            })
            .await
        })
    }
}
