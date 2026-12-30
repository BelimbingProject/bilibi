//! Reviewed operations shared by the Audit pages and agent connections.
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::Queue;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

const MODULE: &str = "base/audit_views";
pub(crate) const RETAIN: &str = "base.audit_views.action.retention";
pub(crate) const VERIFY: &str = "base.audit_views.integrity.verify";
pub(crate) const SERVICE: &str = "base/audit_views.operations";
static QUEUE: OnceLock<Arc<Queue>> = OnceLock::new();
pub(crate) struct Operations;
impl Operations {
    pub(crate) fn install(queue: Arc<Queue>) -> bilibi_module_registry::Result<Arc<Self>> {
        QUEUE.set(queue).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate audit operation binding".into(),
            )
        })?;
        Ok(Arc::new(Self))
    }
}
fn id(input: &Value) -> Result<i64> {
    input["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)
}
fn retained(input: &Value) -> Result<bool> {
    input["retained"].as_bool().ok_or(Error::Invalid)
}
/// Plan-local reservations: one retention change per action, one verification start.
const RETAIN_RESERVED: &str = "base/audit_views.retention";
const VERIFY_RESERVED: &str = "base/audit_views.verification";
struct Retain;
impl WriteHandler for Retain {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_single_owner_plan(&self) -> bool {
        true
    }
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/audit/actions"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, crate::LIST).await?;
            bilibi_authz::authorize_proof(client, scope, crate::MANAGE).await?;
            let id = id(input)?;
            let desired = retained(input)?;
            if !client.reserve_preview_value(RETAIN_RESERVED, &id.to_string()) {
                return Err(bilibi_agent_api::invalid(
                    "id",
                    "An earlier operation in this plan changes this action's retention.",
                ));
            }
            let row = client.query_opt("SELECT a.event, COALESCE(m.is_retained,a.is_retained) FROM base_audit_actions a LEFT JOIN base_audit_action_metadata m ON m.partition_month=a.partition_month AND m.action_id=a.id WHERE a.tenant_id=$1 AND a.id=$2", &[&scope.tenant(), &id]).await?.ok_or(Error::NotFound)?;
            let current: bool = row.get(1);
            if current == desired {
                return Err(Error::Conflict.into());
            }
            let event: String = row.get(0);
            // A plan takes its actions in ID order, so two plans changing the
            // same actions never hold one each while waiting for the other.
            client.reserve_plan_row(MODULE, id, |tx, scope, id| {
                Box::pin(async move { Ok(bilibi_audit::lock_action(tx, scope, id).await?) })
            });
            Ok(json!({
                "summary": format!("{} audit action {} ({})", if desired { "Retain" } else { "Release" }, id, event),
                "id": id,
                "action": format!("#{id} ({event})"),
                "changes": [{"field": "retained", "from": current, "to": desired}]
            })
            .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, crate::LIST).await?;
            bilibi_authz::authorize_key(tx.sql(), scope, crate::MANAGE).await?;
            let id = id(input)?;
            let desired = retained(input)?;
            let (before, after) = bilibi_audit::toggle_retained(tx.sql(), scope, id)
                .await?
                .ok_or(Error::NotFound)?;
            if after != desired {
                return Err(Error::Conflict.into());
            }
            tx.record(Change {
                kind: "audit_action_retention".into(),
                id,
                old: json!({"is_retained":before}),
                new: json!({"is_retained":after}),
            })
            .await?;
            Ok(json!({"id":id,"retained":after}).into())
        })
    }
}
struct Verify;
impl WriteHandler for Verify {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_single_owner_plan(&self) -> bool {
        true
    }
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::integrity::PATH))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, crate::LIST).await?;
            bilibi_tenancy::prove_operator(client, scope).await?;
            if scope.impersonator().is_some() {
                return Err(Error::Forbidden.into());
            }
            if !client.reserve_preview_value(VERIFY_RESERVED, "start") {
                return Err(bilibi_agent_api::invalid(
                    "operations",
                    "An earlier operation in this plan already starts a verification.",
                ));
            }
            if bilibi_audit::verification_running(client).await? {
                return Err(Error::Conflict.into());
            }
            Ok(json!({
                "summary": "Start a background verification of the audit history across all workspaces.",
                "scope": "All workspaces"
            })
            .into())
        })
    }
    /// Taken before any action a plan retains, so a plan never holds an
    /// action while waiting for another plan's verification start.
    fn lock_before_plan<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a, ()> {
        Box::pin(async move { Ok(bilibi_audit::hold_verification_start(tx).await?) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_operator(tx.sql(), scope, crate::LIST).await?;
            let id = bilibi_audit::request_verification(tx, scope).await?;
            QUEUE
                .get()
                .ok_or(Error::Internal)?
                .enqueue_for(tx, scope, crate::VERIFY_WORKER, json!({"verification":id}))
                .await?;
            Ok(json!({"id":id}).into())
        })
    }
}
fn retention_input() -> Value {
    json!({"type":"object","required":["id","retained"],"properties":{"id":{"type":"integer","minimum":1},"retained":{"type":"boolean"}}})
}
fn empty() -> Value {
    json!({"type":"object","properties":{}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS, SERVICE, Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: RETAIN, title:"Change audit action retention", summary:"Retain or release an action in this workspace.", keywords:&["audit","retention"], capability:crate::MANAGE, input:retention_input, output, handler:Handler::SafeWrite(&Retain), channels:Channels::Every, step_up:&[] },
        Operation { key: VERIFY, title:"Verify audit history", summary:"Start a background verification across all workspaces.", keywords:&["audit","integrity","verify"], capability:crate::LIST, input:empty, output, handler:Handler::SafeWrite(&Verify), channels:Channels::Every, step_up:&[] },
        crate::history::RECORD_HISTORY,
    ], guides:&[],
}) }
