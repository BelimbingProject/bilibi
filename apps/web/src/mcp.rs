//! `/mcp`: stateless Streamable HTTP with JSON replies, no SSE and no session
//! store. The host negotiates: Origin, protocol
//! version, POST only, Accept, then the per-sender limit from
//! `agent_api.mcp_requests_per_minute`. Public messages (initialize, ping,
//! tools/list, notifications) need no credential. Private messages pass the
//! same bearer edge as `/api/v1` (`api::authenticate`) with the MCP resource as
//! audience, and plans reprove the grant with the same `Grant` authority. The
//! protocol itself is `bilibi_base::agent_api::mcp`; this file adds nothing a
//! domain or permission decision depends on. The agent's self-report may come
//! in `params._meta` under `SelfReport::MCP_META` as well as in the header; the
//! body's value wins, and both are evidence only.
//!
//! `/mcp/uploads` is the file door beside the messages: the same bearer
//! token, a raw body, stored by Core Document's `store_file` so its page
//! rules (type, scan, permission) apply, answering the `artifact_id` a
//! document write takes.
use crate::{
    agent_targets,
    api::{self, Exchange, Grant, Reported},
    App,
};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, post},
    Router,
};
use bilibi_base::{
    agent_api::{
        mcp::{self as protocol, Outcome, Session},
        plans::PlannedOperation,
        AppSource, SearchOptions,
    },
    integration::Target,
};
use bilibi_core::document::StreamUpload;
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_tenancy::{ClientIdentity, Scope, SelfReport};
use futures_util::Stream;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, ReadBuf};

pub fn router() -> Router<App> {
    Router::new()
        .route("/mcp", any(crate::handler::boxed(handle)))
        .route("/mcp/uploads", post(crate::handler::boxed(upload)))
}

/// True when the header is absent or has exactly one acceptable value.
fn single_or_absent(headers: &HeaderMap, name: &str, accept: impl Fn(&str) -> bool) -> bool {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => value.to_str().is_ok_and(accept),
        _ => false,
    }
}

/// The most a message may weigh before a live token is proven. The public
/// messages (`initialize`, `ping`, the tool list) are far smaller.
const PUBLIC_BODY_LIMIT: usize = 64 << 10;
/// How long such a message may take to arrive.
const PUBLIC_BODY_WAIT: Duration = Duration::from_secs(10);

async fn handle(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let headers = request.headers().clone();
    if !single_or_absent(&headers, "origin", |value| value == api::origin(&app)) {
        return api::reply(StatusCode::FORBIDDEN, json!({"error": "invalid_origin"}));
    }
    if !single_or_absent(&headers, "mcp-protocol-version", |value| {
        protocol::VERSIONS.contains(&value)
    }) {
        return api::reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "unsupported_protocol_version"}),
        );
    }
    if request.method() != Method::POST {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, HeaderValue::from_static("POST"))],
        )
            .into_response();
    }
    let accept: Vec<&str> = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    let accept = accept.join(",");
    if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
        return api::reply(
            StatusCode::NOT_ACCEPTABLE,
            json!({
                "error": "not_acceptable",
                "message": "Send Accept: application/json, text/event-stream on every /mcp request."
            }),
        );
    }
    match allowed(db, &app, api::peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from_static("60"))],
            )
                .into_response()
        }
        Err(error) => return api::unavailable(&error).into_response(),
    }
    let mut trace = api::trace(&request);
    // The token before the body. Without a live one only a public message
    // is served, and those are small: nothing larger is read, or waited for.
    let proven = api::prove(db, &app, &headers, Some(&api::mcp_resource(&app))).await;
    db.release();
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let bytes = match &proven {
        Ok(_) => axum::body::to_bytes(request.into_body(), api::API_BODY_LIMIT)
            .await
            .ok(),
        Err(_) if declared.is_some_and(|length| length > PUBLIC_BODY_LIMIT) => None,
        Err(_) => tokio::time::timeout(
            PUBLIC_BODY_WAIT,
            axum::body::to_bytes(request.into_body(), PUBLIC_BODY_LIMIT),
        )
        .await
        .ok()
        .and_then(Result::ok),
    };
    let Some(bytes) = bytes else {
        return match proven {
            Ok(_) => api::error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large").into_response(),
            // The token is what is wrong: say so, so the app signs in again.
            Err(refused) => unproven(&app, refused.answer(&app, db).await, None, None),
        };
    };
    let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
        let mut response = api::reply(
            StatusCode::BAD_REQUEST,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32_700, "message": "Parse error"}}),
        );
        response.extensions_mut().insert(Exchange {
            scope: None,
            operation: Some("mcp.invalid_request".into()),
            reported: None,
            client_identity: None,
            targets: Vec::new(),
            refusal: None,
            error_class: None,
            idle_poll: false,
        });
        return response;
    };
    let meta = message
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get(SelfReport::MCP_META));
    match Reported::from_meta(meta) {
        Reported::Absent => {}
        reported => trace.reported = reported,
    }
    // Tool arguments are model-accessible; they override _meta and headers.
    if message.get("method").and_then(Value::as_str) == Some("tools/call")
        && message
            .pointer("/params/name")
            .and_then(Value::as_str)
            .is_some_and(|name| protocol::takes_self_report(&app.api.registry, name))
    {
        match Reported::from_meta(
            message.pointer(&format!("/params/arguments/{}", SelfReport::MCP_ARGUMENT)),
        ) {
            Reported::Absent => {}
            reported => trace.reported = reported,
        }
    }
    // Stateless: initialize's clientInfo is evidence for that exchange only.
    let initialize_client = (message.get("method").and_then(Value::as_str) == Some("initialize"))
        .then(|| {
            let name = message.pointer("/params/clientInfo/name")?.as_str()?;
            let version = message.pointer("/params/clientInfo/version")?.as_str()?;
            ClientIdentity::parse(&format!("MCP clientInfo: {name}/{version}"))
        })
        .flatten();
    let operation = protocol::operation(&message);
    let edge = &app.api;
    let request_id = message.get("id").cloned();
    if protocol::public(&message) {
        let outcome = protocol::dispatch(db, &edge.registry, &edge.plans, None, &message).await;
        let mut response = answer(
            &app,
            outcome,
            None,
            operation,
            &trace.reported,
            Vec::new(),
            request_id.as_ref(),
        );
        if let Some(exchange) = response.extensions_mut().get_mut::<Exchange>() {
            exchange.client_identity = initialize_client;
        }
        return response;
    }
    let agent = match proven {
        Ok(proven) => api::seal(db, &app, &headers, &trace, proven).await,
        Err(refused) => Err(refused.answer(&app, db).await),
    };
    let agent = match agent {
        Ok(agent) => agent,
        Err(refusal) => return unproven(&app, refusal, Some(operation), Some(trace.reported)),
    };
    let api::Agent {
        scope,
        claims,
        trace,
        ..
    } = agent;
    let scope = scope.over_mcp();
    let authority = Grant {
        records: &edge.records,
        access: &edge.access,
        claims: &claims,
        trace: &trace,
    };
    let session = Session {
        scope: &scope,
        authority: &authority,
        step_up: &app.step_up,
        reviews: &edge.reviews,
        chat: Some(edge.access.as_ref()),
    };
    let mut outcome =
        protocol::dispatch(db, &edge.registry, &edge.plans, Some(session), &message).await;
    if operation == "mcp.search" {
        outcome = page_hits(db, &app, &scope, &message, outcome).await;
    } else if operation == "mcp.commit" {
        outcome = step_up_confirm_link(db, &app, &scope, &message, outcome).await;
    }
    let receipt = matches!(operation.as_str(), "mcp.commit" | "mcp.plan")
        && matches!(
            &outcome,
            Outcome::Reply(reply) if reply.pointer("/result/structuredContent").is_some_and(api::is_receipt)
        );
    // A busy bot learns of waiting chat from any other call (ADR 40): a count
    // only, and never on the chat tools themselves, which carry the tenant
    // in their own answers. Every other answer names the tenant it ran in.
    if operation != "mcp.chat_next" && operation != "mcp.chat_reply" {
        if let Outcome::Reply(reply) = &mut outcome {
            if reply.pointer("/result/structuredContent").is_some() {
                let waiting = edge.access.chat_waiting(db, &scope).await;
                protocol::note_chat_waiting(reply, waiting);
                if !receipt {
                    protocol::note_company_left_out(reply, &scope);
                    // A platform operator's call on another tenant's setup names
                    // that tenant in its own `tenant_id` argument: no note.
                    if message.pointer("/params/arguments/tenant_id").is_none() {
                        protocol::note_tenant(reply, scope.tenant(), &scope.tenant_name);
                    }
                }
            }
        }
    }
    let (operation, targets) = if receipt {
        ("mcp.receipt".to_owned(), Vec::new())
    } else {
        (operation, targets(&app, &message, &outcome))
    };
    answer(
        &app,
        outcome,
        Some(scope),
        operation,
        &trace.reported,
        targets,
        request_id.as_ref(),
    )
}

/// `POST /mcp/uploads?file_name=quotation.pdf`: the AI Connect file door.
/// It takes the same bearer token as `/mcp` (audience: the MCP resource)
/// and streams the raw body through Core Document's file rules, so the
/// page's type, malware-scan and permission checks apply. It answers the
/// `artifact_id` that `core.document.create` and
/// `core.document.add_revision` take.
///
/// `POST /mcp/uploads?ticket=<token>` is the short-lived, single-use form
/// `core.document.upload_link` issues: no bearer token, the ticket names its
/// file, and its owner and workplace are re-proved before the bytes arrive.
async fn upload(State(app): State<App>, request: Request) -> Response {
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = api::trace(&request);
    let headers = request.headers().clone();
    let query = Query::<HashMap<String, String>>::try_from_uri(request.uri())
        .map(|Query(query)| query)
        .unwrap_or_default();
    if !single_or_absent(&headers, "origin", |value| value == api::origin(&app)) {
        return api::reply(StatusCode::FORBIDDEN, json!({"error": "invalid_origin"}));
    }
    match allowed(db, &app, api::peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from_static("60"))],
            )
                .into_response()
        }
        Err(error) => return api::unavailable(&error).into_response(),
    }
    let ticket = query
        .get("ticket")
        .filter(|ticket| !ticket.is_empty())
        .cloned();
    let (scope, reported, mut response, refusal) = if let Some(ticket) = ticket {
        let reader = BodyReader::new(request.into_body());
        let (response, refusal) = match app
            .api
            .documents
            .store_link_upload(db, &ticket, reader)
            .await
        {
            Ok(stored) => (api::reply(StatusCode::OK, uploaded(stored)), None),
            Err(error) => {
                let (response, refusal) = document_error(error);
                (*response, refusal)
            }
        };
        (None, trace.reported, response, refusal)
    } else {
        match api::authenticate(db, &app, &headers, &trace, Some(&api::mcp_resource(&app))).await {
            Ok(agent) => {
                let scope = agent.scope.over_mcp();
                let (response, refusal) =
                    match store_upload(db, &app, &scope, &query, request).await {
                        Ok(body) => (api::reply(StatusCode::OK, body), None),
                        Err((response, refusal)) => (*response, refusal),
                    };
                (Some(scope), agent.trace.reported, response, refusal)
            }
            Err(refused) => (None, trace.reported, refused.into_response(), None),
        }
    };
    if response.status() == StatusCode::UNAUTHORIZED {
        response = challenge(&app, response);
    }
    // A ticket lives in the query, and the answer may carry a fresh one.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.extensions_mut().insert(Exchange {
        scope,
        operation: Some("core.document.store_file".into()),
        reported: Some(reported),
        client_identity: None,
        targets: Vec::new(),
        error_class: refusal.clone(),
        refusal,
        idle_poll: false,
    });
    response
}

/// A refused upload's answer and the policy refusal to note on the connection.
type Refused = (Box<Response>, Option<String>);

async fn store_upload(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    query: &HashMap<String, String>,
    request: Request,
) -> Result<Value, Refused> {
    let file_name = query
        .get("file_name")
        .filter(|name| !name.is_empty())
        .cloned()
        .ok_or_else(|| {
            (
                Box::new(api::reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "invalid_request", "message": "Name the file: ?file_name=<name with extension>."}),
                )),
                None,
            )
        })?;
    db.release();
    let reader = BodyReader::new(request.into_body());
    let stored = app
        .api
        .documents
        .store_file_stream(db, scope, StreamUpload { file_name, reader })
        .await
        .map_err(document_error)?;
    Ok(uploaded(stored))
}

fn uploaded(stored: bilibi_core::document::StoredFile) -> Value {
    json!({"result": {
        "artifact_id": stored.artifact_id,
        "scan_status": stored.scan_status.code(),
        "file_name": stored.file_name,
        "content_type": stored.content_type,
        "byte_size": stored.byte_size,
        "sha256": stored.sha256,
        "max_bytes": stored.max_bytes,
        "next": "Pass artifact_id to core.document.create or core.document.add_revision."
    }})
}

/// The request body as an `AsyncRead` the document store can stream.
struct BodyReader {
    stream: axum::body::BodyDataStream,
    current: Vec<u8>,
    offset: usize,
}
impl BodyReader {
    fn new(body: axum::body::Body) -> Self {
        Self {
            stream: body.into_data_stream(),
            current: Vec::new(),
            offset: 0,
        }
    }
}
impl AsyncRead for BodyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        loop {
            if this.offset < this.current.len() {
                let rest = &this.current[this.offset..];
                let take = rest.len().min(buf.remaining());
                buf.put_slice(&rest[..take]);
                this.offset += take;
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut this.stream).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.current = chunk.to_vec();
                    this.offset = 0;
                }
                Poll::Ready(Some(Err(_))) => {
                    return Poll::Ready(Err(io::Error::other("the upload body failed")))
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

fn document_error(failure: bilibi_core::document::WriteError) -> Refused {
    use bilibi_core::document::WriteError as E;
    let (status, body) = match failure {
        E::Invalid(fields) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({
                "error": "invalid_input",
                "fields": fields
                    .iter()
                    .map(|field| json!({"field": field.field, "message": field.message}))
                    .collect::<Vec<_>>()
            }),
        ),
        E::TooLarge { max_bytes } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error": "payload_too_large", "max_bytes": max_bytes}),
        ),
        E::Forbidden | E::Access(Error::Forbidden) => {
            (StatusCode::FORBIDDEN, json!({"error": "forbidden"}))
        }
        E::NotFound | E::Access(Error::NotFound) => {
            (StatusCode::NOT_FOUND, json!({"error": "not_found"}))
        }
        E::Access(Error::Unauthorized) => return (Box::new(api::refused().into_response()), None),
        E::Access(Error::Refused(why)) if why == "ai_tenant_off" => {
            return (
                Box::new(api::tenant_off_refusal().into_response()),
                Some("ai_tenant_off".into()),
            )
        }
        E::Access(error) => return (Box::new(api::unavailable(&error).into_response()), None),
        other => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_input", "message": other.to_string()}),
        ),
    };
    let refusal = api::policy_refusal_code(&body);
    (Box::new(api::reply(status, body)), refusal)
}

async fn step_up_confirm_link(
    db: &Db,
    app: &App,
    scope: &Scope,
    message: &Value,
    mut outcome: Outcome,
) -> Outcome {
    if let Outcome::Reply(reply) = &mut outcome {
        if let Some(content) = reply.pointer_mut("/result/structuredContent") {
            if content.get("error").and_then(Value::as_str) == Some("step_up_required") {
                let operations: Vec<PlannedOperation> = message
                    .pointer("/params/arguments/operations")
                    .cloned()
                    .and_then(|list| serde_json::from_value(list).ok())
                    .unwrap_or_default();
                api::attach_step_up_link(db, app, scope, &operations, content).await;
                reply["result"] = protocol::tool_result(content.clone(), true);
            }
        }
    }
    outcome
}

async fn page_hits(
    db: &Db,
    app: &App,
    scope: &Scope,
    message: &Value,
    mut outcome: Outcome,
) -> Outcome {
    if let Outcome::Reply(reply) = &mut outcome {
        let arguments = &message["params"]["arguments"];
        if let (Some(query), Some(content)) = (
            arguments["query"].as_str(),
            reply.pointer_mut("/result/structuredContent"),
        ) {
            if content.get("result").is_some() {
                let limit = SearchOptions::from_arguments(arguments).limit;
                match crate::page_search::hits(db, app, scope, query, limit).await {
                    Ok(pages) => {
                        content["pages"] = json!(pages);
                        reply["result"] = protocol::tool_result(content.clone(), false);
                    }
                    Err(error) => return Outcome::Unavailable(error),
                }
            }
        }
    }
    outcome
}

/// The answer to a message that needed a live token and had none.
fn unproven(
    app: &App,
    refusal: api::Refusal,
    operation: Option<String>,
    reported: Option<Reported>,
) -> Response {
    let mut response = refusal.into_response();
    if response.status() == StatusCode::UNAUTHORIZED {
        response = challenge(app, response);
    }
    response.extensions_mut().insert(Exchange {
        scope: None,
        operation,
        reported,
        client_identity: None,
        targets: Vec::new(),
        refusal: None,
        error_class: None,
        idle_poll: false,
    });
    response
}

async fn allowed(db: &Db, app: &App, address: Option<std::net::IpAddr>) -> Result<bool, Error> {
    let client = db.get().await?;
    let limit = app
        .api
        .settings
        .get_global(&**client, protocol::REQUESTS_PER_MINUTE)
        .await?
        .as_u64()
        .and_then(|limit| u32::try_from(limit).ok())
        .ok_or(Error::Invalid)?;
    Ok(app.api.admit_machine("mcp", address, limit))
}

/// The bearer challenge names the protected-resource document, so a client
/// can discover the authorization server (RFC 9728).
fn challenge(app: &App, mut response: Response) -> Response {
    let value = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
        api::origin(app)
    );
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&value).unwrap_or(HeaderValue::from_static("Bearer")),
    );
    response
}

fn answer(
    app: &App,
    outcome: Outcome,
    scope: Option<Scope>,
    operation: String,
    reported: &Reported,
    targets: Vec<Target>,
    request_id: Option<&Value>,
) -> Response {
    let error_class = match &outcome {
        Outcome::Reply(reply) => api::mcp_is_error_class(reply),
        _ => None,
    };
    let refusal = match &outcome {
        Outcome::Reply(reply) if error_class.is_some() => reply
            .pointer("/result/structuredContent")
            .and_then(api::policy_refusal_code),
        _ => None,
    };
    // An idle `chat_next` leaves no exchange row (`Exchange::idle_poll`).
    let idle_poll = operation == "mcp.chat_next"
        && matches!(&outcome, Outcome::Reply(reply)
            if reply.pointer("/result/isError").and_then(Value::as_bool) == Some(false)
                && reply.pointer("/result/structuredContent").is_some_and(api::is_idle_poll));
    // An MCP tool error is HTTP 200 with `isError`, and a JSON-RPC error is
    // HTTP 200 with an `error` object: record either so the activity views do
    // not read a refused commit as a saved change.
    let error_class = match &outcome {
        Outcome::Reply(reply)
            if reply
                .pointer("/result/isError")
                .and_then(Value::as_bool)
                .unwrap_or(false) =>
        {
            Some(refusal.clone().unwrap_or_else(|| "tool_error".to_owned()))
        }
        Outcome::Reply(reply) if reply.get("error").is_some() => Some("json_rpc_error".to_owned()),
        Outcome::Reply(reply) if operation == "mcp.read" => reply
            .pointer("/result/structuredContent")
            .and_then(api::unanswered_reads_class),
        Outcome::Unavailable(_) => Some("temporarily_unavailable".to_owned()),
        _ => None,
    };
    let mut response = match outcome {
        Outcome::Accepted => StatusCode::ACCEPTED.into_response(),
        Outcome::Reply(reply) => api::reply(StatusCode::OK, record_urls(app, reply)),
        Outcome::Unauthorized => challenge(app, api::refused().into_response()),
        Outcome::Unavailable(error) => match request_id {
            Some(id) => {
                let busy = matches!(error, Error::Busy);
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: MCP storage failure: {error}"
                );
                let message = if busy {
                    "Temporarily busy. Please try again shortly."
                } else {
                    "The server could not complete the request due to a temporary storage error."
                };
                let mut reply = api::reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32_603,
                            "message": message,
                            "data": {
                                "error": if busy { "busy" } else { "temporarily_unavailable" },
                                "message": message
                            }
                        }
                    }),
                );
                if busy {
                    crate::retry_shortly(reply.headers_mut());
                }
                reply
            }
            None => api::unavailable(&error).into_response(),
        },
    };
    response.extensions_mut().insert(Exchange {
        scope,
        operation: Some(operation),
        reported: Some(reported.clone()),
        client_identity: None,
        targets,
        refusal,
        error_class,
        idle_poll,
    });
    response
}

/// What a tool call operated on, for the exchange row (`agent_targets.rs`): a
/// `read` or an app's card names one operation, a `plan` or `commit` each
/// operation of its list. A failed call names nothing it did not do: only
/// reads and committed writes record their answer's records.
fn targets(app: &App, message: &Value, outcome: &Outcome) -> Vec<Target> {
    let Outcome::Reply(reply) = outcome else {
        return Vec::new();
    };
    let (Some(name), Some(arguments)) = (
        message.pointer("/params/name").and_then(Value::as_str),
        message.pointer("/params/arguments"),
    ) else {
        return Vec::new();
    };
    let failed = reply
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let answer = reply.pointer("/result/structuredContent");
    let records = &app.api.records;
    let planned = || -> Vec<PlannedOperation> {
        arguments
            .get("operations")
            .cloned()
            .and_then(|list| serde_json::from_value(list).ok())
            .unwrap_or_default()
    };
    match name {
        "read" if !failed && arguments.get("reads").is_some() => {
            let reads: Vec<PlannedOperation> =
                serde_json::from_value(arguments["reads"].clone()).unwrap_or_default();
            api::read_targets(app, &reads, answer)
        }
        "read" if !failed => {
            let (Some(key), Some(input)) = (
                arguments.get("key").and_then(Value::as_str),
                arguments.get("input"),
            ) else {
                return Vec::new();
            };
            vec![agent_targets::read(records, key, input, answer)]
        }
        "plan" => api::planned_targets(app, &planned(), None),
        "commit" if !failed => api::planned_targets(app, &planned(), answer),
        _ => match app
            .api
            .registry
            .apps
            .get(name)
            .map(|app| &app.definition.source)
        {
            Some(AppSource::Operation(key)) if !failed => {
                vec![agent_targets::read(records, key, arguments, answer)]
            }
            _ => Vec::new(),
        },
    }
}

/// Absolute result links belong to the host; domain operations return paths.
/// Search results carry a `path`, and record references their `kind`, `id`
/// and `path` (`api::record_urls`).
fn record_urls(app: &App, mut reply: Value) -> Value {
    let Some(structured) = reply.pointer_mut("/result/structuredContent") else {
        return reply;
    };
    let before = structured.clone();
    api::record_urls(api::origin(app), structured);
    if *structured == before {
        return reply;
    }
    let content_value = reply["result"]["structuredContent"].clone();
    let updated_links = bilibi_base::agent_api::links_text(&content_value);
    if let Some(blocks) = reply
        .pointer_mut("/result/content")
        .and_then(Value::as_array_mut)
    {
        if let Some(first) = blocks.first_mut() {
            first["text"] = json!(content_value.to_string());
        }
        if let Some(note) = updated_links {
            for block in blocks.iter_mut().skip(1) {
                if block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.starts_with("Where to see the completed work"))
                {
                    block["text"] = json!(note);
                }
            }
        }
    } else {
        reply["result"]["content"] = json!([{"type": "text", "text": content_value.to_string()}]);
    }
    reply
}
