//! Read operations for the AI Interactions pages. The same list capability
//! and the same facade scoping as the pages: the AI sees the metadata the
//! person can open, and no prompt or reply text (the log stores none).
use crate::{Ai, Filter, Interaction, Outcome, LIST};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    DEFINITIONS,
};
use bilibi_database::Error;
use bilibi_module_registry::{Contribution, Provenance, Ready, RegistryError};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const LIST_INTERACTIONS: &str = "base.ai.interaction.list";
pub const GET_INTERACTION: &str = "base.ai.interaction.get";

static BOUND: std::sync::OnceLock<Arc<Ai>> = std::sync::OnceLock::new();

fn bound() -> bilibi_agent_api::Result<&'static Arc<Ai>> {
    BOUND.get().ok_or_else(|| Error::Internal.into())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: crate::MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Ready {
    module: crate::MODULE,
    check: |services| BOUND
        .set(services.get(crate::SERVICE)?)
        .map_err(|_| RegistryError::Service("duplicate AI interactions binding".into())),
} }

inventory::submit! { Contribution::new(DEFINITIONS, crate::MODULE, provenance!(), &Definitions {
    operations: &[
        Operation {
            key: LIST_INTERACTIONS,
            title: "List AI interactions",
            summary: "List AI call metadata the signed-in person can open. No prompt or reply text is stored.",
            keywords: &["ai", "interaction", "interactions", "model", "provider", "list"],
            capability: LIST,
            input: list_input,
            output: list_output,
            handler: Handler::Read(&Read::List),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: GET_INTERACTION,
            title: "Get AI interaction",
            summary: "Read one AI call's metadata by id, the same row the AI Interactions page shows. No prompt or reply text.",
            keywords: &["ai", "interaction", "model", "provider"],
            capability: LIST,
            input: id_input,
            output: interaction_output,
            handler: Handler::Read(&Read::Get),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[],
}) }

enum Read {
    List,
    Get,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let ai = bound()?;
            let sql = client.sql_client().await?;
            let value = match self {
                Self::List => list(ai, sql, scope, input).await?,
                Self::Get => {
                    let id = text_id(input)?;
                    let row = ai.interaction(sql, scope, &id).await.map_err(map_db)?;
                    interaction_json(&row)
                }
            };
            Ok(value.into())
        })
    }
}

fn map_db(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        Error::Forbidden => bilibi_agent_api::Error::Forbidden,
        other => bilibi_agent_api::Error::Backend(other),
    }
}

fn text_id(input: &Value) -> bilibi_agent_api::Result<String> {
    match input["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => Ok(id.to_owned()),
        None => Err(bilibi_agent_api::invalid("id", "is required")),
    }
}

async fn list(
    ai: &Ai,
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let page = input["page"].as_i64().unwrap_or(1).clamp(1, 10_000);
    let page_size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
    let outcome = match input["outcome"].as_str().unwrap_or("").trim() {
        "" => None,
        other => Some(Outcome::parse(other).ok_or_else(|| {
            bilibi_agent_api::invalid("outcome", "must be generated or unavailable")
        })?),
    };
    let search = input["q"].as_str().unwrap_or("").trim().to_owned();
    let found = ai
        .interactions(sql, scope, &Filter { outcome, search }, page, page_size)
        .await
        .map_err(map_db)?;
    Ok(json!({
        "entries": found.entries.iter().map(interaction_json).collect::<Vec<_>>(),
        "page": found.page,
        "page_size": found.page_size,
        "total_entries": found.total_entries,
        "total_pages": found.total_pages,
        "more": found.more,
    }))
}

fn interaction_json(row: &Interaction) -> Value {
    json!({
        "id": row.id,
        "tenant_id": row.tenant_id,
        "user_id": row.user_id,
        "principal": row.principal,
        "connection_id": row.connection_id,
        "impersonator_id": row.impersonator_id,
        "company_id": row.company_id,
        "module": row.module,
        "provider": row.provider,
        "model": row.model,
        "outcome": row.outcome,
        "reason": row.reason,
        "input_characters": row.input_characters,
        "output_characters": row.output_characters,
        "duration_ms": row.duration_ms,
        "exchange_id": row.exchange_id,
        "created_at": iso(row.created_at),
    })
}

fn iso(at: SystemTime) -> String {
    Timestamp::try_from(at)
        .or_else(|_| Timestamp::try_from(UNIX_EPOCH))
        .map(|at| at.to_string())
        .unwrap_or_default()
}

fn list_input() -> Value {
    json!({"type":"object","properties":{
        "q":{"type":"string","maxLength":200,"description":"Words matched against the module, provider, model, person id or principal."},
        "outcome":{"type":"string","enum":["generated","unavailable"],"description":"Only this outcome. Omit for both."},
        "page":{"type":"integer","minimum":1},
        "page_size":{"type":"integer","minimum":1,"maximum":100}
    }})
}

fn id_input() -> Value {
    json!({"type":"object","required":["id"],"properties":{
        "id":{"type":"string","maxLength":64}
    }})
}

fn list_output() -> Value {
    json!({"type":"object","description":"The AI Interactions list: metadata only, no prompt or reply text.","properties":{
        "entries":{"type":"array","items":interaction_output()},
        "page":{"type":"integer"},
        "page_size":{"type":"integer"},
        "total_entries":{"type":"integer"},
        "total_pages":{"type":"integer"},
        "more":{"type":"boolean"}
    }})
}

fn interaction_output() -> Value {
    json!({"type":"object","description":"One AI call's metadata, as the AI Interactions page shows it. There is no prompt or reply text."})
}
