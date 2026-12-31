//! Host inbound webhook boundary. Registrations are the discovered `Webhook`
//! contributions, bound to their `WebhookService` at boot; a missing service
//! fails startup. `/webhooks/{identifier}` serves `POST` deliveries (and `GET`
//! verification challenges when a handler implements `challenge`), reading
//! bounded raw bytes for every content type before any decoding, admitting the
//! sender and the handler within a fixed window, calling the owner's `verify`
//! then `handle` (or `challenge`), and answering one fixed response per
//! outcome: `202 {"status":"accepted"}` (or `200 <challenge>` for `GET`),
//! `403 {"error":"delivery_refused"}`, or the retryable
//! `503 {"error":"delivery_unavailable"}`. No cookie, CSRF or Origin check
//! applies: this reserved namespace carries signed machine traffic only.
//!
//! Admission is per node. A window opens on the first delivery after the
//! previous one closed, reads the `webhooks.*` settings once and holds them
//! until it closes. It counts attempts per sender per handler before the body
//! is read, and verified deliveries per handler; failed attempts never consume
//! verified capacity. A sender is its IPv4 address or the /64 network of its
//! IPv6 address (`api::sender_key`), as at the agent edge. Refusals of a
//! sender that proved nothing (limits, unknown identifiers, an unreadable or
//! oversized body or query, a refused verification) are absorbed here: they
//! become one audit row per handler and reason, with a count, when the window
//! closes. Every other attempt is one audit action `webhook.delivery` carrying
//! only the registered identifier (or `unknown`) and a host-owned reason:
//! never a body, header, signature, callback error or verified context. If
//! that row cannot be written, the delivery is refused.
//!
//! An attempt whose sender proved itself (the owner's `verify` passed and the
//! handler ran, or a check was answered) is also an incoming API exchange of
//! the public site's tenant (`exchange`). No other attempt writes one.
mod exchange;

use crate::handler::boxed;
use crate::{api, App};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use bilibi_authz::{SystemAuthentication, SystemScope};
use bilibi_base::{
    audit::{record_action, Attribution, RequestInfo},
    integration::{
        webhooks::{
            Challenge, Delivery, DeliveryError, Verified, Webhook, WebhookService, WEBHOOKS,
        },
        Integration, Refusal, Seen, WebhookLimits, WEBHOOK_SETTINGS,
    },
    settings::Settings,
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::Services;
use bilibi_tenancy::Authentication;
use http_body_util::BodyExt;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const PATH: &str = "/webhooks/{identifier}";
const EVENT: &str = "webhook.delivery";
/// Senders seen in one window are bounded; beyond this every attempt is refused
/// as rate limited until the window closes.
const MAX_COUNTERS: usize = 100_000;
const MAX_CHALLENGE_QUERY_BYTES: usize = 4096;
const MAX_CHALLENGE_PARAMS: usize = 64;
const MAX_CHALLENGE_ANSWER_BYTES: usize = 512;

pub fn router() -> Router<App> {
    Router::new()
        .route(PATH, get(boxed(challenge)).post(boxed(deliver)))
        .layer(DefaultBodyLimit::disable())
}

/// Host-owned outcome codes: the only webhook facts that reach audit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Accepted,
    UnknownHandler,
    RateLimited,
    BodyTooLarge,
    QueryTooLarge,
    BodyUnreadable,
    VerificationRefused,
    HandlerRefused,
    HandlerRetryable,
    HostUnavailable,
    AuditUnavailable,
}
impl Outcome {
    fn reason(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::UnknownHandler => "unknown_handler",
            Self::RateLimited => "rate_limited",
            Self::BodyTooLarge => "body_too_large",
            Self::QueryTooLarge => "query_too_large",
            Self::BodyUnreadable => "body_unreadable",
            Self::VerificationRefused => "verification_refused",
            Self::HandlerRefused => "handler_refused",
            Self::HandlerRetryable => "handler_retryable",
            Self::HostUnavailable => "host_unavailable",
            Self::AuditUnavailable => "audit_unavailable",
        }
    }
    /// What the tenant sees at the callback address. The host's own trouble
    /// says nothing about the sender.
    fn seen(self, check: bool) -> Option<Seen> {
        Some(match self {
            Self::Accepted if check => Seen::Checked,
            Self::Accepted => Seen::Received,
            Self::VerificationRefused if check => Seen::Refused(Refusal::Check),
            Self::VerificationRefused => Seen::Refused(Refusal::Signature),
            Self::HandlerRefused => Seen::Refused(Refusal::Message),
            Self::HandlerRetryable => Seen::Refused(Refusal::Unfinished),
            Self::RateLimited => Seen::Refused(Refusal::TooMany),
            Self::BodyTooLarge | Self::QueryTooLarge => Seen::Refused(Refusal::TooLarge),
            Self::BodyUnreadable => Seen::Refused(Refusal::Unreadable),
            Self::UnknownHandler | Self::HostUnavailable | Self::AuditUnavailable => return None,
        })
    }
    fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::BodyUnreadable
                | Self::HandlerRetryable
                | Self::HostUnavailable
                | Self::AuditUnavailable
        )
    }
}
/// What an attempt leaves behind.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Record {
    /// The sender proved itself: an audit row and an API exchange.
    Proven,
    /// An audit row only: the host or the owner could not finish, before the
    /// sender proved anything.
    Audit,
    /// Counted into the window's audit rows.
    Aggregated,
}

type Limits = WebhookLimits<u64>;
#[derive(Clone)]
struct BoundHandler {
    service: Arc<WebhookService>,
    principal: Option<&'static str>,
    default_verified_delivery_limit: Option<u64>,
}
struct Window {
    generation: u64,
    opened: Instant,
    limits: Limits,
    rate_limit_overridden: bool,
    counts: HashMap<String, u64>,
    refused: BTreeMap<(String, &'static str), u64>,
}
pub struct Boundary {
    handlers: HashMap<&'static str, BoundHandler>,
    window: Mutex<Option<Window>>,
    generation: AtomicU64,
    settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    integration: Arc<Integration>,
    /// For the window's closing flush, which runs after the request that
    /// opened the window ended, on a unit of its own (ADR 38).
    pool: bilibi_database_pool::Pool,
}
impl Boundary {
    /// Every registration must resolve to its service now, not at first delivery.
    pub fn bind(services: &Services, pool: &bilibi_database_pool::Pool) -> Result<Self> {
        let mut handlers = HashMap::new();
        let vocabulary = bilibi_authz::Vocabulary::from_catalog(services.catalog()?)?;
        for entry in services.catalog()?.entries::<Webhook>(WEBHOOKS)? {
            let webhook = entry.get::<Webhook>()?;
            let service = services
                .get::<WebhookService>(webhook.service)
                .map_err(|_| {
                    bilibi_module_registry::RegistryError::Contribution(format!(
                        "webhook {} at {}:{} names no WebhookService {}",
                        webhook.identifier,
                        entry.provenance.source,
                        entry.provenance.line,
                        webhook.service
                    ))
                })?;
            let principal = webhook.receives_deliveries.then_some(webhook.identifier);
            if principal.is_some_and(|principal| {
                !vocabulary.tenant_bounded_principal(entry.provenance.module, principal)
            }) {
                return Err(bilibi_module_registry::RegistryError::Contribution(format!(
                    "webhook {} at {}:{} needs a principal of the same name, declared by its module with tenant capabilities only",
                    webhook.identifier, entry.provenance.source, entry.provenance.line
                ))
                .into());
            }
            handlers.insert(
                webhook.identifier,
                BoundHandler {
                    service,
                    principal,
                    default_verified_delivery_limit: webhook.default_verified_delivery_limit,
                },
            );
        }
        Ok(Self {
            handlers,
            window: Mutex::new(None),
            generation: AtomicU64::new(0),
            settings: services.get("base/settings.store")?,
            authentication: services.get("base/tenancy.authentication")?,
            integration: services.get(bilibi_base::integration::SERVICE)?,
            pool: pool.clone(),
        })
    }
    /// Whether `path` is a registered webhook's delivery address.
    pub(crate) fn serves(&self, path: &str) -> bool {
        path.strip_prefix("/webhooks/")
            .is_some_and(|identifier| self.handlers.contains_key(identifier))
    }
    fn state(&self) -> std::sync::MutexGuard<'_, Option<Window>> {
        self.window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    async fn read_limits(&self, db: &Db) -> Result<(Limits, bool)> {
        let client = db.get().await?;
        let mut values = [0_u64; 5];
        let keys = WEBHOOK_SETTINGS;
        let mut rate_limit_overridden = false;
        for (slot, key) in values.iter_mut().zip([
            keys.max_bytes,
            keys.rate_limit,
            keys.sender_rate_limit,
            keys.window_ms,
            keys.read_timeout_ms,
        ]) {
            let resolved = self.settings.get_global_resolved(&**client, key).await?;
            *slot = resolved.value.as_u64().ok_or(Error::Invalid)?;
            if key == keys.rate_limit {
                rate_limit_overridden = resolved.overridden;
            }
        }
        Ok((
            Limits {
                max_bytes: values[0],
                rate_limit: values[1],
                sender_rate_limit: values[2],
                window_ms: values[3],
                read_timeout_ms: values[4],
            },
            rate_limit_overridden,
        ))
    }
    /// The open window's limits, opening one when none is open. Settings are
    /// read once per window; a closing window flushes its aggregated refusals.
    async fn limits(self: &Arc<Self>, db: &Db) -> Result<Limits> {
        let expired = {
            let mut state = self.state();
            match state.as_ref() {
                Some(window) if !closed(window) => return Ok(window.limits),
                Some(_) => state.take().map(|window| window.refused),
                None => None,
            }
        };
        if let Some(refused) = expired {
            self.flush(db, refused).await;
        }
        let (limits, rate_limit_overridden) = self.read_limits(db).await?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut state = self.state();
            if let Some(window) = state.as_ref().filter(|window| !closed(window)) {
                return Ok(window.limits);
            }
            *state = Some(Window {
                generation,
                opened: Instant::now(),
                limits,
                rate_limit_overridden,
                counts: HashMap::new(),
                refused: BTreeMap::new(),
            });
        }
        let boundary = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(limits.window_ms)).await;
            let db = boundary.pool.open();
            boundary.close(&db, generation).await;
        });
        Ok(limits)
    }
    async fn close(&self, db: &Db, generation: u64) {
        let refused = {
            let mut state = self.state();
            match state.as_ref() {
                Some(window) if window.generation == generation => state.take().map(|w| w.refused),
                _ => None,
            }
        };
        if let Some(refused) = refused {
            self.flush(db, refused).await;
        }
    }
    /// Count one attempt against `key` within the open window.
    fn take(
        &self,
        key: String,
        limit: fn(&Limits) -> u64,
        handler_default: Option<u64>,
        handler: &str,
    ) -> Option<bool> {
        let mut state = self.state();
        let window = state.as_mut().filter(|window| !closed(window))?;
        let allowed = if window.rate_limit_overridden {
            limit(&window.limits)
        } else {
            handler_default.unwrap_or_else(|| limit(&window.limits))
        };
        let count = match window.counts.get(&key) {
            Some(count) => *count,
            None if window.counts.len() >= MAX_COUNTERS => allowed,
            None => 0,
        };
        if count < allowed {
            window.counts.insert(key, count + 1);
            Some(true)
        } else {
            absorb(window, handler, Outcome::RateLimited);
            Some(false)
        }
    }
    async fn admit(
        self: &Arc<Self>,
        db: &Db,
        key: String,
        limit: fn(&Limits) -> u64,
        handler_default: Option<u64>,
        handler: &str,
    ) -> Result<Option<Limits>> {
        // The timer may close the window between reading limits and counting.
        for _ in 0..3 {
            let limits = self.limits(db).await?;
            if let Some(admitted) = self.take(key.clone(), limit, handler_default, handler) {
                return Ok(admitted.then_some(limits));
            }
        }
        Err(Error::Internal)
    }
    /// An absorbed refusal outside admission counting (unknown identifiers,
    /// and attempts refused before the sender proved anything).
    async fn refuse(self: &Arc<Self>, db: &Db, handler: &str, outcome: Outcome) -> Result<()> {
        for _ in 0..3 {
            self.limits(db).await?;
            let mut state = self.state();
            if let Some(window) = state.as_mut().filter(|window| !closed(window)) {
                absorb(window, handler, outcome);
                return Ok(());
            }
        }
        Err(Error::Internal)
    }
    async fn flush(&self, db: &Db, refused: BTreeMap<(String, &'static str), u64>) {
        for ((handler, reason), count) in refused {
            let payload =
                json!({"handler": handler, "reason": reason, "result": "refused", "count": count});
            if let Err(error) = self.record(db, None, payload).await {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: aggregated webhook refusals for {handler} were not audited: {error}"
                );
            }
        }
    }
    async fn record(&self, db: &Db, ip: Option<IpAddr>, payload: serde_json::Value) -> Result<i64> {
        let client = db.get().await?;
        let request = RequestInfo {
            ip,
            ..RequestInfo::default()
        };
        record_action(&**client, &guest(), Some(&request), EVENT, payload, false).await
    }
}
fn closed(window: &Window) -> bool {
    window.opened.elapsed() >= Duration::from_millis(window.limits.window_ms)
}
fn absorb(window: &mut Window, handler: &str, outcome: Outcome) {
    *window
        .refused
        .entry((handler.to_owned(), outcome.reason()))
        .or_insert(0) += 1;
}
/// Deliveries are unauthenticated at the host: a guest, no tenant. The agent
/// edge's aggregated refusals (`api_gate.rs`) are recorded as the same guest.
pub(crate) fn guest() -> Attribution {
    Attribution {
        tenant: None,
        actor_type: "guest",
        actor_id: 0,
        impersonator_id: None,
        actor_role: None,
        system_principal: None,
        trace_id: None,
        agent_self_report: None,
        client_identity: None,
        actor_tenant: None,
        agent_permission: None,
        agent_connection: None,
    }
}

/// The request as the owner sees it, with only the delivery metadata and body.
struct Owned {
    method: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
    ip: Option<IpAddr>,
    tenant: Option<i64>,
}
impl Owned {
    fn delivery(&self) -> Delivery<'_> {
        Delivery {
            method: &self.method,
            headers: &self.headers,
            body: &self.body,
            remote_ip: self.ip,
        }
    }
}
struct OwnedChallenge {
    query: Vec<(String, String)>,
    headers: Vec<(String, Vec<u8>)>,
    ip: Option<IpAddr>,
    tenant: Option<i64>,
}
impl OwnedChallenge {
    fn challenge(&self) -> Challenge<'_> {
        Challenge {
            query: &self.query,
            headers: &self.headers,
            remote_ip: self.ip,
            tenant: self.tenant,
        }
    }
}
async fn verify(
    db: &mut Db,
    handler: &WebhookService,
    owned: &Owned,
) -> std::result::Result<Verified, DeliveryError> {
    let tenant = owned.tenant.ok_or(DeliveryError::Refused)?;
    db.isolated(async |db| handler.0.verify(db, &owned.delivery(), tenant).await)
        .await
        .unwrap_or(Err(DeliveryError::Retryable))
}
async fn handle(
    db: &mut Db,
    boundary: &Boundary,
    handler: &BoundHandler,
    owned: &Owned,
    verified: Verified,
) -> std::result::Result<(), DeliveryError> {
    let tenant = owned.tenant.ok_or(DeliveryError::Refused)?;
    let principal = handler.principal.ok_or(DeliveryError::Refused)?;
    // On the delivery's own unit, with a handler's panic caught there: a
    // spawned task would need a second unit while this one waits (ADR 38).
    db.isolated(async |db| {
        let scope = {
            let client = db.get().await.map_err(|_| DeliveryError::Retryable)?;
            let system = SystemScope::rehydrate(&**client, tenant, Some(principal))
                .await
                .map_err(|_| DeliveryError::Retryable)?;
            boundary
                .authentication
                .for_system(&**client, &system)
                .await
                .map_err(|_| DeliveryError::Retryable)?
        };
        handler
            .service
            .0
            .handle(db, &scope, &owned.delivery(), verified)
            .await
    })
    .await
    .unwrap_or(Err(DeliveryError::Retryable))
}
async fn verify_challenge(
    db: &mut Db,
    handler: &WebhookService,
    owned: &OwnedChallenge,
) -> std::result::Result<String, DeliveryError> {
    db.isolated(async |db| handler.0.challenge(db, &owned.challenge()).await)
        .await
        .unwrap_or(Err(DeliveryError::Retryable))
}

/// A refused verification proved nothing, so it is counted. One the owner
/// could not finish is the host's own trouble and keeps its row.
async fn verification_failure(
    boundary: &Arc<Boundary>,
    db: &Db,
    handler: &str,
    error: DeliveryError,
) -> (Outcome, Record) {
    match error {
        DeliveryError::Refused => {
            unproven(boundary, db, handler, Outcome::VerificationRefused).await
        }
        DeliveryError::Retryable => (Outcome::HandlerRetryable, Record::Audit),
    }
}

/// Exact bytes up to the limit, whatever Content-Length claims, within the read timeout.
async fn read_body(body: Body, limits: &Limits) -> std::result::Result<Vec<u8>, Outcome> {
    let max = usize::try_from(limits.max_bytes).unwrap_or(usize::MAX);
    let read = async {
        let mut body = body;
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| Outcome::BodyUnreadable)?;
            if let Ok(data) = frame.into_data() {
                if bytes.len() + data.len() > max {
                    return Err(Outcome::BodyTooLarge);
                }
                bytes.extend_from_slice(&data);
            }
        }
        Ok(bytes)
    };
    tokio::time::timeout(Duration::from_millis(limits.read_timeout_ms), read)
        .await
        .unwrap_or(Err(Outcome::BodyUnreadable))
}

/// An attempt refused before the sender proved anything joins the window's
/// counts: a row each would let anyone grow the audit log at will.
async fn unproven(
    boundary: &Arc<Boundary>,
    db: &Db,
    handler: &str,
    outcome: Outcome,
) -> (Outcome, Record) {
    match boundary.refuse(db, handler, outcome).await {
        Ok(()) => (outcome, Record::Aggregated),
        Err(_) => (Outcome::HostUnavailable, Record::Audit),
    }
}

fn sender_key(id: &str, tenant: Option<i64>, sender: &str) -> String {
    match tenant {
        Some(t) => format!("sender:{id}:{t}:{sender}"),
        None => format!("sender:{id}:{sender}"),
    }
}

fn verified_key(id: &str, tenant: Option<i64>) -> String {
    match tenant {
        Some(t) => format!("verified:{id}:{t}"),
        None => format!("verified:{id}"),
    }
}

async fn challenge(
    State(app): State<App>,
    Path(identifier): Path<String>,
    request: Request,
) -> Response {
    if request.method() != axum::http::Method::GET {
        return respond(Outcome::VerificationRefused, None);
    }
    dispatch(app, identifier, request, true).await
}

async fn deliver(
    State(app): State<App>,
    Path(identifier): Path<String>,
    request: Request,
) -> Response {
    dispatch(app, identifier, request, false).await
}

async fn dispatch(app: App, identifier: String, request: Request, is_challenge: bool) -> Response {
    let started = Instant::now();
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let boundary = app.webhooks.clone();
    let ip = api::peer_address(&request);
    let sender = api::sender_key(ip);
    let tenant = app.public_scope().ok().map(|scope| scope.tenant());
    // An address opened in a browser asks nothing, so it is not a check.
    let asked = !is_challenge || request.uri().query().is_some_and(|query| !query.is_empty());
    let registered = boundary.handlers.get_key_value(identifier.as_str());
    let handler = registered.map_or("unknown", |(id, _)| id);
    let (outcome, record, challenge_answer) = match registered {
        None => match boundary
            .refuse(db, "unknown", Outcome::UnknownHandler)
            .await
        {
            Ok(()) => (Outcome::UnknownHandler, Record::Aggregated, None),
            Err(_) => (Outcome::HostUnavailable, Record::Audit, None),
        },
        Some((id, handler)) => {
            let from = From {
                sender: &sender,
                ip,
                tenant,
            };
            if is_challenge {
                attempt_challenge(db, &boundary, id, handler.clone(), from, request).await
            } else {
                let (outcome, record) =
                    attempt(db, &boundary, id, handler.clone(), from, request).await;
                (outcome, record, None)
            }
        }
    };
    let outcome = if record == Record::Aggregated {
        outcome
    } else {
        let payload = json!({
            "handler": handler,
            "kind": if is_challenge { "challenge" } else { "delivery" },
            "method": if is_challenge { "GET" } else { "POST" },
            "reason": outcome.reason(),
            "result": if outcome == Outcome::Accepted { "succeeded" } else { "refused" },
        });
        match boundary.record(db, ip, payload).await {
            Ok(_) => outcome,
            Err(error) if outcome == Outcome::Accepted && !is_challenge => {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: accepted webhook {handler} was committed but its host action was not audited: {error}"
                );
                outcome
            }
            Err(_) => Outcome::AuditUnavailable,
        }
    };
    if let (Some((id, _)), Some(tenant), Some(seen), true) =
        (registered, tenant, outcome.seen(is_challenge), asked)
    {
        boundary
            .integration
            .note_callback(db, tenant, id, is_challenge, seen)
            .await;
    }
    let response = respond(outcome, challenge_answer);
    if let (Record::Proven, Some((id, handler)), Some(tenant)) = (record, registered, tenant) {
        let attempt = exchange::Attempt {
            tenant,
            identifier: id,
            principal: handler.principal,
            check: is_challenge,
            outcome,
            status: response.status(),
            started,
        };
        exchange::record(db, &boundary, attempt).await;
    }
    response
}

/// Who an attempt came from: the admission key, the address the owner is
/// told, and the public site's tenant.
#[derive(Clone, Copy)]
struct From<'a> {
    sender: &'a str,
    ip: Option<IpAddr>,
    tenant: Option<i64>,
}

async fn attempt_challenge(
    db: &mut Db,
    boundary: &Arc<Boundary>,
    id: &'static str,
    handler: BoundHandler,
    from: From<'_>,
    request: Request,
) -> (Outcome, Record, Option<String>) {
    let From { sender, ip, tenant } = from;
    match boundary
        .admit(
            db,
            sender_key(id, tenant, sender),
            |limits| limits.sender_rate_limit,
            None,
            id,
        )
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return (Outcome::RateLimited, Record::Aggregated, None),
        Err(_) => return (Outcome::HostUnavailable, Record::Audit, None),
    }
    let raw_query = request.uri().query().unwrap_or("");
    if raw_query.len() > MAX_CHALLENGE_QUERY_BYTES {
        let (outcome, record) = unproven(boundary, db, id, Outcome::QueryTooLarge).await;
        return (outcome, record, None);
    }
    let query: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
        .into_owned()
        .take(MAX_CHALLENGE_PARAMS + 1)
        .collect();
    if query.len() > MAX_CHALLENGE_PARAMS {
        let (outcome, record) = unproven(boundary, db, id, Outcome::QueryTooLarge).await;
        return (outcome, record, None);
    }
    let headers: Vec<(String, Vec<u8>)> = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();
    db.release();
    let owned = OwnedChallenge {
        query,
        headers,
        ip,
        tenant,
    };
    let answer = match verify_challenge(db, &handler.service, &owned).await {
        Ok(answer) => answer,
        Err(error) => {
            let (outcome, record) = verification_failure(boundary, db, id, error).await;
            return (outcome, record, None);
        }
    };
    if answer.is_empty()
        || answer.len() > MAX_CHALLENGE_ANSWER_BYTES
        || !answer.bytes().all(|b| b.is_ascii_graphic())
    {
        let (outcome, record) = unproven(boundary, db, id, Outcome::VerificationRefused).await;
        return (outcome, record, None);
    }
    match boundary
        .admit(
            db,
            verified_key(id, tenant),
            |limits| limits.rate_limit,
            None,
            id,
        )
        .await
    {
        Ok(Some(_)) => (Outcome::Accepted, Record::Proven, Some(answer)),
        Ok(None) => (Outcome::RateLimited, Record::Aggregated, None),
        Err(_) => (Outcome::HostUnavailable, Record::Audit, None),
    }
}

async fn attempt(
    db: &mut Db,
    boundary: &Arc<Boundary>,
    id: &'static str,
    handler: BoundHandler,
    from: From<'_>,
    request: Request,
) -> (Outcome, Record) {
    let From { sender, ip, tenant } = from;
    let limits = match boundary
        .admit(
            db,
            sender_key(id, tenant, sender),
            |limits| limits.sender_rate_limit,
            None,
            id,
        )
        .await
    {
        Ok(Some(limits)) => limits,
        Ok(None) => return (Outcome::RateLimited, Record::Aggregated),
        Err(_) => return (Outcome::HostUnavailable, Record::Audit),
    };
    let method = request.method().to_string();
    let headers: Vec<(String, Vec<u8>)> = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();
    // The body arrives at the sender's pace: no connection is held meanwhile.
    db.release();
    let body = match read_body(request.into_body(), &limits).await {
        Ok(body) => body,
        Err(outcome) => return unproven(boundary, db, id, outcome).await,
    };
    let owned = Owned {
        method,
        headers,
        body,
        ip,
        tenant,
    };
    let verified = match verify(db, &handler.service, &owned).await {
        Ok(verified) => verified,
        Err(error) => return verification_failure(boundary, db, id, error).await,
    };
    match boundary
        .admit(
            db,
            verified_key(id, tenant),
            |limits| limits.rate_limit,
            handler.default_verified_delivery_limit,
            id,
        )
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return (Outcome::RateLimited, Record::Aggregated),
        Err(_) => return (Outcome::HostUnavailable, Record::Audit),
    }
    match handle(db, boundary, &handler, &owned, verified).await {
        Ok(()) => (Outcome::Accepted, Record::Proven),
        Err(DeliveryError::Refused) => (Outcome::HandlerRefused, Record::Proven),
        Err(DeliveryError::Retryable) => (Outcome::HandlerRetryable, Record::Proven),
    }
}

fn respond(outcome: Outcome, challenge_answer: Option<String>) -> Response {
    if outcome == Outcome::Accepted {
        if let Some(answer) = challenge_answer {
            return (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                )],
                answer,
            )
                .into_response();
        }
        return (
            StatusCode::ACCEPTED,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            r#"{"status":"accepted"}"#,
        )
            .into_response();
    }
    if outcome.retryable() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            r#"{"error":"delivery_unavailable"}"#,
        )
            .into_response();
    }
    (
        StatusCode::FORBIDDEN,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"error":"delivery_refused"}"#,
    )
        .into_response()
}
