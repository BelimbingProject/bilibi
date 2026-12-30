//! Host agent edge: OAuth discovery, device authorization and token endpoints,
//! the bearer `AgentAuth` boundary and the `/api/v1` operation and plan
//! endpoints; `/mcp` (`mcp.rs`) shares this boundary and its recorder. Answers
//! are JSON only, errors included. Every request here is one incoming
//! Integration exchange, recorded after dispatch, except a refusal that proved
//! no credential: `api_gate.rs` budgets those per sender and counts them
//! instead. Bodies, query strings, authorization headers and token values
//! never reach the recorder.
//!
//! A bearer token is a claim, never a grant: each request reproves the grant,
//! the account and its party facets (`AgentAccess::seal`), then seals a fresh
//! scope carrying the agent facet. Nothing is cached across requests.
use crate::{agent_targets, App};
#[path = "api_reviews.rs"]
mod reviews;
use axum::{
    body::Body,
    extract::{ConnectInfo, FromRequest, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use bilibi_agent::{
    AgentAccess, AgentClaims, ClientRegistration, CodeExchange, OAuthError, Throttle, CLIENT_ID,
    DEVICE_GRANT, OAUTH_REQUESTS_PER_MINUTE, OAUTH_SCOPE,
};
use bilibi_base::{
    agent_api::{
        plans::{CredentialHold, PlanAuthority, PlanIdentity, PlannedOperation, Plans},
        refusal, Attempt, Kind, Registry, SearchOptions, SEARCH_LIMIT,
    },
    integration::{Incoming, Integration, Target},
    settings::Settings,
    tenancy::{ClientIdentity, ProofFuture, Scope, SelfReport},
};
use bilibi_database::Db;
use bilibi_database::Error;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Instant,
};
use tokio_postgres::Transaction;

pub const AGENT_ID_HEADER: &str = "x-bilibi-agent-id";
const RUN_ID_HEADER: &str = "x-bilibi-run-id";
pub(crate) const TRACE_HEADER: &str = "x-bilibi-trace-id";
/// A plan may encode up to 1 MiB canonically, plus inline file content; leave
/// room for whitespace.
pub(crate) const API_BODY_LIMIT: usize = (2 << 20) + bilibi_base::agent_api::INLINE_FILE_BASE64;

/// Host-owned paths no discovered page may claim.
pub fn reserved(path: &str) -> bool {
    path == "/api/v1"
        || path.starts_with("/api/v1/")
        || path.starts_with("/.well-known/")
        || path == "/scim"
        || path.starts_with("/scim/")
        || path == "/webhooks"
        || path.starts_with("/webhooks/")
        || crate::visitor::reserved(path)
        || [
            "/oauth/device_authorization",
            "/oauth/token",
            "/oauth/register",
            "/mcp",
        ]
        .contains(&path)
}

/// Services this edge composes; built once at boot from the registry.
pub struct Edge {
    pub(crate) access: Arc<AgentAccess>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) plans: Arc<Plans>,
    pub(crate) reviews: Arc<bilibi_base::agent_api::Reviews>,
    /// Names the record kind an operation acts on, for the exchange row.
    pub(crate) records: Arc<bilibi_base::records::Records>,
    pub(crate) documents: Arc<bilibi_core::document::Documents>,
    bulk_data: Arc<bilibi_base::bulk_data::BulkData>,
    integration: Arc<Integration>,
    pub(crate) settings: Arc<Settings>,
    users: Arc<bilibi_user::UserService>,
    /// Per-sender minutes of the machine edges: OAuth, MCP, SCIM and the SSO
    /// back-channel.
    machines: Throttle,
    /// Per-sender minutes of people signing in, accepting an invitation or
    /// recovering a password, kept apart so a flood of machine requests never
    /// crowds out a sign-in key.
    people: Throttle,
    /// Verified invitation IDs, counted across senders.
    invitations: Throttle,
    /// The per-sender budget and refusal counts of unauthenticated traffic.
    pub(crate) gate: crate::api_gate::Gate,
}
impl Edge {
    pub fn new(services: &bilibi_module_registry::Services) -> bilibi_database::Result<Self> {
        Ok(Self {
            access: services.get("core/agent.grants")?,
            registry: services.get("base/agent_api.registry")?,
            plans: services.get("base/agent_api.plans")?,
            reviews: services.get("base/agent_api.reviews")?,
            records: services.get(bilibi_base::records::SERVICE)?,
            documents: services.get(bilibi_core::document::SERVICE)?,
            bulk_data: services.get(bilibi_base::bulk_data::SERVICE)?,
            integration: services.get(bilibi_base::integration::SERVICE)?,
            settings: services.get("base/settings.store")?,
            users: services.get("core/user.accounts")?,
            machines: Throttle::default(),
            people: Throttle::default(),
            invitations: Throttle::default(),
            gate: crate::api_gate::Gate::default(),
        })
    }
    /// Whether `address` may make another `kind` request this minute on a
    /// machine edge, keyed by [`sender_key`].
    pub(crate) fn admit_machine(
        &self,
        kind: &str,
        address: Option<IpAddr>,
        per_minute: u32,
    ) -> bool {
        let key = format!("{kind}:{}", sender_key(address));
        self.machines.allow_among(&key, per_minute, SENDER_KEYS)
    }
    /// The same for a person signing in, accepting an invitation, recovering a
    /// password or starting SSO, counted apart from the machine edges.
    /// Throttled requests fold into the per-minute guest audit aggregate.
    pub(crate) fn admit_person(
        &self,
        kind: &'static str,
        address: Option<IpAddr>,
        per_minute: u32,
    ) -> bool {
        let key = format!("{kind}:{}", sender_key(address));
        let allowed = self.people.allow_among(&key, per_minute, SENDER_KEYS);
        if !allowed {
            self.users.count_sign_in_refusal(kind, "throttled");
        }
        allowed
    }

    /// Only after Core User verified the link and the form passed validation.
    /// One password attempt per link also bounds concurrent submissions before
    /// the transaction spends the link. Repeats cost no other member a place.
    pub(crate) fn admit_join(
        &self,
        invitation: &bilibi_user::InvitationAcceptance,
        address: Option<IpAddr>,
        per_minute: u32,
    ) -> bool {
        if !self
            .invitations
            .allow_among(&invitation.id.to_string(), 1, SENDER_KEYS)
        {
            self.users.count_sign_in_refusal("invitation", "throttled");
            return false;
        }
        self.admit_person("invitation", address, per_minute)
    }
}

/// Senders each edge limiter counts in one minute, as the visitor edge and
/// the gate do; a new sender beyond this is refused until the minute ends.
/// With IPv6 keyed by /64, filling it takes 65,536 networks.
const SENDER_KEYS: usize = 65_536;

pub fn router(app: App) -> Router<App> {
    let api = Router::new()
        .route("/api/v1/hello", get(hello))
        .route("/api/v1/search", get(search))
        .route("/api/v1/operations", get(describe_each))
        .route("/api/v1/operations/{key}", get(describe))
        .route("/api/v1/guides", get(guide_each))
        .route("/api/v1/guides/{key}", get(guide))
        .route("/api/v1/reads", post(read_each))
        .route("/api/v1/operations/{key}/call", post(call))
        .route("/api/v1/plans", post(plan))
        .route("/api/v1/plans/commit", post(commit))
        .route("/api/v1/reviews", post(reviews::create))
        .route("/api/v1/reviews/status", post(reviews::status))
        .route("/api/v1/bulk-data/uploads", post(bulk_upload))
        .route("/api/v1/chat/next", post(chat_next))
        .route("/api/v1/chat/reply", post(chat_reply))
        .route("/api/v1", any(not_found))
        .route("/api/v1/{*rest}", any(not_found));
    Router::new()
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route("/.well-known/bilibi", get(descriptor))
        .route("/oauth/device_authorization", post(device))
        .route("/oauth/token", post(token))
        .route("/oauth/register", post(register))
        .merge(api)
        .merge(crate::mcp::router())
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::from_fn_with_state(app, record))
}

/// One request's correlation ID and what it said about its agent, set before
/// dispatch.
#[derive(Clone, Default)]
pub(crate) struct Trace {
    pub(crate) id: String,
    pub(crate) reported: Reported,
    pub(crate) client_identity: Option<ClientIdentity>,
}
/// The self-report a request carried (ADR 01, "Agent identity at runtime").
/// A malformed value is dropped and only the fact is recorded; neither case
/// refuses the request, and nothing here is ever authority.
#[derive(Clone, Default)]
pub(crate) enum Reported {
    #[default]
    Absent,
    Valid(SelfReport),
    Malformed,
}
impl Reported {
    /// One header value; a repeated or non-text header is malformed.
    fn from_headers(headers: &HeaderMap) -> Self {
        let mut values = headers.get_all(SelfReport::HEADER).iter();
        match (values.next(), values.next()) {
            (None, _) => Self::Absent,
            (Some(value), None) => value.to_str().map_or(Self::Malformed, Self::parse),
            _ => Self::Malformed,
        }
    }
    /// An MCP request's `params._meta` entry; absent when not sent.
    pub(crate) fn from_meta(value: Option<&Value>) -> Self {
        match value {
            None => Self::Absent,
            Some(Value::String(value)) => Self::parse(value),
            Some(_) => Self::Malformed,
        }
    }
    fn parse(value: &str) -> Self {
        SelfReport::parse(value).map_or(Self::Malformed, Self::Valid)
    }
    pub(crate) fn report(&self) -> Option<&SelfReport> {
        match self {
            Self::Valid(report) => Some(report),
            Self::Absent | Self::Malformed => None,
        }
    }
}
/// What dispatch learned for the exchange row. The scope is the sealed bearer
/// scope; without one the row is a system row the operator alone can see.
/// `reported` replaces the header's self-report when the body carried one.
#[derive(Clone, Default)]
pub(crate) struct Exchange {
    pub(crate) scope: Option<Scope>,
    pub(crate) operation: Option<String>,
    pub(crate) reported: Option<Reported>,
    pub(crate) client_identity: Option<ClientIdentity>,
    /// What the request operated on (`agent_targets.rs`).
    pub(crate) targets: Vec<Target>,
    /// A successful `chat_next` that delivered and acknowledged nothing: an
    /// idle poll writes no row, so polling cannot push real requests out of the activity views or
    /// make a connection read "just now" while it only waits.
    pub(crate) idle_poll: bool,
    /// Policy refusal code to record on the connection, extracted by
    /// [`policy_refusal_code`].
    pub(crate) refusal: Option<String>,
    /// Class stored on the exchange row. Set for a policy refusal and for an
    /// MCP `isError` tool result, including HTTP 200, which would otherwise
    /// record as a successful save.
    pub(crate) error_class: Option<String>,
}

/// Extract a recordable policy refusal code from a `/api/v1` or `/mcp` error body.
pub(crate) fn policy_refusal_code(body: &Value) -> Option<String> {
    let code = body.get("error").and_then(Value::as_str)?;
    matches!(
        code,
        "ai_tenant_off"
            | "forbidden"
            | "channel_not_allowed"
            | "review_required"
            | "step_up_required"
    )
    .then(|| code.to_owned())
}

/// Error class of an MCP tool result that failed with `isError`. `None` when
/// the tool succeeded. A missing or unsafe code is `tool_error`, so the row
/// still records a failure the activity list can name.
pub(crate) fn mcp_is_error_class(reply: &Value) -> Option<String> {
    if reply.pointer("/result/isError").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(
        reply
            .pointer("/result/structuredContent/error")
            .and_then(Value::as_str)
            .filter(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
            .unwrap_or("tool_error")
            .to_owned(),
    )
}

async fn record(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let started = Instant::now();
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let method = request.method().to_string();
    let endpoint = request.uri().path().to_owned();
    let agent_id = label(request.headers(), AGENT_ID_HEADER);
    let run_id = label(request.headers(), RUN_ID_HEADER);
    let reported = Reported::from_headers(request.headers());
    let client_identity = client_identity(
        request.headers(),
        matches!(endpoint.as_str(), "/mcp" | "/mcp/uploads"),
    );
    // Before anything else is read: a sender out of budget costs no lookup,
    // no handler and no row.
    let gate = &app.api.gate;
    // Discovery and sign-in check no token, so one sent there changes nothing.
    let bearer = bearer(request.headers()).is_some() && crate::api_gate::checks_token(&endpoint);
    let sender = sender_key(peer_address(&request));
    // A unit of its own, ended before the request's (ADR 38).
    if let Err(error) = gate.open(&app.pool.open(), &app).await {
        return unavailable(&error).into_response();
    }
    if !gate.admit(&sender, bearer) {
        gate.absorb(&endpoint, StatusCode::TOO_MANY_REQUESTS);
        let mut response = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    request.extensions_mut().insert(Trace {
        id: trace.clone(),
        reported: reported.clone(),
        client_identity: client_identity.clone(),
    });
    let mut response = next.run(request).await;
    let exchange = response
        .extensions_mut()
        .remove::<Exchange>()
        .unwrap_or_default();
    let status = response.status();
    if exchange.scope.is_none() && crate::api_gate::absorbed(status) {
        if bearer && status == StatusCode::UNAUTHORIZED {
            gate.spend(&sender);
        }
        gate.absorb(&endpoint, status);
        return response;
    }
    if exchange.idle_poll && status == StatusCode::OK {
        // A successful idle poll proves the app works again: drop the
        // connection's refusal, whichever tenant stored it, so the views stop
        // showing a recovered one.
        if let Some(scope) = exchange.scope.as_ref() {
            let db = app.pool.open();
            if let Err(error) = app.api.access.clear_refusal(&db, scope).await {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: recovered agent refusal was not cleared: {error}"
                );
            }
        }
        if let Ok(value) = HeaderValue::from_str(&trace) {
            response.headers_mut().insert(TRACE_HEADER, value);
        }
        return response;
    }
    let reported = exchange.reported.unwrap_or(reported);
    let incoming = Incoming {
        method: Some(method),
        operation: Some(
            exchange
                .operation
                .unwrap_or_else(|| endpoint.clone())
                .chars()
                .take(255)
                .collect(),
        ),
        endpoint: Some(endpoint),
        response_status: i16::try_from(status.as_u16()).ok(),
        duration_ms: Some(i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX)),
        connection_id: exchange
            .scope
            .as_ref()
            .and_then(Scope::agent)
            .map(|agent| agent.connection().to_string()),
        agent_id,
        run_id,
        agent_self_report: reported.report().map(|report| report.as_str().to_owned()),
        agent_self_report_malformed: matches!(reported, Reported::Malformed),
        client_identity: exchange
            .client_identity
            .or(client_identity)
            .map(|client| client.as_str().to_owned()),
        correlation_id: Some(trace.clone()),
        targets: exchange.targets,
        error_class: exchange
            .error_class
            .clone()
            .or_else(|| exchange.refusal.clone()),
        ..Incoming::default()
    };
    let integration = &app.api.integration;
    let recorded = match &exchange.scope {
        Some(scope) => {
            let outcome = integration.record_incoming(scope, &incoming).await;
            if let (Some(agent), Some(code)) = (scope.agent(), exchange.refusal.as_deref()) {
                let db = app.pool.open();
                note_refusal(&app.api.access, &db, agent.connection(), code).await;
            }
            outcome
        }
        None => integration.record_incoming_system(&incoming).await,
    };
    if let Err(error) = recorded {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: API exchange {trace} was not recorded: {error}"
        );
    }
    if let Ok(value) = HeaderValue::from_str(&trace) {
        response.headers_mut().insert(TRACE_HEADER, value);
    }
    response
}

/// Transport evidence only: never infer a model from a harness User-Agent.
/// An omitted/malformed label is stated explicitly for every MCP exchange.
pub(crate) fn client_identity(headers: &HeaderMap, mcp: bool) -> Option<ClientIdentity> {
    let mut values = headers.get_all(header::USER_AGENT).iter();
    let client = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(|value| {
            let value: String = value.chars().take(ClientIdentity::MAX_LEN - 12).collect();
            ClientIdentity::parse(&format!("User-Agent: {value}"))
        }),
        _ => None,
    };
    client.or_else(|| {
        mcp.then(|| ClientIdentity::parse("MCP: client identity not supplied"))
            .flatten()
    })
}

/// A self-reported label; an unshowable value is treated as not stated.
pub(crate) fn label(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    (values.next().is_none() && bilibi_agent::valid_label(value)).then(|| value.to_owned())
}

/// Absolute links belong to the host; operations return paths. Every record
/// reference in an answer (an object with `kind`, `id` and a page `path`,
/// as `base/records` returns them) gains its `url`.
pub(crate) fn record_urls(origin: &str, value: &mut Value) {
    fn visit(origin: &str, value: &mut Value) {
        match value {
            Value::Object(map) => {
                let url = (map.contains_key("kind") && map.contains_key("id"))
                    .then(|| map.get("path").and_then(Value::as_str))
                    .flatten()
                    .filter(|path| path.starts_with('/'))
                    .map(|path| format!("{origin}{path}"));
                if let Some(url) = url {
                    map.insert("url".into(), json!(url));
                }
                for value in map.values_mut() {
                    visit(origin, value);
                }
            }
            Value::Array(items) => {
                for value in items {
                    visit(origin, value);
                }
            }
            _ => {}
        }
    }
    visit(origin, value);
    bilibi_base::agent_api::retarget_origin(origin, value);
    if let Some(receipt) = value
        .get_mut("committed")
        .filter(|receipt| receipt["replayed"] == true)
    {
        bilibi_base::agent_api::retarget_origin(origin, receipt);
    }
}

pub(crate) fn is_receipt(answer: &Value) -> bool {
    answer["replayed"] == true || answer["committed"]["replayed"] == true
}

/// What a plan or commit operated on: each operation with its input and, for
/// a commit, its committed entry (`results[i]`).
pub(crate) fn planned_targets(
    app: &App,
    operations: &[PlannedOperation],
    committed: Option<&Value>,
) -> Vec<Target> {
    operations
        .iter()
        .take(Target::MAX)
        .enumerate()
        .map(|(index, op)| {
            let done = committed.and_then(|answer| answer.pointer(&format!("/results/{index}")));
            agent_targets::write(&app.api.records, &op.key, &op.input, done)
        })
        .collect()
}

/// What a list of reads operated on: each read that answered.
pub(crate) fn read_targets(
    app: &App,
    reads: &[PlannedOperation],
    answer: Option<&Value>,
) -> Vec<Target> {
    let answered = reads.iter().enumerate().filter_map(|(index, read)| {
        let entry = answer?.pointer(&format!("/results/{index}"))?;
        entry.get("result")?;
        Some((read.key.as_str(), &read.input, entry))
    });
    agent_targets::reads(&app.api.records, answered)
}

/// The error class of a list of reads none of which answered, so it records
/// as refused, as one refused read does. `None` for any other answer.
pub(crate) fn unanswered_reads_class(answer: &Value) -> Option<String> {
    let entries = answer.get("results")?.as_array()?;
    if entries.iter().any(|entry| entry.get("result").is_some()) {
        return None;
    }
    Some(
        entries
            .iter()
            .find_map(policy_refusal_code)
            .unwrap_or_else(|| "tool_error".to_owned()),
    )
}

/// An operation, plan or commit answer with `record_urls` applied to its
/// body, a refusal's too (a rejected plan carries the previews of its other
/// operations), as `/mcp` does for every tool result.
fn with_record_urls(app: &App, result: Result<Value, Refusal>) -> Result<Value, Refusal> {
    match result {
        Ok(mut answer) => {
            record_urls(origin(app), &mut answer);
            Ok(answer)
        }
        Err(mut refusal) => {
            record_urls(origin(app), &mut refusal.body);
            Err(refusal)
        }
    }
}

pub(crate) fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}
/// A JSON refusal; `challenge` adds the bearer `WWW-Authenticate` header.
pub(crate) struct Refusal {
    status: StatusCode,
    body: Value,
    challenge: bool,
    busy: bool,
}
impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut response = reply(self.status, self.body);
        if self.challenge {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.busy {
            crate::retry_shortly(response.headers_mut());
        }
        response
    }
}
fn refusal(status: StatusCode, body: Value) -> Refusal {
    Refusal {
        status,
        body,
        challenge: false,
        busy: false,
    }
}
pub(crate) fn error(status: StatusCode, code: &str) -> Refusal {
    refusal(status, json!({"error": code}))
}
async fn not_found() -> Refusal {
    error(StatusCode::NOT_FOUND, "not_found")
}
async fn method_not_allowed() -> Refusal {
    error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
}
pub(crate) fn unavailable(error: &Error) -> Refusal {
    bilibi_module_registry::server_log!(Warning, "warning: agent edge storage failure: {error}");
    let busy = matches!(error, Error::Busy);
    let message = if busy {
        "The server is temporarily busy. Please try again shortly."
    } else {
        "The server could not complete the request due to a temporary storage error."
    };
    Refusal {
        busy,
        ..refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": if busy { "busy" } else { "temporarily_unavailable" },
                "message": message
            }),
        )
    }
}

pub(crate) fn origin(app: &App) -> &str {
    app.origin.trim_end_matches('/')
}
/// The MCP endpoint's protected-resource identifier, from `APP_ORIGIN`.
pub fn mcp_resource(app: &App) -> String {
    format!("{}/mcp", origin(app))
}

// --- OAuth discovery ---------------------------------------------------------

async fn metadata(State(app): State<App>) -> Response {
    let base = origin(&app);
    reply(
        StatusCode::OK,
        json!({
            "issuer": base,
            "device_authorization_endpoint": format!("{base}/oauth/device_authorization"),
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "client_id_metadata_document_supported": true,
            "response_types_supported": ["code"],
            "grant_types_supported": [DEVICE_GRANT, "authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": [OAUTH_SCOPE],
            "authorization_response_iss_parameter_supported": true,
            "token_endpoint_auth_methods_supported": ["none"],
        }),
    )
}
async fn protected_resource(State(app): State<App>) -> Response {
    reply(
        StatusCode::OK,
        json!({
            "resource": mcp_resource(&app),
            "authorization_servers": [origin(&app)],
            "scopes_supported": [OAUTH_SCOPE],
            "bearer_methods_supported": ["header"],
        }),
    )
}
async fn descriptor(State(app): State<App>) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let instance = match app.instance(db).await {
        Ok(instance) => instance,
        Err(error) => return unavailable(&error).into_response(),
    };
    let base = origin(&app);
    reply(
        StatusCode::OK,
        json!({
            "api_base": format!("{base}/api/v1"),
            "api_version": "1",
            "plan_endpoint": format!("{base}/api/v1/plans"),
            "commit_endpoint": format!("{base}/api/v1/plans/commit"),
            "reviews_endpoint": format!("{base}/api/v1/reviews"),
            "review_status_endpoint": format!("{base}/api/v1/reviews/status"),
            "server_name": instance.server_name(),
            "mcp_endpoint": mcp_resource(&app),
            "device_authorization_endpoint": format!("{base}/oauth/device_authorization"),
            "verification_uri": format!("{base}{}", bilibi_agent::DEVICE_PAGE),
            "client_id": CLIENT_ID,
        }),
    )
}

// --- OAuth device authorization and token ------------------------------------

/// OAuth form fields, urlencoded as RFC 6749 requires or as a JSON object.
/// Non-string values count as absent.
async fn params(request: Request) -> Option<HashMap<String, String>> {
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if json {
        let Json(fields) = Json::<Map<String, Value>>::from_request(request, &())
            .await
            .ok()?;
        Some(
            fields
                .into_iter()
                .filter_map(|(key, value)| match value {
                    Value::String(value) => Some((key, value)),
                    _ => None,
                })
                .collect(),
        )
    } else {
        let axum::Form(fields) = axum::Form::<HashMap<String, String>>::from_request(request, &())
            .await
            .ok()?;
        Some(fields)
    }
}

/// [`client_address`] of a whole request.
pub(crate) fn peer_address(request: &Request) -> Option<IpAddr> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    client_address(peer, request.headers())
}

/// The client's address, for callers that hold the peer and the headers
/// apart (a form handler that cannot take the whole request). The peer is
/// the client itself, the client a listed proxy on another machine named
/// (`proxies::resolve` put it in the peer's place), or a proxy on this
/// machine, whose `X-Forwarded-For` is then read as
/// `TrustedProxies::client` describes. `None` only when the server was not
/// given connection info.
pub(crate) fn client_address(peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    Some(
        bilibi_base::session::TrustedProxies::default()
            .client(peer?.ip(), crate::proxies::hops(headers)),
    )
}

/// The key a public edge budgets a sender under: its IPv4 address, or the
/// /64 network of its IPv6 address, since one subscriber is usually handed a
/// whole /64 and could otherwise take a fresh key per request.
pub(crate) fn sender_key(address: Option<IpAddr>) -> String {
    match address.map(|ip| ip.to_canonical()) {
        Some(IpAddr::V6(ip)) => {
            let [a, b, c, d, ..] = ip.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
        Some(ip) => ip.to_string(),
        None => "unknown".into(),
    }
}

/// Whether `address` may make another `kind` request this minute on a
/// machine edge, under `agent_access.oauth_requests_per_minute`.
pub(crate) async fn allowed(
    db: &Db,
    app: &App,
    kind: &str,
    address: Option<IpAddr>,
) -> Result<bool, Error> {
    Ok(app
        .api
        .admit_machine(kind, address, oauth_limit(db, app).await?))
}

/// `agent_access.oauth_requests_per_minute`.
pub(crate) async fn oauth_limit(db: &Db, app: &App) -> Result<u32, Error> {
    let client = db.get().await?;
    app.api
        .settings
        .get_global(&**client, OAUTH_REQUESTS_PER_MINUTE)
        .await?
        .as_u64()
        .and_then(|limit| u32::try_from(limit).ok())
        .ok_or(Error::Invalid)
}

/// Token-endpoint answers are never cached (RFC 6749 section 5.1).
fn oauth(result: Result<Value, OAuthError>) -> Response {
    let mut response = match result {
        Ok(body) => reply(StatusCode::OK, body),
        Err(OAuthError::Other(error)) => unavailable(&error).into_response(),
        Err(code) => error(StatusCode::BAD_REQUEST, &code.to_string()).into_response(),
    };
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// A sender past its minute on an endpoint that starts something
/// (registration, device authorization): `429` with `Retry-After`, as the
/// gate answers. `slow_down` is RFC 8628's answer to a poll of the token
/// endpoint, where it tells the client to keep polling at a longer interval;
/// a client that has no device code yet has nothing to poll.
fn rate_limited() -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// A registration body refused before `AgentAccess` could read it.
async fn unreadable_registration(app: &App, db: &Db, why: &'static str) -> Response {
    app.api.access.refused_request(db, "register", why).await;
    oauth(Err(OAuthError::InvalidClientMetadata))
}

/// RFC 7591 registration is intentionally unauthenticated. The same direct
/// sender attribution and operator-set limiter as the token edge apply.
async fn register(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match allowed(db, &app, "register", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return rate_limited(),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Ok(Json(value)) = Json::<Value>::from_request(request, &app).await else {
        return unreadable_registration(&app, db, "the registration is not a JSON object").await;
    };
    if value.get("client_secret").is_some() || value.get("client_secret_expires_at").is_some() {
        return unreadable_registration(&app, db, "the registration contains a client secret")
            .await;
    }
    let Ok(registration) = serde_json::from_value::<ClientRegistration>(value) else {
        return unreadable_registration(&app, db, "the registration has a field of the wrong type")
            .await;
    };
    let result = app.api.access.register_client(db, &registration).await;
    let success = result.is_ok();
    let mut response = oauth(result);
    if success {
        *response.status_mut() = StatusCode::CREATED;
    }
    response
}

async fn device(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match allowed(db, &app, "device", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return rate_limited(),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Some(fields) = params(request).await else {
        let why = "the device request could not be read";
        app.api.access.refused_request(db, "device", why).await;
        return oauth(Err(OAuthError::InvalidRequest));
    };
    let field = |key: &str| fields.get(key).map(String::as_str).unwrap_or_default();
    // An empty field is an absent one, as `field` reads the others.
    let stated = |key: &str| {
        fields
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let started = app
        .api
        .access
        .start_device_for(
            db,
            field("client_id"),
            stated("agent_id"),
            stated("resource"),
            &mcp_resource(&app),
        )
        .await;
    oauth(started.map(|start| {
        let uri = format!("{}{}", origin(&app), bilibi_agent::DEVICE_PAGE);
        json!({
            "device_code": start.device_code,
            "user_code": start.user_code,
            "expires_in": start.expires_in,
            "interval": start.interval,
            "verification_uri_complete": format!("{uri}?user_code={}", query_value(&start.user_code)),
            "verification_uri": uri,
        })
    }))
}

fn query_value(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

async fn token(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match app.secure_origin(db).await {
        Ok(true) => {}
        Ok(false) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_request", "error_description":"APP_ORIGIN must use HTTPS. Only a Dev copy on this computer may use HTTP on a loopback address."}),
            )
        }
        Err(error) => return unavailable(&error).into_response(),
    }
    let client_identity = client_identity(request.headers(), false);
    match allowed(db, &app, "token", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return oauth(Err(OAuthError::SlowDown)),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Some(fields) = params(request).await else {
        let why = "the token request could not be read";
        app.api.access.refused_request(db, "token", why).await;
        return oauth(Err(OAuthError::InvalidRequest));
    };
    let field = |key: &str| fields.get(key).map(String::as_str).unwrap_or_default();
    let access = &app.api.access;
    let issued = match fields.get("grant_type").map(String::as_str) {
        None => {
            let why = "the token request names no grant_type";
            access.refused_request(db, "token", why).await;
            Err(OAuthError::InvalidRequest)
        }
        Some(DEVICE_GRANT) => {
            access
                .exchange(db, field("client_id"), field("device_code"))
                .await
        }
        Some("refresh_token") => {
            access
                .refresh(
                    db,
                    field("client_id"),
                    field("refresh_token"),
                    fields.get("resource").map(String::as_str),
                )
                .await
        }
        Some("authorization_code") => {
            let exchange = CodeExchange {
                code: field("code").into(),
                client_id: field("client_id").into(),
                redirect_uri: field("redirect_uri").into(),
                code_verifier: field("code_verifier").into(),
                resource: field("resource").into(),
            };
            access
                .exchange_code_from(db, &exchange, &mcp_resource(&app), client_identity.as_ref())
                .await
        }
        Some(_) => {
            let why = "the token request asks for a grant_type Bilibi does not offer";
            access.refused_request(db, "token", why).await;
            return oauth_code("unsupported_grant_type");
        }
    };
    oauth(issued.map(|tokens| {
        let mut body = json!({
            "access_token": tokens.access_token,
            "refresh_token": tokens.refresh_token,
            "token_type": tokens.token_type,
            "expires_in": tokens.expires_in,
        });
        if let Some(scope) = tokens.scope {
            body["scope"] = json!(scope);
        }
        body
    }))
}
fn oauth_code(code: &str) -> Response {
    let mut response = error(StatusCode::BAD_REQUEST, code).into_response();
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

// --- AgentAuth ---------------------------------------------------------------

/// A bearer request whose grant, account and party facets were proven live
/// for this request alone.
pub(crate) struct Agent {
    pub(crate) scope: Scope,
    pub(crate) claims: AgentClaims,
    pub(crate) trace: Trace,
    /// Counts the chat waiting for this connection (the answer's note).
    access: Arc<AgentAccess>,
}

/// HTTP authentication scheme names are case-insensitive; token bytes are not.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let mut parts = value.split_whitespace();
    let (scheme, token) = (parts.next()?, parts.next()?);
    (scheme.eq_ignore_ascii_case("bearer") && parts.next().is_none()).then_some(token)
}

pub(crate) fn refused() -> Refusal {
    Refusal {
        challenge: true,
        ..error(StatusCode::UNAUTHORIZED, "invalid_token")
    }
}

fn refused_with(body: Value) -> Refusal {
    Refusal {
        challenge: true,
        ..refusal(StatusCode::UNAUTHORIZED, body)
    }
}

async fn note_refusal(access: &AgentAccess, db: &Db, connection: i64, code: &str) {
    if let Err(error) = access.record_refusal(db, connection, code).await {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: agent refusal for connection {connection} was not recorded: {error}"
        );
    }
}

pub(crate) fn tenant_off_refusal() -> Refusal {
    refusal(
        StatusCode::FORBIDDEN,
        json!({
            "error": "ai_tenant_off",
            "error_description": bilibi_base::agent_api::TENANT_OFF_MESSAGE,
        }),
    )
}

fn fail(error: OAuthError) -> Refusal {
    match error {
        OAuthError::Other(error) if error.is_retryable_lock_contention() => refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"rejected","reason":"record_changed"}),
        ),
        OAuthError::Other(error) => unavailable(&error),
        OAuthError::TenantUnavailable => refusal(
            StatusCode::CONFLICT,
            json!({
                "error": "tenant_unavailable",
                "error_description": "The tenant this AI connection works in is unavailable to your person. Nothing was done; the connection remains in that tenant. Ask the person to restore access before retrying.",
            }),
        ),
        OAuthError::TenantOff => tenant_off_refusal(),
        _ => refused(),
    }
}

/// A bearer token found live and switched on. Nothing is sealed yet:
/// [`seal`] does that once the request's own report is known.
pub(crate) struct Proven(AgentClaims);

/// Why a token proved nothing: the answer, and the refusal its connection
/// shows on AI Connect once that answer is the one sent.
pub(crate) struct Unproven {
    refusal: Refusal,
    note: Option<(i64, String)>,
}
impl Unproven {
    fn of(refusal: Refusal) -> Self {
        Self {
            refusal,
            note: None,
        }
    }
    fn noted(refusal: Refusal, connection: i64, code: &str) -> Self {
        Self {
            refusal,
            note: Some((connection, code.to_owned())),
        }
    }
    /// Notes the refusal on its connection and returns the answer to send.
    pub(crate) async fn answer(self, app: &App, db: &Db) -> Refusal {
        if let Some((connection, code)) = self.note {
            note_refusal(&app.api.access, db, connection, &code).await;
        }
        self.refusal
    }
}

/// Cookies and caller-supplied identity are unused. `resource` is the audience
/// the token must have been issued for: none for `/api/v1`, the MCP resource for
/// `/mcp`, so neither edge accepts the other's tokens.
pub(crate) async fn authenticate(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    trace: &Trace,
    resource: Option<&str>,
) -> Result<Agent, Refusal> {
    match prove(db, app, headers, resource).await {
        Ok(proven) => seal(db, app, headers, trace, proven).await,
        Err(unproven) => Err(unproven.answer(app, db).await),
    }
}

/// The first half of [`authenticate`], from the headers alone and with
/// nothing written: `/mcp` runs it before it reads the body, whose size it
/// allows by the answer.
pub(crate) async fn prove(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    resource: Option<&str>,
) -> Result<Proven, Unproven> {
    let access = &app.api.access;
    let token = bearer(headers).ok_or_else(|| Unproven::of(refused()))?;
    let providers = headers.get_all("x-bilibi-identity-provider");
    let mut providers = providers.iter();
    let claims = match if let Some(public) = providers.next() {
        if providers.next().is_some() {
            return Err(Unproven::of(refused()));
        }
        let Ok(public) = public.to_str() else {
            return Err(Unproven::of(refused()));
        };
        access
            .authenticate_provider(db, public, token, resource)
            .await
    } else {
        access.authenticate(db, token, resource).await
    } {
        Ok(claims) => claims,
        Err(error) => {
            return Err(match error.invalid_token_refusal() {
                Some((Some((connection, code)), body)) => {
                    Unproven::noted(refused_with(body), connection, &code)
                }
                Some((None, body)) => Unproven::of(refused_with(body)),
                None => Unproven::of(fail(error)),
            });
        }
    };
    let allowed = access
        .session_switch_on(db, &claims)
        .await
        .map_err(|error| Unproven::of(unavailable(&error)))?;
    if !allowed {
        // A cleared session is a switch-off. Otherwise the connection's account
        // can no longer act: browser sign-out never refuses (ADR 43).
        if claims.enabled_session.is_some() {
            return Err(Unproven::noted(
                fail(OAuthError::TenantUnavailable),
                claims.connection,
                "tenant_unavailable",
            ));
        }
        let settings_url = format!("{}/settings/ai-connections", origin(app));
        return Err(Unproven::noted(
            refusal(
                StatusCode::FORBIDDEN,
                json!({
                    "error": "ai_switched_off",
                    "error_description": format!("AI access is off for this connection. Open {settings_url}, switch it on, then try again."),
                    "settings_url": settings_url,
                }),
            ),
            claims.connection,
            "ai_switched_off",
        ));
    }
    Ok(Proven(claims))
}

/// The second half of [`authenticate`]: seals the scope with what the
/// request said about its agent.
pub(crate) async fn seal(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    trace: &Trace,
    Proven(claims): Proven,
) -> Result<Agent, Refusal> {
    let access = &app.api.access;
    let report = trace.reported.report();
    let scope = match access.seal(db, &claims, &trace.id, report).await {
        Ok(scope) => scope,
        Err(OAuthError::TenantUnavailable) => {
            note_refusal(access, db, claims.connection, "tenant_unavailable").await;
            return Err(fail(OAuthError::TenantUnavailable));
        }
        Err(OAuthError::TenantOff) => {
            note_refusal(access, db, claims.connection, "ai_tenant_off").await;
            return Err(fail(OAuthError::TenantOff));
        }
        Err(error) => return Err(fail(error)),
    };
    access
        .observe(
            db,
            &claims,
            label(headers, AGENT_ID_HEADER).as_deref(),
            report,
            trace.client_identity.as_ref(),
        )
        .await
        .map_err(fail)?;
    if let Some(raw_msg) = headers
        .get(bilibi_base::agent_api::CHAT_MESSAGE_ID_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        use bilibi_base::agent_api::ChatTransport as _;
        access
            .verify_message_tenant(db, &scope, raw_msg)
            .await
            .map_err(chat_error)?;
    }
    Ok(Agent {
        scope: scope.with_client_identity(trace.client_identity.clone()),
        claims,
        trace: trace.clone(),
        access: app.api.access.clone(),
    })
}

impl Agent {
    /// Attaches the sealed scope so the exchange row belongs to its tenant.
    /// Records a refused or failed call, naming the keys in `named`, then
    /// answers it.
    async fn answer(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        targets: Vec<Target>,
        result: Result<Value, Refusal>,
    ) -> Response {
        self.finish(db, named, operation, targets, result, true)
            .await
    }

    /// The answer of `chat_next` and `chat_reply`, which carry no
    /// waiting-chat note: they are the doors that collect and answer chat.
    async fn answer_chat(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        result: Result<Value, Refusal>,
    ) -> Response {
        self.finish(db, named, operation, Vec::new(), result, false)
            .await
    }

    async fn finish(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        targets: Vec<Target>,
        mut result: Result<Value, Refusal>,
        note_chat: bool,
    ) -> Response {
        // A busy bot learns of waiting chat from any other call (ADR 40): a
        // count only, never message text. The answer also names the tenant it
        // ran in, unless it already does.
        if note_chat {
            let receipt = result.as_ref().is_ok_and(is_receipt);
            if let Ok(Value::Object(body)) = &mut result {
                let waiting = self.access.chat_waiting(db, &self.scope).await;
                if waiting > 0 {
                    body.insert(
                        bilibi_base::agent_api::mcp::CHAT_WAITING_FIELD.into(),
                        json!(waiting),
                    );
                }
                if !receipt {
                    if !body.contains_key("tenant_id") && !body.contains_key("tenant_name") {
                        body.insert("tenant_id".into(), json!(self.scope.tenant()));
                        body.insert("tenant_name".into(), json!(self.scope.tenant_name));
                    }
                    if let Some(withheld) = self.scope.withheld_company() {
                        body.insert(
                            bilibi_base::agent_api::mcp::COMPANY_LEFT_OUT_FIELD.into(),
                            bilibi_base::agent_api::mcp::company_left_out(withheld),
                        );
                    }
                }
            }
        }
        match &result {
            Ok(answer) => refusal::record(db, &self.scope, named, Ok(answer)).await,
            // A grant that stopped proving live is the sign-in door's refusal.
            Err(refused) if refused.status == StatusCode::UNAUTHORIZED => {}
            Err(refused) => refusal::record_body(db, &self.scope, named, &refused.body).await,
        }
        let refusal = result
            .as_ref()
            .err()
            .filter(|err| err.status == StatusCode::FORBIDDEN)
            .and_then(|err| policy_refusal_code(&err.body));
        let unanswered = result
            .as_ref()
            .ok()
            .filter(|_| operation.as_deref() == Some("agent_api.read"))
            .and_then(unanswered_reads_class);
        let mut response = match result {
            Ok(body) => reply(StatusCode::OK, body),
            Err(refusal) => refusal.into_response(),
        };
        response.extensions_mut().insert(Exchange {
            scope: Some(self.scope),
            operation,
            reported: None,
            client_identity: None,
            targets,
            refusal: refusal.clone(),
            error_class: refusal.or(unanswered),
            idle_poll: false,
        });
        response
    }
}

/// The plan service's credential adapter: reproves and locks the grant on the
/// plan's own transaction. The binding names the connection, not the rotating
/// access token, so a refreshed token can still commit its connection's plan.
pub(crate) struct Grant<'a> {
    pub(crate) records: &'a bilibi_base::records::Records,
    pub(crate) access: &'a AgentAccess,
    pub(crate) claims: &'a AgentClaims,
    pub(crate) trace: &'a Trace,
}
impl Grant<'_> {
    fn verify_with<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        lock: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(
                    tx,
                    self.claims,
                    lock,
                    &self.trace.id,
                    self.trace.reported.report(),
                )
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    OAuthError::TenantOff => Error::Refused("ai_tenant_off".into()),
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                credential_binding: format!("agent-connection:{}", self.claims.connection),
                scope: scope.with_client_identity(self.trace.client_identity.clone()),
            })
        })
    }
}
impl PlanAuthority for Grant<'_> {
    fn record_on_path(&self, path: &str) -> Option<(&'static str, String)> {
        self.records.record_on_path(path)
    }
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(&self, _identity: &PlanIdentity) -> Option<CredentialHold> {
        Some(CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

/// Augments a `step_up_required` JSON refusal with a short Bilibi confirmation
/// link (`/ai/confirm/{id}`) so the person can type their 2FA code in Bilibi
/// instead of chat. Returns the refusal unchanged when step-up cannot be
/// satisfied (impersonating/unavailable) or if creating the row fails.
pub(crate) async fn attach_step_up_link(
    db: &Db,
    app: &App,
    scope: &Scope,
    operations: &[PlannedOperation],
    body: &mut Value,
) {
    if body.get("error").and_then(Value::as_str) != Some("step_up_required") {
        return;
    }
    let Some(operation) = body.get("operation").and_then(Value::as_str) else {
        return;
    };
    let Some(reason) = body.get("reason").and_then(Value::as_str) else {
        return;
    };
    if matches!(reason, "impersonating" | "unavailable") {
        return;
    }
    let Ok(created) = app
        .api
        .access
        .create_step_up_confirmation(db, scope, operation, reason, operations)
        .await
    else {
        return;
    };
    let confirm_url = format!("{}/ai/confirm/{}", origin(app), created.id);
    if let Some(map) = body.as_object_mut() {
        map.insert("confirm_id".into(), json!(created.id));
        map.insert("confirm_url".into(), json!(confirm_url));
        map.insert(
            "status_operation".into(),
            json!("core.agent.confirm.status"),
        );
        map.insert(
            "message".into(),
            json!(format!(
                "Ask the person to open {confirm_url} in Bilibi to enter their 2FA code, then wait with core.agent.confirm.status and retry the same commit."
            )),
        );
    }
}

/// `/api/v1` wire errors, preserving structured `missing_capability` context.
fn door_error(error: bilibi_base::agent_api::DoorError) -> Refusal {
    match error {
        bilibi_base::agent_api::DoorError::MissingCapability { details, .. } => {
            refusal(StatusCode::FORBIDDEN, details.door_error_json())
        }
        bilibi_base::agent_api::DoorError::Other(error) => api_error(error),
    }
}

/// `/api/v1` wire errors: the shared refusal body with its HTTP status.
fn api_error(error: bilibi_base::agent_api::Error) -> Refusal {
    use bilibi_base::agent_api::Error as E;
    let status = match &error {
        // The grant stopped proving live between the edge and the commit.
        E::Backend(Error::Unauthorized) => return refused(),
        E::TenantOff => return tenant_off_refusal(),
        E::Backend(Error::Refused(why)) if why == "ai_tenant_off" => return tenant_off_refusal(),
        E::Forbidden
        | E::ChannelNotAllowed
        | E::ReviewRequired { .. }
        | E::Backend(Error::Forbidden | Error::StepUpRequired { .. }) => StatusCode::FORBIDDEN,
        E::UnknownOperation | E::UnknownGuide | E::NotFound | E::Backend(Error::NotFound) => {
            StatusCode::NOT_FOUND
        }
        E::WritesNotEnabled => StatusCode::CONFLICT,
        E::InvalidInput(_)
        | E::PlanRejected(_)
        | E::Backend(Error::Conflict | Error::Stale { .. } | Error::Refused(_) | Error::Invalid) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        E::Backend(Error::UnrecoveredTransaction(_)) => StatusCode::SERVICE_UNAVAILABLE,
        E::Backend(other) => return unavailable(other),
    };
    refusal(status, bilibi_base::agent_api::refusal_body(&error))
}

/// A refused call on one operation or guide, saying what to call next.
async fn guided(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    attempt: Attempt<'_>,
    mut refused: Refusal,
) -> Refusal {
    if refused.status != StatusCode::UNAUTHORIZED {
        if let Ok(client) = db.get().await {
            app.api
                .registry
                .guide_refusal(&**client, scope, attempt, &mut refused.body)
                .await;
        }
    }
    refused
}

/// [`guided`] for a refused plan or commit of exactly one operation, by what
/// the caller may do in the `tenant` it named. A refused `tenant` gets none:
/// the operation's input is not at fault.
async fn guided_single(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    tenant: Option<i64>,
    operations: &[PlannedOperation],
    refused: Refusal,
) -> Refusal {
    let [only] = operations else {
        return refused;
    };
    let sealed = match tenant {
        Some(tenant) => {
            let plans = &app.api.plans;
            match plans.seal_tenant_setup_for_door(db, scope, tenant).await {
                Ok(sealed) => Some(sealed),
                Err(_) => return refused,
            }
        }
        None => None,
    };
    let scope = sealed.as_ref().unwrap_or(scope);
    let attempt = Attempt {
        key: &only.key,
        input: Some(&only.input),
    };
    guided(db, app, scope, attempt, refused).await
}

fn invalid_request() -> Refusal {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}

/// A JSON object body within the API limit, or the JSON refusal to send.
/// Read it after `authenticate`, and after releasing the unit's connection:
/// a sender that proved no token is answered before any of its body is read,
/// and a proven sender's body arrives at its own pace with no connection held.
async fn body(request: Request<Body>) -> Result<Map<String, Value>, Refusal> {
    let bytes = axum::body::to_bytes(request.into_body(), API_BODY_LIMIT)
        .await
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(invalid_request()),
    }
}

// --- /api/v1 -----------------------------------------------------------------

/// The connection check (`bilibi_agent_api::hello`): the bearer edge proved
/// the transport, the grant and the AI switch before this ran, and its answer
/// never depends on a capability.
async fn hello(State(app): State<App>, uri: Uri, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        if query.keys().any(|key| key != "message") {
            return Err(invalid_request());
        }
        app.api
            .plans
            .hello(db, &agent.scope, query.get("message").map(String::as_str))
            .await
            .map_err(api_error)?
            .ok_or_else(invalid_request)
    }
    .await;
    agent
        .answer(
            db,
            &["hello"],
            Some("agent_api.hello".into()),
            Vec::new(),
            result,
        )
        .await
}

async fn search(State(app): State<App>, uri: Uri, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let limit = match query.get("limit") {
            None => SearchOptions::default().limit,
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|limit| (1..=SEARCH_LIMIT).contains(limit))
                .ok_or_else(|| {
                    let range = format!("must be a whole number from 1 to {SEARCH_LIMIT}");
                    api_error(bilibi_base::agent_api::invalid("limit", range))
                })?,
        };
        let kind = match query.get("kind").map(String::as_str) {
            None => None,
            Some("read") => Some(Kind::Read),
            Some("write") => Some(Kind::Write),
            Some(_) => {
                return Err(api_error(bilibi_base::agent_api::invalid(
                    "kind",
                    "must be read or write",
                )))
            }
        };
        let include_unavailable = match query.get("include_unavailable").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => {
                return Err(api_error(bilibi_base::agent_api::invalid(
                    "include_unavailable",
                    "must be true or false",
                )))
            }
        };
        let client = db.get().await.map_err(|e| unavailable(&e.into()))?;
        let words = query.get("q").map(String::as_str).unwrap_or_default();
        let options = SearchOptions {
            kind,
            limit,
            include_unavailable,
        };
        let found = app
            .api
            .registry
            .search(&**client, &agent.scope, words, options)
            .await
            .map_err(api_error)?;
        db.release();
        let pages = crate::page_search::hits(db, &app, &agent.scope, words, limit)
            .await
            .map_err(|error| unavailable(&error))?;
        Ok(json!({"result": found, "pages": pages}))
    }
    .await;
    agent
        .answer(db, &["search"], None, Vec::new(), result)
        .await
}

pub(crate) fn trace(request: &Request) -> Trace {
    request
        .extensions()
        .get::<Trace>()
        .cloned()
        .unwrap_or_default()
}

async fn describe(State(app): State<App>, Path(key): Path<String>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = match db.get().await {
        Ok(client) => app
            .api
            .registry
            .describe_for_door(&**client, &agent.scope, &key)
            .await
            .map_err(door_error),
        Err(error) => Err(unavailable(&error.into())),
    };
    let result = match result {
        Err(refused) => {
            let attempt = Attempt {
                key: &key,
                input: None,
            };
            Err(guided(db, &app, &agent.scope, attempt, refused).await)
        }
        answer => answer,
    };
    agent.answer(db, &[&key], None, Vec::new(), result).await
}

async fn guide(State(app): State<App>, Path(key): Path<String>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = match db.get().await {
        Ok(client) => app
            .api
            .registry
            .guide_for_door(&**client, &agent.scope, &key)
            .await
            .map_err(door_error),
        Err(error) => Err(unavailable(&error.into())),
    };
    let result = match result {
        Err(refused) => {
            let attempt = Attempt {
                key: &key,
                input: None,
            };
            Err(guided(db, &app, &agent.scope, attempt, refused).await)
        }
        answer => answer,
    };
    agent.answer(db, &[&key], None, Vec::new(), result).await
}

async fn call(State(app): State<App>, Path(key): Path<String>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let input = match fields.remove("input") {
            Some(input @ Value::Object(_)) => input,
            _ => return Err(invalid_request()),
        };
        setup = setup_tenant(&mut fields)?;
        let scope = match setup {
            Some(tenant) => app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &agent.scope, tenant)
                .await
                .map_err(door_error)?,
            None => agent.scope.clone(),
        };
        let answer = app
            .api
            .registry
            .read_for_door(db, &scope, &key, &input)
            .await;
        if let Ok(answer) = &answer {
            targets.push(agent_targets::read(
                &app.api.records,
                &key,
                &input,
                Some(answer),
            ));
        }
        match answer {
            Ok(answer) => Ok(answer),
            Err(error) => {
                let attempt = Attempt {
                    key: &key,
                    input: Some(&input),
                };
                Err(guided(db, &app, &scope, attempt, door_error(error)).await)
            }
        }
    }
    .await;
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    agent
        .answer(db, &[&key], Some(key.clone()), targets, result)
        .await
}

async fn describe_each(State(app): State<App>, uri: Uri, request: Request) -> Response {
    keyed(app, uri, request, true).await
}
async fn guide_each(State(app): State<App>, uri: Uri, request: Request) -> Response {
    keyed(app, uri, request, false).await
}

/// `GET operations?keys=a,b` and `GET guides?keys=a,b`: each key's own answer.
async fn keyed(app: App, uri: Uri, request: Request, operations: bool) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let mut named = Vec::new();
    let result = async {
        let Query(mut query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let keys = query.remove("keys").unwrap_or_default();
        if !query.is_empty() {
            return Err(invalid_request());
        }
        named = keys
            .split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect();
        batch_size("keys", named.len())?;
        let registry = &app.api.registry;
        if operations {
            registry.describe_each(db, &agent.scope, &named).await
        } else {
            registry.guide_each(db, &agent.scope, &named).await
        }
        .map_err(api_error)
    }
    .await;
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent.answer(db, &named, None, Vec::new(), result).await
}

fn batch_size(field: &str, entries: usize) -> Result<(), Refusal> {
    if (1..=bilibi_base::agent_api::BATCH_LIMIT).contains(&entries) {
        return Ok(());
    }
    Err(refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error": "invalid_input", "fields": {field: [bilibi_base::agent_api::batch_size_message()]}}),
    ))
}

/// `POST reads` (`{"reads":[{"key":…,"input":{…}}]}`): each read's own answer.
async fn read_each(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut reads = Vec::new();
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        reads = key_inputs("reads", fields.remove("reads").ok_or_else(invalid_request)?)?;
        batch_size("reads", reads.len())?;
        setup = setup_tenant(&mut fields)?;
        let scope = match setup {
            Some(tenant) => app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &agent.scope, tenant)
                .await
                .map_err(door_error)?,
            None => agent.scope.clone(),
        };
        app.api
            .registry
            .read_each(db, &agent.scope, &scope, &reads)
            .await
            .map_err(api_error)
    }
    .await;
    let targets = read_targets(&app, &reads, result.as_ref().ok());
    let named = keys(&reads);
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    agent
        .answer(db, &named, Some("agent_api.read".into()), targets, result)
        .await
}

/// A platform operator's call on another tenant's setup answers that
/// tenant's id, so the answer never names the operator's own tenant instead.
fn named_setup_tenant(
    result: Result<Value, Refusal>,
    setup: Option<i64>,
) -> Result<Value, Refusal> {
    result.map(|mut answer| {
        if let (Some(tenant), Value::Object(body)) = (setup, &mut answer) {
            body.insert("tenant_id".into(), json!(tenant));
        }
        answer
    })
}

/// The optional `tenant_id` a platform operator sends to run a call on
/// another tenant's setup (ADR 36); a value that is not a positive id is a
/// malformed request.
fn setup_tenant(fields: &mut serde_json::Map<String, Value>) -> Result<Option<i64>, Refusal> {
    match fields.remove(bilibi_base::agent_api::TENANT_ARGUMENT) {
        None => Ok(None),
        Some(tenant) => tenant
            .as_i64()
            .filter(|tenant| *tenant > 0)
            .map(Some)
            .ok_or_else(invalid_request),
    }
}

/// The ordered list exactly as sent; a malformed list is a reviewable input
/// error, as the plan service reports its own bounds.
fn operations(value: Value) -> Result<Vec<PlannedOperation>, Refusal> {
    key_inputs("operations", value)
}

/// The key/input list a body carries in `field`.
fn key_inputs(field: &str, value: Value) -> Result<Vec<PlannedOperation>, Refusal> {
    serde_json::from_value(value).map_err(|_| {
        refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"invalid_input","fields":{field:["must be a bounded non-empty list of key/input objects"]}}),
        )
    })
}

fn keys(operations: &[PlannedOperation]) -> Vec<String> {
    operations.iter().map(|op| op.key.clone()).collect()
}

async fn plan(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut named = vec!["plan".to_owned()];
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let operations = operations(fields.remove("operations").ok_or_else(invalid_request)?)?;
        let tenant = setup_tenant(&mut fields)?;
        setup = tenant;
        targets = planned_targets(&app, &operations, None);
        named = keys(&operations);
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let tenant_setup = tenant.map(|tenant| app.api.plans.tenant_setup(&authority, tenant));
        let authority: &dyn PlanAuthority = match &tenant_setup {
            Some(tenant_setup) => tenant_setup,
            None => &authority,
        };
        let planned = match fields.get("request_key") {
            Some(key) => {
                let key = key.as_str().ok_or_else(invalid_request)?;
                async {
                    let scope = match tenant {
                        Some(tenant) => {
                            app.api
                                .plans
                                .seal_tenant_setup(db, &agent.scope, tenant)
                                .await?
                        }
                        None => agent.scope.clone(),
                    };
                    app.api
                        .plans
                        .recheck(db, &scope, authority, &operations, key)
                        .await
                }
                .await
            }
            None => {
                app.api
                    .plans
                    .preview_for_door(db, authority, &operations)
                    .await
            }
        };
        let planned = planned.map_err(|error| match error {
            bilibi_base::agent_api::Error::Forbidden
            | bilibi_base::agent_api::Error::Backend(Error::Forbidden)
                if tenant.is_some() =>
            {
                refusal(
                    StatusCode::FORBIDDEN,
                    bilibi_base::agent_api::MissingCapability::for_tenant_setup().door_error_json(),
                )
            }
            other => api_error(other),
        });
        match planned {
            Ok(answer) => Ok(answer),
            Err(refused) => {
                Err(guided_single(db, &app, &agent.scope, tenant, &operations, refused).await)
            }
        }
    }
    .await;
    let operation = if result.as_ref().is_ok_and(is_receipt) {
        targets.clear();
        setup = None;
        "agent_api.receipt"
    } else {
        "agent_api.plan"
    };
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent
        .answer(db, &named, Some(operation.into()), targets, result)
        .await
}

async fn commit(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut named = vec!["commit".to_owned()];
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let operations = operations(fields.remove("operations").ok_or_else(invalid_request)?)?;
        named = keys(&operations);
        use bilibi_base::agent_api::ChatTransport as _;
        if let Some(message) = headers
            .get(bilibi_base::agent_api::CHAT_MESSAGE_ID_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            agent
                .access
                .check_chat_commit(db, &agent.scope, message)
                .await
                .map_err(chat_error)?;
        }
        // The account holder's step-up code, sent after a `step_up_required`.
        let scope = match fields.remove("step_up_code") {
            None => agent.scope.clone(),
            Some(Value::String(step_up)) => agent.scope.clone().presenting_step_up(&step_up),
            Some(_) => return Err(invalid_request()),
        };
        let tenant = setup_tenant(&mut fields)?;
        setup = tenant;
        let request_key = fields.remove("request_key");
        let key = request_key
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default();
        let review = match fields.remove("without_review") {
            None | Some(Value::Bool(false)) => {
                bilibi_base::agent_api::plans::CommitReview::Standard
            }
            Some(Value::Bool(true)) => bilibi_base::agent_api::plans::CommitReview::WithoutReview,
            Some(_) => return Err(invalid_request()),
        };
        if !fields.is_empty() {
            return Err(invalid_request());
        }
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let committed = match tenant {
            Some(tenant) => match app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &scope, tenant)
                .await
            {
                Ok(scope) => {
                    let authority = app.api.plans.tenant_setup(&authority, tenant);
                    app.api
                        .plans
                        .commit_with_review_for_door(
                            db,
                            &scope,
                            &authority,
                            &operations,
                            review,
                            key,
                        )
                        .await
                }
                Err(error) => Err(error),
            },
            None => {
                app.api
                    .plans
                    .commit_with_review_for_door(db, &scope, &authority, &operations, review, key)
                    .await
            }
        };
        if let Ok(answer) = &committed {
            if !is_receipt(answer) {
                targets = planned_targets(&app, &operations, Some(answer));
            }
        }
        match committed {
            Ok(answer) => Ok(answer),
            Err(bilibi_base::agent_api::DoorError::Other(
                bilibi_base::agent_api::Error::Backend(Error::StepUpRequired { operation, reason }),
            )) => {
                let mut body = bilibi_base::step_up::refusal(operation, reason);
                attach_step_up_link(db, &app, &scope, &operations, &mut body).await;
                Err(refusal(StatusCode::FORBIDDEN, body))
            }
            Err(error) => {
                let unknown_outcome = matches!(
                    error,
                    bilibi_base::agent_api::DoorError::Other(
                        bilibi_base::agent_api::Error::Backend(Error::UnrecoveredTransaction(_))
                    )
                );
                let mut refused = door_error(error);
                if let Some(object) = refused.body.as_object_mut() {
                    if unknown_outcome {
                        object.insert("write_outcome".into(), json!("unknown"));
                        object.insert(
                            "next_step".into(),
                            json!(bilibi_base::agent_api::UNKNOWN_COMMIT_GUIDANCE),
                        );
                    } else {
                        object.insert("committed".into(), json!(false));
                        object.insert("write_outcome".into(), json!("rolled_back"));
                    }
                }
                Err(guided_single(db, &app, &scope, tenant, &operations, refused).await)
            }
        }
    }
    .await;
    let operation = if result.as_ref().is_ok_and(is_receipt) {
        setup = None;
        "agent_api.receipt"
    } else {
        "agent_api.commit"
    };
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent
        .answer(db, &named, Some(operation.into()), targets, result)
        .await
}

/// Bearer-authenticated raw CSV or JSONL upload for large imports above the
/// 1 MiB plan payload bound (ADR 39). Respects ADR 37: `start=true` (real
/// write) requires **Save without asking me**, whereas draft uploads and
/// `dry_run=true` checks write zero business records.
async fn bulk_upload(State(app): State<App>, request: Request) -> Response {
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let uri = request.uri().clone();
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let record_type = query
            .get("record_type")
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid_request)?;
        let file_name = query
            .get("file_name")
            .map(String::as_str)
            .filter(|v| !v.is_empty());
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let format = match query.get("format").map(String::as_str) {
            Some("csv") => bilibi_base::bulk_data::Format::Csv,
            Some("jsonl") => bilibi_base::bulk_data::Format::Jsonl,
            Some(_) => return Err(invalid_request()),
            None if content_type.contains("ndjson")
                || content_type.contains("jsonl")
                || file_name.is_some_and(|n| n.to_ascii_lowercase().ends_with(".jsonl")) =>
            {
                bilibi_base::bulk_data::Format::Jsonl
            }
            None => bilibi_base::bulk_data::Format::Csv,
        };
        let flag = |key: &str| -> std::result::Result<bool, Refusal> {
            match query.get(key).map(String::as_str) {
                None | Some("false") => Ok(false),
                Some("true") => Ok(true),
                Some(_) => Err(invalid_request()),
            }
        };
        let start = flag("start")?;
        let dry_run = flag("dry_run")?;
        let start_immediately = start || dry_run;
        if start && !dry_run {
            let auto_save = agent
                .scope
                .agent()
                .is_some_and(|facet| facet.permission().skips_review());
            if !auto_save {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    json!({
                        "error": "review_required",
                        "message": "Starting an import directly requires Save without asking me. Upload as a draft (omit start=true) and plan base.bulk_data.import.start, or turn on Save without asking me.",
                        "settings_url": format!("{}/settings/ai-connections", app.origin.trim_end_matches('/')),
                    }),
                ));
            }
        }
        let duplicates = match query.get("duplicates").map(String::as_str) {
            None => None,
            Some("skip") => Some(bilibi_base::bulk_data::Policy::Skip),
            Some("update") => Some(bilibi_base::bulk_data::Policy::Update),
            Some("create") => Some(bilibi_base::bulk_data::Policy::Create),
            Some(_) => return Err(invalid_request()),
        };
        let source_key = query.get("source_key").cloned();
        let company = query
            .get("company_id")
            .map(|id| id.parse::<i64>().map_err(|_| invalid_request()))
            .transpose()?;
        let default_name = match format {
            bilibi_base::bulk_data::Format::Csv => "import.csv",
            bilibi_base::bulk_data::Format::Jsonl => "import.jsonl",
        };
        db.release();
        let bytes = axum::body::to_bytes(
            request.into_body(),
            usize::try_from(bilibi_ui::upload::MAX_FILE_SIZE).unwrap_or(usize::MAX),
        )
            .await
            .map_err(|_| {
                refusal(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"error": "payload_too_large"}),
                )
            })?;
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let uploaded = app
            .api
            .bulk_data
            .upload_raw(
                db,
                &agent.scope,
                bilibi_base::bulk_data::UploadOptions {
                    record_type,
                    format,
                    file_name: file_name.unwrap_or(default_name),
                    start_immediately,
                    dry_run,
                    duplicates,
                    source_key,
                    company,
                },
                &bytes,
                Some(&authority),
            )
            .await
            .map_err(|err| match err {
                Error::NotFound => error(StatusCode::NOT_FOUND, "not_found"),
                Error::Forbidden => error(StatusCode::FORBIDDEN, "forbidden"),
                Error::Unauthorized => error(StatusCode::UNAUTHORIZED, "invalid_token"),
                Error::Refused(why) if why == "ai_tenant_off" => tenant_off_refusal(),
                other => unavailable(&other),
            })?;
        match uploaded {
            Ok(run) => {
                let label = app.api.bulk_data.label(&run.record_type);
                let mut answer = run.json(label);
                answer["url"] = json!(format!(
                    "{}/imports/{}",
                    app.origin.trim_end_matches('/'),
                    run.id
                ));
                Ok(json!({"result": answer}))
            }
            Err(message) => Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "invalid_input", "message": message}),
            )),
        }
    }
    .await;
    agent
        .answer(
            db,
            &["base.bulk_data.import.upload"],
            Some("base.bulk_data.import.upload".into()),
            Vec::new(),
            result,
        )
        .await
}

fn chat_error(err: bilibi_base::agent_api::ChatError) -> Refusal {
    use bilibi_base::agent_api::ChatError;
    match err {
        ChatError::Refusal(refused) => {
            let status =
                StatusCode::from_u16(refused.status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
            refusal(
                status,
                json!({"error": refused.code, "message": refused.message}),
            )
        }
        ChatError::Unauthorized => refused(),
        ChatError::NotFound => error(StatusCode::NOT_FOUND, "not_found"),
        ChatError::Forbidden => error(StatusCode::FORBIDDEN, "forbidden"),
        ChatError::Invalid { field, message } => refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_input", "fields": [{"field": field, "message": message}]}),
        ),
        ChatError::Backend(err) => unavailable(&err),
    }
}

async fn chat_next(State(app): State<App>, request: Request) -> Response {
    use bilibi_base::agent_api::{ChatNextInput, ChatTransport as _};
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let result = async {
        let fields = fields?;
        let input: ChatNextInput =
            serde_json::from_value(Value::Object(fields)).map_err(|_| invalid_request())?;
        app.api
            .access
            .next(db, &agent.scope, input)
            .await
            .map_err(chat_error)
    }
    .await;
    let idle = result.as_ref().is_ok_and(is_idle_poll);
    let mut response = agent
        .answer_chat(
            db,
            &["chat_next"],
            Some("agent_api.chat_next".into()),
            result,
        )
        .await;
    if let Some(exchange) = response.extensions_mut().get_mut::<Exchange>() {
        exchange.idle_poll = idle;
    }
    response
}

/// True when a `chat_next` answer carries empty `messages` and `acked` lists.
pub(crate) fn is_idle_poll(answer: &Value) -> bool {
    ["messages", "acked"]
        .iter()
        .all(|field| answer[*field].as_array().is_some_and(Vec::is_empty))
}

async fn chat_reply(State(app): State<App>, request: Request) -> Response {
    use bilibi_base::agent_api::{ChatReplyInput, ChatTransport as _};
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let result = async {
        let fields = fields?;
        let input: ChatReplyInput =
            serde_json::from_value(Value::Object(fields)).map_err(|_| invalid_request())?;
        app.api
            .access
            .reply(db, &agent.scope, input)
            .await
            .map_err(chat_error)
    }
    .await;
    agent
        .answer_chat(
            db,
            &["chat_reply"],
            Some("agent_api.chat_reply".into()),
            result,
        )
        .await
}
