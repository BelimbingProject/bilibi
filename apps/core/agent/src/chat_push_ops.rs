//! Shared write operation `core.agent.connection.set_chat_push` for setting,
//! rotating, or clearing an AI connection's signed chat push address and
//! optional app link (available to browser, API, and MCP callers). Where
//! chat messages are sent, and where the Open button leads, are the person's
//! to choose: an AI connection may clear either, keep what is stored and
//! rotate its secret, and is sent to AI Connect for a new address or link.
use crate::chat_push::{
    sanitize_push_url_display, validate_app_url, validate_push_url, SetChatPushInput,
};
use crate::{AgentAccess, ConnectionSummary, OAuthError};
use bilibi_agent_api::{
    invalid,
    json::Output,
    page::{Call, PageContracts},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_system_instance::Instance;
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::GenericClient;

const ID: &str = "core/agent";
const PAGES_SERVICE: &str = "core/agent.pages";

pub const SET_CHAT_PUSH: &str = "core.agent.connection.set_chat_push";
pub(crate) const SAVE_CHAT_PUSH_EVENT: &str = "save_chat_push";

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
        .map_err(|_| RegistryError::Service("duplicate chat push operation binding".into()))
}

fn ready() -> bilibi_agent_api::Result<&'static Ready> {
    READY
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

fn map_oauth_error(error: OAuthError) -> AgentError {
    match error {
        OAuthError::NotFound => AgentError::NotFound,
        OAuthError::AccessDenied => AgentError::Forbidden,
        OAuthError::InvalidRequest => invalid(
            "push_url",
            "Push delivery requires BILIBI_SETTINGS_KEY to be configured on this server.",
        ),
        OAuthError::Other(error) => AgentError::Backend(error),
        _ => AgentError::Forbidden,
    }
}

/// Submits `core.agent.connection.set_chat_push` through `PageContracts` from
/// `/settings/ai-connections` and returns the commit result envelope.
pub(crate) async fn set_chat_push_from_page(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    input: Value,
) -> bilibi_agent_api::Result<Value> {
    let ready = ready()?;
    ready
        .contracts
        .submit(
            db,
            &Call {
                scope,
                credential,
                service: PAGES_SERVICE,
                event: SAVE_CHAT_PUSH_EVENT,
                contract: SET_CHAT_PUSH,
            },
            input,
        )
        .await
}

fn parse_target_id(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<i64> {
    if let Some(agent) = scope.agent() {
        return match input.get("id") {
            Some(Value::Null) | None => Ok(agent.connection()),
            Some(value) => {
                let id = value
                    .as_i64()
                    .filter(|id| *id >= 1)
                    .ok_or_else(|| invalid("id", "Must be a positive connection id."))?;
                if id != agent.connection() {
                    return Err(AgentError::Forbidden);
                }
                Ok(id)
            }
        };
    }
    match input.get("id") {
        Some(value) => value
            .as_i64()
            .filter(|id| *id >= 1)
            .ok_or_else(|| invalid("id", "Must be a positive connection id.")),
        None => Err(invalid("id", "Choose a connection id.")),
    }
}

async fn parse_and_validate(
    access: &AgentAccess,
    client: &dyn ReadClient,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<SetChatPushInput> {
    let id = parse_target_id(scope, input)?;
    let push_url = match input.get("push_url") {
        None => return Err(invalid("push_url", "Provide push_url (or null to clear).")),
        Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            if !access.settings.encryption_available() {
                return Err(invalid(
                    "push_url",
                    "Push delivery requires BILIBI_SETTINGS_KEY to be configured on this server.",
                ));
            }
            let validated = validate_push_url(&access.settings, client, raw)
                .await
                .map_err(|msg| invalid("push_url", msg))?;
            Some(validated)
        }
        Some(_) => return Err(invalid("push_url", "Must be a URL string or null.")),
    };
    let app_url = match input.get("app_url") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(raw)) if raw.trim().is_empty() => Some(None),
        Some(Value::String(raw)) => {
            let validated = validate_app_url(raw).map_err(|msg| invalid("app_url", msg))?;
            Some(Some(validated))
        }
        Some(_) => return Err(invalid("app_url", "Must be a URL string or null.")),
    };
    let rotate_secret = match input.get("rotate_secret") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid("rotate_secret", "Must be true or false."))?,
    };
    Ok(SetChatPushInput {
        id,
        push_url,
        app_url,
        rotate_secret,
    })
}

/// Sending chat messages to an outside address, and the link Bilibi shows
/// behind its own Open button, are the person's decisions. An AI connection
/// keeps or clears what is stored; a new address or link is refused with the
/// page where the person enters it. Keeping the address keeps it exactly as
/// stored, so `parsed` is rewritten to the stored form.
async fn refuse_agent_new_address(
    access: &AgentAccess,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    stored: &ConnectionSummary,
    parsed: &mut SetChatPushInput,
) -> bilibi_agent_api::Result<()> {
    if scope.agent().is_none() {
        return Ok(());
    }
    let new_push = match parsed.push_url.as_deref().map(sanitize_push_url_display) {
        Some(display) if stored.chat_push_url.as_deref() == Some(display.as_str()) => {
            parsed.push_url = Some(display);
            false
        }
        Some(_) => true,
        None => false,
    };
    let new_link = matches!(
        &parsed.app_url,
        Some(Some(link)) if stored.chat_app_url.as_deref() != Some(link.as_str())
    );
    if !new_push && !new_link {
        return Ok(());
    }
    let instance = Instance::resolve(&access.settings, client).await?;
    let page = format!(
        "{}/settings/ai-connections",
        instance.origin.trim_end_matches('/')
    );
    Err(if new_push {
        invalid(
            "push_url",
            format!(
                "Only a person can choose where chat messages are sent. Ask them to enter this address under Chat delivery at {page}, then send it again with rotate_secret: true to receive the signing secret."
            ),
        )
    } else {
        invalid(
            "app_url",
            format!(
                "Only a person can set the link behind the Open button. Ask them to enter it under Chat delivery at {page}."
            ),
        )
    })
}

struct SetChatPush;

impl WriteHandler for SetChatPush {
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
            let sql = client.sql_client().await?;
            let mut parsed = parse_and_validate(access, sql, scope, input).await?;
            let summary = access
                .live_connection_summary_on(sql, scope, parsed.id)
                .await
                .map_err(map_oauth_error)?;
            refuse_agent_new_address(access, sql, scope, &summary, &mut parsed).await?;
            let will_generate_secret = parsed.push_url.is_some()
                && (!summary.chat_push_configured || parsed.rotate_secret);
            let sanitized = parsed.push_url.as_deref().map(sanitize_push_url_display);
            let consequence = match &sanitized {
                Some(url) if will_generate_secret => format!(
                    "AI Chat messages addressed to “{}” will be pushed to {url} and a new signing secret will be issued once.",
                    summary.label
                ),
                Some(url) => format!(
                    "AI Chat messages addressed to “{}” will be pushed to {url} using its existing signing secret.",
                    summary.label
                ),
                None => format!(
                    "Push delivery and its signing secret will be cleared for “{}”. It will collect chat messages when it checks in with chat_next.",
                    summary.label
                ),
            };
            Ok(Output::from(json!({
                "id": summary.id,
                "agent_id": summary.agent_id,
                "label": summary.label,
                "chat_push_configured": parsed.push_url.is_some(),
                "chat_push_url": sanitized,
                "chat_app_url": parsed.app_url.unwrap_or(summary.chat_app_url),
                "will_issue_secret": will_generate_secret,
                "consequence": consequence,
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
            let mut parsed = parse_and_validate(access, tx.sql(), scope, input).await?;
            if scope.agent().is_some() {
                let stored = access
                    .live_connection_summary_on(tx.sql(), scope, parsed.id)
                    .await
                    .map_err(map_oauth_error)?;
                refuse_agent_new_address(access, tx.sql(), scope, &stored, &mut parsed).await?;
            }
            let result = access
                .set_chat_push_in_tx(tx, scope, parsed)
                .await
                .map_err(map_oauth_error)?;
            Ok(Output::from(json!({
                "id": result.id,
                "agent_id": result.agent_id,
                "label": result.label,
                "chat_push_configured": result.chat_push_configured,
                "chat_push_url": result.chat_push_url,
                "chat_app_url": result.chat_app_url,
                "signing_secret": result.signing_secret,
            })))
        })
    }
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["push_url"],
        "properties": {
            "id": {
                "type": "integer",
                "minimum": 1,
                "description": "Numeric AI connection identifier. On API/MCP calls this defaults to the calling connection and cannot target another connection."
            },
            "push_url": {
                "type": "string",
                "nullable": true,
                "maxLength": 2048,
                "description": "HTTPS webhook URL that receives signed chat.message POST events, or null to clear push delivery and its secret. Only a person sets a new address, under Chat delivery on AI Connect; on API/MCP calls send the stored address to keep it (with rotate_secret to receive a fresh secret) or null to clear it."
            },
            "app_url": {
                "type": "string",
                "nullable": true,
                "maxLength": 2048,
                "description": "Optional https://, claude://, or claude-cli:// deep link used for the Open button when push delivery is not configured. Only a person sets a new link, under Chat delivery on AI Connect; on API/MCP calls leave it out to keep it or send null to clear it."
            },
            "rotate_secret": {
                "type": "boolean",
                "description": "Set true to issue a fresh HMAC-SHA256 signing secret (returned once in signing_secret)."
            }
        }
    })
}

fn output_schema() -> Value {
    json!({
        "type": "object",
        "x-one-time-secret": true,
        "additionalProperties": false,
        "required": [
            "id",
            "agent_id",
            "label",
            "chat_push_configured",
            "chat_push_url",
            "chat_app_url",
            "signing_secret"
        ],
        "properties": {
            "id": { "type": "integer" },
            "agent_id": { "type": "string" },
            "label": { "type": "string" },
            "chat_push_configured": { "type": "boolean" },
            "chat_push_url": { "type": ["string", "null"] },
            "chat_app_url": { "type": ["string", "null"] },
            "signing_secret": {
                "type": ["string", "null"],
                "description": "One-time HMAC-SHA256 signing secret returned only when enabling push or rotating; null otherwise."
            }
        }
    })
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.connection.set_chat_push",
        Provenance { module: ID, source: file!(), line: line!() },
        &Definitions {
            operations: &[Operation {
                key: SET_CHAT_PUSH,
                title: "Configure AI Chat push delivery",
                summary: "Keep, rotate, or clear the signed webhook push URL and optional app link for an AI connection. A person enters a new address or link under Chat delivery on AI Connect. Returns a one-time HMAC-SHA256 signing_secret when rotate_secret is true.",
                keywords: &["ai", "chat", "push", "webhook", "signing secret", "connection"],
                capability: SIGNED_IN,
                input: input_schema,
                output: output_schema,
                handler: Handler::SafeWrite(&SetChatPush),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}
