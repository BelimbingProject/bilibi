//! The Base Audit action of a refused or failed agent operation or page
//! event. A committed write records itself inside its transaction and a
//! refusal rolls that back, so the door that answers the caller (`/mcp`,
//! `/api/v1`, a page's host through [`crate::page::record`]) records it here,
//! outside that transaction.
use crate::Error;
use bilibi_audit::{bounded_text, record_action, Attribution};
use bilibi_database::{Db, Error as Backend};
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};

const EVENT: &str = "agent_api.refused";
/// Keys and refused plan steps kept from one call: the caller chooses how
/// many it names.
pub(crate) const KEPT: usize = 20;

/// Records `outcome` when the call was refused or failed: an error, or a dry
/// run that answered `valid: false`. Anything else writes nothing.
/// `operations` are the keys the caller named. The record holds the error
/// class, the owner's refusal sentence and field names, never the input itself.
pub async fn record(
    db: &mut Db,
    scope: &Scope,
    operations: &[&str],
    outcome: Result<&Value, &Error>,
) {
    if let Some(why) = of(outcome) {
        operation(db, scope, operations, why).await;
    }
}

/// Why `outcome` is a refusal or failure; `None` when it is neither.
pub(crate) fn of(outcome: Result<&Value, &Error>) -> Option<Map<String, Value>> {
    match outcome {
        Ok(answer) if answer["valid"] == false => Some(rejected(&answer["results"])),
        Ok(_) => None,
        Err(error) => why(error),
    }
}

/// [`record`] for a refusal a door answers as a body.
pub async fn record_body(db: &mut Db, scope: &Scope, operations: &[&str], body: &Value) {
    let why = if body["results"].is_array() {
        rejected(&body["results"])
    } else {
        let mut why = described(&body["error"], body);
        if let Some(fields) = field_names(&body["fields"]) {
            why.insert("fields".into(), fields);
        }
        why
    };
    operation(db, scope, operations, why).await;
}

/// The field names a refusal points at. The caller can send any property name,
/// so text not shaped like a declared field is left out of the record.
fn field_names(fields: &Value) -> Option<Value> {
    let names: Vec<&str> = match fields {
        Value::Object(fields) => fields.keys().map(String::as_str).take(KEPT).collect(),
        Value::Array(fields) => fields
            .iter()
            .filter_map(|field| field["field"].as_str())
            .take(KEPT)
            .collect(),
        _ => return None,
    };
    Some(json!(names.into_iter().map(field_name).collect::<Vec<_>>()))
}

fn field_name(name: &str) -> &str {
    let shaped = (1..=64).contains(&name.len())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-[]".contains(&byte)
        });
    if shaped {
        name
    } else {
        "unknown"
    }
}

/// A door's refusal body or a plan step's error: its code, its sentence
/// (`reason`, else `message`) and the capability it names as missing.
fn described(code: &Value, body: &Value) -> Map<String, Value> {
    let why = class(code.as_str().unwrap_or("refused"));
    let text = body["reason"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .or_else(|| body["fields"][0]["message"].as_str());
    match (text, body["capability"].as_str()) {
        (Some(text), Some(capability)) => reason(why, &format!("{text}: {capability}")),
        (Some(text), None) => reason(why, text),
        (None, Some(capability)) => reason(why, &format!("missing_capability: {capability}")),
        (None, None) => why,
    }
}

pub(crate) fn class(code: &str) -> Map<String, Value> {
    Map::from_iter([("error".to_owned(), json!(code))])
}

pub(crate) fn reason(mut why: Map<String, Value>, text: &str) -> Map<String, Value> {
    why.insert("reason".into(), json!(bounded_text(text)));
    why
}

fn why(error: &Error) -> Option<Map<String, Value>> {
    Some(match error {
        Error::InvalidInput(fields) => {
            let mut why = class("invalid_input");
            why.insert(
                "fields".into(),
                json!(fields
                    .keys()
                    .take(KEPT)
                    .map(|name| field_name(name))
                    .collect::<Vec<_>>()),
            );
            why
        }
        Error::Forbidden => class("forbidden"),
        Error::PlanRejected(results) => rejected(results),
        Error::NotFound => class("not_found"),
        Error::Backend(error) => return database(error),
        other => class(&other.to_string()),
    })
}

/// `None` for a session or grant that stopped proving live: that is the
/// sign-in door's refusal, not an operation's.
pub(crate) fn database(error: &Backend) -> Option<Map<String, Value>> {
    Some(match error {
        Backend::Unauthorized => return None,
        Backend::Forbidden => class("forbidden"),
        Backend::NotFound => class("not_found"),
        error if error.is_conflict() => class("conflict"),
        Backend::Invalid => reason(
            class("invalid_input"),
            "One or more input fields are invalid or missing.",
        ),
        Backend::Refused(why) if why == "ai_tenant_off" => class("ai_tenant_off"),
        Backend::Refused(why) => reason(class("rejected"), why),
        Backend::StepUpRequired { reason: why, .. } => reason(class("step_up_required"), why),
        Backend::Busy => class("busy"),
        Backend::UnrecoveredTransaction(_) => class("transaction_unrecovered"),
        _ => class("unavailable"),
    })
}

/// The refused steps of a plan: each one's key, code, sentence and field names.
fn rejected(results: &Value) -> Map<String, Value> {
    let refused: Vec<Value> = results
        .as_array()
        .into_iter()
        .flatten()
        .filter(|result| result["valid"] == false)
        .take(KEPT)
        .map(|result| {
            let error = &result["error"];
            let mut step = described(&error["code"], error);
            if let Some(key) = result["key"].as_str().filter(|key| is_key(key)) {
                step.insert("operation".into(), json!(key));
            }
            if let Some(fields) = field_names(&error["fields"]) {
                step.insert("fields".into(), fields);
            }
            Value::Object(step)
        })
        .collect();
    let mut why = class("plan_rejected");
    why.insert("steps".into(), json!(refused));
    why
}

/// Shaped like an operation key (dotted, as the registry admits them) or a tool
/// name. Other text a caller sent in its place is left out of the record.
fn is_key(key: &str) -> bool {
    let dotted = key.contains('.');
    (1..=128).contains(&key.len())
        && key.starts_with(|first: char| first.is_ascii_lowercase())
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte == b'_'
                || (dotted && (byte.is_ascii_digit() || b".-".contains(&byte)))
        })
}

async fn operation(
    db: &mut Db,
    scope: &Scope,
    operations: &[&str],
    mut payload: Map<String, Value>,
) {
    let mut keys: Vec<&str> = Vec::new();
    for key in operations {
        if keys.len() < KEPT && is_key(key) && !keys.contains(key) {
            keys.push(key);
        }
    }
    payload.insert("operations".into(), json!(keys));
    write(db, scope, EVENT, payload).await;
}

pub(crate) async fn write(
    db: &mut Db,
    scope: &Scope,
    event: &str,
    mut payload: Map<String, Value>,
) {
    let failed = matches!(
        payload.get("error").and_then(Value::as_str),
        Some("busy" | "transaction_unrecovered" | "unavailable" | "temporarily_unavailable")
    );
    payload.insert(
        "result".into(),
        json!(if failed { "failed" } else { "refused" }),
    );
    payload.insert("channel".into(), json!(scope.channel().as_str()));
    let mut who = Attribution::from_scope(scope);
    // The same trace as the request's exchange row.
    who.trace_id = Some(scope.mutation_context(event).trace_id);
    let written = async {
        let client = db.get().await.map_err(|error| error.to_string())?;
        record_action(&**client, &who, None, event, payload.into(), false)
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    if let Err(error) = written {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: a {event} action was not recorded: {error}"
        );
    }
}
