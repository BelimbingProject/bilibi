//! Presentation of the authorized facts on an approval request.
use crate::{approval_web::Pages, ApprovalHistory};
use bilibi_database::{Db, Error, Result};
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    history::{Circle, Details, Event, History, Person},
    Html,
};
use serde_json::Value;

pub(crate) async fn render_history(
    pages: &Pages,
    db: &Db,
    scope: &Scope,
    history: &ApprovalHistory,
) -> Result<Html> {
    let client = db.get().await?;
    let locale = pages.locales.resolve(&**client, scope, None).await?.locale;
    let display = pages
        .display
        .display(&**client, scope, None, locale)
        .await?;
    let principal = |id| PrincipalRef::new(PrincipalKind::User, id).ok();
    let ids: Vec<_> = history
        .events
        .iter()
        .flat_map(accounts)
        .filter_map(principal)
        .collect();
    let names = pages
        .directory
        .rank(&**client, scope, &ids, &Query::default())
        .await
        .map_err(|_| Error::Internal)?;
    let label = |id| principal(id).map_or_else(|| "System".into(), |user| names.label(user));
    let events = history
        .events
        .iter()
        .map(|fact| approval_event(fact, history, label))
        .collect::<Result<Vec<_>>>()?;
    let changes = history
        .events
        .iter()
        .filter(|fact| !matches!(fact["event"].as_str(), Some("submitted" | "routed")))
        .count();
    History::new(
        "approval-history",
        "Approval history",
        events,
        &display.timezone,
        display.mode.as_str(),
    )
    .expandable_card("approval-history-card", "change", changes)
    .map_err(|_| Error::Internal)
}

fn accounts(fact: &Value) -> impl Iterator<Item = i64> + '_ {
    [
        fact["actor"].as_i64(),
        fact["impersonator"].as_i64(),
        fact["detail"]["grantor"].as_i64(),
    ]
    .into_iter()
    .flatten()
    .chain(
        recipients(&fact["detail"])
            .iter()
            .filter_map(Value::as_i64)
            .take(5),
    )
}

fn recipients(detail: &Value) -> &[Value] {
    detail["recipients"].as_array().map_or(&[], Vec::as_slice)
}

fn approval_event(
    fact: &Value,
    history: &ApprovalHistory,
    label: impl Fn(i64) -> String,
) -> Result<Event<'static>> {
    let detail = &fact["detail"];
    let stage = history
        .request
        .stages
        .iter()
        .enumerate()
        .find(|(_, stage)| Some(stage.key.as_str()) == detail["stage"].as_str());
    let step = stage.map_or(Circle::Neutral, |(index, _)| Circle::Step(index + 1));
    let (status, circle) = match fact["event"].as_str() {
        Some("submitted") => ("Submitted", Circle::Created),
        Some("routed") => ("Approvers assigned", step),
        Some("reassigned") => ("Approvers changed", step),
        Some("escalated") => ("Escalated", Circle::Attention),
        Some("recalled") => ("Recalled", Circle::Neutral),
        Some("superseded") => ("Replaced", Circle::Neutral),
        Some("exception_reviewed") => ("Exception reviewed", Circle::Done),
        Some("decision") if detail["state"] == "rejected" => ("Rejected", Circle::Rejected),
        Some("decision") => ("Approved", Circle::Done),
        _ => ("Recorded", Circle::Neutral),
    };
    let at = fact["at"]
        .as_str()
        .and_then(|at| at.parse().ok())
        .ok_or(Error::Internal)?;
    let id = fact["id"].as_i64().ok_or(Error::Internal)?;
    let mut event = Event::new(format!("approval-history-{id}"), at, status);
    event.circle = circle;
    event.person = if detail["agent_connection"].is_i64() {
        Person::ai(detail["agent_handle"].as_str())
    } else {
        Person::named(label(fact["actor"].as_i64().unwrap_or(0)))
    };
    if let Some((_, stage)) = stage {
        event.tags.push(stage.label.clone());
        if let Some(seat) = stage
            .seats
            .iter()
            .find(|seat| Some(seat.key.as_str()) == detail["seat"].as_str())
        {
            event.tags.push(seat.label.clone());
        }
    }
    event.comment = detail["reason"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let mut facts = Vec::new();
    let recipients = recipients(detail);
    let names: Vec<_> = recipients
        .iter()
        .filter_map(Value::as_i64)
        .take(5)
        .map(&label)
        .collect();
    if !names.is_empty() {
        let mut list = names.join(", ");
        if recipients.len() > names.len() {
            list.push_str(&format!(" and {} more", recipients.len() - names.len()));
        }
        facts.push(("Recipients".into(), list));
    }
    if detail["agent_connection"].is_i64() {
        facts.push((
            "Acting for".into(),
            label(fact["actor"].as_i64().unwrap_or(0)),
        ));
    }
    if let Some(grantor) = detail["grantor"].as_i64() {
        facts.push(("Covering for".into(), label(grantor)));
    }
    if let Some(operator) = fact["impersonator"].as_i64() {
        facts.push(("Operated by".into(), label(operator)));
    }
    if let Some(connection) = detail["agent_connection"].as_i64() {
        facts.push(("Assistant connection".into(), connection.to_string()));
    }
    event.details = Some(Details {
        id: id.to_string(),
        facts,
    });
    Ok(event)
}
