//! Current page context for AI Chat: captures what page or record the staff
//! person is viewing (workspace tile or standalone tab), re-checks route
//! authorization against the live `Scope`, and exposes `core.agent.chat.current_page`.
use crate::contributions::CHAT_VIEW;
use crate::{tenant_switch, AgentAccess};
use bilibi_agent_api::{
    json::Output, Channels, Definitions, Error as AgentError, Handler, Operation, OperationFuture,
    ReadHandler, DEFINITIONS,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_records::Reference;
use bilibi_tenancy::{Channel, ProofClient, Scope};
use bilibi_tiling::{admit_page, current_view, page_target, Admit};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use tokio_postgres::GenericClient;

pub const CURRENT_PAGE: &str = "core.agent.chat.current_page";
const ANCHOR: &str = "/ai/chat";
const MAX_FILTERS: usize = 20;
const MAX_FILTER_KEY_LEN: usize = 64;
const MAX_FILTER_VALUE_LEN: usize = 256;
const MAX_OPEN_TILES: usize = 12;

const STRIPPED_QUERY_KEYS: &[&str] = &[
    "return_to",
    "t",
    "open",
    "beside",
    "focus",
    "inplace",
    "framed",
    "token",
    "code",
    "state",
    "secret",
    "password",
];

const AGENT_ONLY: Channels = Channels::Only {
    channels: &[Channel::Api, Channel::Mcp],
    reason: "Returns the page or record the person is currently viewing for the calling AI bot.",
};

static ACCESS: OnceLock<Arc<AgentAccess>> = OnceLock::new();

pub(crate) fn bind(access: Arc<AgentAccess>) -> bilibi_module_registry::Result<()> {
    ACCESS
        .set(access)
        .map_err(|_| RegistryError::Service("duplicate current-page binding".into()))
}

fn access() -> bilibi_agent_api::Result<&'static Arc<AgentAccess>> {
    ACCESS
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

/// Sanitized, route-authorized summary of what the staff person is viewing.
/// Never carries untrusted DOM text or record body content.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company_id: Option<i64>,
    pub path: String,
    pub pathname: String,
    pub record_kind: Option<String>,
    pub record_id: Option<String>,
    pub filters: BTreeMap<String, String>,
    pub in_workspace: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_tiles: Vec<OpenTileContext>,
}

/// One non-chat tile open alongside the main page in a workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenTileContext {
    pub path: String,
    pub pathname: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    pub focused: bool,
}

struct LiveAdmitter {
    capabilities: BTreeSet<&'static str>,
    operator: bool,
    owner: bool,
}

impl LiveAdmitter {
    async fn load(client: &(impl GenericClient + ProofClient), scope: &Scope) -> Result<Self> {
        let capabilities = effective_capabilities(client, scope).await?;
        let operator = match bilibi_tenancy::prove_operator(client, scope).await {
            Ok(_) => true,
            Err(Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        let owner = match bilibi_tenancy::prove_owner(client, scope).await {
            Ok(_) => true,
            Err(Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        Ok(Self {
            capabilities,
            operator,
            owner,
        })
    }

    fn admits(&self, pathname: &str) -> bool {
        admit_page(&self.capabilities, self.operator, self.owner, pathname) == Admit::Open
    }
}

fn clean_component(value: &str, max_len: usize) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Splits a same-origin page path into `(clean_path, pathname, filters)`,
/// stripping workspace/internal/credential query parameters and bounding size.
pub(crate) fn sanitize_path(raw: &str) -> Option<(String, String, BTreeMap<String, String>)> {
    if !page_target(raw) {
        return None;
    }
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    let (pathname, query_opt) = match without_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (without_fragment, None),
    };
    if !page_target(pathname) {
        return None;
    }
    let mut filters = BTreeMap::new();
    if let Some(query) = query_opt {
        for (raw_key, raw_value) in url::form_urlencoded::parse(query.as_bytes()) {
            if filters.len() >= MAX_FILTERS {
                break;
            }
            let Some(key) = clean_component(&raw_key, MAX_FILTER_KEY_LEN) else {
                continue;
            };
            let lower = key.to_ascii_lowercase();
            if STRIPPED_QUERY_KEYS.contains(&lower.as_str()) {
                continue;
            }
            let Some(value) = clean_component(&raw_value, MAX_FILTER_VALUE_LEN) else {
                continue;
            };
            filters.insert(key, value);
        }
    }
    let clean_path = if filters.is_empty() {
        pathname.to_owned()
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &filters {
            ser.append_pair(k, v);
        }
        format!("{pathname}?{}", ser.finish())
    };
    Some((clean_path, pathname.to_owned(), filters))
}

impl AgentAccess {
    /// The page this person has open beside the chat, in the company they work
    /// in now. `None` for a session that is not the person's own.
    fn viewed_page(&self, scope: &Scope, framed: bool) -> Option<bilibi_tiling::CurrentView> {
        if scope.impersonator().is_some()
            || scope.setup_operator().is_some()
            || scope.principal().is_some()
        {
            return None;
        }
        current_view(scope.tenant(), scope.user(), ANCHOR, framed)
            .filter(|view| view.company == scope.current_company().map(|id| id.get()))
    }

    /// The record on that page. A name still goes through
    /// [`bilibi_records::Records::resolve`], which checks access.
    pub(crate) fn viewed_record(&self, scope: &Scope, framed: bool) -> Option<Reference> {
        let view = self.viewed_page(scope, framed)?;
        let (_, pathname, _) = sanitize_path(&view.path)?;
        let (kind, id) = self.records.record_on_path(&pathname)?;
        Some(Reference::new(kind, id))
    }

    /// Captures and route-authorizes the page the staff person is currently
    /// viewing in `scope.tenant()`, enriched with `Records::record_on_path`.
    pub(crate) async fn capture_page_context(
        &self,
        client: &(impl GenericClient + ProofClient),
        scope: &Scope,
        framed: bool,
    ) -> Result<Option<PageContext>> {
        let Some(view) = self.viewed_page(scope, framed) else {
            return Ok(None);
        };
        let admitter = LiveAdmitter::load(client, scope).await?;
        let Some((clean_path, pathname, filters)) = sanitize_path(&view.path) else {
            return Ok(None);
        };
        if !admitter.admits(&pathname) {
            return Ok(None);
        }
        let (record_kind, record_id) = match self.records.record_on_path(&pathname) {
            Some((kind, id)) => (Some(kind.to_owned()), Some(id)),
            None => (None, None),
        };
        let mut open_tiles = Vec::new();
        for tile in view.open_tiles.into_iter().take(MAX_OPEN_TILES) {
            let Some((tile_path, tile_pathname, _)) = sanitize_path(&tile.path) else {
                continue;
            };
            if !admitter.admits(&tile_pathname) {
                continue;
            }
            let (t_kind, t_id) = match self.records.record_on_path(&tile_pathname) {
                Some((kind, id)) => (Some(kind.to_owned()), Some(id)),
                None => (None, None),
            };
            open_tiles.push(OpenTileContext {
                path: tile_path,
                pathname: tile_pathname,
                record_kind: t_kind,
                record_id: t_id,
                focused: tile.focused,
            });
        }
        Ok(Some(PageContext {
            company_id: view.company,
            path: clean_path,
            pathname,
            record_kind,
            record_id,
            filters,
            in_workspace: view.in_workspace,
            open_tiles,
        }))
    }

    /// Re-checks a stored `page_context` JSON value against the receiving bot's
    /// live `Scope` before delivering it via push or `chat_next`. Drops any
    /// page or tile the bot's live scope is no longer admitted to view.
    pub(crate) async fn filter_page_context_for_scope(
        &self,
        client: &(impl GenericClient + ProofClient),
        scope: &Scope,
        stored: Option<Value>,
    ) -> Result<Option<Value>> {
        let Some(raw) = stored else {
            return Ok(None);
        };
        let Ok(mut ctx) = serde_json::from_value::<PageContext>(raw) else {
            return Ok(None);
        };
        let expected_company = scope.current_company().map(|id| id.get());
        if ctx.company_id != expected_company {
            return Ok(None);
        }
        let admitter = LiveAdmitter::load(client, scope).await?;
        if !page_target(&ctx.pathname) || !admitter.admits(&ctx.pathname) {
            return Ok(None);
        }
        ctx.open_tiles
            .retain(|tile| page_target(&tile.pathname) && admitter.admits(&tile.pathname));
        Ok(serde_json::to_value(ctx).ok())
    }
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "available",
            "tenant_id",
            "tenant_name",
            "company_id",
            "path",
            "pathname",
            "record_kind",
            "record_id",
            "filters",
            "in_workspace",
            "open_tiles"
        ],
        "properties": {
            "available": { "type": "boolean" },
            "tenant_id": { "type": "integer" },
            "tenant_name": { "type": "string" },
            "company_id": { "type": ["integer", "null"] },
            "path": { "type": ["string", "null"] },
            "pathname": { "type": ["string", "null"] },
            "record_kind": { "type": ["string", "null"] },
            "record_id": { "type": ["string", "null"] },
            "filters": {
                "type": "object",
                "additionalProperties": { "type": "string" }
            },
            "in_workspace": { "type": "boolean" },
            "open_tiles": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "pathname", "focused"],
                    "properties": {
                        "path": { "type": "string" },
                        "pathname": { "type": "string" },
                        "record_kind": { "type": ["string", "null"] },
                        "record_id": { "type": ["string", "null"] },
                        "focused": { "type": "boolean" }
                    }
                }
            }
        }
    })
}

struct CurrentPage;

impl ReadHandler for CurrentPage {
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
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            if scope.agent().is_none() || scope.impersonator().is_some() {
                return Err(AgentError::Forbidden);
            }
            let access = access()?;
            let client = db
                .get()
                .await
                .map_err(Error::from)
                .map_err(AgentError::Backend)?;
            if !tenant_switch::is_enabled_for_request(&**client, &access.settings, scope.tenant())
                .await
                .map_err(AgentError::Backend)?
            {
                return Err(AgentError::Forbidden);
            }
            let page = access
                .capture_page_context(&**client, scope, false)
                .await
                .map_err(AgentError::Backend)?;
            match page {
                Some(ctx) => Ok(Output::from(json!({
                    "available": true,
                    "tenant_id": scope.tenant(),
                    "tenant_name": scope.tenant_name,
                    "company_id": ctx.company_id,
                    "path": ctx.path,
                    "pathname": ctx.pathname,
                    "record_kind": ctx.record_kind,
                    "record_id": ctx.record_id,
                    "filters": ctx.filters,
                    "in_workspace": ctx.in_workspace,
                    "open_tiles": ctx.open_tiles,
                }))),
                None => Ok(Output::from(json!({
                    "available": false,
                    "tenant_id": scope.tenant(),
                    "tenant_name": scope.tenant_name,
                    "company_id": scope.current_company().map(|id| id.get()),
                    "path": Value::Null,
                    "pathname": Value::Null,
                    "record_kind": Value::Null,
                    "record_id": Value::Null,
                    "filters": {},
                    "in_workspace": false,
                    "open_tiles": [],
                }))),
            }
        })
    }
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.chat.current_page",
        Provenance { module: "core/agent", source: file!(), line: line!() },
        &Definitions {
            operations: &[Operation {
                key: CURRENT_PAGE,
                title: "Read the page the person is viewing",
                summary: "Return the Bilibi page path, record kind and ID, active filters, and open workspace tiles the person is currently viewing in this tenant. Useful when the person messages you from your own app outside Bilibi.",
                keywords: &["current page", "context", "workspace", "record", "chat", "AI bot"],
                capability: CHAT_VIEW,
                input: input_schema,
                output: output_schema,
                handler: Handler::Read(&CurrentPage),
                channels: AGENT_ONLY,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}
