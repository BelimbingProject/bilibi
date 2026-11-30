//! Agent-only operations to request "Save without asking me" on the calling AI
//! connection, wait for the person's 2FA confirmation link, or turn the setting
//! off without 2FA.
use crate::{
    change,
    confirmations::{cancel_pending_in, utc_rfc3339, valid_confirm_id},
    AgentAccess, Connection, OAuthError, STEP_UP_SAVE_WITHOUT_ASKING,
};
use bilibi_agent_api::{
    invalid, json::Output, Channels, Definitions, Error as AgentError, Handler, Operation,
    OperationClient, OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_system::Instance;
use bilibi_tenancy::{Channel, Scope};
use serde_json::{json, Value};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

pub const ENABLE: &str = "core.agent.save_without_asking.enable";
pub const DISABLE: &str = "core.agent.save_without_asking.disable";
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

fn enable_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "duration": {
                "type": "string",
                "enum": ["1h", "today", "until_off"],
                "description": "How long to keep Save without asking me on (default: \"1h\")."
            }
        },
        "additionalProperties": false
    })
}

fn enable_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "properties": {
            "status": {"type": "string"},
            "duration": {"type": "string"},
            "save_without_asking": {"type": "boolean"},
            "save_without_asking_until": {"type": "string", "nullable": true},
            "confirm_id": {"type": "string"},
            "confirm_url": {"type": "string"},
            "status_operation": {"type": "string"},
            "expires_at": {"type": "string"},
            "message": {"type": "string"}
        }
    })
}

fn disable_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn disable_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "properties": {
            "status": {"type": "string"},
            "save_without_asking": {"type": "boolean"}
        }
    })
}

fn status_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm_id": {
                "type": "string",
                "description": "The 32-character confirm_id returned by enable or step_up_required."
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
            "save_without_asking": {"type": "boolean"},
            "save_without_asking_until": {"type": "string", "nullable": true},
            "step_up_window_opened": {"type": "boolean"}
        }
    })
}

fn parse_duration(input: &Value) -> bilibi_agent_api::Result<(&'static str, &'static str)> {
    match input
        .get("duration")
        .and_then(Value::as_str)
        .unwrap_or("1h")
    {
        "1h" => Ok(("1h", "for 1 hour")),
        "today" => Ok(("today", "until end of today")),
        "until_off" => Ok(("until_off", "until turned off")),
        _ => Err(invalid(
            "duration",
            "Must be \"1h\", \"today\", or \"until_off\".",
        )),
    }
}

fn resolve_until(duration: &str, timezone: &str) -> bilibi_agent_api::Result<Option<SystemTime>> {
    match duration {
        "1h" => Ok(Some(SystemTime::now() + Duration::from_secs(3600))),
        "today" => {
            let tz = jiff::tz::TimeZone::get(timezone).unwrap_or(jiff::tz::TimeZone::UTC);
            let now = jiff::Timestamp::now().to_zoned(tz.clone());
            let tomorrow = now
                .date()
                .tomorrow()
                .map_err(|_| AgentError::Backend(Error::Internal))?;
            let midnight = tomorrow
                .at(0, 0, 0, 0)
                .to_zoned(tz)
                .map_err(|_| AgentError::Backend(Error::Internal))?;
            Ok(Some(SystemTime::from(midnight.timestamp())))
        }
        "until_off" => Ok(None),
        _ => Err(invalid(
            "duration",
            "Must be \"1h\", \"today\", or \"until_off\".",
        )),
    }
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

async fn company_timezone(
    access: &AgentAccess,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> String {
    access
        .settings
        .get(
            client,
            scope,
            bilibi_settings::Target::Tenant,
            bilibi_datetime::TIMEZONE_KEY,
        )
        .await
        .ok()
        .and_then(|setting| setting.value.as_str().map(str::to_owned))
        .unwrap_or_else(|| bilibi_datetime::DEFAULT_TIMEZONE.to_owned())
}

struct EnableAutoSave;
impl WriteHandler for EnableAutoSave {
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
            let (duration, label) = parse_duration(input)?;
            Ok(Output::from(json!({
                "summary": format!("Allow {} to save without asking {label}", connection.agent_id),
                "connection": connection.agent_id,
                "duration": duration,
                "save_without_asking_until": Value::Null,
                "requires_2fa": true,
                "effects": [
                    "Commit returns a short Bilibi link where the person enters their 2FA code; wait on core.agent.confirm.status.",
                    "Turning this on always requires a fresh 2FA code in Bilibi and also opens this connection's sliding 2FA window.",
                    "Save without asking me is turned off automatically if this connection switches tenants."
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
            let (duration, _) = parse_duration(input)?;
            let tz = company_timezone(access, tx.sql(), scope).await;
            let until = resolve_until(duration, &tz)?;
            let (created, cancelled) = access
                .create_save_without_asking_confirmation_in(tx.sql(), scope, &connection, until)
                .await
                .map_err(|error| match error {
                    OAuthError::InvalidRequest => invalid(
                        "duration",
                        "Requested end time has already passed. Choose another duration.",
                    ),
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
                "duration": duration,
                "save_without_asking": false,
                "confirm_id": created.id,
                "confirm_url": confirm_url,
                "status_operation": CONFIRM_STATUS,
                "expires_at": utc_rfc3339(created.expires_at),
                "save_without_asking_until": until.and_then(utc_rfc3339),
                "message": format!(
                    "Ask the person to open {confirm_url} in Bilibi and enter their 2FA code, then call read `{CONFIRM_STATUS}` with confirm_id and wait_seconds: 25."
                )
            })))
        })
    }
}

struct DisableAutoSave;
impl WriteHandler for DisableAutoSave {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn disables_save_without_asking(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let sql = client.sql_client().await?;
            let connection = calling_connection(access, sql, scope, false).await?;
            Ok(Output::from(json!({
                "summary": format!("Turn off Save without asking me for {}", connection.agent_id),
                "connection": connection.agent_id,
                "save_without_asking": false
            })))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let connection = calling_connection(access, tx.sql(), scope, true).await?;
            let (id, home_tenant, home_user) = (connection.id, connection.tenant, connection.user);
            let old_enabled = connection.save_without_asking;
            let old_until = connection.save_without_asking_until.and_then(utc_rfc3339);
            let cancelled = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        sql.execute(
                            "UPDATE core_agent_connections SET save_without_asking=false,save_without_asking_until=NULL,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3",
                            &[&id, &home_tenant, &home_user],
                        )
                        .await?;
                        let cancelled = cancel_pending_in(sql, &[id]).await?;
                        Ok((
                            cancelled,
                            vec![change(
                                "agent_connection",
                                id,
                                json!({"save_without_asking":old_enabled,"save_without_asking_until":old_until}),
                                json!({"save_without_asking":false,"save_without_asking_until":null}),
                            )],
                        ))
                    })
                })
                .await?;
            tx.after_commit(move || {
                access.notify_confirmations(cancelled);
                access.connections_changed_for(home_tenant, home_user);
            });
            Ok(Output::from(json!({
                "status": "disabled",
                "save_without_asking": false
            })))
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

inventory::submit! { Contribution::new(DEFINITIONS, "core/agent.auto_save", Provenance { module: "core/agent", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation {
            key: ENABLE,
            title: "Turn on Save without asking me",
            summary: "Request Save without asking me on this AI connection (duration: 1h, today, or until_off). Plan and commit only, never a review_entries card. Commit returns a short Bilibi link where the person enters their 2FA code (then wait with core.agent.confirm.status). Always requires a fresh 2FA code in Bilibi, opens this connection's sliding 2FA window, and turns off if the connection switches tenants.",
            keywords: &["save without asking", "bypass review", "auto save", "bulk import", "2fa", "trusted writes"],
            capability: SIGNED_IN,
            input: enable_input_schema,
            output: enable_output_schema,
            handler: Handler::SafeWrite(&EnableAutoSave),
            channels: AGENT_ONLY,
            step_up: &[STEP_UP_SAVE_WITHOUT_ASKING],
        },
        Operation {
            key: DISABLE,
            title: "Turn off Save without asking me",
            summary: "Turn off Save without asking me on this AI connection immediately. Plan and commit only, never a review_entries card. Needs no 2FA code.",
            keywords: &["save without asking", "disable", "turn off", "require review"],
            capability: SIGNED_IN,
            input: disable_input_schema,
            output: disable_output_schema,
            handler: Handler::SafeWrite(&DisableAutoSave),
            channels: AGENT_ONLY,
            step_up: &[],
        },
        Operation {
            key: CONFIRM_STATUS,
            title: "Check a browser 2FA confirmation",
            summary: "Wait up to 25 seconds for the person to enter their 2FA code at a /ai/confirm/{id} link (from core.agent.save_without_asking.enable or a step_up_required refusal). Call again while status is pending.",
            keywords: &["confirm", "2fa", "step up", "save without asking", "status", "wait"],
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
