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
use crate::handler::boxed;
use crate::{agent_targets, App};
mod auth;
mod chat;
mod oauth;
mod operations;
mod record;
#[path = "api_reviews.rs"]
mod reviews;
mod writes;
pub(crate) use auth::*;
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
pub(crate) use chat::*;
use oauth::*;
use operations::*;
pub(crate) use record::*;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Instant,
};
use tokio_postgres::Transaction;
use writes::*;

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
        .route("/api/v1/hello", get(boxed(hello)))
        .route("/api/v1/search", get(boxed(search)))
        .route("/api/v1/operations", get(boxed(describe_each)))
        .route("/api/v1/operations/{key}", get(boxed(describe)))
        .route("/api/v1/guides", get(boxed(guide_each)))
        .route("/api/v1/guides/{key}", get(boxed(guide)))
        .route("/api/v1/reads", post(boxed(read_each)))
        .route("/api/v1/operations/{key}/call", post(boxed(call)))
        .route("/api/v1/plans", post(boxed(plan)))
        .route("/api/v1/plans/commit", post(boxed(commit)))
        .route("/api/v1/reviews", post(boxed(reviews::create)))
        .route("/api/v1/reviews/status", post(boxed(reviews::status)))
        .route("/api/v1/bulk-data/uploads", post(boxed(bulk_upload)))
        .route("/api/v1/chat/next", post(boxed(chat_next)))
        .route("/api/v1/chat/reply", post(boxed(chat_reply)))
        .route("/api/v1", any(boxed(not_found)))
        .route("/api/v1/{*rest}", any(boxed(not_found)));
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(boxed(metadata)),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(boxed(protected_resource)),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(boxed(protected_resource)),
        )
        .route("/.well-known/bilibi", get(boxed(descriptor)))
        .route("/oauth/device_authorization", post(boxed(device)))
        .route("/oauth/token", post(boxed(token)))
        .route("/oauth/register", post(boxed(register)))
        .merge(api)
        .merge(crate::mcp::router())
        .method_not_allowed_fallback(boxed(method_not_allowed))
        .layer(middleware::from_fn_with_state(app, record))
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
