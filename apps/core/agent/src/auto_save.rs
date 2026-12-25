//! Agent-only operations for the calling AI connection's permission, label, and handle.
use crate::{
    confirmations::{utc_rfc3339, valid_confirm_id},
    permission_from_code, AgentAccess, Connection, OAuthError, STEP_UP_PERMISSION,
};
use bilibi_agent_api::{
    invalid, json::Output, Channels, Definitions, Error as AgentError, Handler, Operation,
    OperationClient, OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_system_instance::Instance;
use bilibi_tenancy::{AgentPermission, Channel, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub const SET_PERMISSION: &str = "core.agent.permission.set";
pub const RENAME: &str = "core.agent.connection.rename";
pub const SET_HANDLE: &str = "core.agent.connection.set_handle";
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
            "permission_label": {"type": "string"},
            "requested_permission": {"type": "string"},
            "confirm_id": {"type": "string"},
            "confirm_url": {"type": "string"},
            "status_operation": {"type": "string"},
            "expires_at": {"type": "string"},
            "message": {"type": "string"}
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

fn set_handle_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "handle": {
                "type": "string",
                "description": "1 to 63 lowercase letters, digits, hyphens or underscores, starting with a letter or digit (a leading @ is stripped and uppercase letters are lowercased). Must be unique among your live connections."
            }
        },
        "required": ["handle"],
        "additionalProperties": false
    })
}

fn set_handle_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "properties": {
            "handle": {
                "type": "string",
                "description": "Normalized handle without the leading @."
            }
        }
    })
}

fn status_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm_id": {
                "type": "string",
                "description": "The 32-character confirm_id returned by core.agent.permission.set or step_up_required."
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
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/settings/ai-connections",
        ))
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
            Ok(Output::from(json!({
                "summary": if requested == connection.permission {
                    format!("Keep {} at {}", connection.agent_id, requested.label())
                } else {
                    format!("Set {} to {}", connection.agent_id, requested.label())
                },
                "connection": connection.agent_id,
                "permission": requested.code(),
                "permission_label": requested.label(),
                "permission_cap": cap.code(),
                "permission_cap_label": cap.label(),
                "requires_2fa": requested > connection.permission
                    && access
                        .step_up
                        .required(scope, STEP_UP_PERMISSION)
                        .await
                        .map_err(AgentError::Backend)?,
                "effects": [
                    "Raising the level returns a Bilibi link where the person confirms it; wait on core.agent.confirm.status.",
                    "Lowering the level takes effect immediately."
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
            if requested == connection.permission {
                return Ok(Output::from(json!({
                    "status": "unchanged",
                    "permission": requested.code(),
                    "permission_label": requested.label()
                })));
            }
            if requested < connection.permission {
                access
                    .set_permission_in(tx, &connection, requested)
                    .await
                    .map_err(AgentError::Backend)?;
                return Ok(Output::from(json!({
                    "status": "changed",
                    "permission": requested.code(),
                    "permission_label": requested.label()
                })));
            }
            let (created, cancelled) = access
                .create_permission_confirmation_in(tx, scope, scope, &connection, requested)
                .await
                .map_err(|error| match error {
                    OAuthError::InvalidRequest => invalid("level", "Choose a higher level."),
                    OAuthError::PermissionCapped(cap) => {
                        invalid("level", format!("Your role allows up to {}.", cap.label()))
                    }
                    OAuthError::Other(error) => AgentError::Backend(error),
                    _ => AgentError::Forbidden,
                })?;
            if !cancelled.is_empty() {
                tx.after_commit(move || {
                    access.notify_confirmations(cancelled);
                });
            }
            let instance = Instance::resolve(&access.settings, tx.sql()).await?;
            let confirm_url = format!(
                "{}/ai/confirm/{}",
                instance.origin.trim_end_matches('/'),
                created.id
            );
            Ok(Output::from(json!({
                "status": "confirmation_required",
                "permission": connection.permission.code(),
                "requested_permission": requested.code(),
                "confirm_id": created.id,
                "confirm_url": confirm_url,
                "status_operation": CONFIRM_STATUS,
                "expires_at": utc_rfc3339(created.expires_at),
                "message": format!(
                    "Ask the person to open {confirm_url} in Bilibi and confirm it there, then call read `{CONFIRM_STATUS}` with confirm_id and wait_seconds: 25."
                )
            })))
        })
    }
}

struct Rename;
impl WriteHandler for Rename {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/settings/ai-connections",
        ))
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
            let _ = access
                .rename_connection_in(tx, &connection, None, &label)
                .await
                .map_err(AgentError::Backend)?;
            Ok(Output::from(json!({"label": label})))
        })
    }
}

const INVALID_HANDLE_MESSAGE: &str =
    "Use 1 to 63 lowercase letters, digits, hyphens or underscores, starting with a letter or digit.";
const TAKEN_HANDLE_MESSAGE: &str = "Handle is already used by another live connection.";

fn normalized_handle_input(input: &Value) -> bilibi_agent_api::Result<String> {
    let raw = bilibi_agent_api::text_field(input, "handle");
    let handle = crate::chat::normalize_handle(&raw);
    if !crate::chat::valid_handle(&handle) {
        return Err(invalid("handle", INVALID_HANDLE_MESSAGE));
    }
    Ok(handle)
}

struct SetHandle;
impl WriteHandler for SetHandle {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/settings/ai-connections",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            crate::own_connection_access(scope).map_err(|_| AgentError::Forbidden)?;
            let sql = client.sql_client().await?;
            let connection = calling_connection(access, sql, scope, false).await?;
            let handle = normalized_handle_input(input)?;
            if access
                .handle_taken_on(
                    sql,
                    connection.id,
                    connection.tenant,
                    connection.user,
                    connection.identity,
                    &handle,
                )
                .await
                .map_err(AgentError::Backend)?
            {
                return Err(invalid("handle", TAKEN_HANDLE_MESSAGE));
            }
            Ok(Output::from(json!({
                "summary": format!("Set handle of {} to @{handle}", connection.agent_id),
                "handle": handle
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
            crate::own_connection_access(scope).map_err(|_| AgentError::Forbidden)?;
            let connection = calling_connection(access, tx.sql(), scope, true).await?;
            let handle = normalized_handle_input(input)?;
            let _ = access
                .rename_handle_in(tx, &connection, None, &handle)
                .await
                .map_err(|error| match error {
                    OAuthError::InvalidRequest => invalid("handle", INVALID_HANDLE_MESSAGE),
                    OAuthError::HandleTaken => invalid("handle", TAKEN_HANDLE_MESSAGE),
                    OAuthError::NotFound | OAuthError::InvalidGrant | OAuthError::AccessDenied => {
                        AgentError::Forbidden
                    }
                    OAuthError::Other(error) => AgentError::Backend(error),
                    _ => AgentError::Forbidden,
                })?;
            Ok(Output::from(json!({"handle": handle})))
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
            title: "Set AI Connect permission",
            summary: "Set Ask before saving, Save without asking, or Full access on this connection. Raising the level returns a Bilibi confirmation link for the person; lowering takes effect immediately. Actions that always need 2FA still ask for it.",
            keywords: &["permissions", "skip review", "extra 2fa", "trusted writes"],
            capability: SIGNED_IN,
            input: permission_input_schema,
            output: permission_output_schema,
            handler: Handler::SafeWrite(&SetPermission),
            channels: AGENT_ONLY,
            step_up: &[STEP_UP_PERMISSION],
        },
        Operation {
            key: RENAME,
            title: "Rename this AI Connect app",
            summary: "Change the app label shown for the calling connection (use core.agent.connection.set_handle for its @handle). This changes display text only and needs no 2FA code.",
            keywords: &["rename", "label", "connection", "app"],
            capability: SIGNED_IN,
            input: rename_input_schema,
            output: rename_output_schema,
            handler: Handler::SafeWrite(&Rename),
            channels: AGENT_ONLY,
            step_up: &[],
        },
        Operation {
            key: SET_HANDLE,
            title: "Set this AI Connect handle",
            summary: "Change the @handle shown for the calling connection and used to address it in AI Chat. This changes display text of the calling connection only and needs no 2FA code.",
            keywords: &["handle", "mention", "chat", "rename", "connection", "app"],
            capability: SIGNED_IN,
            input: set_handle_input_schema,
            output: set_handle_output_schema,
            handler: Handler::SafeWrite(&SetHandle),
            channels: AGENT_ONLY,
            step_up: &[],
        },
        Operation {
            key: CONFIRM_STATUS,
            title: "Check a browser confirmation",
            summary: "Wait up to 25 seconds for the person to confirm at a /ai/confirm/{id} link (from core.agent.permission.set or a step_up_required refusal). Call again while status is pending.",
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
