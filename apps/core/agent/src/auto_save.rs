//! Agent-only operations for the calling AI connection's permission and label.
use crate::{
    confirmations::valid_confirm_id, permission_from_code, AgentAccess, Connection, OAuthError,
};
use bilibi_agent_api::{
    invalid, json::Output, Channels, Definitions, Error as AgentError, Handler, Operation,
    OperationClient, OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_tenancy::{AgentPermission, Channel, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub const SET_PERMISSION: &str = "core.agent.permission.set";
pub const RENAME: &str = "core.agent.connection.rename";
pub const CONFIRM_STATUS: &str = "core.agent.confirm.status";

const AGENT_ONLY: Channels = Channels::Only {
    channels: &[Channel::Api, Channel::Mcp],
    reason: "Applies to the calling AI connection only.",
};

static ACCESS: OnceLock<Arc<AgentAccess>> = OnceLock::new();
pub(crate) fn bind(access: Arc<AgentAccess>) -> bilibi_module_registry::Result<()> {
    ACCESS
        .set(access)
        .map_err(|_| RegistryError::Service("duplicate agent auto-save operation binding".into()))
}
fn access() -> bilibi_agent_api::Result<&'static Arc<AgentAccess>> {
    ACCESS
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

fn permission_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "level": {
                "type": "string",
                "enum": ["review", "skip_review", "full"],
                "description": "Ask before saving, Save without asking, or Full access."
            }
        },
        "required": ["level"],
        "additionalProperties": false
    })
}

fn permission_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "properties": {
            "status": {"type": "string"},
            "permission": {"type": "string"},
            "permission_label": {"type": "string"}
        }
    })
}

fn rename_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"label": {"type": "string"}},
        "required": ["label"],
        "additionalProperties": false
    })
}

fn rename_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "properties": {
            "label": {"type": "string"}
        }
    })
}

fn status_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm_id": {
                "type": "string",
                "description": "The 32-character confirm_id returned with a step_up_required refusal."
            },
            "wait_seconds": {
                "type": "integer",
                "minimum": 0,
                "maximum": 25,
                "description": "Wait up to 25 seconds for the person to confirm in the browser before returning."
            }
        },
        "required": ["confirm_id"],
        "additionalProperties": false
    })
}

fn status_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm_id": {"type": "string"},
            "kind": {"type": "string"},
            "operation": {"type": "string"},
            "status": {"type": "string"},
            "permission": {"type": "string"},
            "permission_cap": {"type": "string"},
            "requested_permission": {"type": "string"},
            "step_up_window_opened": {"type": "boolean"}
        }
    })
}

fn requested_permission(input: &Value) -> bilibi_agent_api::Result<AgentPermission> {
    input
        .get("level")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("level", "Choose a permission level."))
        .and_then(|code| {
            permission_from_code(code)
                .map_err(|_| invalid("level", "Choose review, skip_review, or full."))
        })
}

async fn calling_connection(
    access: &AgentAccess,
    client: &impl tokio_postgres::GenericClient,
    scope: &Scope,
    lock: bool,
) -> bilibi_agent_api::Result<Connection> {
    let agent = scope.agent().ok_or(AgentError::ChannelNotAllowed)?;
    let connection = access
        .connection(client, agent.connection(), lock)
        .await
        .map_err(|error| match error {
            OAuthError::Other(error) => AgentError::Backend(error),
            _ => AgentError::Forbidden,
        })?;
    if !connection.live || connection.enabled_session.is_none() {
        return Err(AgentError::Forbidden);
    }
    Ok(connection)
}

struct SetPermission;
impl WriteHandler for SetPermission {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn reduces_agent_permission(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let sql = client.sql_client().await?;
            let connection = calling_connection(access, sql, scope, false).await?;
            let requested = requested_permission(input)?;
            let cap = crate::role_caps::effective_cap(sql, &access.settings, scope)
                .await
                .map_err(AgentError::Backend)?;
            if requested > cap {
                return Err(invalid(
                    "level",
                    format!("Your role allows up to {}.", cap.label()),
                ));
            }
            if requested > connection.permission {
                return Err(invalid(
                    "level",
                    "Only a person can raise a connection's permission. Open AI Connect in Bilibi.",
                ));
            }
            Ok(Output::from(json!({
                "summary": format!("Lower {} to {}", connection.agent_id, requested.label()),
                "connection": connection.agent_id,
                "permission": requested.code(),
                "permission_label": requested.label(),
                "permission_cap": cap.code(),
                "permission_cap_label": cap.label(),
                "effects": [
                    "Lowering the level takes effect immediately and needs no 2FA.",
                    "Only a person can raise the level in AI Connect.",
                    "Switching tenants returns the connection to Ask before saving."
                ]
            })))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let connection = calling_connection(access, tx.sql(), scope, true).await?;
            let requested = requested_permission(input)?;
            let cap = crate::role_caps::effective_cap(tx.sql(), &access.settings, scope)
                .await
                .map_err(AgentError::Backend)?;
            if requested > cap {
                return Err(invalid(
                    "level",
                    format!("Your role allows up to {}.", cap.label()),
                ));
            }
            if requested > connection.permission {
                return Err(invalid(
                    "level",
                    "Only a person can raise a connection's permission. Open AI Connect in Bilibi.",
                ));
            }
            access
                .set_permission_in(tx, &connection, requested)
                .await
                .map_err(AgentError::Backend)?;
            Ok(Output::from(json!({
                "status": "changed",
                "permission": requested.code(),
                "permission_label": requested.label()
            })))
        })
    }
}

struct Rename;
impl WriteHandler for Rename {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let sql = client.sql_client().await?;
            let connection = calling_connection(access, sql, scope, false).await?;
            let label = bilibi_agent_api::text_field(input, "label");
            if !crate::valid_label(&label) {
                return Err(invalid("label", "Use 1 to 255 printable characters."));
            }
            Ok(Output::from(
                json!({"summary": format!("Rename {} to {label}", connection.agent_id), "label": label}),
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
            let access = access()?;
            let connection = calling_connection(access, tx.sql(), scope, true).await?;
            let label = bilibi_agent_api::text_field(input, "label");
            if !crate::valid_label(&label) {
                return Err(invalid("label", "Use 1 to 255 printable characters."));
            }
            access
                .rename_connection_in(tx, &connection, &label)
                .await
                .map_err(AgentError::Backend)?;
            Ok(Output::from(json!({"label": label})))
        })
    }
}

struct ConfirmStatus;
impl ReadHandler for ConfirmStatus {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn on_unit(&self) -> bool {
        true
    }

    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let confirm_id = input
                .get("confirm_id")
                .and_then(Value::as_str)
                .filter(|id| valid_confirm_id(id))
                .ok_or_else(|| invalid("confirm_id", "Must be a 32-character hex confirm_id."))?;
            let wait_seconds = input
                .get("wait_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(25);
            let answer = access
                .confirmation_status(db, scope, confirm_id, wait_seconds)
                .await
                .map_err(|error| match error {
                    OAuthError::NotFound => AgentError::NotFound,
                    OAuthError::AccessDenied => AgentError::Forbidden,
                    OAuthError::Other(error) => AgentError::Backend(error),
                    _ => AgentError::Forbidden,
                })?;
            Ok(Output::from(answer))
        })
    }
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/agent.permissions", Provenance { module: "core/agent", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation {
            key: SET_PERMISSION,
            title: "Lower AI Connect permission",
            summary: "Lower this connection to Ask before saving or Save without asking. A person must raise its permission in AI Connect. Actions that always need 2FA still ask for it.",
            keywords: &["permissions", "skip review", "extra 2fa", "trusted writes"],
            capability: SIGNED_IN,
            input: permission_input_schema,
            output: permission_output_schema,
            handler: Handler::SafeWrite(&SetPermission),
            channels: AGENT_ONLY,
            step_up: &[],
        },
        Operation {
            key: RENAME,
            title: "Rename this AI Connect app",
            summary: "Change the label shown for the calling connection. This changes display text only and needs no 2FA code.",
            keywords: &["rename", "label", "connection", "app"],
            capability: SIGNED_IN,
            input: rename_input_schema,
            output: rename_output_schema,
            handler: Handler::SafeWrite(&Rename),
            channels: AGENT_ONLY,
            step_up: &[],
        },
        Operation {
            key: CONFIRM_STATUS,
            title: "Check a browser 2FA confirmation",
            summary: "Wait up to 25 seconds for the person to enter their 2FA code at a /ai/confirm/{id} link from a step_up_required refusal. Call again while status is pending.",
            keywords: &["confirm", "2fa", "step up", "permissions", "status", "wait"],
            capability: SIGNED_IN,
            input: status_input_schema,
            output: status_output_schema,
            handler: Handler::Read(&ConfirmStatus),
            channels: AGENT_ONLY,
            step_up: &[],
        },
    ],
    guides: &[],
}) }
