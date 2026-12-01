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
use bilibi_session::{client_name, is_valid_session_key, SessionWriteError, Termination, MANAGE};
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

async fn preview_terminate(
    bound: &Bound,
    client: &tokio_postgres::Client,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    authorize_operator(client, scope, MANAGE).await?;
    let key = parse_session_key(input)?;
    let current = bound.sessions.current_id(client, scope).await?;
    let target = bound
        .sessions
        .find_by_key(client, &key)
        .await?
        .ok_or(AgentError::NotFound)?;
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
    authorize_operator(tx.sql(), scope, MANAGE).await?;
    let key = parse_session_key(input)?;
    let current = bound.sessions.current_id(tx.sql(), scope).await?;
    let target = bound
        .sessions
        .find_by_key(tx.sql(), &key)
        .await?
        .ok_or(AgentError::NotFound)?;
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
    let current = bound.sessions.current_id(client, scope).await?;
    let rows = bound.sessions.own_sessions(client, scope).await?;
    let others: Vec<Value> = rows
        .iter()
        .filter(|row| current.as_deref() != Some(row.id.as_str()))
        .map(|row| {
            json!({
                "session_key": row.key(),
                "device": client_name(row.user_agent.as_deref()),
                "ip_address": row.ip_address,
                "place": row.place,
            })
        })
        .collect();
    let count = others.len();
    let consequence = if scope.agent().is_some() {
        if current.is_some() {
            if count == 1 {
                "1 other browser session will be signed out; the browser session holding this AI connection stays signed in.".to_owned()
            } else {
                format!("{count} other browser sessions will be signed out; the browser session holding this AI connection stays signed in.")
            }
        } else {
            format!("{count} active browser session(s) will be signed out; any AI connection switched on in one of those browser sessions will also switch off.")
        }
    } else if count == 1 {
        "1 other session will be signed out; this device stays signed in.".to_owned()
    } else {
        format!("{count} other sessions will be signed out; this device stays signed in.")
    };
    Ok(json!({
        "count": count,
        "keeps_current_browser_session": current.is_some(),
        "sessions": others,
        "consequence": consequence,
    }))
}

async fn commit_own_sign_out_others(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let current = bound.sessions.current_id(tx.sql(), scope).await?;
    let ended = bound
        .sessions
        .terminate_others(tx, scope, current.as_deref())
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
