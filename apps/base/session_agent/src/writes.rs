//! Safe-write operation handlers and PageWriter adapter for `base/session_agent`.
use crate::{
    reads::{resolve_user_names, user_label},
    Bound,
};
use bilibi_agent_api::{
    invalid, text_field, Error as AgentError, OperationClient, OperationFuture, WriteHandler,
};
use bilibi_authz::authorize_operator;
use bilibi_database::{Error, MutationTransaction};
use bilibi_session::{
    client_name, is_valid_session_key, SessionWriteError, Summary, Termination, LIST, MANAGE,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

const CURRENT_OPERATOR: &str = "You cannot terminate your current session.";
const CURRENT_OWN: &str = "This device stays signed in from this page.";

pub(crate) enum Write {
    Terminate,
    OwnSignOut,
    OwnSignOutOthers,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(match self {
            Self::Terminate => bilibi_session::PATH,
            Self::OwnSignOut | Self::OwnSignOutOthers => bilibi_session::OWN_PATH,
        }))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let sql = client.sql_client().await?;
            let value = match self {
                Self::Terminate => preview_terminate(bound, sql, scope, input).await?,
                Self::OwnSignOut => preview_own_sign_out(bound, sql, scope, input).await?,
                Self::OwnSignOutOthers => preview_own_sign_out_others(bound, sql, scope).await?,
            };
            Ok(value.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let value = match self {
                Self::Terminate => commit_terminate(bound, tx, scope, input).await?,
                Self::OwnSignOut => commit_own_sign_out(bound, tx, scope, input).await?,
                Self::OwnSignOutOthers => commit_own_sign_out_others(bound, tx, scope).await?,
            };
            Ok(value.into())
        })
    }
}

fn parse_session_key(input: &Value) -> bilibi_agent_api::Result<String> {
    let key = text_field(input, "session_key");
    if !is_valid_session_key(&key) {
        return Err(invalid(
            "session_key",
            "must be a 24-character lowercase hexadecimal session key",
        ));
    }
    Ok(key)
}

async fn operator_target(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<(Option<String>, Summary)> {
    authorize_operator(client, scope, LIST).await?;
    authorize_operator(client, scope, MANAGE).await?;
    let key = parse_session_key(input)?;
    let current = bound.sessions.current_id(client, scope).await?;
    let target = bound
        .sessions
        .find_by_key(client, &key)
        .await?
        .ok_or(AgentError::NotFound)?;
    Ok((current, target))
}

async fn preview_terminate(
    bound: &Bound,
    client: &tokio_postgres::Client,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let (current, target) = operator_target(bound, client, scope, input).await?;
    if current.as_deref() == Some(target.id.as_str()) {
        return Err(invalid("session_key", CURRENT_OPERATOR));
    }
    let names = resolve_user_names(bound, client, scope, [target.user_id]).await?;
    let who = user_label(target.user_id, &names);
    let device = client_name(target.user_agent.as_deref());
    let address = target.ip_address.as_deref().unwrap_or("an unknown address");
    Ok(json!({
        "session_key": target.key(),
        "user_id": target.user_id,
        "user_label": who,
        "device": device,
        "ip_address": target.ip_address,
        "place": target.place,
        "idle_seconds": target.idle_seconds,
        "consequence": format!("The {who} session ({device} from {address}) will be terminated and signed out on that device immediately."),
    }))
}

async fn commit_terminate(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let (current, target) = operator_target(bound, tx.sql(), scope, input).await?;
    match bound
        .sessions
        .terminate_maybe_current(tx, &target.id, current.as_deref())
        .await?
    {
        Termination::Terminated => Ok(json!({
            "terminated": true,
            "session_key": target.key(),
            "user_id": target.user_id,
            "ip_address": target.ip_address,
        })),
        Termination::NotFound => Err(AgentError::NotFound),
        Termination::CurrentSession => Err(invalid("session_key", CURRENT_OPERATOR)),
    }
}

async fn preview_own_sign_out(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let key = parse_session_key(input)?;
    let current = bound.sessions.current_id(client, scope).await?;
    let target = bound
        .sessions
        .find_own_by_key(client, scope, &key)
        .await?
        .ok_or(AgentError::NotFound)?;
    if current.as_deref() == Some(target.id.as_str()) {
        return Err(invalid("session_key", CURRENT_OWN));
    }
    let device = client_name(target.user_agent.as_deref());
    let address = target.ip_address.as_deref().unwrap_or("an unknown address");
    let consequence = if scope.agent().is_some() {
        format!("{device} at {address} will be signed out. If that browser session holds an AI connection switch, AI access switches off too.")
    } else {
        format!("{device} at {address} will be signed out.")
    };
    Ok(json!({
        "session_key": target.key(),
        "device": device,
        "ip_address": target.ip_address,
        "place": target.place,
        "consequence": consequence,
    }))
}

async fn commit_own_sign_out(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let key = parse_session_key(input)?;
    let current = bound.sessions.current_id(tx.sql(), scope).await?;
    let target = bound
        .sessions
        .find_own_by_key(tx.sql(), scope, &key)
        .await?
        .ok_or(AgentError::NotFound)?;
    match bound
        .sessions
        .terminate_own(tx, scope, &target.id, current.as_deref())
        .await?
    {
        Termination::Terminated => Ok(json!({
            "signed_out": true,
            "session_key": target.key(),
            "device": client_name(target.user_agent.as_deref()),
        })),
        Termination::NotFound => Err(AgentError::NotFound),
        Termination::CurrentSession => Err(invalid("session_key", CURRENT_OWN)),
    }
}

async fn preview_own_sign_out_others(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let current = bound
        .sessions
        .current_id(client, scope)
        .await?
        .ok_or(Error::Unauthorized)?;
    let rows = bound.sessions.own_sessions(client, scope).await?;
    let count = rows.iter().filter(|row| row.id != current).count();
    let kept = if scope.agent().is_some() {
        "The browser session holding this AI connection stays signed in."
    } else {
        "This device stays signed in."
    };
    Ok(json!({
        "count": count,
        "keeps_current_browser_session": true,
        "consequence": format!("Every other active session will be signed out. {kept} Other active sessions at preview time: {count}."),
    }))
}

async fn commit_own_sign_out_others(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let current = bound
        .sessions
        .current_id(tx.sql(), scope)
        .await?
        .ok_or(Error::Unauthorized)?;
    let ended = bound
        .sessions
        .terminate_others(tx, scope, Some(&current))
        .await?;
    Ok(json!({
        "signed_out_count": ended.len(),
    }))
}

pub(crate) fn map_page_error(error: AgentError) -> SessionWriteError {
    match error {
        AgentError::NotFound => SessionWriteError::NotFound,
        AgentError::Forbidden => SessionWriteError::Forbidden,
        AgentError::InvalidInput(fields) => {
            if fields.values().flatten().any(|message| {
                message.contains("current session") || message.contains("stays signed in")
            }) {
                SessionWriteError::CurrentSession
            } else {
                SessionWriteError::Database(Error::Invalid)
            }
        }
        AgentError::Backend(error) => SessionWriteError::Database(error),
        _ => SessionWriteError::Database(Error::Internal),
    }
}
