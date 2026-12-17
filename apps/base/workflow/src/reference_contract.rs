//! Reviewed actions for the disposable Workflow reference page.
use crate::{runs::human::reserve_request_lock, ActionRequest, AvailableActions, Engine};
use bilibi_agent_api::{Channels, OperationClient, OperationFuture, ReadHandler, WriteHandler};
use bilibi_database::{Error, MutationTransaction};
use bilibi_tenancy::{Channel, Scope};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const READ: &str = "base.workflow.reference.actions";
pub(crate) const EXECUTE: &str = "base.workflow.reference.execute";
const ACTIONS: [&str; 2] = ["reference.acknowledge", "reference.review.submit"];

pub(crate) fn reference_actions(mut available: AvailableActions) -> AvailableActions {
    available
        .actions
        .retain(|action| ACTIONS.contains(&action.key.as_str()));
    available
}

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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceRequest {
    action_key: String,
    idempotency_key: String,
    expected_subject_version: i64,
    process_run_id: Option<i64>,
    work_item_id: Option<i64>,
    expected_work_version: Option<i64>,
}

fn request(input: &Value) -> bilibi_database::Result<ActionRequest> {
    let wire: ReferenceRequest =
        serde_json::from_value(input["request"].clone()).map_err(|_| Error::Invalid)?;
    if !ACTIONS.contains(&wire.action_key.as_str()) {
        return Err(Error::Invalid);
    }
    let mut request = ActionRequest::new(
        wire.action_key,
        wire.idempotency_key,
        wire.expected_subject_version,
    );
    request.process_run_id = wire.process_run_id;
    request.work_item_id = wire.work_item_id;
    request.expected_work_version = wire.expected_work_version;
    Ok(request)
}
impl ReadHandler for Contract {
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn describes_write(&self) -> Option<&'static str> {
        Some(EXECUTE)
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
            let available = engine
                .available_actions_on(sql, scope, crate::web::SUBJECT, id(input)?)
                .await?;
            Ok(json!(reference_actions(available)).into())
        })
    }
}
impl WriteHandler for Contract {
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/workflow/reference/{id}",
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
            let engine = self.0.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let id = id(input)?;
            let request = request(input)?;
            let subject = crate::web::SUBJECT;
            let key = &request.idempotency_key;
            let intent = format!("{key}:{}", request.intent_hash(subject, id, scope.user()));
            let prior_intent = client.preview_value_reserved("workflow.reference.intent", &intent);
            if client.preview_value_reserved("workflow.reference.request", key) && !prior_intent {
                return Err(Error::Conflict.into());
            }
            let preview = engine
                .preview_action_on(sql, scope, subject, id, &request, prior_intent)
                .await?;
            if preview.get("replay").is_none() {
                if !client.reserve_preview_value(subject, &id.to_string()) {
                    return Err(Error::Conflict.into());
                }
                client.reserve_preview_value("workflow.reference.request", key);
                client.reserve_preview_value("workflow.reference.intent", &intent);
            }
            engine.reserve_subject_lock(client, subject, id)?;
            reserve_request_lock(client, scope, key);
            Ok(preview.into())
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
            let result = engine
                .execute_human_action_in(
                    tx,
                    scope,
                    crate::web::SUBJECT,
                    id(input)?,
                    request(input)?,
                    Some(crate::web::APPROVE),
                )
                .await?;
            Ok(json!(result).into())
        })
    }
}
fn read_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn write_schema() -> Value {
    json!({"type":"object","required":["id","request"],"properties":{"id":{"type":"integer","minimum":1},"request":{"type":"object","required":["action_key","idempotency_key","expected_subject_version"],"properties":{"action_key":{"type":"string","enum":ACTIONS},"idempotency_key":{"type":"string","maxLength":200},"expected_subject_version":{"type":"integer","minimum":0},"process_run_id":{"type":"integer","minimum":1,"nullable":true},"work_item_id":{"type":"integer","minimum":1,"nullable":true},"expected_work_version":{"type":"integer","minimum":1,"nullable":true}}}}})
}
const REFERENCE_CHANNELS: Channels = Channels::Only {
    channels: &[Channel::Web, Channel::Api, Channel::Mcp],
    reason: "The fixture serves interactive Workflow actions.",
};

static OPERATIONS: &[bilibi_agent_api::Operation] = &[
    bilibi_agent_api::Operation {
        key: READ,
        title: "Workflow reference actions",
        summary: "List available actions for a reference record.",
        keywords: &["workflow", "actions"],
        capability: crate::web::APPROVE,
        input: read_schema,
        output: || json!({"type":"object"}),
        handler: bilibi_agent_api::Handler::Read(&CONTRACT),
        channels: REFERENCE_CHANNELS,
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
        channels: REFERENCE_CHANNELS,
        step_up: &[],
    },
];
/// Route and operation declarations for the disposable reference owner.
pub struct ReferencePage;

impl ReferencePage {
    pub const DEFINITIONS: bilibi_agent_api::Definitions = bilibi_agent_api::Definitions {
        operations: OPERATIONS,
        guides: &[],
    };

    pub const ROUTE: bilibi_module_registry::contributions::Route =
        bilibi_module_registry::contributions::Route {
            company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
            method: bilibi_module_registry::contributions::Method::Get,
            path: "/workflow/reference/{id}",
            service: "base/workflow.pages",
            operation: "reference",
            access: bilibi_module_registry::contributions::Access::Capability(crate::web::APPROVE),
            framed: true,
        };

    pub const PAGE_WRITES: bilibi_module_registry::contributions::PageWrites =
        bilibi_module_registry::contributions::PageWrites {
            service: Self::ROUTE.service,
            contracts: &[("execute", EXECUTE)],
            pending: bilibi_module_registry::contributions::Pending::None,
        };
}
