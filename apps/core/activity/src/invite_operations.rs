//! Invitation operation contracts: prepare/review, send (with review binding),
//! and per-send attempt status read.
use crate::agent_operations::{guest_record, id, invalid, owner, record};
use crate::{
    AttemptStatus, InvitationSend, InviteAttempt, InviteMessage, Invites, PreparedGuest,
    PreparedInvites, ReviewedRecipient, SendInvitesInput,
};
use bilibi_agent_api::{OperationClient, OperationFuture, ReadHandler, WriteHandler};
use bilibi_database::{Error, MutationTransaction};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn iso(time: Option<Timestamp>) -> Value {
    time.map_or(Value::Null, |t| json!(t.to_string()))
}

pub(crate) fn attempt_record(attempt: &InviteAttempt) -> Value {
    json!({
        "id": attempt.id,
        "send_id": attempt.send_id,
        "activity_id": attempt.activity_id,
        "guest_id": attempt.guest_id,
        "channel": attempt.channel.code(),
        "target_user_id": attempt.target_user_id,
        "target_person_id": attempt.target_person_id,
        "target_email": attempt.target_email,
        "status": attempt.status.code(),
        "reason": attempt.reason,
        "attempted_at": iso(attempt.attempted_at),
        "settled_at": iso(attempt.settled_at),
        "created_at": attempt.created_at.to_string(),
    })
}

pub(crate) fn message_record(message: &InviteMessage) -> Value {
    json!({
        "subject": message.subject,
        "body": message.body,
        "when": message.when_text,
        "location": message.location,
        "join_url": message.join_url,
        "description": message.description,
        "reply_to_name": message.reply_to_name,
        "reply_to_email": message.reply_to_email,
        "fingerprint": message.fingerprint,
    })
}

fn prepared_guest_record(item: &PreparedGuest) -> Value {
    let mut value = guest_record(&item.guest);
    value["channel"] = json!(item.channel.code());
    value["email"] = json!(item.email);
    value["fingerprint"] = json!(item.fingerprint);
    value["eligible"] = json!(item.eligible);
    value["default_selected"] = json!(item.default_selected);
    value["skip_reason"] = json!(item.skip_reason);
    value["latest_attempt"] = item
        .latest_attempt
        .as_ref()
        .map_or(Value::Null, attempt_record);
    value
}

fn prepared_record(prepared: &PreparedInvites) -> Value {
    json!({
        "activity": record(&prepared.activity, None),
        "message": message_record(&prepared.message),
        "guests": prepared.guests.iter().map(prepared_guest_record).collect::<Vec<_>>(),
        "email_planned": prepared.email_planned,
        "bell_planned": prepared.bell_planned,
        "skipped_guest_ids": prepared.skipped_guest_ids,
    })
}

fn send_record(send: &InvitationSend) -> Value {
    let sent = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Sent)
        .count();
    let queued = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Queued)
        .count();
    let unconfirmed = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Unconfirmed)
        .count();
    let skipped = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Skipped)
        .count();
    let failed = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Failed)
        .count();
    let bounced = send
        .attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Bounced)
        .count();
    json!({
        "send_id": send.id,
        "activity_id": send.activity_id,
        "sender_user_id": send.sender_user_id,
        "requested_at": send.requested_at.to_string(),
        "subject": send.subject,
        "when": send.when_text,
        "reply_to_email": send.reply_to_email,
        "counts": {
            "sent": sent,
            "queued": queued,
            "unconfirmed": unconfirmed,
            "skipped": skipped,
            "failed": failed,
            "bounced": bounced,
        },
        "attempts": send.attempts.iter().map(attempt_record).collect::<Vec<_>>(),
    })
}

fn parse_guest_ids(input: &Value) -> bilibi_agent_api::Result<Option<Vec<i64>>> {
    let Some(value) = input.get("guest_ids").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(items) = value.as_array() else {
        return Err(bilibi_agent_api::Error::InvalidInput(BTreeMap::from([(
            "guest_ids".to_owned(),
            vec!["must be a list of guest IDs".to_owned()],
        )])));
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_i64().filter(|id| *id > 0) else {
            return Err(bilibi_agent_api::Error::InvalidInput(BTreeMap::from([(
                "guest_ids".to_owned(),
                vec!["each guest ID must be positive".to_owned()],
            )])));
        };
        ids.push(id);
    }
    Ok(Some(ids))
}

fn parse_reviewed(input: &Value) -> bilibi_agent_api::Result<Option<Vec<ReviewedRecipient>>> {
    let Some(value) = input.get("reviewed").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(items) = value.as_array() else {
        return Err(bilibi_agent_api::Error::InvalidInput(BTreeMap::from([(
            "reviewed".to_owned(),
            vec!["must be a list of reviewed recipients".to_owned()],
        )])));
    };
    let mut reviewed = Vec::with_capacity(items.len());
    for item in items {
        let guest_id = item["guest_id"].as_i64().filter(|id| *id > 0);
        let fingerprint = item["fingerprint"]
            .as_str()
            .filter(|fp| !fp.is_empty() && fp.len() <= 128);
        match (guest_id, fingerprint) {
            (Some(guest_id), Some(fingerprint)) => reviewed.push(ReviewedRecipient {
                guest_id,
                fingerprint: fingerprint.to_owned(),
            }),
            _ => {
                return Err(bilibi_agent_api::Error::InvalidInput(BTreeMap::from([(
                    "reviewed".to_owned(),
                    vec!["each reviewed entry needs guest_id and fingerprint".to_owned()],
                )])));
            }
        }
    }
    Ok(Some(reviewed))
}

fn parse_send_input(input: &Value) -> bilibi_agent_api::Result<SendInvitesInput> {
    Ok(SendInvitesInput {
        guest_ids: parse_guest_ids(input)?,
        reviewed: parse_reviewed(input)?,
    })
}

fn send_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    Ok(input["send_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)?)
}

fn invites_record(invites: &Invites, preview: bool) -> Value {
    let mut result = json!({
        "activity": record(&invites.activity, None),
        "message": message_record(&invites.message),
        "guests": invites.guests.iter().map(guest_record).collect::<Vec<_>>(),
        "skipped_guest_ids": invites.skipped,
    });
    if preview {
        result["email_planned"] = json!(invites.emailable);
        result["bell_planned"] = json!(invites.bell_count);
        result["reviewed"] = json!(invites
            .reviewed
            .iter()
            .map(|item| json!({"guest_id": item.guest_id, "fingerprint": item.fingerprint}))
            .collect::<Vec<_>>());
    } else {
        result["send_id"] = json!(invites.send_id);
        result["email_queued"] = json!(invites.emailable);
        result["notified_in_bell"] = json!(invites.bell_count);
        result["attempts"] = json!(invites
            .attempts
            .iter()
            .map(attempt_record)
            .collect::<Vec<_>>());
    }
    result
}

pub(crate) struct PrepareInvites;
impl ReadHandler for PrepareInvites {
    fn owner(&self) -> &'static str {
        crate::MODULE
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
            let activity_id = id(input)?;
            let guest_ids = parse_guest_ids(input)?;
            let prepared = owner()?
                .prepare_invites(db, scope, activity_id, guest_ids.as_deref())
                .await
                .map_err(|e| invalid(e, ""))?;
            Ok(prepared_record(&prepared).into())
        })
    }
}

pub(crate) struct InvitationSendRead;
impl ReadHandler for InvitationSendRead {
    fn owner(&self) -> &'static str {
        crate::MODULE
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
            let send = owner()?.invitation_send(db, scope, send_id(input)?).await?;
            Ok(send_record(&send).into())
        })
    }
}

pub(crate) struct SendInvites;
impl WriteHandler for SendInvites {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn review_binding(&self) -> Option<&'static str> {
        Some("reviewed")
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/activities/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let send_input = parse_send_input(input)?;
            let invites = owner()?
                .preview_send_invites(client, scope, id(input)?, &send_input)
                .await
                .map_err(|e| invalid(e, ""))?;
            Ok(invites_record(&invites, true).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let send_input = parse_send_input(input)?;
            let invites = owner()?
                .send_invites(tx, scope, id(input)?, &send_input)
                .await
                .map_err(|e| invalid(e, ""))?;
            Ok(invites_record(&invites, false).into())
        })
    }
}

pub(crate) fn prepare_invites_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"integer","minimum":1},
        "guest_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"Optional guest IDs to invite; omitted selects eligible guests not yet sent this exact invitation."}
    }})
}

pub(crate) fn send_invites_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"integer","minimum":1},
        "guest_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"Optional guest IDs to invite; omitted selects eligible guests not yet sent this exact invitation."},
        "reviewed":{"type":"array","description":"Bound review fingerprints captured during preview; leave out when requesting a review.","items":{
            "type":"object",
            "required":["guest_id","fingerprint"],
            "properties":{
                "guest_id":{"type":"integer","minimum":1},
                "fingerprint":{"type":"string","maxLength":128}
            }
        }}
    }})
}

pub(crate) fn invitation_send_schema() -> Value {
    json!({"type":"object","required":["send_id"],"properties":{
        "send_id":{"type":"integer","minimum":1,"description":"The send_id returned by core.activity.send_invites."}
    }})
}

pub(crate) fn prepare_invites_output() -> Value {
    json!({"type":"object","description":"activity, exact rendered message (subject, body, when, location, join_url, description, reply_to_email, fingerprint), guests with channel, email, eligible, default_selected, skip_reason and latest_attempt, plus email_planned, bell_planned and skipped_guest_ids."})
}

pub(crate) fn invitation_send_output() -> Value {
    json!({"type":"object","description":"One invitation send: send_id, activity_id, sender_user_id, requested_at, subject, when, reply_to_email, counts (sent, queued, unconfirmed, skipped, failed, bounced) and per-guest attempts."})
}
