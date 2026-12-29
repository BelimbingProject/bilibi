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
            let company = input
                .get("company_id")
                .map(|id| {
                    id.as_i64()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| invalid("company_id", "must be a positive whole number"))
                })
                .transpose()?;
            let check = owner()?
                .availability_on(client, scope, (start, end), &users, except, company)
                .await
                .map_err(|error| match error {
                    Error::Invalid => invalid("user_ids", "choose active staff accounts"),
                    Error::Forbidden => bilibi_agent_api::Error::Forbidden,
                    Error::NotFound if except.is_some() => bilibi_agent_api::Error::Forbidden,
                    other => other.into(),
                })?;
            let accounts: Vec<_> = check
                .into_iter()
                .map(|(user, diary)| {
                    let mut account = json!({"user_id":user, "busy":diary.busy});
                    if !diary.entries.is_empty() {
                        account["entries"] =
                            Value::Array(diary.entries.iter().map(entry).collect());
                    }
                    if diary.more_entries {
                        account["more_entries"] = json!(true);
                    }
                    account
                })
                .collect();
            Ok(json!({"accounts":accounts}).into())
        })
    }
}

fn entry(item: &crate::DiaryEntry) -> Value {
    let mut value = json!({"title":item.title, "starts_at":item.starts_at.to_string(), "ends_at":item.ends_at.to_string()});
    if let Some(location) = &item.location {
        value["location"] = json!(location);
    }
    if let Some(meeting_type) = &item.meeting_type {
        value["meeting_type"] = json!(meeting_type);
    }
    if let Some(direction) = item.direction {
        value["direction"] = json!(direction.code());
    }
    if let Some(description) = &item.description {
        value["description"] = json!(description);
    }
    value
}

fn input() -> Value {
    json!({"type":"object","required":["starts_at","ends_at","user_ids"],"properties":{
        "starts_at":{"type":"string","maxLength":40,"description":"Start with UTC offset and at most microsecond precision."},
        "ends_at":{"type":"string","maxLength":40,"description":"Exclusive end with UTC offset and at most microsecond precision."},
        "user_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":format!("Choose 1 to {MAX_ACCOUNTS} active staff accounts.")},
        "company_id":{"type":"integer","minimum":1,"description":"Operating company for the planned activity. Defaults to the excluded activity’s company or your current desk."},
        "except_id":{"type":"integer","minimum":1,"description":"Omit the activity you are moving."}
    }})
}
fn output() -> Value {
    json!({"type":"object","description":"Each account has user_id and busy. The optional entries array lists visible overlaps with title, starts_at and ends_at, plus location, meeting_type, direction and description when every participant shares full details (never join links or internal notes). more_entries is true when further visible overlaps were omitted. Busy time can be private."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/activity.availability", Provenance { module: crate::MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[Operation {
        key: "core.activity.availability", title: "Check availability",
        summary: "Check who is busy and show the calls and meetings colleagues share at that time.",
        keywords: &["calendar", "free", "busy", "availability", "overlap", "schedule a meeting"],
        capability: VIEW, input, output, handler: Handler::Read(&Check), channels: Channels::Every, step_up: &[],
    }],
    guides: &[],
}) }
