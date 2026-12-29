//! Stateless MCP protocol adapter over the one Agent API. Generic tools discover and call installed
//! operations; no transport duplicates domain handlers or permission
//! evaluation. Reads cannot call writes. Dry-run results let a host show a
//! complete review; the host waits for a human go before sending the same
//! operations to commit, which Bilibi does not attest. The host owns transport
//! negotiation, authentication and the per-sender limit; it hands a private
//! message a `Session` proven live for that request alone.
//!
//! MCP Apps: a registered [`App`] is one more tool
//! that opens a card, plus the `resources/list` and `resources/read` messages
//! that hand the host the card's HTML. The card then calls the same generic
//! tools through the host, so it adds no permission path of its own.
use crate::{
    chat::{ChatError, ChatNextInput, ChatReplyInput, ChatTransport, CHAT_MESSAGE_ID_ARGUMENT},
    plans::{PlanAuthority, PlannedOperation, Plans},
    App, AppSource, Attempt, DoorError, Error, MissingCapability, Registry, Reviews, SearchOptions,
    APP_MIME_TYPE,
};
use bilibi_database::Db;
use bilibi_system_instance::Instance;
use bilibi_tenancy::{Scope, SelfReport};
use serde_json::{json, Map, Value};

/// Supported protocol revisions, newest first; `initialize` falls back to the
/// first when the client names another.
pub const VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];
/// Global operator setting: MCP requests per sender address per minute per node.
pub const REQUESTS_PER_MINUTE: &str = "agent_api.mcp_requests_per_minute";
const NOTIFICATIONS: [&str; 2] = ["notifications/initialized", "notifications/cancelled"];
/// Generic tools; an [`App`] tool may not take one of these names.
pub const GENERIC_TOOLS: [&str; 11] = [
    "hello",
    "search",
    "describe",
    "guide",
    "read",
    "plan",
    "commit",
    "review_status",
    "review_outcome",
    "chat_next",
    "chat_reply",
];
/// JSON-RPC: the resource does not exist (MCP `resources/read`).
const RESOURCE_NOT_FOUND: i64 = -32_002;
const SELF_REPORT_INSTRUCTION: &str = "Optional `agent_self_report` (`harness/model-version-effort`): include if known, fine to leave out when unattended, never guess.";
const INSTRUCTIONS: &str = "Describe operations before calling. Batch describe and guide with keys, read with reads. On chat_waiting or 'chat waiting: N', call chat_next. Use page_context for interactive messages or core.agent.chat.current_page when asked outside chat.";
const INLINE: &str = "This client advertises MCP Apps. review_entries opens inline.";
const LINK: &str =
    "This client does not advertise MCP Apps. review_entries returns text and a browser link.";
const UNKNOWN: &str = "MCP Apps support unknown. review_entries returns both card and link.";

fn instructions(app: &str) -> String {
    format!(
        "{}\n{} {INSTRUCTIONS} {SELF_REPORT_INSTRUCTION} {app}",
        crate::REVIEW_INSTRUCTIONS,
        crate::BUSINESS_CONTEXT
    )
}

pub(crate) fn check_instructions() -> bilibi_module_registry::Result<()> {
    if [INLINE, LINK, UNKNOWN]
        .iter()
        .any(|app| instructions(app).chars().count() >= 4000)
    {
        return Err(crate::contribution_error(
            "MCP instructions must fit under 4000 characters",
        ));
    }
    Ok(())
}

/// Whether a tool accepts the optional `agent_self_report` argument: the
/// generic tools and every app tool. The host consumes it as transport
/// evidence before the tool sees its input.
pub fn takes_self_report(registry: &Registry, name: &str) -> bool {
    GENERIC_TOOLS.contains(&name) || registry.apps.contains_key(name)
}
/// The schema every tool declares for `agent_self_report`.
fn self_report_schema() -> Value {
    json!({
        "type": "string",
        "description": "Optional self-report, harness/model-version-effort in lower case (maximum 120 characters). Include if known; fine to leave out when unattended; never guess. Evidence only, never authorization."
    })
}

/// Optional chat message ID argument on non-chat tools, guarding against `tenant_moved`.
fn chat_message_id_schema() -> Value {
    json!({
        "type": "string",
        "pattern": "^[0-9a-f]{32}$",
        "description": "Optional 32-character hex chat message_id this call acts on; refused with tenant_moved if the connection now works in a different tenant than that message."
    })
}

/// A private message's proven caller: the sealed scope, the message's unit
/// of work (ADR 38) and the credential authority plans reprove inside their
/// own transaction.
pub struct Session<'a> {
    pub scope: &'a Scope,
    pub authority: &'a dyn PlanAuthority,
    /// Read-only presentation of the caller's enrolled 2FA methods.
    pub step_up: &'a bilibi_step_up::StepUp,
    pub reviews: &'a Reviews,
    /// Transport for `chat_next`, `chat_reply`, and `chat_message_id` tenant checks.
    pub chat: Option<&'a dyn ChatTransport>,
}

pub enum Outcome {
    /// A notification: no JSON-RPC reply.
    Accepted,
    /// One JSON-RPC response object, result or error.
    Reply(Value),
    /// The grant stopped proving live inside the request.
    Unauthorized,
    /// Storage failed; nothing was decided.
    Unavailable(bilibi_database::Error),
}

/// Messages every client may send before authenticating. A card's HTML is
/// public like the tool list: it holds no data and no credential, and a host
/// may fetch it before the person has signed in.
pub fn public(message: &Value) -> bool {
    matches!(
        method(message),
        Some(
            "initialize"
                | "ping"
                | "tools/list"
                | "resources/list"
                | "resources/read"
                | "notifications/initialized"
                | "notifications/cancelled"
        )
    )
}
/// The host's exchange operation label for a message.
pub fn operation(message: &Value) -> String {
    match method(message) {
        Some("tools/call") => match message.pointer("/params/name").and_then(Value::as_str) {
            Some(name) => format!("mcp.{name}"),
            None => "mcp.tools/call".into(),
        },
        Some(method) => format!("mcp.{method}"),
        None => "mcp.invalid_request".into(),
    }
}
fn method(message: &Value) -> Option<&str> {
    message.get("method").and_then(Value::as_str)
}

pub async fn dispatch(
    db: &mut Db,
    registry: &Registry,
    plans: &Plans,
    session: Option<Session<'_>>,
    message: &Value,
) -> Outcome {
    let (Some(object), Some(method)) = (message.as_object(), method(message)) else {
        return error(Value::Null, -32_600, "Invalid request");
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return error(Value::Null, -32_600, "Invalid request");
    }
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let empty = Map::new();
    let params = match object.get("params") {
        None => &empty,
        Some(Value::Object(params)) => params,
        Some(_) => return error(id, -32_602, "Invalid params"),
    };
    if !object.contains_key("id") && NOTIFICATIONS.contains(&method) {
        return Outcome::Accepted;
    }
    if !(id.is_i64() || id.is_u64() || id.is_string()) {
        return error(Value::Null, -32_600, "Invalid request");
    }
    match method {
        "initialize" => match plans.instance(db).await {
            Ok(instance) => initialize(id, params, &instance),
            Err(backend) => Outcome::Unavailable(backend),
        },
        "ping" => result(id, json!({})),
        "tools/list" => {
            if params.contains_key("cursor") {
                error(id, -32_602, "Unsupported cursor")
            } else if params.keys().any(|key| key != "_meta")
                || params.get("_meta").is_some_and(|meta| !meta.is_object())
            {
                error(id, -32_602, "Invalid params")
            } else {
                match plans.instance(db).await {
                    Ok(_) => result(id, json!({"tools": listed(registry)})),
                    Err(backend) => Outcome::Unavailable(backend),
                }
            }
        }
        "resources/list" => {
            if params.contains_key("cursor") {
                error(id, -32_602, "Unsupported cursor")
            } else {
                let resources: Vec<Value> = registry
                    .apps
                    .values()
                    .map(|app| resource_entry(app.definition, false))
                    .collect();
                result(id, json!({"resources": resources}))
            }
        }
        "resources/read" => match params.get("uri").and_then(Value::as_str) {
            Some(uri) => match registry.apps.values().find(|app| app.definition.uri == uri) {
                Some(app) => result(
                    id,
                    json!({"contents": [resource_entry(app.definition, true)]}),
                ),
                None => error(id, RESOURCE_NOT_FOUND, "Resource not found"),
            },
            None => error(id, -32_602, "Invalid params"),
        },
        "tools/call" => match params.get("name").and_then(Value::as_str) {
            Some(name) => {
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match invoke(db, registry, plans, session, name, arguments, false).await {
                    Ok(value) => {
                        let text =
                            (name == "review_entries").then(|| crate::review::text_summary(&value));
                        let note = (name == "commit"
                            || (name == "review_status"
                                && matches!(
                                    value["status"].as_str(),
                                    Some("saved" | "edited_and_saved")
                                )))
                        .then(|| crate::result_page::links_text(&value))
                        .flatten();
                        result(id, tool_result_with_note(value, false, text, note))
                    }
                    Err(Invoke::Protocol(code, message)) => error(id, code, &message),
                    Err(Invoke::Refusal(mut body)) => {
                        attach_commit_outcome(name, &mut body, false);
                        result(id, tool_result(body, true))
                    }
                    Err(Invoke::Failed(Error::Backend(bilibi_database::Error::Unauthorized))) => {
                        Outcome::Unauthorized
                    }
                    Err(Invoke::Failed(reason)) => {
                        let unknown_outcome = matches!(
                            reason,
                            Error::Backend(bilibi_database::Error::UnrecoveredTransaction(_))
                        );
                        let mut body = failure(reason);
                        attach_commit_outcome(name, &mut body, unknown_outcome);
                        result(id, tool_result(body, true))
                    }
                }
            }
            None => error(id, -32_602, "Invalid params"),
        },
        _ => error(id, -32_601, "Method not found"),
    }
}

fn initialize(id: Value, params: &Map<String, Value>, instance: &Instance) -> Outcome {
    let (Some(version), Some(Value::Object(_)), Some(Value::Object(_))) = (
        params.get("protocolVersion").and_then(Value::as_str),
        params.get("capabilities"),
        params.get("clientInfo"),
    ) else {
        return error(id, -32_602, "Invalid initialize params");
    };
    let negotiated = if VERSIONS.contains(&version) {
        version
    } else {
        VERSIONS[0]
    };
    // MCP Apps extension 2026-01-26: clients advertise support at
    // capabilities.extensions["io.modelcontextprotocol/ui"].mimeTypes.
    let app_instruction = match params
        .get("capabilities")
        .and_then(|value| value.pointer("/extensions/io.modelcontextprotocol~1ui/mimeTypes"))
    {
        Some(Value::Array(types)) if types.iter().any(|kind| kind == APP_MIME_TYPE) => INLINE,
        Some(Value::Array(_)) | None => LINK,
        Some(_) => UNKNOWN,
    };
    result(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {"tools": {"listChanged": false}, "resources": {"subscribe": false, "listChanged": false}},
            // The name every door gives this Bilibi (`Instance::server_name`):
            // its address, so a host that lists servers by name never merges
            // two deployments.
            "serverInfo": {"name": instance.server_name(), "title": format!("Bilibi at {}", instance.origin), "version": env!("CARGO_PKG_VERSION")},
            "instructions": instructions(app_instruction),
        }),
    )
}

enum Invoke {
    Protocol(i64, String),
    Failed(Error),
    /// A ready tool failure body with no Agent API error behind it.
    Refusal(Value),
}
impl From<Error> for Invoke {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}
impl From<DoorError> for Invoke {
    fn from(error: DoorError) -> Self {
        match error {
            DoorError::MissingCapability { details, .. } => {
                Self::Refusal(details.door_error_json())
            }
            DoorError::Other(error) => Self::Failed(error),
        }
    }
}
impl From<ChatError> for Invoke {
    fn from(error: ChatError) -> Self {
        match error {
            ChatError::Refusal(refusal) => {
                Self::Refusal(json!({"error": refusal.code, "message": refusal.message}))
            }
            ChatError::Unauthorized => {
                Self::Failed(Error::Backend(bilibi_database::Error::Unauthorized))
            }
            ChatError::NotFound => Self::Failed(Error::NotFound),
            ChatError::Forbidden => Self::Failed(Error::Forbidden),
            ChatError::Invalid { field, message } => Self::Failed(crate::invalid(&field, message)),
            ChatError::Backend(error) => Self::Failed(Error::Backend(error)),
        }
    }
}
/// Business refusals the tool reports as `isError`; these are storage faults.
fn storage(error: &bilibi_database::Error) -> bool {
    use bilibi_database::Error as E;
    !matches!(
        error,
        E::Forbidden
            | E::NotFound
            | E::Conflict
            | E::Stale { .. }
            | E::Invalid
            | E::Refused(_)
            | E::Unauthorized
            | E::UnrecoveredTransaction(_)
            | E::StepUpRequired { .. }
    )
}

/// Every tool call, `/mcp`'s and the review card's: a refused or failed one is
/// recorded in Base Audit.
async fn invoke(
    db: &mut Db,
    registry: &Registry,
    plans: &Plans,
    session: Option<Session<'_>>,
    name: &str,
    arguments: Value,
    trusted_card: bool,
) -> Result<Value, Invoke> {
    // A call with no session proved nothing; the edge counts those.
    let caller = session.as_ref().map(|session| session.scope);
    let named = named(name, &arguments);
    // What the call's one operation was sent.
    let input = match name {
        "read" => Some(arguments["input"].clone()),
        "plan" | "commit" => match arguments["operations"].as_array().map(Vec::as_slice) {
            Some([only]) => Some(only["input"].clone()),
            _ => None,
        },
        _ => None,
    };
    let tenant = arguments[crate::TENANT_ARGUMENT].as_i64();
    let mut result = run_tool(db, registry, plans, session, name, arguments, trusted_card).await;
    if let Some(scope) = caller {
        let keys: Vec<&str> = named.iter().map(String::as_str).collect();
        match &result {
            Ok(answer) => crate::refusal::record(db, scope, &keys, Ok(answer)).await,
            Err(Invoke::Failed(error)) => {
                crate::refusal::record(db, scope, &keys, Err(error)).await
            }
            Err(Invoke::Protocol(..)) => {
                let body = json!({"error": "invalid_request"});
                crate::refusal::record_body(db, scope, &keys, &body).await
            }
            Err(Invoke::Refusal(body)) => crate::refusal::record_body(db, scope, &keys, body).await,
        }
        let key = match (&result, keys.as_slice()) {
            (Err(Invoke::Failed(Error::UnknownOperation)), many) => many
                .iter()
                .find(|key| !registry.operations.contains_key(*key)),
            (_, [key]) => Some(key),
            _ => None,
        };
        // Guided by what the caller may do in the tenant it named. A refused
        // `tenant_id` is no fault of the operation's input, so it gets none.
        let scope = match tenant {
            Some(tenant) if result.is_err() => plans
                .seal_tenant_setup_for_door(db, scope, tenant)
                .await
                .ok(),
            _ => Some(scope.clone()),
        };
        if let (Some(key), Some(scope)) = (key, &scope) {
            let attempt = Attempt {
                key,
                input: input.as_ref(),
            };
            result = guided(db, registry, scope, attempt, result).await;
        }
    }
    result
}

/// `result` with its refusal saying what to call next. A failure the dispatcher
/// must still tell apart (storage, a lost session) passes through unchanged.
async fn guided(
    db: &mut Db,
    registry: &Registry,
    scope: &Scope,
    attempt: Attempt<'_>,
    result: Result<Value, Invoke>,
) -> Result<Value, Invoke> {
    use bilibi_database::Error as E;
    let mut body = match result {
        Err(Invoke::Refusal(body)) => body,
        Err(Invoke::Failed(Error::Backend(
            error @ (E::Unauthorized | E::UnrecoveredTransaction(_)),
        ))) => return Err(Invoke::Failed(Error::Backend(error))),
        Err(Invoke::Failed(Error::Backend(error))) if storage(&error) => {
            return Err(Invoke::Failed(Error::Backend(error)));
        }
        Err(Invoke::Failed(error)) => failure(error),
        other => return other,
    };
    if let Ok(client) = db.get().await {
        registry
            .guide_refusal(&**client, scope, attempt, &mut body)
            .await;
    }
    Err(Invoke::Refusal(body))
}

/// The input schema this installation lists for a tool, if it has one.
fn tool_input_schema(registry: &Registry, name: &str) -> Option<Value> {
    listed(registry)
        .into_iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|tool| tool.get("inputSchema").cloned())
}

/// Field errors as one sentence that names each field and its reason.
fn schema_mismatch(fields: &crate::schema::FieldErrors) -> String {
    let named: Vec<String> = fields
        .iter()
        .map(|(field, reasons)| {
            format!(
                "`{}` {}",
                if field.is_empty() { "arguments" } else { field },
                reasons.join("; ")
            )
        })
        .collect();
    format!(
        "Arguments do not match the tool schema: {}. Fix those fields and call the tool again; tools/list shows its inputSchema.",
        named.join("; ")
    )
}

/// The operation keys a tool call names; the tool's own name when it names none.
fn named(tool: &str, arguments: &Value) -> Vec<String> {
    let steps = ["operations", "reads"]
        .into_iter()
        .filter_map(|list| arguments[list].as_array())
        .flatten();
    let keys: Vec<String> = std::iter::once(&arguments["key"])
        .chain(arguments["keys"].as_array().into_iter().flatten())
        .chain(steps.map(|step| &step["key"]))
        .filter_map(|key| key.as_str().map(str::to_owned))
        .collect();
    if keys.is_empty() {
        vec![tool.to_owned()]
    } else {
        keys
    }
}

async fn run_tool(
    db: &mut Db,
    registry: &Registry,
    plans: &Plans,
    session: Option<Session<'_>>,
    name: &str,
    arguments: Value,
    trusted_card: bool,
) -> Result<Value, Invoke> {
    let Some(session) = session else {
        return Err(Invoke::Refusal(json!({"error": "authentication_required"})));
    };
    let Value::Object(mut args) = arguments else {
        return Err(Invoke::Protocol(
            -32_602,
            "Arguments must be an object".into(),
        ));
    };
    // Transport evidence is consumed by the host, never operation input.
    if takes_self_report(registry, name) {
        args.remove(SelfReport::MCP_ARGUMENT);
    }
    let unchanged = if trusted_card && name == "commit" {
        args.remove("review_unchanged")
            .map(|value| {
                serde_json::from_value::<Vec<usize>>(value)
                    .ok()
                    .filter(|rows| rows.len() <= crate::review::MAX_REVIEW_ENTRIES)
                    .ok_or_else(|| {
                        Invoke::Protocol(
                            -32_602,
                            "`review_unchanged` must list at most 1,000 row positions.".into(),
                        )
                    })
            })
            .transpose()?
    } else {
        None
    };
    // The tool schema is the first contract: name the field and the reason
    // before the per-tool arms decide anything else.
    if let Some(schema) = tool_input_schema(registry, name) {
        if let Err(fields) = crate::schema::validate(&schema, &Value::Object(args.clone())) {
            return Err(Invoke::Protocol(-32_602, schema_mismatch(&fields)));
        }
    }
    let mismatch = || {
        let accepted = tool_input_schema(registry, name)
            .and_then(|schema| {
                schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
            })
            .unwrap_or_default();
        Invoke::Protocol(
            -32_602,
            format!(
                "Arguments do not match the `{name}` tool schema. Accepted fields: {}. Check each field's type and required fields in tools/list.",
                accepted.join(", ")
            ),
        )
    };
    let string = |args: &Map<String, Value>, key: &str| {
        args.get(key).and_then(Value::as_str).map(str::to_owned)
    };
    if name == "commit" {
        if let (Some(chat), Some(message)) = (
            session.chat,
            args.get(CHAT_MESSAGE_ID_ARGUMENT).and_then(Value::as_str),
        ) {
            chat.check_chat_commit(db, session.scope, message).await?;
        }
    }
    // Optional chat message guard: if the app carries the message_id it is
    // acting on and has since switched tenants, refuse with `tenant_moved`.
    if !matches!(name, "chat_next" | "chat_reply") {
        if let Some(raw_msg) = args.remove(CHAT_MESSAGE_ID_ARGUMENT) {
            let msg_id = raw_msg.as_str().ok_or_else(mismatch)?;
            let chat = session.chat.ok_or(Invoke::Failed(Error::NotFound))?;
            chat.verify_message_tenant(db, session.scope, msg_id)
                .await?;
        }
    }
    // The platform operator's `read`, `plan` or `commit` on another tenant's
    // setup (ADR 36): taken out first, so the arms below keep one shape.
    let tenant = match matches!(name, "read" | "plan" | "commit")
        .then(|| args.remove(crate::TENANT_ARGUMENT))
        .flatten()
    {
        None => None,
        Some(tenant) => Some(
            tenant
                .as_i64()
                .filter(|tenant| *tenant > 0)
                .ok_or_else(mismatch)?,
        ),
    };
    match name {
        // Reaching here proved the transport and the session; no capability is needed.
        "hello" if args.len() <= 1 => {
            let message = match args.remove("message") {
                None => None,
                Some(Value::String(message)) => Some(message),
                Some(_) => return Err(mismatch()),
            };
            if !args.is_empty() {
                return Err(mismatch());
            }
            plans
                .hello(db, session.scope, message.as_deref())
                .await?
                .ok_or_else(mismatch)
        }
        "search" => {
            let query = string(&args, "query").ok_or_else(mismatch)?;
            let options = SearchOptions::from_arguments(&Value::Object(args));
            let client = db
                .get()
                .await
                .map_err(|error| Error::Backend(error.into()))?;
            let found = registry
                .search(&**client, session.scope, &query, options)
                .await?;
            Ok(json!({"result": found}))
        }
        "describe" | "guide" if args.len() == 1 && args.contains_key("keys") => {
            let keys: Vec<String> = batch(&mut args, "keys")?;
            Ok(if name == "describe" {
                registry.describe_each(db, session.scope, &keys).await?
            } else {
                registry.guide_each(db, session.scope, &keys).await?
            })
        }
        "describe" if args.len() == 1 => {
            let key = string(&args, "key").ok_or_else(mismatch)?;
            let client = db
                .get()
                .await
                .map_err(|error| Error::Backend(error.into()))?;
            Ok(registry
                .describe_for_door(&**client, session.scope, &key)
                .await?)
        }
        "guide" if args.len() == 1 => {
            let key = string(&args, "key").ok_or_else(mismatch)?;
            let client = db
                .get()
                .await
                .map_err(|error| Error::Backend(error.into()))?;
            Ok(registry
                .guide_for_door(&**client, session.scope, &key)
                .await?)
        }
        "describe" | "guide" => Err(Invoke::Protocol(
            -32_602,
            format!(
                "Send `key` for one, or `keys` for up to {}.",
                crate::BATCH_LIMIT
            ),
        )),
        "read"
            if args.len() == 2 && args.contains_key("key") && args.contains_key("input")
                || args.len() == 1 && args.contains_key("reads") =>
        {
            let reads: Option<Vec<PlannedOperation>> = args
                .contains_key("reads")
                .then(|| batch(&mut args, "reads"))
                .transpose()?;
            let scope = match tenant {
                Some(tenant) => {
                    plans
                        .seal_tenant_setup_for_door(db, session.scope, tenant)
                        .await?
                }
                None => session.scope.clone(),
            };
            if let Some(reads) = reads {
                return Ok(registry
                    .read_each(db, session.scope, &scope, &reads)
                    .await?);
            }
            let key = string(&args, "key").ok_or_else(mismatch)?;
            let input = match args.remove("input") {
                Some(input @ Value::Object(_)) => input,
                _ => return Err(mismatch()),
            };
            Ok(registry.read_for_door(db, &scope, &key, &input).await?)
        }
        "read" => Err(Invoke::Protocol(
            -32_602,
            format!(
                "Send `key` and `input` for one read, or `reads` for up to {}.",
                crate::BATCH_LIMIT
            ),
        )),
        "plan" if args.contains_key("request_key") => {
            if args.len() != 2 {
                return Err(mismatch());
            }
            let key = string(&args, "request_key")
                .filter(|k| !k.is_empty())
                .ok_or_else(mismatch)?;
            let operations = operations(args.remove("operations").ok_or_else(mismatch)?)?;
            Ok(match tenant {
                Some(tenant) => {
                    let scope = plans
                        .seal_tenant_setup_for_door(db, session.scope, tenant)
                        .await?;
                    let authority = plans.tenant_setup(session.authority, tenant);
                    plans
                        .recheck(db, &scope, &authority, &operations, &key)
                        .await?
                }
                None => {
                    plans
                        .recheck(db, session.scope, session.authority, &operations, &key)
                        .await?
                }
            })
        }
        "plan" if tenant.is_none() && args.contains_key("review_id") => {
            let id = string(&args, "review_id").ok_or_else(mismatch)?;
            let operations = operations(args.remove("operations").ok_or_else(mismatch)?)?;
            let rows = args
                .remove("review_rows")
                .map(serde_json::from_value::<Vec<usize>>)
                .transpose()
                .map_err(|_| mismatch())?;
            Ok(plans
                .preview_card(
                    db,
                    session.authority,
                    &operations,
                    &id,
                    rows.as_deref(),
                    trusted_card,
                )
                .await?)
        }
        "plan" if args.len() == 1 => {
            let operations = operations(args.remove("operations").ok_or_else(mismatch)?)?;
            Ok(match tenant {
                Some(tenant) => plans
                    .preview_for_door(
                        db,
                        &plans.tenant_setup(session.authority, tenant),
                        &operations,
                    )
                    .await
                    .map_err(|error| match error {
                        Error::Forbidden | Error::Backend(bilibi_database::Error::Forbidden) => {
                            Invoke::Refusal(MissingCapability::for_tenant_setup().door_error_json())
                        }
                        other => Invoke::Failed(other),
                    })?,
                None => {
                    plans
                        .preview_for_door(db, session.authority, &operations)
                        .await?
                }
            })
        }
        "commit" if (1..=6).contains(&args.len()) => {
            let operations = operations(args.remove("operations").ok_or_else(mismatch)?)?;
            // The account holder's step-up code, when an operation asked for it.
            let scope = match args.remove("step_up_code") {
                None => session.scope.clone(),
                Some(Value::String(step_up)) => session.scope.clone().presenting_step_up(&step_up),
                Some(_) => return Err(mismatch()),
            };
            let without_review = match args.remove("without_review") {
                None => false,
                Some(Value::Bool(flag)) => flag,
                Some(_) => return Err(mismatch()),
            };
            let request_key = args.remove("request_key");
            let check = match args.remove("review_check") {
                None => None,
                Some(Value::String(check)) if crate::review::valid_review_id(&check) => Some(check),
                Some(_) => return Err(mismatch()),
            };
            let review_id = match args.remove("review_id") {
                None => None,
                Some(Value::String(id)) => Some(id),
                Some(_) => return Err(mismatch()),
            };
            let review_rows = match args.remove("review_rows") {
                None => None,
                Some(Value::Array(items)) => {
                    let mut rows = Vec::with_capacity(items.len());
                    for item in items {
                        let idx = item
                            .as_u64()
                            .and_then(|v| usize::try_from(v).ok())
                            .ok_or_else(mismatch)?;
                        rows.push(idx);
                    }
                    Some(rows)
                }
                Some(_) => return Err(mismatch()),
            };
            if unchanged.is_some() && review_rows.is_none() {
                return Err(mismatch());
            }
            if check.is_some() && review_id.is_none() {
                return Err(mismatch());
            }
            if review_id.is_some() && request_key.is_some() {
                return Err(mismatch());
            }
            if review_id.is_some() && without_review {
                return Err(Invoke::Protocol(
                    -32_602,
                    "`review_id` and `without_review` cannot be sent together: commit a review as reviewed, or skip review without one.".into(),
                ));
            }
            if review_id.is_some() && tenant.is_some() {
                return Err(Invoke::Protocol(
                    -32_602,
                    "`review_id` cannot be sent with `tenant_id`: the review already belongs to a tenant.".into(),
                ));
            }
            if review_rows.is_some() && review_id.is_none() {
                return Err(Invoke::Protocol(
                    -32_602,
                    "`review_rows` needs `review_id`: it names rows of that review.".into(),
                ));
            }
            if !args.is_empty() {
                let names: Vec<&str> = args.keys().map(String::as_str).collect();
                return Err(Invoke::Protocol(
                    -32_602,
                    format!(
                        "Unknown field(s) for `commit`: {}. Accepted fields are operations, request_key, step_up_code, without_review, review_id, review_rows, review_check and tenant_id.",
                        names.join(", ")
                    ),
                ));
            }
            if let Some(id) = review_id {
                let claim = crate::review_batches::ReviewCommit {
                    selection: crate::review_batches::ReviewRows {
                        id: &id,
                        trusted_card,
                        rows: review_rows.as_deref(),
                    },
                    reviews: session.reviews,
                    check: check.as_deref(),
                    unchanged: unchanged.as_deref().unwrap_or_default(),
                };
                return Ok(plans
                    .commit_reviewed_for_door(db, &scope, session.authority, &operations, claim)
                    .await?);
            }
            let key = request_key
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or_default();
            let review = if without_review {
                crate::plans::CommitReview::WithoutReview
            } else {
                crate::plans::CommitReview::Standard
            };
            Ok(match tenant {
                Some(tenant) => {
                    let scope = plans.seal_tenant_setup_for_door(db, &scope, tenant).await?;
                    let authority = plans.tenant_setup(session.authority, tenant);
                    plans
                        .commit_with_review_for_door(
                            db,
                            &scope,
                            &authority,
                            &operations,
                            review,
                            key,
                        )
                        .await?
                }
                None => {
                    plans
                        .commit_with_review_for_door(
                            db,
                            &scope,
                            session.authority,
                            &operations,
                            review,
                            key,
                        )
                        .await?
                }
            })
        }
        "review_status" if (1..=2).contains(&args.len()) => {
            let review_id = string(&args, "review_id").ok_or_else(mismatch)?;
            let wait_seconds = args.remove("wait_seconds").map_or(Ok(0), |value| {
                value
                    .as_u64()
                    .filter(|seconds| *seconds <= 25)
                    .ok_or_else(mismatch)
            })?;
            Ok(session
                .reviews
                .status(
                    db,
                    session.scope,
                    &review_id,
                    wait_seconds,
                    plans,
                    session.authority,
                )
                .await?)
        }
        "review_outcome" if args.len() == 3 => {
            let review_id = string(&args, "review_id").ok_or_else(mismatch)?;
            let status = string(&args, "status").ok_or_else(mismatch)?;
            let outcome = args
                .remove("outcome")
                .filter(Value::is_object)
                .ok_or_else(mismatch)?;
            Ok(session
                .reviews
                .finish_agent(
                    db,
                    session.scope,
                    session.authority,
                    &review_id,
                    &status,
                    outcome,
                )
                .await?)
        }
        "chat_next" => {
            let chat = session.chat.ok_or(Invoke::Failed(Error::NotFound))?;
            let wait_seconds = match args.remove("wait_seconds") {
                None => 0,
                Some(value) => value.as_u64().ok_or_else(mismatch)?,
            };
            let ack = match args.remove("ack") {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut ids = Vec::with_capacity(items.len());
                    for item in items {
                        ids.push(item.as_str().ok_or_else(mismatch)?.to_owned());
                    }
                    ids
                }
                Some(_) => return Err(mismatch()),
            };
            let limit = match args.remove("limit") {
                None => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(mismatch)?,
                ),
            };
            if !args.is_empty() {
                return Err(mismatch());
            }
            Ok(chat
                .next(
                    db,
                    session.scope,
                    ChatNextInput {
                        wait_seconds,
                        ack,
                        limit,
                    },
                )
                .await?)
        }
        "chat_reply" => {
            let chat = session.chat.ok_or(Invoke::Failed(Error::NotFound))?;
            let message_id = args
                .remove("message_id")
                .and_then(|v| v.as_str().map(str::to_owned))
                .ok_or_else(mismatch)?;
            let text = args
                .remove("text")
                .and_then(|v| v.as_str().map(str::to_owned))
                .ok_or_else(mismatch)?;
            let conversation_id = match args.remove("conversation_id") {
                None => None,
                Some(Value::String(cid)) => Some(cid),
                Some(_) => return Err(mismatch()),
            };
            if !args.is_empty() {
                return Err(mismatch());
            }
            Ok(chat
                .reply(
                    db,
                    session.scope,
                    ChatReplyInput {
                        message_id,
                        conversation_id,
                        text,
                    },
                )
                .await?)
        }
        _ if GENERIC_TOOLS.contains(&name) => Err(mismatch()),
        // An app's tool is its module's read operation under the tool's
        // name: the registry validates the input and checks the capability.
        _ if registry.apps.contains_key(name) => match registry.apps[name].definition.source {
            AppSource::Operation(operation) => Ok(registry
                .read_for_door(db, session.scope, operation, &Value::Object(args))
                .await?),
            AppSource::ReviewEntries => {
                Ok(crate::review::open(db, registry, plans, &session, Value::Object(args)).await?)
            }
        },
        _ => Err(Invoke::Protocol(-32_602, "Unknown tool".into())),
    }
}

/// The browser frame adapter calls the exact tool dispatcher an MCP App host
/// calls. Return receipt read failures to the card for a read-only retry.
/// Other storage faults stay errors for the live page boundary.
pub async fn card_call(
    db: &mut Db,
    registry: &Registry,
    plans: &Plans,
    session: Session<'_>,
    name: &str,
    arguments: Value,
) -> std::result::Result<Value, bilibi_database::Error> {
    match invoke(db, registry, plans, Some(session), name, arguments, true).await {
        Ok(value) => Ok(tool_result(value, false)),
        Err(Invoke::Protocol(_, message)) => Ok(tool_result(
            json!({"error":"invalid_request","reason":message}),
            true,
        )),
        Err(Invoke::Refusal(mut body)) => {
            attach_commit_outcome(name, &mut body, false);
            Ok(tool_result(body, true))
        }
        Err(Invoke::Failed(Error::Backend(backend)))
            if name != "review_status" && storage(&backend) =>
        {
            Err(backend)
        }
        Err(Invoke::Failed(reason)) => {
            let unknown_outcome = matches!(
                reason,
                Error::Backend(bilibi_database::Error::UnrecoveredTransaction(_))
            );
            let mut body = failure(reason);
            attach_commit_outcome(name, &mut body, unknown_outcome);
            Ok(tool_result(body, true))
        }
    }
}

/// The list a `describe`, `guide` or `read` call carries in `field`.
fn batch<T: serde::de::DeserializeOwned>(
    args: &mut Map<String, Value>,
    field: &str,
) -> Result<Vec<T>, Invoke> {
    args.remove(field)
        .and_then(|list| serde_json::from_value::<Vec<T>>(list).ok())
        .filter(|list| (1..=crate::BATCH_LIMIT).contains(&list.len()))
        .ok_or_else(|| {
            Invoke::Protocol(
                -32_602,
                format!("`{field}` {}.", crate::batch_size_message()),
            )
        })
}

/// The ordered list exactly as sent; a malformed list is a reviewable input
/// error, as the plan service reports its own bounds.
fn operations(value: Value) -> Result<Vec<PlannedOperation>, Invoke> {
    serde_json::from_value(value).map_err(|_| {
        let mut fields = crate::schema::FieldErrors::new();
        fields.insert(
            "operations".into(),
            vec!["must be a bounded non-empty list of key/input objects".into()],
        );
        Invoke::Failed(Error::InvalidInput(fields))
    })
}

/// Adds explicit rollback/unknown status to `commit` failures so callers know
/// whether anything was written before retrying.
fn attach_commit_outcome(name: &str, body: &mut Value, unknown_outcome: bool) {
    if name != "commit" {
        return;
    }
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if unknown_outcome {
        object.insert("write_outcome".into(), json!("unknown"));
        object.insert("next_step".into(), json!(crate::UNKNOWN_COMMIT_GUIDANCE));
    } else {
        object.insert("committed".into(), json!(false));
        object.insert("write_outcome".into(), json!("rolled_back"));
    }
}

/// Tool failure bodies; the tool result carries them as `isError`.
pub(crate) fn failure(error: Error) -> Value {
    if let Error::Backend(backend) = &error {
        if storage(backend) && !matches!(backend, bilibi_database::Error::Busy) {
            bilibi_module_registry::server_log!(
                Warning,
                "warning: agent MCP backend error: {backend}"
            );
        }
    }
    crate::refusal_body(&error)
}

/// The tools as this installation lists them: the generic ones, then one
/// tool per registered app.
fn listed(registry: &Registry) -> Vec<Value> {
    let mut tools = tools();
    tools.extend(app_tools(registry));
    tools
}

/// One tool per registered app, naming no installation (the plugin package
/// lists these in its skills). The tool carries its card in
/// `_meta.ui.resourceUri` (MCP Apps) and the older `openai/outputTemplate`
/// alias ChatGPT still reads.
pub fn app_tools(registry: &Registry) -> Vec<Value> {
    registry
        .apps
        .values()
        .map(|app| {
            let app = app.definition;
            let mut input = match app.source {
                AppSource::Operation(key) => registry.operations[key].input.clone(),
                AppSource::ReviewEntries => crate::review::input_schema(),
            };
            // Hosts that check arguments against the schema, and models that
            // follow the connect instructions, send the self-report here too.
            if let Some(properties) = input
                .as_object_mut()
                .map(|schema| schema.entry("properties").or_insert_with(|| json!({})))
            {
                properties[SelfReport::MCP_ARGUMENT] = self_report_schema();
                properties[CHAT_MESSAGE_ID_ARGUMENT] = chat_message_id_schema();
            }
            let mut tool = json!({
                "name": app.tool,
                "title": app.title,
                "description": app.description,
                "inputSchema": input,
            });
            tool["_meta"] = json!({
                "securitySchemes": security_schemes(),
                "ui": {"resourceUri": app.uri, "visibility": ["model", "app"]},
                "openai/outputTemplate": app.uri,
                "openai/widgetAccessible": true,
                "openai/toolInvocation/invoking": format!("Opening {}", app.title),
                "openai/toolInvocation/invoked": format!("{} is ready", app.title),
            });
            tool["securitySchemes"] = security_schemes();
            tool["annotations"] = json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            });
            tool
        })
        .collect()
}

/// A card as `resources/list` names it and, with its HTML, as
/// `resources/read` returns it. The content policy names only what the card
/// declared; an empty list means the card reaches nothing but the host's
/// `tools/call` bridge.
fn resource_entry(app: &App, with_html: bool) -> Value {
    let csp =
        json!({"connectDomains": app.connect_domains, "resourceDomains": app.resource_domains});
    let mut entry = json!({
        "uri": app.uri,
        "name": app.tool,
        "title": app.title,
        "description": app.description,
        "mimeType": APP_MIME_TYPE,
        "_meta": {
            "ui": {"csp": csp, "prefersBorder": true},
            "openai/widgetCSP": {"connect_domains": app.connect_domains, "resource_domains": app.resource_domains},
            "openai/widgetPrefersBorder": true,
        },
    });
    if with_html {
        entry["text"] = json!(app.html);
    }
    entry
}

/// The OAuth scope name is the host's; Base cannot import Core's constant.
fn security_schemes() -> Value {
    json!([{"type": "oauth2", "scopes": ["bilibi"]}])
}

/// The generic tools, naming no installation (the plugin package lists
/// these in its skill).
pub fn tools() -> Vec<Value> {
    let operation = json!({
        "type": "object",
        "properties": {"key": {"type": "string"}, "input": {"type": "object", "additionalProperties": true}},
        "required": ["key", "input"],
        "additionalProperties": false
    });
    let operations = |description: &str| json!({"type": "array", "items": operation.clone(), "minItems": 1, "description": description});
    let keys = |of: &str| json!({"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": crate::BATCH_LIMIT, "description": format!("Instead of key: up to {} {of} keys. results answers each in order, a refused one with its own error.", crate::BATCH_LIMIT)});
    vec![
        tool(
            "hello",
            "Check the connection. It answers with your message and this Bilibi's name, so a working call proves the connection and the sign-in before any business operation.",
            json!({"message": {"type": "string", "maxLength": crate::HELLO_MESSAGE_LIMIT, "description": "Optional text to get back."}}),
            true,
        ),
        tool(
            "search",
            "Find available Bilibi operations, guides, pages and page sections for a task, the best matches first.",
            json!({
                "query": {"type": "string", "description": format!("Required. The person's own words for the task, an operation key, a page title or a record kind. Name the task first: only the first {} words are used.", crate::search::MAX_QUERY_WORDS)},
                "limit": {"type": "integer", "minimum": 1, "maximum": crate::SEARCH_LIMIT, "description": format!("Most results to return (default {}). Ask for more when none of them fits.", SearchOptions::default().limit)}
            }),
            true,
        ),
        tool(
            "describe",
            "Inspect the exact schemas and permissions of discovered operations. Ask for every operation the task needs in one call.",
            json!({"key": {"type": "string", "description": "One operation key from search."}, "keys": keys("operation")}),
            true,
        ),
        tool(
            "guide",
            "Read discovered guides explaining business meaning and prerequisites.",
            json!({"key": {"type": "string", "description": "One guide key from search."}, "keys": keys("guide")}),
            true,
        ),
        tool(
            "read",
            "Call discovered read operations with their schema-declared inputs. Send reads that do not depend on each other in one call. Writes are refused.",
            json!({
                "key": {"type": "string", "description": "One read operation key from search, sent with input."},
                "input": {"type": "object", "additionalProperties": true, "description": "Inputs matching the operation's input schema; describe shows it. Send {} when it needs none."},
                "reads": {"type": "array", "items": operation.clone(), "minItems": 1, "maxItems": crate::BATCH_LIMIT, "description": format!("Instead of key and input: up to {} reads. results answers each in order, a refused one with its own error.", crate::BATCH_LIMIT)},
                "tenant_id": tenant_argument()
            }),
            true,
        ),
        tool(
            "plan",
            "Validate changes together. If may_skip_review is false, show the complete preview and get explicit approval before saving.",
            json!({"operations": operations("Required. One or more ordered steps to check; nothing is written."), "request_key":{"type":"string","description":"Recheck the original operations after an uncertain commit. A saved result appears under committed. A preview alone does not confirm a save. Never retry automatically. Omit for review cards."}, "review_id":{"type":"string","pattern":"^[0-9a-f]{32}$","description":"The open review whose entries the card is checking."}, "review_rows":{"type":"array","items":{"type":"integer","minimum":0},"description":"Positions in the batch the review card is checking."}, "tenant_id": tenant_argument()}),
            false,
        ),
        tool(
            "commit",
            "Write the unchanged plan under the current permission and approval rules. Never retry automatically.",
            json!({
                "operations": operations("Required. The exact unchanged steps from plan or review_entries."),
                "request_key": {"type":"string","description":"Echo the key from plan on every commit and retry. Omit only for review_id."},
                "step_up_code": {"type": "string", "description": "Optional current authenticator code passed by the inline review card or direct API clients when a commit answered step_up_required. Never ask the person to type a 2FA code into chat; use confirm_url instead."},
                "without_review": {"type": "boolean", "description": "Set true to commit directly when hello or plan reports Save without asking or Full access, or when plan answers without_approval. Otherwise refused with review_required."},
                "review_id": {"type": "string", "pattern": "^[0-9a-f]{32}$", "description": "Passed by the review_entries card when the person approves in the card."},
                "review_check": {"type":"string","pattern":"^[0-9a-f]{32}$","description":"The card sends submission.check from the approved batch when present."},
                "review_rows": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Passed by the review_entries card to record which rows a batch saves."},
                "tenant_id": tenant_argument()
            }),
            false,
        ),
        tool(
            "review_status",
            "Check a review without repeating a write. saved_rows lists confirmed zero-based rows even before finalisation. Read the records for values. Wait at most 25 seconds, then call again while status is open. When status is saved or edited_and_saved, immediately tell the person what was saved and include the returned Bilibi links (`links`) in your reply without waiting to be asked.",
            json!({"review_id": {"type":"string","pattern":"^[0-9a-f]{32}$","description":"Required. The review_id returned by review_entries."}, "wait_seconds":{"type":"integer","minimum":0,"maximum":25,"description":"Wait up to 25 seconds for the review to change before answering."}}),
            true,
        ),
        tool(
            "chat_next",
            "Collect staff chat messages addressed to this AI connection in its current working tenant, which each answer names (tenant_id, tenant_name). Carry chat_message_id on calls for a message. For scheduled messages, prepare only, share the review link via chat_reply and stop. Only interactive messages include page_context. Connections with a push URL configured via `core.agent.connection.set_chat_push` receive signed webhook POSTs automatically; `chat_next` remains the fallback for connections without a push address. A person who chats with you from another of their tenants moves the connection there; the waiting call then answers tenant_changed. Waits up to 25 seconds for a new message without holding a database connection; delivers at least once with stable message_ids until acknowledged in ack (at most 100 IDs per call).",
            json!({
                "wait_seconds": {"type": "integer", "minimum": 0, "maximum": 25, "description": "Wait up to 25 seconds for a new message before returning."},
                "ack": {"type": "array", "maxItems": 100, "items": {"type": "string", "pattern": "^[0-9a-f]{32}$"}, "description": "Optional message_ids previously delivered to this connection to acknowledge as Read (at most 100 per call)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20, "description": "Maximum messages to return in one call (default 10)."}
            }),
            false,
        ),
        tool(
            "chat_reply",
            "Reply to one delivered staff chat message addressed to this AI connection (at most 5 replies per staff message; further replies return 409 reply_limit). Refused for undelivered messages, other conversations, or after switching tenants.",
            json!({
                "message_id": {"type": "string", "pattern": "^[0-9a-f]{32}$", "description": "Required. The 32-character hex message_id returned by chat_next or a signed chat.message push webhook."},
                "text": {"type": "string", "minLength": 1, "maxLength": 4000, "description": "Required. Plain-text reply (1 to 4,000 characters)."},
                "conversation_id": {"type": "string", "pattern": "^[0-9a-f]{32}$", "description": "Optional conversation_id; when provided it must match the message."}
            }),
            false,
        ),
        app_tool(
            "review_outcome",
            "Record what the shared review card showed its person.",
            json!({"review_id":{"type":"string","pattern":"^[0-9a-f]{32}$","description":"Required. The review this outcome ends."},"status":{"type":"string","enum":["saved","edited_and_saved","cancelled","refused","uncertain"],"description":"Required. What happened to the review."},"outcome":{"type":"object","additionalProperties":false,"properties":{
                "submission":{"type":"object","additionalProperties":false,"required":["rows","digest","browser"],"properties":{
                    "rows":{"type":"array","items":{"type":"integer","minimum":0},"maxItems":crate::review::MAX_REVIEW_ENTRIES},
                    "check":{"type":"string","pattern":"^[0-9a-f]{32}$"},
                    "digest":{"type":"string","pattern":"^[0-9a-f]{64}$"},
                    "browser":{"type":"boolean"}
                }},
                "final_rows":{"type":"array","items":{"type":"integer","minimum":0}},
                "total":{"type":"integer","minimum":0},
                "excluded":{"type":"integer","minimum":0}
            },"description":"Required. For a save or uncertain save, include final_rows (the selected rows), total (entries in the review) and excluded (entries left out). Only committed rows count as saved."}}),
        ),
    ]
}
fn tool(name: &str, description: &str, mut properties: Value, read: bool) -> Value {
    let schemes = security_schemes();
    let mut required: Vec<String> = properties
        .as_object()
        .map(|p| {
            p.keys()
                .filter(|key| {
                    !matches!(
                        key.as_str(),
                        "key"
                            | "keys"
                            | "input"
                            | "reads"
                            | "request_key"
                            | "step_up_code"
                            | "without_review"
                            | "review_id"
                            | "review_rows"
                            | "review_check"
                            | "wait_seconds"
                            | "ack"
                            | "limit"
                            | "conversation_id"
                            | "message"
                            | crate::TENANT_ARGUMENT
                            | crate::chat::CHAT_MESSAGE_ID_ARGUMENT
                    )
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    required.sort_unstable();
    properties[SelfReport::MCP_ARGUMENT] = self_report_schema();
    if !matches!(name, "chat_next" | "chat_reply") {
        properties[CHAT_MESSAGE_ID_ARGUMENT] = chat_message_id_schema();
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        },
        "securitySchemes": schemes,
        // `openai/widgetAccessible`: a card may call this tool through the
        // host's bridge (MCP Apps `_meta.ui.visibility` defaults to the same).
        "_meta": {"securitySchemes": schemes, "openai/widgetAccessible": true},
        "annotations": {
            "readOnlyHint": read,
            "destructiveHint": name == "commit",
            "idempotentHint": read,
            "openWorldHint": false
        }
    })
}
/// The optional target of `read`, `plan` and `commit` (ADR 36).
fn tenant_argument() -> Value {
    json!({"type": "integer", "minimum": 1, "description": crate::TENANT_ARGUMENT_HELP})
}
fn app_tool(name: &str, description: &str, properties: Value) -> Value {
    let mut result = tool(name, description, properties, false);
    result["_meta"]["ui"] = json!({"visibility":["app"]});
    result
}

/// The field and note an answer carries while chat waits for the connection
/// (`chat_waiting`, "chat waiting: 2"). It is a count only, never message
/// text; the bot collects the messages with `chat_next`.
pub const CHAT_WAITING_FIELD: &str = "chat_waiting";

/// Adds the waiting-chat count to a successful tool answer: the
/// `chat_waiting` field in `structuredContent` and one extra text line, so a
/// client that shows only text still sees it. A failed answer, a reply that
/// is not a tool result and a count of zero are left alone.
pub fn note_chat_waiting(reply: &mut Value, count: i64) {
    if count <= 0 || reply.pointer("/result/isError").and_then(Value::as_bool) != Some(false) {
        return;
    }
    let Some(result) = reply.get_mut("result") else {
        return;
    };
    let Some(structured) = result
        .get_mut("structuredContent")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    structured.insert(CHAT_WAITING_FIELD.into(), json!(count));
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({"type": "text", "text": format!("chat waiting: {count}")}));
    }
}

/// Adds the tenant the call ran in to a successful tool answer: the
/// `tenant_id` and `tenant_name` fields in `structuredContent` (unless the
/// answer already has them) and one extra text line, so the bot always knows
/// which tenant it acts in. A failed answer or a reply that is not a tool
/// result is left alone.
pub fn note_tenant(reply: &mut Value, tenant_id: i64, tenant_name: &str) {
    if reply.pointer("/result/isError").and_then(Value::as_bool) != Some(false) {
        return;
    }
    let Some(result) = reply.get_mut("result") else {
        return;
    };
    let Some(structured) = result
        .get_mut("structuredContent")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if structured.contains_key("tenant_id") || structured.contains_key("tenant_name") {
        return;
    }
    structured.insert("tenant_id".into(), json!(tenant_id));
    structured.insert("tenant_name".into(), json!(tenant_name));
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({"type": "text", "text": format!("tenant: {tenant_name} (tenant_id {tenant_id})")}));
    }
}

/// The field an answer carries when the connection's company is left out for
/// its required sign-in.
pub const COMPANY_LEFT_OUT_FIELD: &str = "company_left_out";

pub fn company_left_out(withheld: &bilibi_tenancy::WithheldCompany) -> Value {
    json!({"id": withheld.id.get(), "name": withheld.name, "message": withheld.refusal()})
}

/// Says in a successful tool answer which company was left out, in
/// `structuredContent` and one extra text line.
pub fn note_company_left_out(reply: &mut Value, scope: &bilibi_tenancy::Scope) {
    let Some(withheld) = scope.withheld_company() else {
        return;
    };
    if reply.pointer("/result/isError").and_then(Value::as_bool) != Some(false) {
        return;
    }
    let Some(result) = reply.get_mut("result") else {
        return;
    };
    let Some(structured) = result
        .get_mut("structuredContent")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    structured.insert(COMPANY_LEFT_OUT_FIELD.into(), company_left_out(withheld));
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({"type": "text", "text": withheld.refusal()}));
    }
}

/// Structured content plus the same JSON as text, for clients without
/// structured-content support.
pub fn tool_result(value: Value, failed: bool) -> Value {
    tool_result_with_note(value, failed, None, None)
}
fn tool_result_with_note(
    value: Value,
    failed: bool,
    text: Option<String>,
    note: Option<String>,
) -> Value {
    let text = text.unwrap_or_else(|| value.to_string());
    let mut content = vec![json!({"type": "text", "text": text})];
    if let Some(note) = note {
        content.push(json!({"type": "text", "text": note}));
    }
    json!({
        "content": content,
        "structuredContent": value,
        "isError": failed
    })
}
fn result(id: Value, value: Value) -> Outcome {
    Outcome::Reply(json!({"jsonrpc": "2.0", "id": id, "result": value}))
}
fn error(id: Value, code: i64, message: &str) -> Outcome {
    Outcome::Reply(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
}

use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType};
inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS, REQUESTS_PER_MINUTE, Provenance {module:"base/agent_api",source:file!(),line:line!()}, &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!(120), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(10_000.0), validator: None,
    editor: Some(Editor { group: "Agent API", label: "MCP requests per minute", help: "Most MCP requests one sender can make per minute, on each server.", capability: None, reveal_duration_ms: 5_000 }),
})) }
