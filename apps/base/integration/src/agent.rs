//! AI Connect operation contracts and `PageContracts` wiring for
//! `base/integration` (`/system/api-exchanges`).
use crate::{
    authorize_key, Direction, Filter, Integration, Outcome, Summary, DELETE, LIST, PAYLOAD,
};
use bilibi_agent_api::{
    invalid,
    page::{Call, PageContracts},
    text_field, Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{
    contributions::{PageWrites, Pending, PAGE_WRITES},
    Contribution, Provenance, Ready, RegistryError,
};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    sync::{Arc, OnceLock},
    time::SystemTime,
};

const ID: &str = "base/integration";
const PAGES_SERVICE: &str = "base/integration.pages";
const DELETE_EVENT: &str = "delete";
const AGENT_PAGE_SIZES: [i64; 3] = [25, 50, 100];

pub const LIST_EXCHANGES: &str = "base.integration.exchange.list";
pub const GET_EXCHANGE: &str = "base.integration.exchange.get";
pub const PAYLOAD_EXCHANGE: &str = "base.integration.exchange.payload";
pub const DELETE_EXCHANGE: &str = "base.integration.exchange.delete";

static BOUND: OnceLock<Arc<Integration>> = OnceLock::new();

fn bound() -> bilibi_agent_api::Result<&'static Arc<Integration>> {
    BOUND.get().ok_or_else(|| Error::Internal.into())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: ID,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Ready {
    module: ID,
    check: |services| BOUND
        .set(services.get(crate::SERVICE)?)
        .map_err(|_| RegistryError::Service("duplicate integration binding".into())),
} }

inventory::submit! { Contribution::new(DEFINITIONS, ID, provenance!(), &Definitions {
    operations: &[
        Operation {
            key: LIST_EXCHANGES,
            title: "List API exchanges",
            summary: "List incoming or outgoing HTTP API exchange metadata without payloads.",
            keywords: &["api", "exchanges", "http", "integration", "webhooks", "list"],
            capability: LIST,
            input: list_input_schema,
            output: list_output_schema,
            handler: Handler::Read(&Read::List),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: GET_EXCHANGE,
            title: "Get API exchange",
            summary: "Inspect metadata for one incoming or outgoing HTTP API exchange by id.",
            keywords: &["api", "exchange", "http", "integration", "metadata"],
            capability: LIST,
            input: id_input_schema,
            output: summary_schema,
            handler: Handler::Read(&Read::Get),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: PAYLOAD_EXCHANGE,
            title: "Inspect API exchange payload",
            summary: "Read the redacted request and response headers and body previews for one API exchange.",
            keywords: &["api", "exchange", "payload", "headers", "body", "integration"],
            capability: PAYLOAD,
            input: id_input_schema,
            output: payload_output_schema,
            handler: Handler::Read(&Read::Payload),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: DELETE_EXCHANGE,
            title: "Delete API exchange",
            summary: "Permanently delete one API exchange record and any retained payload with a metadata audit entry.",
            keywords: &["api", "exchange", "delete", "remove", "integration"],
            capability: DELETE,
            input: id_input_schema,
            output: delete_output_schema,
            handler: Handler::SafeWrite(&Write::Delete),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[],
}) }

inventory::submit! { Contribution::new(PAGE_WRITES, PAGES_SERVICE, provenance!(), &PageWrites {
    service: PAGES_SERVICE,
    contracts: &[
        ("grid", "base.grid.view.save"),
        ("grid", "base.grid.view.delete"),
        (DELETE_EVENT, DELETE_EXCHANGE),
    ],
    pending: Pending::None,
}) }

pub(crate) async fn delete_from_page(
    contracts: &PageContracts,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    id: &str,
) -> Result<()> {
    let call = Call {
        scope,
        credential,
        service: PAGES_SERVICE,
        event: DELETE_EVENT,
        contract: DELETE_EXCHANGE,
    };
    let envelope = contracts
        .submit(db, &call, json!({ "id": id }))
        .await
        .map_err(map_page_error)?;
    let deleted = envelope
        .get("result")
        .and_then(|value| value.get("deleted"))
        .and_then(Value::as_bool);
    if deleted == Some(true) {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}

fn map_page_error(error: AgentError) -> Error {
    match error {
        AgentError::NotFound => Error::NotFound,
        AgentError::Forbidden => Error::Forbidden,
        AgentError::InvalidInput(_) => Error::Invalid,
        AgentError::Backend(error) => error,
        _ => Error::Internal,
    }
}

fn map_db_error(error: Error) -> AgentError {
    match error {
        Error::NotFound => AgentError::NotFound,
        Error::Forbidden => AgentError::Forbidden,
        other => AgentError::Backend(other),
    }
}

enum Read {
    List,
    Get,
    Payload,
}

impl ReadHandler for Read {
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
            let integration = bound()?;
            let sql = client.sql_client().await?;
            let value = match self {
                Self::List => read_list(integration, sql, scope, input).await?,
                Self::Get => {
                    let id = parse_id(input)?;
                    let summary = integration
                        .get(sql, scope, &id)
                        .await
                        .map_err(map_db_error)?;
                    summary_json(&summary)?
                }
                Self::Payload => {
                    let id = parse_id(input)?;
                    let payload = integration
                        .payload(sql, scope, &id)
                        .await
                        .map_err(map_db_error)?;
                    json!({
                        "id": id,
                        "request_headers": payload.request_headers,
                        "request_body": payload.request_body,
                        "response_headers": payload.response_headers,
                        "response_body": payload.response_body,
                    })
                }
            };
            Ok(value.into())
        })
    }
}

enum Write {
    Delete,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/system/api-exchanges"))
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            if !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
            Ok(())
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let integration = bound()?;
            let sql = client.sql_client().await?;
            authorize_key(sql, scope, LIST)
                .await
                .map_err(map_db_error)?;
            authorize_key(sql, scope, DELETE)
                .await
                .map_err(map_db_error)?;
            let id = parse_id(input)?;
            let summary = integration
                .get(sql, scope, &id)
                .await
                .map_err(map_db_error)?;
            if !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
            let mut value = summary_json(&summary)?;
            let status_text = summary
                .response_status
                .map_or_else(String::new, |status| format!(" (HTTP {status})"));
            value["consequence"] = json!(format!(
                "Exchange {} ({} {} on {}{}) and any retained payload will be permanently deleted.",
                summary.id, summary.direction, summary.operation, summary.system, status_text
            ));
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
            let integration = bound()?;
            let id = parse_id(input)?;
            let summary = integration
                .delete_in_tx(tx, scope, &id)
                .await
                .map_err(map_db_error)?;
            Ok(json!({
                "deleted": true,
                "id": summary.id,
                "direction": summary.direction,
                "system": summary.system,
                "operation": summary.operation,
                "outcome": summary.outcome,
            })
            .into())
        })
    }
}

async fn read_list(
    integration: &Integration,
    sql: &tokio_postgres::Client,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let direction = match input.get("direction") {
        None => Direction::Outgoing,
        Some(value) => match value.as_str() {
            Some("outgoing") => Direction::Outgoing,
            Some("incoming") => Direction::Incoming,
            _ => return Err(invalid("direction", "must be 'outgoing' or 'incoming'")),
        },
    };
    let outcome = match input.get("outcome") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parsed = value.as_str().and_then(Outcome::parse);
            if parsed.is_none() {
                return Err(invalid(
                    "outcome",
                    "must be 'success', 'refused', 'http_error', 'connection_error', or 'unknown'",
                ));
            }
            parsed
        }
    };
    let search = parse_optional_text(input, "search", 200)?;
    let actor = parse_optional_text(input, "actor", 255)?;
    let http_status = match input.get("http_status") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let status = value
                .as_i64()
                .and_then(|n| i16::try_from(n).ok())
                .filter(|&n| (100..=599).contains(&n))
                .ok_or_else(|| invalid("http_status", "must be an HTTP status from 100 to 599"))?;
            Some(status)
        }
    };
    let since = parse_timestamp(input, "since")?;
    let until = parse_timestamp(input, "until")?;
    let page = match input.get("page") {
        None => 1,
        Some(value) => value
            .as_i64()
            .filter(|&n| n >= 1)
            .ok_or_else(|| invalid("page", "must be an integer >= 1"))?,
    };
    let page_size = match input.get("page_size") {
        None => 25,
        Some(value) => value
            .as_i64()
            .filter(|n| AGENT_PAGE_SIZES.contains(n))
            .ok_or_else(|| invalid("page_size", "must be 25, 50, or 100"))?,
    };
    if page
        .checked_sub(1)
        .and_then(|prev| prev.checked_mul(page_size))
        .is_none()
    {
        return Err(invalid("page", "page offset exceeds supported range"));
    }
    let filter = Filter {
        direction,
        outcome,
        search,
        http_status,
        actor,
        since,
        until,
    };
    let result = integration
        .list(sql, scope, &filter, page, page_size)
        .await
        .map_err(map_db_error)?;
    let entries = result
        .entries
        .iter()
        .map(summary_json)
        .collect::<bilibi_agent_api::Result<Vec<_>>>()?;
    Ok(json!({
        "total_entries": result.total_entries,
        "more": result.more,
        "total_pages": result.total_pages,
        "page": result.page,
        "page_size": result.page_size,
        "entries": entries,
    }))
}

fn parse_id(input: &Value) -> bilibi_agent_api::Result<String> {
    let id = text_field(input, "id");
    if id.is_empty() || id.len() > 64 {
        return Err(invalid(
            "id",
            "must be a non-empty exchange id up to 64 characters",
        ));
    }
    Ok(id)
}

fn parse_optional_text(input: &Value, field: &str, max: usize) -> bilibi_agent_api::Result<String> {
    match input.get(field) {
        None => Ok(String::new()),
        Some(value) => {
            let Some(text) = value.as_str() else {
                return Err(invalid(field, "must be a string"));
            };
            if text.len() > max {
                return Err(invalid(field, format!("must be at most {max} bytes")));
            }
            Ok(text.to_owned())
        }
    }
}

fn parse_timestamp(input: &Value, field: &str) -> bilibi_agent_api::Result<Option<SystemTime>> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(raw) = value.as_str() else {
                return Err(invalid(field, "must be an RFC 3339 date-time string"));
            };
            let ts: Timestamp = raw
                .parse()
                .map_err(|_| invalid(field, "must be a valid RFC 3339 date-time string"))?;
            Ok(Some(SystemTime::from(ts)))
        }
    }
}

fn summary_json(summary: &Summary) -> bilibi_agent_api::Result<Value> {
    let occurred_at = Timestamp::try_from(summary.occurred_at)
        .map_err(|_| Error::Internal)?
        .to_string();
    Ok(json!({
        "id": summary.id,
        "tenant_id": summary.tenant_id,
        "direction": summary.direction,
        "system": summary.system,
        "provider": summary.provider,
        "operation": summary.operation,
        "endpoint": summary.endpoint,
        "method": summary.method,
        "host": summary.host,
        "path": summary.path,
        "response_status": summary.response_status,
        "duration_ms": summary.duration_ms,
        "outcome": summary.outcome,
        "error_class": summary.error_class,
        "owner_type": summary.owner_type,
        "owner_id": summary.owner_id,
        "correlation_id": summary.correlation_id,
        "user_id": summary.user_id,
        "impersonator_id": summary.impersonator_id,
        "connection_id": summary.connection_id,
        "agent_id": summary.agent_id,
        "run_id": summary.run_id,
        "agent_self_report": summary.agent_self_report,
        "client_identity": summary.client_identity,
        "agent_self_report_malformed": summary.agent_self_report_malformed,
        "targets": summary
            .targets
            .iter()
            .map(crate::Target::to_json)
            .collect::<Vec<_>>(),
        "occurred_at": occurred_at,
    }))
}

fn id_input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id"],
        "properties": {
            "id": {
                "type": "string",
                "maxLength": 64,
                "description": "Public exchange identifier returned by base.integration.exchange.list."
            }
        }
    })
}

fn list_input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "direction": {
                "type": "string",
                "enum": ["outgoing", "incoming"],
                "description": "Filter by direction ('outgoing' by default)."
            },
            "outcome": {
                "type": "string",
                "nullable": true,
                "enum": ["success", "refused", "http_error", "connection_error", "unknown"],
                "description": "Optional outcome filter."
            },
            "search": {
                "type": "string",
                "maxLength": 200,
                "description": "Search host, path, operation, HTTP status, user id, or agent id."
            },
            "http_status": {
                "type": "integer",
                "nullable": true,
                "minimum": 100,
                "maximum": 599,
                "description": "Optional exact HTTP status code."
            },
            "actor": {
                "type": "string",
                "maxLength": 255,
                "description": "Optional exact user id or agent id filter."
            },
            "since": {
                "type": "string",
                "nullable": true,
                "format": "date-time",
                "description": "Inclusive lower bound UTC RFC 3339 timestamp."
            },
            "until": {
                "type": "string",
                "nullable": true,
                "format": "date-time",
                "description": "Exclusive upper bound UTC RFC 3339 timestamp."
            },
            "page": {
                "type": "integer",
                "minimum": 1,
                "description": "1-based page number (default 1)."
            },
            "page_size": {
                "type": "integer",
                "enum": [25, 50, 100],
                "description": "Results per page (default 25; AI Connect caps page_size at 100)."
            }
        }
    })
}

fn target_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["operation", "count"],
        "properties": {
            "operation": { "type": "string" },
            "kind": { "type": "string", "nullable": true },
            "count": { "type": "integer", "minimum": 0 },
            "id": { "type": "string", "nullable": true }
        }
    })
}

fn summary_schema() -> Value {
    json!({
        "type": "object",
        "required": [
            "id",
            "direction",
            "system",
            "operation",
            "endpoint",
            "path",
            "outcome",
            "agent_self_report_malformed",
            "targets",
            "occurred_at"
        ],
        "properties": {
            "id": { "type": "string" },
            "tenant_id": { "type": "integer", "nullable": true },
            "direction": { "type": "string" },
            "system": { "type": "string" },
            "provider": { "type": "string", "nullable": true },
            "operation": { "type": "string" },
            "endpoint": { "type": "string" },
            "method": { "type": "string", "nullable": true },
            "host": { "type": "string", "nullable": true },
            "path": { "type": "string" },
            "response_status": { "type": "integer", "nullable": true },
            "duration_ms": { "type": "integer", "nullable": true },
            "outcome": { "type": "string" },
            "error_class": { "type": "string", "nullable": true },
            "owner_type": { "type": "string", "nullable": true },
            "owner_id": { "type": "integer", "nullable": true },
            "correlation_id": { "type": "string", "nullable": true },
            "user_id": { "type": "integer", "nullable": true },
            "impersonator_id": { "type": "integer", "nullable": true },
            "connection_id": { "type": "string", "nullable": true },
            "agent_id": { "type": "string", "nullable": true },
            "run_id": { "type": "string", "nullable": true },
            "agent_self_report": { "type": "string", "nullable": true },
            "client_identity": { "type": "string", "nullable": true },
            "agent_self_report_malformed": { "type": "boolean" },
            "targets": { "type": "array", "items": target_schema() },
            "occurred_at": { "type": "string", "format": "date-time" }
        }
    })
}

fn list_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["total_entries", "more", "total_pages", "page", "page_size", "entries"],
        "properties": {
            "total_entries": { "type": "integer" },
            "more": { "type": "boolean" },
            "total_pages": { "type": "integer" },
            "page": { "type": "integer" },
            "page_size": { "type": "integer" },
            "entries": { "type": "array", "items": summary_schema() }
        }
    })
}

fn payload_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id"],
        "properties": {
            "id": { "type": "string" },
            "request_headers": { "type": ["object", "null"] },
            "request_body": { "type": ["object", "null"] },
            "response_headers": { "type": ["object", "null"] },
            "response_body": { "type": ["object", "null"] }
        }
    })
}

fn delete_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["deleted", "id", "direction", "system", "operation", "outcome"],
        "properties": {
            "deleted": { "type": "boolean" },
            "id": { "type": "string" },
            "direction": { "type": "string" },
            "system": { "type": "string" },
            "operation": { "type": "string" },
            "outcome": { "type": "string" }
        }
    })
}
