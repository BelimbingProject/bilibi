//! Agent-only operations to request "Save without asking me" on the calling AI
//! connection, wait for the person's 2FA confirmation link, or turn the setting
//! off without 2FA.
use crate::{
    change,
    confirmations::{utc_rfc3339, valid_confirm_id},
    AgentAccess, Connection, OAuthError, STEP_UP_SAVE_WITHOUT_ASKING,
};
use bilibi_agent_api::{
    invalid, json::Output, Channels, Definitions, Error as AgentError, Handler, Operation,
    OperationClient, OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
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

/// Upper bound on an explicit `until` timestamp (30 days).
const MAX_UNTIL_SECONDS: i64 = 30 * 86_400;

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
                "description": "How long to keep Save without asking me on (default: \"1h\"). Omit if supplying `until`."
            },
            "until": {
                "type": "string",
                "format": "date-time",
                "description": "Optional explicit end time in RFC 3339 format with offset (at most 30 days ahead). Omit if supplying `duration`."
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
            "save_without_asking": {"type": "boolean"},
            "save_without_asking_until": {"type": "string", "nullable": true},
            "confirm_id": {"type": "string"},
            "confirm_url": {"type": "string"},
            "status_operation": {"type": "string"},
            "expires_at": {"type": "string"},
            "step_up_window_opened": {"type": "boolean"},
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

fn resolve_until(
    input: &Value,
    timezone: &str,
) -> bilibi_agent_api::Result<(Option<SystemTime>, String)> {
    let duration = input.get("duration").and_then(Value::as_str);
    let until_str = input.get("until").and_then(Value::as_str);
    if duration.is_some() && until_str.is_some() {
        return Err(invalid(
            "until",
            "Send either `duration` or `until`, not both.",
        ));
    }
    if let Some(raw) = until_str {
        let parsed: jiff::Timestamp = raw
            .parse()
            .map_err(|_| invalid("until", "Must be a valid RFC 3339 date-time with offset."))?;
        let now = jiff::Timestamp::now();
        let diff = parsed.as_second() - now.as_second();
        if diff <= 0 {
            return Err(invalid("until", "End time must be in the future."));
        }
        if diff > MAX_UNTIL_SECONDS {
            return Err(invalid("until", "End time must be within 30 days."));
        }
        let ts = SystemTime::from(parsed);
        let label = format!(
            "until {}",
            utc_rfc3339(ts).unwrap_or_else(|| raw.to_owned())
        );
        return Ok((Some(ts), label));
    }
    match duration.unwrap_or("1h") {
        "1h" => {
            let ts = SystemTime::now() + Duration::from_secs(3600);
            Ok((Some(ts), "for 1 hour".to_owned()))
        }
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
            Ok((
                Some(SystemTime::from(midnight.timestamp())),
                "until end of today".to_owned(),
            ))
        }
        "until_off" => Ok((None, "until turned off".to_owned())),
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
            let tz = company_timezone(access, sql, scope).await;
            let (until, label) = resolve_until(input, &tz)?;
            Ok(Output::from(json!({
                "summary": format!("Allow {} to save without asking {label}", connection.agent_id),
                "connection": connection.agent_id,
                "save_without_asking_until": until.and_then(utc_rfc3339),
                "requires_2fa": true,
                "effects": [
                    "Commit without step_up_code returns a short Bilibi link where the person enters their 2FA code; wait on core.agent.confirm.status.",
                    "Commit with step_up_code enables it immediately as a fallback.",
                    "Turning this on always requires a fresh 2FA code and also opens this connection's sliding 2FA window."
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
            let tz = company_timezone(access, tx.sql(), scope).await;
            let (until, _) = resolve_until(input, &tz)?;

            // Fallback path: caller supplied a 2FA code directly.
            if scope.step_up_code().is_some() {
                access
                    .step_up
                    .require_code(
                        scope,
                        STEP_UP_SAVE_WITHOUT_ASKING,
                        &format!("agent_connection:{}", connection.id),
                    )
                    .await?;
                let (id, home_tenant, home_user) =
                    (connection.id, connection.tenant, connection.user);
                let old_enabled = connection.save_without_asking;
                let old_until = connection.save_without_asking_until.and_then(utc_rfc3339);
                let new_until = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    "UPDATE core_agent_connections SET save_without_asking=true,save_without_asking_until=$4,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 RETURNING save_without_asking_until::text",
                                    &[&id, &home_tenant, &home_user, &until],
                                )
                                .await?;
                            let stored: Option<String> = row.get(0);
                            Ok((
                                stored.clone(),
                                vec![change(
                                    "agent_connection",
                                    id,
                                    json!({"save_without_asking":old_enabled,"save_without_asking_until":old_until}),
                                    json!({"save_without_asking":true,"save_without_asking_until":stored,"via":"agent_step_up_code"}),
                                )],
                            ))
                        })
                    })
                    .await?;
                tx.after_commit(move || {
                    access.connections_changed_for(home_tenant, home_user);
                });
                return Ok(Output::from(json!({
                    "status": "enabled",
                    "save_without_asking": true,
                    "save_without_asking_until": until.and_then(utc_rfc3339).or(new_until),
                    "step_up_window_opened": true
                })));
            }

            // Primary path: create a short Bilibi confirmation link so the
            // person types their time-sensitive 2FA code in Bilibi, not chat.
            let created = access
                .create_save_without_asking_confirmation_in(tx.sql(), scope, &connection, until)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => AgentError::Backend(error),
                    _ => AgentError::Forbidden,
                })?;
            let instance = Instance::resolve(&access.settings, tx.sql()).await?;
            let confirm_url = format!(
                "{}/ai/confirm/{}",
                instance.origin.trim_end_matches('/'),
                created.id
            );
            Ok(Output::from(json!({
                "status": "confirmation_required",
                "save_without_asking": false,
                "confirm_id": created.id,
                "confirm_url": confirm_url,
                "status_operation": CONFIRM_STATUS,
                "expires_at": utc_rfc3339(created.expires_at),
                "save_without_asking_until": until.and_then(utc_rfc3339),
                "message": format!(
                    "Ask the person to open {confirm_url} in Bilibi and enter their 2FA code, then call read `{CONFIRM_STATUS}` with confirm_id and wait_seconds: 25. As a fallback, commit this operation again with step_up_code."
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
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_connections SET save_without_asking=false,save_without_asking_until=NULL,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3",
                        &[&id, &home_tenant, &home_user],
                    )
                    .await?;
                    Ok((
                        (),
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
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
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
                .confirmation_status(scope, confirm_id, wait_seconds)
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
            summary: "Request Save without asking me on this AI connection (duration: 1h, today, or until_off, or an explicit until timestamp). Plan and commit only, never a review_entries card. Commit without step_up_code returns a short Bilibi link where the person enters their 2FA code (then wait with core.agent.confirm.status); commit with step_up_code enables immediately as a fallback. Always requires a fresh 2FA code and opens this connection's sliding 2FA window.",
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
