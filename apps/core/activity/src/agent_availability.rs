//! Diary check for callers planning a meeting, including private busy time.
use crate::{agent_operations::owner, VIEW};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, DEFINITIONS,
};
use bilibi_database::Error;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};

const MAX_ACCOUNTS: usize = 500;

struct Check;
impl ReadHandler for Check {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn requires_transaction(&self) -> bool {
        true
    }
    fn isolation(&self) -> tokio_postgres::IsolationLevel {
        tokio_postgres::IsolationLevel::RepeatableRead
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let time = |key: &str| {
                input[key]
                    .as_str()
                    .unwrap_or_default()
                    .parse::<Timestamp>()
                    .map_err(|_| invalid(key, "must be a date and time with an offset"))
            };
            let start = time("starts_at")?;
            let end = time("ends_at")?;
            if start >= end {
                return Err(invalid("ends_at", "must be after the start"));
            }
            let users = input["user_ids"]
                .as_array()
                .and_then(|items| items.iter().map(Value::as_i64).collect::<Option<Vec<_>>>())
                .ok_or_else(|| invalid("user_ids", "must list staff accounts"))?;
            if users.is_empty() || users.len() > MAX_ACCOUNTS {
                return Err(invalid(
                    "user_ids",
                    format!("choose 1 to {MAX_ACCOUNTS} staff accounts"),
                ));
            }
            let except = input
                .get("except_id")
                .map(|id| {
                    id.as_i64()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| invalid("except_id", "must be a positive activity ID"))
                })
                .transpose()?;
            let check = owner()?
                .availability_on(client, scope, start, end, &users, except)
                .await
                .map_err(|error| match error {
                    Error::Invalid => invalid("user_ids", "choose active staff accounts"),
                    Error::NotFound | Error::Forbidden if except.is_some() => {
                        bilibi_agent_api::Error::Forbidden
                    }
                    other => other.into(),
                })?;
            let accounts: Vec<_> = check
                .accounts
                .into_iter()
                .map(|(user, overlap)| {
                    let mut result = json!({"user_id":user, "busy":overlap.is_some()});
                    if let Some(slot) = overlap {
                        result["starts_at"] = json!(slot.starts_at.to_string());
                        result["ends_at"] = json!(slot.ends_at.to_string());
                        result["more"] = json!(slot.more);
                        if let Some(title) = slot.title {
                            result["title"] = json!(title);
                        }
                    }
                    result
                })
                .collect();
            Ok(
                json!({"accounts":accounts,"next_start":check.next_start.map(|t| t.to_string())})
                    .into(),
            )
        })
    }
}

fn input() -> Value {
    json!({"type":"object","required":["starts_at","ends_at","user_ids"],"properties":{
        "starts_at":{"type":"string","maxLength":40,"description":"Start with UTC offset."},
        "ends_at":{"type":"string","maxLength":40,"description":"Exclusive end with UTC offset."},
        "user_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":format!("Choose 1 to {MAX_ACCOUNTS} active staff accounts.")},
        "except_id":{"type":"integer","minimum":1,"description":"Omit the activity you are moving."}
    }})
}
fn output() -> Value {
    json!({"type":"object","description":"accounts has one user_id and busy flag per colleague. Busy includes one overlap (starts_at, ends_at, more, and title only for participants or oversight). When busy, next_start is the next common opening of the same length within 24 hours, or null. Times are UTC. Checks scheduled calls and meetings only."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/activity.availability", Provenance { module: crate::MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[Operation {
        key: "core.activity.availability", title: "Check availability",
        summary: "Check who is busy with a call or meeting and find the next time everyone is free.",
        keywords: &["calendar", "free", "busy", "availability", "overlap", "schedule a meeting"],
        capability: VIEW, input, output, handler: Handler::Read(&Check), channels: Channels::Every, step_up: &[],
    }],
    guides: &[],
}) }
