//! Shared reviewed writes for the operator's own saved queries.
use crate::database_queries::{self as queries, QueryError, QueryInput, QueryKey, QueryService};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::GenericClient;

const LIST: &str = "core.user.database_query.list";
pub(super) const CREATE: &str = "core.user.database_query.create";
pub(super) const UPDATE: &str = "core.user.database_query.update";
pub(super) const DUPLICATE: &str = "core.user.database_query.duplicate";
pub(super) const DELETE: &str = "core.user.database_query.delete";

static QUERIES: OnceLock<Arc<QueryService>> = OnceLock::new();

pub(super) fn bind(service: Arc<QueryService>) -> bilibi_module_registry::Result<()> {
    QUERIES.set(service).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate query operation binding".into())
    })
}

fn service() -> bilibi_database::Result<&'static QueryService> {
    QUERIES.get().map(Arc::as_ref).ok_or(Error::Internal)
}

fn refusal(error: QueryError) -> AgentError {
    match error {
        QueryError::Validation { field, message } => invalid(field, message),
        QueryError::Other(Error::Forbidden) => AgentError::Forbidden,
        QueryError::Other(Error::NotFound) => AgentError::NotFound,
        QueryError::Other(error) => error.into(),
    }
}

fn receipt(query: &queries::SavedQuery) -> Value {
    json!({
        "id": query.id,
        "version": query.version,
        "name": query.name,
        "slug": query.slug,
        "path": format!("{}/{}", crate::query_ui::ROOT, query.slug),
    })
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/user"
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
            let page = service()?
                .list(
                    db,
                    scope,
                    &queries::ListQuery {
                        search: input["search"].as_str().unwrap_or_default().into(),
                        page: input["page"].as_i64().unwrap_or(1),
                        ..Default::default()
                    },
                )
                .await
                .map_err(refusal)?;
            let entries: Vec<_> = page.entries.iter().map(receipt).collect();
            Ok(
                json!({"entries": entries, "total": page.total, "page": page.page,
                "last_page": page.last_page})
                .into(),
            )
        })
    }
}

enum Write {
    Create,
    Update,
    Duplicate,
    Delete,
}

impl Write {
    async fn preview_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        service()?.write_gate(client, scope).await?;
        if matches!(self, Self::Create) {
            let draft = draft(input)?;
            draft.validate().map_err(refusal)?;
            return Ok(json!({"new": draft}).into());
        }
        let (key, version) = target(input)?;
        let old = queries::versioned(client, scope, key, Some(version), false)
            .await
            .map_err(refusal)?;
        let preview = match self {
            Self::Create => unreachable!(),
            Self::Update => {
                let proposed = draft(input)?;
                proposed.validate().map_err(refusal)?;
                json!({"query": receipt(&old), "old": old.input(), "new": proposed})
            }
            Self::Duplicate => {
                let mut copy = json!(old.copy_input());
                copy["icon"] = json!(old.icon);
                json!({"source": receipt(&old), "new": copy})
            }
            Self::Delete => json!({
                "query": receipt(&old),
                "consequence": format!("Delete the saved query “{}”.", old.name),
            }),
        };
        Ok(preview.into())
    }
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "core/user"
    }

    fn requires_work_company(&self) -> bool {
        false
    }

    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Create | Self::Duplicate).then_some(bilibi_agent_api::CreatedRecord {
            kind: "user_database_query",
            id_pointer: "/id",
        })
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => self.preview_on(tx, scope, input).await,
                None => {
                    self.preview_on(client.sql_client().await?, scope, input)
                        .await
                }
            }
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let queries = service()?;
            let saved = match self {
                Self::Create => queries.create_in(tx, scope, &draft(input)?).await,
                Self::Update => {
                    let (key, version) = target(input)?;
                    queries
                        .update_in(tx, scope, key, version, &draft(input)?)
                        .await
                }
                Self::Duplicate => {
                    let (key, version) = target(input)?;
                    queries.duplicate_in(tx, scope, key, Some(version)).await
                }
                Self::Delete => {
                    let (key, version) = target(input)?;
                    let deleted = queries
                        .delete_in(tx, scope, key, version)
                        .await
                        .map_err(refusal)?;
                    return Ok(json!({"id": deleted.id, "deleted": true}).into());
                }
            }
            .map_err(refusal)?;
            let result = if matches!(self, Self::Create | Self::Update) {
                json!({
                    "id": saved.id,
                    "version": saved.version,
                    "slug": saved.slug,
                    "path": format!("{}/{}", crate::query_ui::ROOT, saved.slug),
                    "draft": saved.input(),
                })
            } else {
                receipt(&saved)
            };
            Ok(result.into())
        })
    }
}

fn draft(input: &Value) -> bilibi_agent_api::Result<QueryInput> {
    let mut fields = input.as_object().ok_or(Error::Invalid)?.clone();
    fields.remove("query_id");
    fields.remove("version");
    serde_json::from_value(Value::Object(fields)).map_err(|_| Error::Invalid.into())
}

fn target(input: &Value) -> bilibi_agent_api::Result<(QueryKey<'_>, i64)> {
    let id = input["query_id"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or(Error::Invalid)?;
    let version = input["version"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or(Error::Invalid)?;
    Ok((QueryKey::Id(id), version))
}

fn list_input() -> Value {
    json!({"type":"object","properties":{
        "search":{"type":"string","maxLength":queries::SEARCH_LIMIT},
        "page":{"type":"integer","minimum":1}
    }})
}

fn create_input() -> Value {
    json!({"type":"object","required":["name","sql_query"],"properties":{
        "name":crate::query_ui::fields::NAME.input(json!({"maxLength":150})),
        "sql_query":crate::query_ui::fields::SQL.input(json!({"maxLength":100000})),
        "description":crate::query_ui::fields::DESCRIPTION.input(json!({"maxLength":100000}))
    }})
}

fn update_input() -> Value {
    let mut schema = create_input();
    schema["required"] = json!(["query_id", "version", "name", "sql_query"]);
    schema["properties"]["query_id"] = json!({"type":"integer","minimum":1});
    schema["properties"]["version"] = json!({"type":"integer","minimum":1});
    schema
}

fn target_input() -> Value {
    json!({"type":"object","required":["query_id","version"],"properties":{
        "query_id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1}
    }})
}

fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/user.database-query", Provenance {
    module: "core/user", source: file!(), line: line!(),
}, &Definitions { operations: &[
    Operation { key: LIST, title: "List my saved queries",
        summary: "Find the IDs and versions of your saved database queries by label or description. Each page holds up to 25 queries.",
        keywords: &["saved query", "database"], capability: queries::LIST, input: list_input, output,
        handler: Handler::Read(&List), channels: Channels::Every, step_up: &[] },
    Operation { key: CREATE, title: "Save a new database query",
        summary: "Save SQL under a label in your own query list. Saving does not run the query.",
        keywords: &["saved query", "database"], capability: queries::EDIT, input: create_input, output,
        handler: Handler::SafeWrite(&Write::Create), channels: Channels::Every, step_up: &[] },
    Operation { key: UPDATE, title: "Save changes to a database query",
        summary: "Replace the saved values for one of your queries. Use the ID and version from core.user.database_query.list.",
        keywords: &["saved query", "database"], capability: queries::EDIT, input: update_input, output,
        handler: Handler::SafeWrite(&Write::Update), channels: Channels::Every, step_up: &[] },
    Operation { key: DUPLICATE, title: "Duplicate a database query",
        summary: "Save a separate copy of one of your queries. Use the ID and version from core.user.database_query.list.",
        keywords: &["saved query", "database"], capability: queries::EDIT, input: target_input, output,
        handler: Handler::SafeWrite(&Write::Duplicate), channels: Channels::Every, step_up: &[] },
    Operation { key: DELETE, title: "Delete a saved database query",
        summary: "Delete one of your saved queries. Use the ID and version from core.user.database_query.list.",
        keywords: &["saved query", "database"], capability: queries::EDIT, input: target_input, output,
        handler: Handler::SafeWrite(&Write::Delete), channels: Channels::Every, step_up: &[] },
], guides: &[] }) }
