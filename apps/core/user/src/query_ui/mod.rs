//! Saved-query screens compose shared UI; SQL execution stays in C9's service.
mod detail;
mod index;
mod view;

use crate::{
    database_queries::{self as queries, QueryError, QueryService},
    query_operations as operations,
};
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as AgentError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES},
    Contribution, Provenance,
};
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest},
    ConfirmDialog, ConfirmPhrase, Html, ListSpec, ListState, StatusKind,
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

pub(super) const ROOT: &str = "/admin/system/database-queries";
/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Save SQL queries and browse their results.";
const SERVICE: &str = "core/user.query-pages";
pub(super) const SIZES: [u64; 4] = [25, 50, 100, 300];

inventory::submit! { Contribution::new(ROUTES, "core/user.database-queries.index", Provenance {
    module: "core/user", source: file!(), line: line!(),
}, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method: Method::Get, path: ROOT, service: SERVICE, operation: "index",
    access: Access::OperatorCapability(queries::LIST), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/user.database-queries.detail", Provenance {
    module: "core/user", source: file!(), line: line!(),
}, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method: Method::Get, path: "/admin/system/database-queries/{slug}", service: SERVICE, operation: "detail",
    access: Access::OperatorCapability(queries::LIST), framed: true,
}) }

inventory::submit! { Contribution::new(PAGE_WRITES, SERVICE, Provenance {
    module: "core/user", source: file!(), line: line!(),
}, &PageWrites {
    service: SERVICE,
    contracts: &[
        ("save", operations::CREATE),
        ("save", operations::UPDATE),
        ("duplicate", operations::DUPLICATE),
        ("request_delete", operations::DELETE),
        ("delete", operations::DELETE),
    ],
    pending: Pending::None,
}) }

bilibi_menu::contribute!(
    "core/user",
    bilibi_menu::MenuItem::page("admin.system.database-query", "Database queries", ROOT)
        .under("admin.system.database")
        .icon("circle-stack")
        .requires(bilibi_menu::Requirement::Capability(queries::LIST))
        .order(20)
);

#[derive(Clone)]
pub(crate) struct Pages {
    pub views: Arc<bilibi_grid::PageViews>,
    pub queries: Arc<QueryService>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
impl Pages {
    async fn write(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> bilibi_agent_api::Result<Value> {
        let call = Call {
            scope,
            credential,
            service: SERVICE,
            event,
            contract,
        };
        if contract == operations::DELETE {
            self.contracts
                .commit(db, &call, input)
                .await
                .map(|reply| reply["results"][0]["result"]["result"].clone())
        } else {
            self.contracts
                .submit(db, &call, input)
                .await
                .map(|reply| reply["result"].clone())
        }
    }
    async fn review_delete(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        id: i64,
        version: i64,
    ) -> bilibi_agent_api::Result<DeleteTarget> {
        let call = Call {
            scope,
            credential,
            service: SERVICE,
            event: "request_delete",
            contract: operations::DELETE,
        };
        let mut reply = self
            .contracts
            .preview(db, &call, target(id, version))
            .await?;
        if reply["valid"] == true {
            serde_json::from_value(reply["results"][0]["preview"]["result"]["query"].take())
                .map_err(|_| Error::Internal.into())
        } else {
            Err(AgentError::PlanRejected(reply["results"].clone()))
        }
    }
    async fn editor(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        bilibi_authz::authorize_operator(&**client, scope, queries::LIST).await?;
        Ok(bilibi_authz::decide(&**client, scope, queries::EDIT)
            .await?
            .allowed)
    }
    /// The mounted state and, for a query page, its document title: "New
    /// Query" for `_new` and the saved query's name otherwise.
    async fn state(
        &self,
        request: &mut PageRequest<'_, Scope>,
    ) -> Result<(Box<dyn LiveState<Scope, Error>>, Option<String>)> {
        let scope = request.scope.ok_or(Error::Unauthorized)?;
        self.editor(request.db, scope).await?;
        match request.operation {
            "index" => Ok((
                Box::new(index::Index::new(self.clone(), request.query)?),
                None,
            )),
            "detail" => {
                let detail = detail::Detail::load(
                    request.db,
                    self.clone(),
                    scope,
                    request.path.get("slug").ok_or(Error::NotFound)?,
                    request.query,
                )
                .await?;
                let title = match &detail.saved {
                    Some(saved) => saved.draft.name.clone(),
                    None => "New query".into(),
                };
                Ok((Box::new(detail), Some(title)))
            }
            _ => Err(Error::NotFound),
        }
    }
}
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        // A query page is titled "New Query" or the query's name (PageBody.title).
        (operation == "index").then_some("Database queries")
    }
    fn render<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let (mut state, title) = self.state(&mut request).await?;
            let body = state
                .update(bilibi_ui::page::LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: bilibi_ui::page::LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move { Ok(Some(self.state(&mut request).await?.0)) })
    }
}
fn fragment<T: askama::Template>(value: &T) -> Result<Html> {
    Html::render(value).map_err(|_| Error::Internal)
}
fn parse(query: &HashMap<String, String>, spec: Arc<ListSpec>) -> Result<ListState> {
    ListState::parse(query, spec).map_err(|_| Error::Internal)
}
fn database_error(error: QueryError) -> Error {
    match error {
        QueryError::Other(error) => error,
        QueryError::Validation { .. } => Error::Invalid,
    }
}
fn write_message(error: AgentError, action: &str) -> Result<String> {
    let error = match error {
        AgentError::PlanRejected(results) => match results[0]["error"]["code"].as_str() {
            Some("missing_capability") => AgentError::Forbidden,
            Some("not_found") => AgentError::NotFound,
            Some("rejected") if results[0]["error"]["reason"] == "record_changed" => {
                Error::Conflict.into()
            }
            _ => Error::Internal.into(),
        },
        error => error,
    };
    match error {
        AgentError::InvalidInput(fields) => Ok(fields
            .into_iter()
            .flat_map(|(field, messages)| {
                messages
                    .into_iter()
                    .map(move |message| format!("{field} {message}"))
            })
            .collect::<Vec<_>>()
            .join(". ")),
        AgentError::Backend(Error::Conflict | Error::Stale { .. }) => {
            Ok(bilibi_ui::stale_record().into())
        }
        AgentError::Forbidden | AgentError::Backend(Error::Forbidden) => {
            Ok(bilibi_ui::forbidden("change saved queries"))
        }
        AgentError::NotFound => Ok("That query no longer exists.".into()),
        AgentError::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
            Err(error)
        }
        _ => Ok(format!("Could not {action} the query. Try again.")),
    }
}
#[derive(serde::Deserialize)]
struct DeleteTarget {
    id: i64,
    version: i64,
    name: String,
}

impl DeleteTarget {
    fn matches_confirmation(&self, key: Option<&str>) -> bool {
        key == Some(rendered_key(self.id, self.version).as_str())
    }
}

fn rendered_key(id: i64, version: i64) -> String {
    format!("{id}:{version}")
}

fn rendered_target(value: Option<&str>) -> Result<(i64, i64)> {
    let (id, version) = value
        .and_then(|value| value.split_once(':'))
        .ok_or(Error::Invalid)?;
    let id = bilibi_ui::params::positive_id(Some(id)).ok_or(Error::Invalid)?;
    let version = bilibi_ui::params::positive_id(Some(version)).ok_or(Error::Invalid)?;
    Ok((id, version))
}

fn target(id: i64, version: i64) -> Value {
    json!({"query_id":id,"version":version})
}
fn saved_path(result: &Value) -> Result<String> {
    result["path"]
        .as_str()
        .map(str::to_owned)
        .ok_or(Error::Internal)
}
fn values(value: &serde_json::Value) -> HashMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.into())))
        .collect()
}

// Saved-query detail fields; result rows have their own dynamic schema.
bilibi_ui::record_fields! { "core/user", pub(crate) mod fields {
    NAME: bilibi_ui::RecordField::new("name", "Label", bilibi_ui::RecordFieldType::String),
    DESCRIPTION: bilibi_ui::RecordField::new("description", "Description", bilibi_ui::RecordFieldType::String).excluded("Long text"),
    SQL: bilibi_ui::RecordField::new("sql_query", "SQL query", bilibi_ui::RecordFieldType::String).excluded("Long text"),
    CREATED: bilibi_ui::RecordField::new("created_at", "Created", bilibi_ui::RecordFieldType::DateTime),
    UPDATED: bilibi_ui::RecordField::new("updated_at", "Updated", bilibi_ui::RecordFieldType::DateTime),
} }
