//! Read operation handlers and query/resolution helpers for `base/session_agent`.
use crate::{schemas::MAX_PAGE, Bound};
use bilibi_agent_api::{invalid, OperationClient, OperationFuture, ReadHandler};
use bilibi_authz::authorize_operator;
use bilibi_database::Error;
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query};
use bilibi_session::{client_name, ListQuery, OwnSummary, SortBy, Summary, LIST, PAGE_SIZES};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{cmp::Ordering, collections::HashMap, time::SystemTime};
use tokio_postgres::GenericClient;

pub(crate) enum Read {
    SessionList,
    OwnList,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let sql = client.sql_client().await?;
            let value = match self {
                Self::SessionList => session_list(bound, sql, scope, input).await?,
                Self::OwnList => own_list(bound, sql, scope, input).await?,
            };
            Ok(value.into())
        })
    }
}

fn parse_search(input: &Value) -> bilibi_agent_api::Result<Option<String>> {
    match input.get("search").and_then(Value::as_str) {
        None => Ok(None),
        Some(raw) => {
            if raw.trim().chars().count() > 255 {
                return Err(invalid("search", "must be at most 255 characters"));
            }
            Ok(Some(raw.to_owned()))
        }
    }
}

fn parse_pagination(input: &Value) -> bilibi_agent_api::Result<(u64, u64)> {
    let page = match input.get("page") {
        None => 1,
        Some(value) => value
            .as_u64()
            .filter(|page| (1..=MAX_PAGE).contains(page))
            .ok_or_else(|| {
                invalid(
                    "page",
                    format!("must be a whole number from 1 to {MAX_PAGE}"),
                )
            })?,
    };
    let page_size = match input.get("page_size") {
        None => 25,
        Some(value) => value
            .as_u64()
            .filter(|size| PAGE_SIZES.contains(size))
            .ok_or_else(|| invalid("page_size", "must be 25, 50, 100, or 300"))?,
    };
    Ok((page, page_size))
}

fn parse_descending(input: &Value) -> bilibi_agent_api::Result<bool> {
    match input.get("sort_dir").and_then(Value::as_str) {
        None | Some("desc") => Ok(true),
        Some("asc") => Ok(false),
        Some(_) => Err(invalid("sort_dir", "must be 'asc' or 'desc'")),
    }
}

pub(crate) async fn resolve_user_names(
    bound: &Bound,
    client: &tokio_postgres::Client,
    scope: &Scope,
    user_ids: impl IntoIterator<Item = i64>,
) -> bilibi_agent_api::Result<HashMap<i64, String>> {
    let mut candidates: Vec<PrincipalRef> = user_ids
        .into_iter()
        .map(|id| PrincipalRef::new(PrincipalKind::User, id))
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| Error::Internal)?;
    candidates.sort_by_key(|principal| principal.id());
    candidates.dedup();
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let ranked = bound
        .directory
        .rank(client, scope, &candidates, &Query::default())
        .await
        .map_err(|_| Error::Internal)?;
    Ok(ranked
        .named
        .into_iter()
        .map(|named| (named.principal.id(), named.name))
        .collect())
}

pub(crate) fn user_label(user_id: i64, names: &HashMap<i64, String>) -> String {
    names
        .get(&user_id)
        .cloned()
        .unwrap_or_else(|| format!("User {user_id}"))
}

async fn session_list(
    bound: &Bound,
    client: &tokio_postgres::Client,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    authorize_operator(client, scope, LIST).await?;
    let search = parse_search(input)?;
    let (page, page_size) = parse_pagination(input)?;
    let sort_by = match input.get("sort_by").and_then(Value::as_str) {
        None | Some("last_activity") => SortBy::LastActivity,
        Some("user_id") => SortBy::UserId,
        Some("ip_address") => SortBy::IpAddress,
        Some("user_agent") => SortBy::UserAgent,
        Some(_) => {
            return Err(invalid(
                "sort_by",
                "must be 'last_activity', 'user_id', 'ip_address', or 'user_agent'",
            ))
        }
    };
    let descending = parse_descending(input)?;
    let query = ListQuery {
        search,
        page,
        page_size,
        sort_by,
        descending,
    };
    let page_data = bound.sessions.list(client, &query).await?;
    let current = bound.sessions.current_id(client, scope).await?;
    let names = resolve_user_names(
        bound,
        client,
        scope,
        page_data.entries.iter().map(|row| row.user_id),
    )
    .await?;
    let entries: Vec<Value> = page_data
        .entries
        .iter()
        .map(|row| session_summary_json(row, &names, current.as_deref()))
        .collect();
    Ok(json!({
        "total_entries": page_data.total_entries,
        "page": page,
        "page_size": page_size,
        "entries": entries,
    }))
}

fn session_summary_json(
    row: &Summary,
    names: &HashMap<i64, String>,
    current: Option<&str>,
) -> Value {
    json!({
        "session_key": row.key(),
        "user_id": row.user_id,
        "user_label": user_label(row.user_id, names),
        "device": client_name(row.user_agent.as_deref()),
        "ip_address": row.ip_address,
        "place": row.place,
        "user_agent": row.user_agent,
        "idle_seconds": row.idle_seconds,
        "is_current": current == Some(row.id.as_str()),
    })
}

fn format_utc(at: SystemTime) -> bilibi_agent_api::Result<String> {
    let ts = Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    Ok(ts.to_string())
}

fn compare_own(a: &OwnSummary, b: &OwnSummary, field: &str) -> Ordering {
    match field {
        "device" => client_name(a.user_agent.as_deref()).cmp(&client_name(b.user_agent.as_deref())),
        "ip_address" => a.ip_address.cmp(&b.ip_address),
        "signed_in" => a.signed_in_at.cmp(&b.signed_in_at),
        _ => a.last_activity.cmp(&b.last_activity),
    }
    .then_with(|| a.id.cmp(&b.id))
}

async fn own_list(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let search = parse_search(input)?
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let (page, page_size) = parse_pagination(input)?;
    let sort_field = match input.get("sort_by").and_then(Value::as_str) {
        None | Some("last_activity") => "last_activity",
        Some("device") => "device",
        Some("ip_address") => "ip_address",
        Some("signed_in") => "signed_in",
        Some(_) => {
            return Err(invalid(
                "sort_by",
                "must be 'last_activity', 'device', 'ip_address', or 'signed_in'",
            ))
        }
    };
    let descending = parse_descending(input)?;
    let current = bound.sessions.current_id(client, scope).await?;
    let all = bound.sessions.own_sessions(client, scope).await?;
    let other_count = all
        .iter()
        .filter(|row| current.as_deref() != Some(row.id.as_str()))
        .count();
    let mut visible: Vec<&OwnSummary> = all
        .iter()
        .filter(|row| {
            search.is_empty()
                || client_name(row.user_agent.as_deref())
                    .to_lowercase()
                    .contains(&search)
                || row
                    .ip_address
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&search)
                || row
                    .place
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&search)
        })
        .collect();
    visible.sort_by(|a, b| compare_own(a, b, sort_field));
    if descending {
        visible.reverse();
    }
    let total_entries = visible.len() as u64;
    let remaining = (page - 1)
        .checked_mul(page_size)
        .and_then(|offset| usize::try_from(offset).ok())
        .and_then(|offset| visible.get(offset..))
        .unwrap_or_default();
    let shown: Vec<Value> = remaining
        .iter()
        .take(page_size as usize)
        .map(|row| own_summary_json(row, current.as_deref()))
        .collect::<bilibi_agent_api::Result<_>>()?;
    Ok(json!({
        "total_entries": total_entries,
        "page": page,
        "page_size": page_size,
        "other_count": other_count,
        "entries": shown,
    }))
}

fn own_summary_json(row: &OwnSummary, current: Option<&str>) -> bilibi_agent_api::Result<Value> {
    Ok(json!({
        "session_key": row.key(),
        "device": client_name(row.user_agent.as_deref()),
        "ip_address": row.ip_address,
        "place": row.place,
        "signed_in_at": format_utc(row.signed_in_at)?,
        "last_activity": format_utc(row.last_activity)?,
        "is_current": current == Some(row.id.as_str()),
    }))
}
