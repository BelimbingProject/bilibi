//! Shared AI Connect and browser page-write operations for listing, switching
//! off, and revoking a person's own AI connections.
use crate::{
    change,
    confirmations::{self, utc_rfc3339},
    own_connection_access, revoke_rows, AgentAccess, ConnectionSummary, ConnectionWriteOutcome,
    OAuthError, Revoked,
};
use bilibi_agent_api::{
    invalid,
    json::Output,
    page::{Call, PageContracts},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{
    contributions::{PageWrites, Pending, PAGE_WRITES},
    Contribution, Provenance, RegistryError,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

const ID: &str = "core/agent";
const PAGES_SERVICE: &str = "core/agent.pages";
const SWITCH_OFF_EVENT: &str = "switch_off";
const CONFIRM_REVOKE_EVENT: &str = "confirm_revoke";

pub const LIST_CONNECTIONS: &str = "core.agent.connection.list";
pub const SWITCH_OFF_CONNECTION: &str = "core.agent.connection.switch_off";
pub const REVOKE_CONNECTION: &str = "core.agent.connection.revoke";

struct Ready {
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
}

static READY: OnceLock<Ready> = OnceLock::new();

pub(crate) fn bind(
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
) -> bilibi_module_registry::Result<()> {
    READY
        .set(Ready { access, contracts })
        .map_err(|_| RegistryError::Service("duplicate agent connection operation binding".into()))
}

fn ready() -> bilibi_agent_api::Result<&'static Ready> {
    READY
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

pub(crate) fn access() -> bilibi_agent_api::Result<&'static AgentAccess> {
    Ok(ready()?.access.as_ref())
}

pub(crate) async fn save_request(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    event: &'static str,
    contract: &'static str,
    input: Value,
) -> Result<()> {
    ready()
        .map_err(map_page_error)?
        .contracts
        .submit(
            db,
            &Call {
                scope,
                credential,
                service: PAGES_SERVICE,
                event,
                contract,
            },
            input,
        )
        .await
        .map(|_| ())
        .map_err(map_page_error)
}

fn map_oauth_error(error: OAuthError) -> AgentError {
    match error {
        OAuthError::NotFound => AgentError::NotFound,
        OAuthError::AccessDenied => AgentError::Forbidden,
        OAuthError::InvalidRequest => invalid("id", "Invalid connection request."),
        OAuthError::Other(error) => AgentError::Backend(error),
        _ => AgentError::Forbidden,
    }
}

fn map_page_error(error: AgentError) -> Error {
    match error {
        AgentError::NotFound => Error::NotFound,
        AgentError::Forbidden | AgentError::ChannelNotAllowed => Error::Forbidden,
        AgentError::InvalidInput(_) => Error::Invalid,
        AgentError::Backend(error) => error,
        _ => Error::Invalid,
    }
}

async fn submit_page_event(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    event: &'static str,
    contract: &'static str,
    id: i64,
) -> Result<()> {
    let ready = ready().map_err(map_page_error)?;
    ready
        .contracts
        .submit(
            db,
            &Call {
                scope,
                credential,
                service: PAGES_SERVICE,
                event,
                contract,
            },
            json!({ "id": id }),
        )
        .await
        .map(|_| ())
        .map_err(map_page_error)
}

pub(crate) async fn switch_off_from_page(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    id: i64,
) -> Result<()> {
    submit_page_event(
        db,
        scope,
        credential,
        SWITCH_OFF_EVENT,
        SWITCH_OFF_CONNECTION,
        id,
    )
    .await
}

pub(crate) async fn revoke_from_page(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    id: i64,
) -> Result<()> {
    submit_page_event(
        db,
        scope,
        credential,
        CONFIRM_REVOKE_EVENT,
        REVOKE_CONNECTION,
        id,
    )
    .await
}

fn parse_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id >= 1)
        .ok_or_else(|| invalid("id", "Must be a positive connection id."))
}

fn reject_self_target(
    scope: &Scope,
    id: i64,
    message: &'static str,
) -> bilibi_agent_api::Result<()> {
    if scope.agent().is_some_and(|agent| agent.connection() == id) {
        return Err(invalid("id", message));
    }
    Ok(())
}

fn status_code(summary: &ConnectionSummary) -> &'static str {
    if summary.revoked_at.is_some() {
        "revoked"
    } else if summary.enabled {
        "on"
    } else {
        "off"
    }
}

fn observed_entries(map: &BTreeMap<String, String>) -> Vec<Value> {
    map.iter()
        .map(|(value, first_seen_at)| {
            json!({
                "value": value,
                "first_seen_at": first_seen_at,
            })
        })
        .collect()
}

fn summary_json(
    scope: &Scope,
    summary: &ConnectionSummary,
    last_use: &HashMap<String, SystemTime>,
) -> Value {
    let current = scope
        .agent()
        .is_some_and(|agent| agent.connection() == summary.id);
    let last_used_at = last_use
        .get(&summary.id.to_string())
        .copied()
        .map(utc_rfc3339);
    json!({
        "id": summary.id,
        "agent_id": summary.agent_id,
        "label": summary.label,
        "handle": summary.handle,
        "status": status_code(summary),
        "live": summary.revoked_at.is_none(),
        "enabled": summary.enabled,
        "current": current,
        "permission": summary.permission.code(),
        "permission_label": summary.permission.label(),
        "stored_permission": summary.stored_permission.code(),
        "permission_cap": summary.permission_cap.code(),
        "permission_cap_label": summary.permission_cap.label(),
        "approved_client": summary.approved_client,
        "created_at": utc_rfc3339(summary.created_at),
        "last_used_at": last_used_at,
        "revoked_at": summary.revoked_at.map(utc_rfc3339),
        "end_reason": summary.end_reason,
        "working_in": summary.working_in,
        "working_available": summary.working_available,
        "chat_push_configured": summary.chat_push_configured,
        "chat_push_url": summary.chat_push_url,
        "chat_app_url": summary.chat_app_url,
        "seen_agent_ids": observed_entries(&summary.seen_agent_ids),
        "self_reported_agents": observed_entries(&summary.self_reported_agents),
        "observed_clients": observed_entries(&summary.observed_clients),
    })
}

struct ListConnections;

impl ReadHandler for ListConnections {
    fn owner(&self) -> &'static str {
        ID
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            crate::own_connection_access(scope).map_err(map_oauth_error)?;
            let include_revoked = match input.get("include_revoked") {
                None => true,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| invalid("include_revoked", "Must be true or false."))?,
            };
            let sql = client.sql_client().await?;
            let rows = access
                .list_connections_on(sql, scope)
                .await
                .map_err(map_oauth_error)?;
            let last_use = access
                .integration
                .own_agent_last_use(sql, scope)
                .await
                .map_err(AgentError::Backend)?;
            let entries = rows
                .iter()
                .filter(|row| include_revoked || row.revoked_at.is_none())
                .map(|row| summary_json(scope, row, &last_use))
                .collect::<Vec<_>>();
            Ok(Output::from(json!({ "entries": entries })))
        })
    }
}

struct SwitchOffConnection;

impl WriteHandler for SwitchOffConnection {
    fn owner(&self) -> &'static str {
        ID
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
            let access = &ready()?.access;
            crate::own_connection_access(scope).map_err(map_oauth_error)?;
            let id = parse_id(input)?;
            reject_self_target(
                scope,
                id,
                "Cannot switch off the current AI connection from itself. Switch it off in AI Connect.",
            )?;
            let sql = client.sql_client().await?;
            let summary = access
                .live_connection_summary_on(sql, scope, id)
                .await
                .map_err(map_oauth_error)?;
            Ok(Output::from(json!({
                "id": summary.id,
                "agent_id": summary.agent_id,
                "label": summary.label,
                "enabled": summary.enabled,
                "permission": summary.permission.code(),
                "permission_label": summary.permission.label(),
                "approved_client": summary.approved_client,
                "consequence": format!(
                    "AI connection “{}” will be switched off and any pending confirmations or reviews on its current session will be cancelled. Its stored permission stays unchanged until you switch it back on in AI Connect.",
                    summary.label
                ),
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
            let access = &ready()?.access;
            crate::own_connection_access(scope).map_err(map_oauth_error)?;
            let id = parse_id(input)?;
            reject_self_target(
                scope,
                id,
                "Cannot switch off the current AI connection from itself. Switch it off in AI Connect.",
            )?;
            let result = access
                .switch_off_in_tx(tx, scope, id)
                .await
                .map_err(map_oauth_error)?;
            Ok(Output::from(json!({
                "id": result.id,
                "agent_id": result.agent_id,
                "label": result.label,
                "enabled": false,
                "status": "off",
            })))
        })
    }
}

struct RevokeConnection;

impl WriteHandler for RevokeConnection {
    fn owner(&self) -> &'static str {
        ID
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
            let access = &ready()?.access;
            crate::own_connection_access(scope).map_err(map_oauth_error)?;
            let id = parse_id(input)?;
            reject_self_target(
                scope,
                id,
                "Cannot revoke the current AI connection from itself. Revoke it in AI Connect.",
            )?;
            let sql = client.sql_client().await?;
            let summary = access
                .live_connection_summary_on(sql, scope, id)
                .await
                .map_err(map_oauth_error)?;
            Ok(Output::from(json!({
                "id": summary.id,
                "agent_id": summary.agent_id,
                "label": summary.label,
                "enabled": summary.enabled,
                "permission": summary.permission.code(),
                "permission_label": summary.permission.label(),
                "approved_client": summary.approved_client,
                "consequence": format!(
                    "AI connection “{}” will be permanently revoked, all of its access and refresh tokens will be deleted, and any pending confirmations or reviews will be cancelled.",
                    summary.label
                ),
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
            let access = &ready()?.access;
            crate::own_connection_access(scope).map_err(map_oauth_error)?;
            let id = parse_id(input)?;
            reject_self_target(
                scope,
                id,
                "Cannot revoke the current AI connection from itself. Revoke it in AI Connect.",
            )?;
            let result = access
                .revoke_in_tx(tx, scope, id)
                .await
                .map_err(map_oauth_error)?;
            Ok(Output::from(json!({
                "id": result.id,
                "agent_id": result.agent_id,
                "label": result.label,
                "revoked": true,
                "status": "revoked",
                "end_reason": "turned_off",
            })))
        })
    }
}

fn observed_array_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["value", "first_seen_at"],
            "properties": {
                "value": { "type": "string" },
                "first_seen_at": { "type": "string" }
            }
        }
    })
}

fn list_input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "include_revoked": {
                "type": "boolean",
                "description": "Include ended (revoked) connections alongside live ones (default true)."
            }
        }
    })
}

fn list_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["entries"],
        "properties": {
            "entries": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": [
                        "id",
                        "agent_id",
                        "label",
                        "handle",
                        "status",
                        "live",
                        "enabled",
                        "current",
                        "permission",
                        "permission_label",
                        "stored_permission",
                        "permission_cap",
                        "permission_cap_label",
                        "approved_client",
                        "created_at",
                        "last_used_at",
                        "revoked_at",
                        "end_reason",
                        "working_in",
                        "working_available",
                        "chat_push_configured",
                        "chat_push_url",
                        "chat_app_url",
                        "seen_agent_ids",
                        "self_reported_agents",
                        "observed_clients"
                    ],
                    "properties": {
                        "id": { "type": "integer" },
                        "agent_id": { "type": "string" },
                        "label": { "type": "string" },
                        "handle": { "type": "string" },
                        "status": { "type": "string", "enum": ["on", "off", "revoked"] },
                        "live": { "type": "boolean" },
                        "enabled": { "type": "boolean" },
                        "current": { "type": "boolean" },
                        "permission": { "type": "string", "enum": ["review", "skip_review", "full"] },
                        "permission_label": { "type": "string" },
                        "stored_permission": { "type": "string", "enum": ["review", "skip_review", "full"] },
                        "permission_cap": { "type": "string", "enum": ["review", "skip_review", "full"] },
                        "permission_cap_label": { "type": "string" },
                        "approved_client": { "type": "string" },
                        "created_at": { "type": "string" },
                        "last_used_at": { "type": ["string", "null"] },
                        "revoked_at": { "type": ["string", "null"] },
                        "end_reason": { "type": ["string", "null"] },
                        "working_in": { "type": ["string", "null"] },
                        "working_available": { "type": "boolean" },
                        "chat_push_configured": { "type": "boolean" },
                        "chat_push_url": { "type": ["string", "null"] },
                        "chat_app_url": { "type": ["string", "null"] },
                        "seen_agent_ids": observed_array_schema(),
                        "self_reported_agents": observed_array_schema(),
                        "observed_clients": observed_array_schema()
                    }
                }
            }
        }
    })
}

fn connection_id_input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id"],
        "properties": {
            "id": {
                "type": "integer",
                "minimum": 1,
                "description": "Numeric AI connection identifier returned by core.agent.connection.list."
            }
        }
    })
}

fn switch_off_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "agent_id", "label", "enabled", "status"],
        "properties": {
            "id": { "type": "integer" },
            "agent_id": { "type": "string" },
            "label": { "type": "string" },
            "enabled": { "type": "boolean" },
            "status": { "type": "string" }
        }
    })
}

fn revoke_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "agent_id", "label", "revoked", "status", "end_reason"],
        "properties": {
            "id": { "type": "integer" },
            "agent_id": { "type": "string" },
            "label": { "type": "string" },
            "revoked": { "type": "boolean" },
            "status": { "type": "string" },
            "end_reason": { "type": "string" }
        }
    })
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.connections",
        Provenance { module: ID, source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation {
                    key: LIST_CONNECTIONS,
                    title: "List AI connections",
                    summary: "List your own AI connections across your portable sign-in (or in this tenant for company sign-in sessions), including handle, on/off or revoked status, permission level, approval browser, last use, and observed client identities.",
                    keywords: &["ai", "connection", "connections", "handle", "mcp", "oauth", "switch", "revoke"],
                    capability: SIGNED_IN,
                    input: list_input_schema,
                    output: list_output_schema,
                    handler: Handler::Read(&ListConnections),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: SWITCH_OFF_CONNECTION,
                    title: "Switch off an AI connection",
                    summary: "Turn off one of your other live AI connections, cancelling pending confirmations and reviews on its current session while keeping its stored permission. The calling AI connection cannot switch itself off.",
                    keywords: &["ai", "connection", "switch off", "pause", "disable", "mcp"],
                    capability: SIGNED_IN,
                    input: connection_id_input_schema,
                    output: switch_off_output_schema,
                    handler: Handler::SafeWrite(&SwitchOffConnection),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: REVOKE_CONNECTION,
                    title: "Revoke an AI connection",
                    summary: "Permanently revoke one of your other live AI connections, deleting all access and refresh tokens and cancelling pending confirmations and reviews. The calling AI connection cannot revoke itself.",
                    keywords: &["ai", "connection", "revoke", "disconnect", "remove", "mcp"],
                    capability: SIGNED_IN,
                    input: connection_id_input_schema,
                    output: revoke_output_schema,
                    handler: Handler::SafeWrite(&RevokeConnection),
                    channels: Channels::Every,
                    step_up: &[],
                },
            ],
            guides: &[],
        },
    )
}

inventory::submit! {
    Contribution::new(
        PAGE_WRITES,
        PAGES_SERVICE,
        Provenance { module: ID, source: file!(), line: line!() },
        &PageWrites {
            service: PAGES_SERVICE,
            contracts: &[
                (CONFIRM_REVOKE_EVENT, REVOKE_CONNECTION),
                ("save_request", crate::standing::CREATE),
                ("pause_request", crate::standing::UPDATE),
                ("update_schedule", crate::standing::UPDATE),
                ("delete_request", crate::standing::DELETE),
                ("undo_delete", crate::standing::RESTORE),
                (SWITCH_OFF_EVENT, SWITCH_OFF_CONNECTION),
                (
                    crate::chat_push_ops::SAVE_CHAT_PUSH_EVENT,
                    crate::chat_push_ops::SET_CHAT_PUSH,
                ),
                (crate::role_caps::CONFIRM_ROLE_CAP_EVENT, crate::SET_ROLE_CAP),
                (
                    crate::tenant_switch::CONFIRM_TENANT_OFF_EVENT,
                    crate::SWITCH_OFF_TENANT_AI,
                ),
            ],
            pending: Pending::HumanOnly {
                events: &[
                    "lookup",
                    "approve",
                    "deny",
                    "switch_on",
                    "app-frame",
                    "confirm",
                    "cancel",
                    "permission",
                    "cancel_permission",
                    "confirm_permission",
                    "chat_push",
                    "cancel_chat_push",
                    "rename_connection_label",
                    "rename_connection_handle",
                    "start_conversation",
                    "send_chat_message",
                    "role_cap",
                    "cancel_role_cap",
                    "tenant_ai_off",
                    "cancel_tenant_ai_off",
                    "tenant_ai_on",
                ],
                reason: "Approving or switching connections, turning tenant AI on, 2FA, reviewed writes, editing another connection's label or handle, and AI chat (ADR 40) are human-only.",
            },
        },
    )
}

struct EndReview {
    id: i64,
    recipients: Vec<(i64, i64)>,
    previous: Option<String>,
    cancelled: Vec<String>,
    at: SystemTime,
    task_name: &'static str,
    reason: &'static str,
}

impl AgentAccess {
    pub(crate) async fn switch_off_in_tx(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> std::result::Result<ConnectionWriteOutcome, OAuthError> {
        own_connection_access(scope)?;
        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let (owner_t, owner_u, owner_id) =
            (owner.tenant(), owner.user(), owner.portable_identity());
        let outcome = tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_opt(
                "WITH previous AS (SELECT tenant_id,user_id,identity_id,enabled_session_id,permission_level,agent_id,COALESCE(display_label,agent_id) AS label FROM core_agent_connections WHERE id=$1 AND (($4::bigint IS NOT NULL AND identity_id=$4) OR (identity_id IS NULL AND tenant_id=$2 AND user_id=$3)) AND revoked_at IS NULL FOR UPDATE), updated AS (UPDATE core_agent_connections AS connection SET enabled_session_id=NULL,updated_at=now() FROM previous WHERE connection.id=$1 RETURNING previous.tenant_id,previous.user_id,previous.identity_id,previous.enabled_session_id AS previous_session_id,previous.permission_level AS old_permission,connection.permission_level AS new_permission,previous.agent_id,previous.label) SELECT tenant_id,user_id,identity_id,previous_session_id,old_permission,new_permission,agent_id,label FROM updated",
                &[&id, &owner_t, &owner_u, &owner_id],
            ).await?.ok_or(Error::NotFound)?;
            let (conn_t, conn_u, conn_id, previous, old_permission, new_permission, agent_id, label): (i64, i64, Option<i64>, Option<String>, String, String, String, String) =
                (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6), row.get(7));
            let cancelled = confirmations::cancel_pending_in(sql, &[id]).await?;
            let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
                sql,
                &[id],
                None,
                crate::chat::REASON_SWITCHED_OFF,
            )
            .await?;
            let mut changes = vec![change("agent_connection", id, json!({"enabled":previous.is_some(),"permission":old_permission}), json!({"enabled":false,"session_bound":false,"permission":new_permission}))];
            changes.extend(chat_changes);
            Ok(((conn_t, conn_u, conn_id, previous.clone(), cancelled, agent_id, label), changes))
        })).await;
        let (conn_t, conn_u, conn_id, previous, cancelled, agent_id, label) = match outcome {
            Ok(v) => v,
            Err(Error::NotFound) => return Err(OAuthError::NotFound),
            Err(e) => return Err(e.into()),
        };
        let recipients = self
            .connection_owner_recipients(tx.sql(), conn_t, conn_u, conn_id)
            .await?;
        let at: SystemTime = tx
            .sql()
            .query_one("SELECT clock_timestamp()", &[])
            .await?
            .get(0);
        self.notify_connection_end(
            tx,
            EndReview {
                id,
                recipients,
                previous,
                cancelled,
                at,
                task_name: "ending the switched-off connection's reviews",
                reason: "The AI connection switch changed.",
            },
        );
        Ok(ConnectionWriteOutcome {
            id,
            agent_id,
            label,
        })
    }

    pub(crate) async fn revoke_in_tx(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> std::result::Result<ConnectionWriteOutcome, OAuthError> {
        own_connection_access(scope)?;
        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let (owner_t, owner_u, owner_id) =
            (owner.tenant(), owner.user(), owner.portable_identity());
        let outcome = tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_opt(
                "SELECT tenant_id,user_id,identity_id,agent_id,COALESCE(display_label,agent_id),enabled_session_id FROM core_agent_connections WHERE id=$1 AND (($4::bigint IS NOT NULL AND identity_id=$4) OR (identity_id IS NULL AND tenant_id=$2 AND user_id=$3)) AND revoked_at IS NULL FOR UPDATE",
                &[&id, &owner_t, &owner_u, &owner_id],
            ).await?.ok_or(Error::NotFound)?;
            let (conn_t, conn_u, conn_id, agent_id, label, previous): (i64, i64, Option<i64>, String, String, Option<String>) =
                (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5));
            let (changes, cancelled) =
                revoke_rows(sql, conn_t, conn_u, Revoked::One(id), "turned_off").await?;
            if changes.is_empty() { return Err(Error::NotFound); }
            Ok(((conn_t, conn_u, conn_id, agent_id, label, previous, cancelled), changes))
        })).await;
        let (conn_t, conn_u, conn_id, agent_id, label, previous, cancelled) = match outcome {
            Ok(v) => v,
            Err(Error::NotFound) => return Err(OAuthError::NotFound),
            Err(e) => return Err(e.into()),
        };
        let recipients = self
            .connection_owner_recipients(tx.sql(), conn_t, conn_u, conn_id)
            .await?;
        let at: SystemTime = tx
            .sql()
            .query_one("SELECT clock_timestamp()", &[])
            .await?
            .get(0);
        self.notify_connection_end(
            tx,
            EndReview {
                id,
                recipients,
                previous,
                cancelled,
                at,
                task_name: "ending the revoked connection's reviews",
                reason: "The AI connection was revoked.",
            },
        );
        Ok(ConnectionWriteOutcome {
            id,
            agent_id,
            label,
        })
    }

    fn notify_connection_end(&self, tx: &mut MutationTransaction<'_>, end: EndReview) {
        let (confirmations, connections, reviews, background) = (
            self.confirmations.clone(),
            self.connections.clone(),
            self.reviews.clone(),
            self.background.clone(),
        );
        tx.after_commit(move || {
            for cid in end.cancelled {
                let _ = confirmations.send(cid);
            }
            for (tenant, user) in end.recipients {
                let _ = connections.send(bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                });
            }
            if let Some(session) = end.previous {
                background.spawn(end.task_name, move |db| async move {
                    let _ = reviews
                        .cancel_connection_session(&db, end.id, &session, Some(end.at), end.reason)
                        .await;
                });
            }
        });
    }
}
