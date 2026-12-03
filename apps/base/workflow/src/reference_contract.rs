//! Reviewed actions for the disposable Workflow reference page.
use crate::{ActionRequest, Engine};
use bilibi_agent_api::{OperationClient, OperationFuture, ReadHandler, WriteHandler};
use bilibi_database::{Error, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const READ: &str = "base.workflow.reference.actions";
pub(crate) const EXECUTE: &str = "base.workflow.reference.execute";
struct Contract(OnceLock<Arc<Engine>>);
static CONTRACT: Contract = Contract(OnceLock::new());
pub(crate) fn bind(engine: Arc<Engine>) -> bilibi_module_registry::Result<()> {
    CONTRACT.0.set(engine).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate Workflow reference contract".into(),
        )
    })
}
fn id(input: &Value) -> bilibi_database::Result<i64> {
    input["id"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or(Error::Invalid)
}
fn request(input: &Value) -> bilibi_database::Result<ActionRequest> {
    serde_json::from_value(input["request"].clone()).map_err(|_| Error::Invalid)
}
impl ReadHandler for Contract {
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn requires_transaction(&self) -> bool {
        true
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.0.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            bilibi_authz::authorize_key(sql, scope, crate::web::APPROVE).await?;
            Ok(json!(
                engine
                    .available_actions_on(sql, scope, crate::web::SUBJECT, id(input)?)
                    .await?
            )
            .into())
        })
    }
}
impl WriteHandler for Contract {
    fn requires_work_company(&self) -> bool {
        false
    }
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.0.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let request = request(input)?;
            if request.payload != json!({}) {
                return Err(Error::Invalid.into());
            }
            if let Some(result) = engine
                .preview_replay_on(sql, scope, crate::web::SUBJECT, id(input)?, &request)
                .await?
            {
                return Ok(json!({"record":id(input)?,"replay":result}).into());
            }
            let available = engine
                .available_actions_on(sql, scope, crate::web::SUBJECT, id(input)?)
                .await?;
            if available.subject_version != request.expected_subject_version {
                return Err(Error::Conflict.into());
            }
            let action = available
                .actions
                .iter()
                .find(|a| {
                    a.key == request.action_key
                        && a.process_run_id == request.process_run_id
                        && a.work_item_id == request.work_item_id
                        && a.work_version == request.expected_work_version
                })
                .ok_or(Error::Forbidden)?;
            Ok(json!({"record":id(input)?,"action":action,"subject_version":available.subject_version}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.0.get().ok_or(Error::Internal)?;
            Ok(json!(
                engine
                    .execute_action_in(tx, scope, crate::web::SUBJECT, id(input)?, request(input)?)
                    .await?
            )
            .into())
        })
    }
}
fn read_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn write_schema() -> Value {
    json!({"type":"object","required":["id","request"],"properties":{"id":{"type":"integer","minimum":1},"request":{"type":"object","required":["action_key","idempotency_key","expected_subject_version"],"properties":{"action_key":{"type":"string","maxLength":200},"idempotency_key":{"type":"string","maxLength":200},"expected_subject_version":{"type":"integer","minimum":0},"process_run_id":{"type":"integer","minimum":1,"nullable":true},"work_item_id":{"type":"integer","minimum":1,"nullable":true},"expected_work_version":{"type":"integer","minimum":1,"nullable":true}}}}})
}
static OPERATIONS: &[bilibi_agent_api::Operation] = &[
    bilibi_agent_api::Operation {
        key: READ,
        title: "Workflow reference actions",
        summary: "List available actions for a reference record.",
        keywords: &["workflow", "actions"],
        capability: bilibi_agent_api::SIGNED_IN,
        input: read_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&CONTRACT),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
    bilibi_agent_api::Operation {
        key: EXECUTE,
        title: "Execute workflow reference action",
        summary: "Execute an available action on a reference record.",
        keywords: &["workflow", "action"],
        capability: crate::web::APPROVE,
        input: write_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::SafeWrite(&CONTRACT),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
];
static DEFINITIONS: bilibi_agent_api::Definitions = bilibi_agent_api::Definitions {
    operations: OPERATIONS,
    guides: &[],
};
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_agent_api::DEFINITIONS, "base/workflow.reference-contract", bilibi_module_registry::Provenance { module:"base/workflow",source:file!(),line:line!() }, &DEFINITIONS) }
