//! Agent operations over the operator facade: the tenant's subscribers and
//! their gaps, its deliveries, and a reviewed replay. The same `Events`
//! methods the Events page calls, reached through Agent API's plans.
//!
//! The replay is a Base Step-up operation (`base.events.replay`), off unless
//! the tenant turns it on: a replay only hands over facts already recorded,
//! and never twice. A commit may answer `step_up_required`; the agent asks its
//! person for a code and commits the same plan again.
use crate::{Events, ReplayFrom, SubscriberState, REPLAY, STEP_UP_REPLAY, VIEW};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Error as AgentError, Guide, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static EVENTS: OnceLock<Arc<Events>> = OnceLock::new();
/// Bound once at boot by the `base/events.agent` service.
pub(crate) fn bind(events: Arc<Events>) -> bool {
    EVENTS.set(events).is_ok()
}
fn events() -> bilibi_agent_api::Result<&'static Arc<Events>> {
    EVENTS.get().ok_or(Error::Internal.into())
}

fn time(at: Timestamp) -> String {
    at.to_string()
}
fn subscriber_json(state: &SubscriberState) -> Value {
    json!({
        "subscriber": state.subscriber,
        "mounted": state.mounted,
        "switched_off": state.switched_off.iter().map(|off| json!({
            "event": off.event,
            "reason": off.reason.describe(),
        })).collect::<Vec<_>>(),
        "events": state.events,
        "last_delivered": state.last_delivered.map(|last| json!({
            "event_id": last.event_id,
            "recorded_at": time(last.recorded_at),
            "delivered_at": time(last.delivered_at),
        })),
        "pending": state.pending,
        "held": state.held,
        "failing": state.failing,
        "first_pending": state.first_pending,
        "last_error": state.last_error,
        "missed": state.missed,
        "missed_more": state.missed_more,
        "first_missed": state.first_missed,
        "gap_from": state.gap_from(),
    })
}

enum Read {
    Subscribers,
    Deliveries,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/events"
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let events = events()?;
            let client = db.get_mut().await.map_err(Error::from)?;
            let data = match self {
                Self::Subscribers => {
                    let states = events.subscriber_states(client, scope).await?;
                    let delivery_allowed =
                        crate::operator::delivery_allowed_for(&**client, scope.tenant()).await?;
                    let mut out = json!({
                        "delivery_allowed": delivery_allowed,
                        "subscribers": states.iter().map(subscriber_json).collect::<Vec<_>>(),
                    });
                    if !delivery_allowed {
                        out["warning"] = json!(
                            "Event delivery is paused for this tenant (domain-events is denied). Allow event subscriptions via base.authz_agent.automation_consent.set before replaying waiting events."
                        );
                    }
                    out
                }
                Self::Deliveries => {
                    let rows = events
                        .deliveries(
                            &**client,
                            scope,
                            input["from_event"].as_i64().unwrap_or(1),
                            input["pending_only"].as_bool().unwrap_or(false),
                            input["limit"].as_i64().unwrap_or(100),
                        )
                        .await?;
                    json!({"deliveries": rows.iter().map(|row| json!({
                        "event_id": row.event_id, "name": row.name, "version": row.version,
                        "subject": row.subject, "key": row.key, "recorded_at": row.recorded_at,
                        "subscriber": row.subscriber, "mounted": row.mounted, "attempts": row.attempts,
                        "last_error": row.last_error, "failed_at": row.failed_at, "held_at": row.held_at, "delivered_at": row.delivered_at,
                    })).collect::<Vec<_>>()})
                }
            };
            Ok(Output::Data(Data::Json(data)))
        })
    }
}

/// The replay's input: a subscriber, exactly one of `from_event` or
/// `from_time`, and an optional batch limit.
fn replay_input(input: &Value) -> bilibi_agent_api::Result<(&str, ReplayFrom, i64)> {
    let subscriber = input["subscriber"].as_str().unwrap_or_default();
    let from = match (input.get("from_event"), input.get("from_time")) {
        (Some(id), None) => ReplayFrom::Event(id.as_i64().unwrap_or_default()),
        (None, Some(at)) => {
            ReplayFrom::Time(at.as_str().unwrap_or_default().parse().map_err(|_| {
                bilibi_agent_api::invalid("from_time", "must be a date-time with an offset")
            })?)
        }
        _ => {
            return Err(bilibi_agent_api::invalid(
                "from_event",
                "give exactly one of from_event or from_time",
            ))
        }
    };
    Ok((subscriber, from, input["limit"].as_i64().unwrap_or(1000)))
}
fn refusal(error: Error) -> AgentError {
    match error {
        Error::NotFound => bilibi_agent_api::invalid("subscriber", "is not a mounted subscriber"),
        error => error.into(),
    }
}
/// A switched-off subscription stays in the routing table for a replay after
/// both ends are upgraded, but runs nothing now, so a replay would only leave
/// deliveries waiting with no job.
fn replayable(events: &Events, subscriber: &str) -> bilibi_agent_api::Result<()> {
    if events.switched_off(subscriber).is_some() {
        return Err(bilibi_agent_api::invalid(
            "subscriber",
            "is switched off until the publisher and subscriber releases match; replay after both are upgraded",
        ));
    }
    Ok(())
}

struct Replay;
impl Replay {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let (subscriber, from, limit) = replay_input(input)?;
        let events = events()?;
        replayable(events, subscriber)?;
        let review = events
            .replay_review(client, scope, subscriber, from, limit)
            .await
            .map_err(refusal)?;
        let delivery_allowed =
            crate::operator::delivery_allowed_for(client, scope.tenant()).await?;
        let mut facts = review.to_json();
        facts["subscriber"] = json!(subscriber);
        facts["delivery_allowed"] = json!(delivery_allowed);
        let erased = if review.erased > 0 {
            format!(
                "; {} events a personal-data erasure changed are left out",
                review.erased
            )
        } else {
            String::new()
        };
        let paused = if !delivery_allowed && review.pending > 0 {
            "; warning: event delivery is currently paused for this tenant — allow event subscriptions before replaying"
        } else {
            ""
        };
        facts["summary"] = json!(if review.pending == 0 {
            format!(
                "Nothing to replay to {subscriber}: every event in the batch is delivered{erased}"
            )
        } else {
            format!(
                "Hand {} events to {subscriber} ({} new deliveries); delivered events are skipped{erased}{paused}",
                review.pending, review.created
            )
        });
        facts["step_up"] = json!([STEP_UP_REPLAY]);
        Ok(facts.into())
    }
}
impl WriteHandler for Replay {
    fn owner(&self) -> &'static str {
        "base/events"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/system/events"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The door's own transaction when it gives one, else its unit's
            // connection (ADR 38).
            match client.transaction() {
                Some(tx) => self.preview_on(tx, scope, input).await,
                None => {
                    let pooled = client.sql_client().await?;
                    self.preview_on(pooled, scope, input).await
                }
            }
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (subscriber, from, limit) = replay_input(input)?;
            let events = events()?;
            replayable(events, subscriber)?;
            let replay = events
                .replay_in(tx, scope, subscriber, from, limit)
                .await
                .map_err(refusal)?;
            let mut result = replay.to_json();
            result["subscriber"] = json!(subscriber);
            Ok(result.into())
        })
    }
}

fn subscribers_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn deliveries_schema() -> Value {
    json!({"type":"object","properties":{
        "from_event":{"type":"integer","minimum":1,"description":"The first event ID listed; default 1"},
        "pending_only":{"type":"boolean","description":"Leave out delivered rows"},
        "limit":{"type":"integer","minimum":1,"maximum":500,"description":"Default 100"}
    }})
}
fn replay_schema() -> Value {
    json!({"type":"object","required":["subscriber"],"properties":{
        "subscriber":{"type":"string","maxLength":200,"description":"A mounted subscriber key, from base.events.subscriber.list"},
        "from_event":{"type":"integer","minimum":1,"description":"Replay from this event ID on (give this or from_time)"},
        "from_time":{"type":"string","format":"date-time","description":"Replay from the first event recorded at or after this instant (give this or from_event)"},
        "limit":{"type":"integer","minimum":1,"maximum":1000,"description":"Events looked at in one batch; default 1000. `next` names where the following batch starts"}
    }})
}
fn subscribers_output() -> Value {
    json!({"type":"object","description":"Whether cross-domain event delivery is currently allowed in this tenant (delivery_allowed, plus warning when paused) and each subscriber: key, mounted, switched_off (each event boot cannot serve because the mounted publisher does not offer it as this subscriber reads it, with the reason), event names it reads, last delivered event, pending, held (pre-upgrade deliveries waiting for explicit replay while new events flow normally) and failing deliveries, last_error (bounded code of the earliest failing delivery such as actor_refused), missed events (no delivery at all; missed_more when the count stopped early, so there are at least that many) and gap_from, the event a replay closing the gap starts at."})
}
fn deliveries_output() -> Value {
    json!({"type":"object","description":"Deliveries in event then subscriber order: event, version, subject, key, subscriber, mounted, attempts, last failure code, hold time and receipt time."})
}
fn replay_output() -> Value {
    json!({"type":"object","description":"The batch looked at (from, through, next), deliveries created and events now pending for the subscriber; pending 0 means nothing was written. erased counts events a personal-data erasure changed, which get no delivery."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "base/events", Provenance { module: "base/events", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key:"base.events.subscriber.list", title:"List event subscribers", summary:"Every subscriber of this tenant's events: whether it is mounted, the last event delivered to it, pending deliveries and the events it missed while unmounted.", keywords:&["event","subscriber","delivery","gap","replay","remount"], capability:VIEW, input:subscribers_schema, output:subscribers_output, handler:Handler::Read(&Read::Subscribers),channels:Channels::Every,step_up:&[] },
        Operation { key:"base.events.delivery.list", title:"List event deliveries", summary:"This tenant's event deliveries from an event ID on, with attempts and the last failure code.", keywords:&["event","delivery","pending","failure"], capability:VIEW, input:deliveries_schema, output:deliveries_output, handler:Handler::Read(&Read::Deliveries),channels:Channels::Every,step_up:&[] },
        Operation { key:"base.events.replay", title:"Replay events to a subscriber", summary:"Hand a mounted subscriber the events it has no delivery for, and requeue its pending ones, from an event ID or a time on. Delivered events are skipped, so a repeat does nothing. Step-up: base.events.replay.", keywords:&["event","replay","subscriber","remount","gap","delivery"], capability:REPLAY, input:replay_schema, output:replay_output, handler:Handler::SafeWrite(&Replay),channels:Channels::Every,step_up:&[STEP_UP_REPLAY] },
    ],
    guides: &[Guide { key:"base.events", title:"Event replay", summary:"Check event delivery health, find a subscriber's gap or blocked deliveries, and replay them.", keywords:&["event","replay","remount","gap","subscriber","paused","blocked"], capability:VIEW,
        body:"A module in one Domain or Extension reacts to another's facts through events. Cross-domain event delivery (domain-events) is allowed by default via a standing grant unless a tenant administrator explicitly paused it on Automation access. List subscribers with base.events.subscriber.list: delivery_allowed tells whether delivery is active, failing and last_error surface blocked or failing deliveries (such as actor_refused when paused), missed counts events a subscriber has no delivery for, and gap_from is where a replay closing the gap starts. If delivery_allowed is false, allow event subscriptions through base.authz_agent.automation_consent.set (kind=events, granted=true) first, then replay with base.events.replay from gap_from (or an earlier event or a time): plan, show the review to the person, then commit. Replaying is safe to repeat; delivered events are skipped. If next is not null, plan again from next. Delivery runs in the background; read the subscriber list again to see it finish. A commit may answer step_up_required; ask the person for the current code from their authenticator app and commit the same plan again with step_up_code." }],
}) }
