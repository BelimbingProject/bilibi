use super::{list, Request, CHAT_VIEW};
use bilibi_agent_api::{
    json::Output, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

pub(crate) const CREATE: &str = "core.agent.standing_request.create";
pub(crate) const UPDATE: &str = "core.agent.standing_request.update";
pub(crate) const DELETE: &str = "core.agent.standing_request.delete";
pub(crate) const RESTORE: &str = "core.agent.standing_request.restore";
const ID: &str = "core/agent";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Create,
    Update,
    Delete,
    Restore,
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        ID
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let requests = list(client.sql_client().await?, scope, false, None, None).await?;
            Ok(Output::from(json!({"requests":requests})))
        })
    }
}
impl WriteHandler for Action {
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        (*self == Self::Create).then_some(bilibi_agent_api::CreatedRecord {
            kind: super::KIND,
            id_pointer: "/id",
        })
    }

    fn owner(&self) -> &'static str {
        ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/ai/chat"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let r = Request::parse(client.sql_client().await?, scope, input, *self).await?;
            Ok(Output::from(
                json!({"id":r.id,"text":r.text,"connection_id":r.connection,"company_id":r.company,
                "frequency":r.plan.frequency.key(),"at_minute":r.plan.at_minute,"weekday":r.plan.weekday,"monthday":r.plan.monthday,
                "timezone":r.zone,"paused":r.paused,"delete":*self==Self::Delete,"next_run_at":crate::confirmations::utc_rfc3339(r.next()?)}),
            ))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let r = Request::parse(tx.sql(), scope, input, *self).await?;
            Ok(Output::from(r.save(tx, scope, *self).await?))
        })
    }
}
fn shape(action: Action) -> Value {
    let mut fields = json!({
        "text":{"type":"string","maxLength":3000,"description":"What the person wants prepared each time, in their words."},
        "frequency":{"type":"string","enum":["daily","weekly","monthly"]},
        "at_minute":{"type":"integer","minimum":0,"maximum":1439,"description":"Minutes after local midnight. 09:00 is 540."},
        "weekday":{"type":"integer","minimum":1,"maximum":7,"description":"For weekly requests, Monday is 1."},
        "monthday":{"type":"integer","minimum":1,"maximum":28,"description":"For monthly requests."},
        "timezone":{"type":"string","maxLength":100,"description":"IANA time zone. Defaults to the company time zone."},
        "paused":{"type":"boolean"}
    });
    let required = if action == Action::Create {
        fields["connection_id"] =
            json!({"type":"integer","minimum":1,"description":"Defaults to this connection."});
        json!(["text", "frequency", "at_minute"])
    } else {
        if matches!(action, Action::Delete | Action::Restore) {
            fields = json!({});
        }
        fields["id"] = json!({"type":"integer","minimum":1});
        fields["version"] = json!({"type":"integer","minimum":1});
        json!(["id", "version"])
    };
    json!({"type":"object","additionalProperties":false,"properties":fields,"required":required})
}
fn result() -> Value {
    json!({"type":"object","properties":{"id":{"type":"integer"},"version":{"type":"integer"},"deleted":{"type":"boolean"},"request":{"type":"object","nullable":true}}})
}
inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.standing_request",
        Provenance { module: ID, source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation {
                    key: "core.agent.standing_request.list",
                    title: "My saved requests",
                    summary: "Read my requests, schedules, last results and chat links.",
                    keywords: &["saved requests","recurring jobs"],
                    capability: CHAT_VIEW,
                    input: || json!({"type":"object","additionalProperties":false,"properties":{}}),
                    output: ||json!({"type":"object","properties":{"requests":{"type":"array","items":{"type":"object"}}}}),
                    handler: Handler::Read(&List),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: CREATE,
                    title: "Save a recurring AI request",
                    summary: "Put a request in my AI chat on a schedule. Prepare work for me to review. I send it.",
                    keywords: &["every Friday","each morning","schedule a request"],
                    capability: CHAT_VIEW,
                    input: || shape(Action::Create),
                    output: result,
                    handler: Handler::SafeWrite(&Action::Create),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: UPDATE,
                    title: "Change a saved request",
                    summary: "Change when or what to prepare, pause or resume my request.",
                    keywords: &["pause a request","change schedule"],
                    capability: CHAT_VIEW,
                    input: || shape(Action::Update),
                    output: result,
                    handler: Handler::SafeWrite(&Action::Update),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: DELETE,
                    title: "Delete a saved request",
                    summary: "Stop my request and keep past replies in chat.",
                    keywords: &["stop a request"],
                    capability: CHAT_VIEW,
                    input: || shape(Action::Delete),
                    output: result,
                    handler: Handler::SafeWrite(&Action::Delete),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: RESTORE,
                    title: "Restore a deleted request",
                    summary: "Bring back a request I deleted, with its chat. Pass the version the delete returned.",
                    keywords: &["undo delete"],
                    capability: CHAT_VIEW,
                    input: || shape(Action::Restore),
                    output: result,
                    handler: Handler::SafeWrite(&Action::Restore),
                    channels: Channels::Every,
                    step_up: &[],
                },
            ],
            guides: &[],
        },
    )
}
