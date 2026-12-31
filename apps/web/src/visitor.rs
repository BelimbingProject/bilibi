//! The public visitor edge (`base/visitor`): a website on another origin opens
//! a session for someone with no account, renews and ends it, downloads files
//! the channel serves, and talks to the Domain's channel over one socket.
//! Nothing here reads a cookie, a staff or customer session, or a CSRF secret,
//! and nothing here can reach a staff route: the token is a different
//! credential in a different store, sent in a body or a first frame, never a
//! cookie. The Platform proves the browser origin, the token, the limits and
//! the site on every use; the Domain's channel decides everything about the
//! conversation.
//!
//! HTTP calls are "simple" cross-origin requests (`POST`, `text/plain`), so a
//! browser sends no preflight to an address nobody checked: the reply carries
//! `Access-Control-Allow-Origin` only when the origin is on the site's
//! allow-list, and every refusal is one fixed answer.
use crate::handler::boxed;
use crate::{api, App};
use axum::{
    body::Bytes,
    extract::{ws::Message, ws::WebSocket, ConnectInfo, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Router,
};
use bilibi_agent::Throttle;
use bilibi_base::visitor::{
    Channel, ChannelService, Download, Frame, Hello, Policy, Revoked, Site, Upload, VisitorScope,
    Visitors, CHANNELS,
};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_module_registry::Services;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

pub const SESSIONS: &str = "/visitor/v1/sessions";
pub const RENEW: &str = "/visitor/v1/session/renew";
pub const END: &str = "/visitor/v1/session/end";
pub const DOWNLOAD: &str = "/visitor/v1/files/download";
pub const LIVE: &str = "/visitor/v1/live";
pub const CLIENT: &str = "/visitor/v1/client.js";
/// Whether `path` is the visitor edge's: no page or download may claim it.
pub fn reserved(path: &str) -> bool {
    path == "/visitor" || path.starts_with("/visitor/")
}

/// A frame the visitor sends is at most this many bytes of JSON; a message is
/// at most [`MESSAGE_LIMIT`] of them, a typing signal [`TYPING_LIMIT`].
const FRAME_LIMIT: usize = 32 * 1024;
const MESSAGE_LIMIT: usize = 16 * 1024;
const TYPING_LIMIT: usize = 1024;
const DETAILS_LIMIT: usize = 4 * 1024;
/// An upload chunk: the same size and eight-byte header (entry id, offset;
/// big-endian `u32`s) as the staff live socket's.
const CHUNK: usize = 64 * 1024;
const HEADER: usize = 8;
/// The largest frame the socket reads: a whole chunk with its header.
const SOCKET_LIMIT: usize = if FRAME_LIMIT > CHUNK + HEADER {
    FRAME_LIMIT
} else {
    CHUNK + HEADER
};
/// A socket that has not said who it is within this long is closed.
const HELLO_WAIT: Duration = Duration::from_secs(10);
/// How often an idle socket proves its session and site again. A frame
/// proves them when it arrives and a revocation closes the socket at once,
/// so this only finds a session that ran out, or was ended on another
/// server, while nobody typed.
const RECHECK: Duration = Duration::from_secs(60);
/// A sender may renew, end, download and reconnect this many times for each
/// session it may start: the budget of the calls that follow an opened session.
const RECONNECTS: u32 = 6;
/// Refused frames in a row after which a socket is closed.
const REFUSALS_BEFORE_CLOSE: u32 = 100;
/// A file being received is dropped when no chunk arrives for this long, or
/// when the whole file has not arrived within [`UPLOAD_WAIT`], so a stalled
/// upload gives its bytes back.
const UPLOAD_IDLE: Duration = Duration::from_secs(30);
const UPLOAD_WAIT: Duration = Duration::from_secs(600);
/// A peer that does not take a frame within this long has left.
const SEND_WAIT: Duration = Duration::from_secs(10);
/// Sender addresses counted in one minute; a new one beyond this is refused.
const SENDER_KEYS: usize = 65_536;

/// The bound channels and the edge's own counters, apart from sign-in's and
/// the other public endpoints'.
pub struct Boundary {
    channels: HashMap<&'static str, Arc<ChannelService>>,
    visitors: Arc<Visitors>,
    senders: Throttle,
    sites: Throttle,
    frames: Throttle,
    sockets: Mutex<Sockets>,
    /// Bytes of every file received and not yet handed to its channel.
    uploading: Mutex<Uploading>,
}
#[derive(Default)]
struct Uploading {
    total: u64,
    /// The same bytes by [`sender`] key, so one address cannot fill
    /// `visitor.upload_buffer_bytes`.
    per_sender: HashMap<String, u64>,
}
#[derive(Default)]
struct Sockets {
    total: u32,
    per_session: HashMap<String, u32>,
    /// Open sockets by [`sender`] key, so one address cannot hold every
    /// place of `visitor.sockets_total`.
    per_sender: HashMap<String, u32>,
    /// Open sockets that said hello, by tenant, channel and site, so one
    /// site cannot hold every place either.
    per_site: HashMap<String, u32>,
}
impl Boundary {
    pub fn bind(services: &Services) -> bilibi_database::Result<Self> {
        let mut channels = HashMap::new();
        for entry in services.catalog()?.entries::<Channel>(CHANNELS)? {
            let channel = entry.get::<Channel>()?;
            channels.insert(channel.key, services.get(channel.service)?);
        }
        Ok(Self {
            channels,
            visitors: services.get(bilibi_base::visitor::SERVICE)?,
            senders: Throttle::default(),
            sites: Throttle::default(),
            frames: Throttle::default(),
            sockets: Mutex::default(),
            uploading: Mutex::default(),
        })
    }
    fn channel(&self, key: &str) -> Result<Arc<ChannelService>, Error> {
        self.channels.get(key).cloned().ok_or(Error::NotFound)
    }
}
/// The bytes of one file in transit, held against
/// `visitor.upload_buffer_bytes` and its sender's share of it from the chunk
/// that brought them until the channel has the file or it is dropped. An
/// announcement holds nothing, so a socket that only announces files cannot
/// keep other visitors' files out.
struct Reserved {
    app: App,
    sender: String,
    bytes: u64,
}
impl Reserved {
    fn empty(app: &App, sender: &str) -> Self {
        Self {
            app: app.clone(),
            sender: sender.to_owned(),
            bytes: 0,
        }
    }
    /// Holds `bytes` more, unless the server's budget or the sender's share
    /// (one file of the size limit) has no room for them.
    fn grow(&mut self, bytes: u64, policy: &Policy) -> bool {
        let mut held = self
            .app
            .visitor
            .uploading
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let sender = held.per_sender.get(&self.sender).copied().unwrap_or(0);
        if held.total.saturating_add(bytes) > policy.upload_buffer_bytes
            || sender.saturating_add(bytes) > policy.upload_max_bytes
        {
            return false;
        }
        held.total += bytes;
        held.per_sender.insert(self.sender.clone(), sender + bytes);
        self.bytes += bytes;
        true
    }
}
impl Drop for Reserved {
    fn drop(&mut self) {
        let mut held = self
            .app
            .visitor
            .uploading
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        held.total = held.total.saturating_sub(self.bytes);
        if let Some(sender) = held.per_sender.get_mut(&self.sender) {
            *sender = sender.saturating_sub(self.bytes);
            if *sender == 0 {
                held.per_sender.remove(&self.sender);
            }
        }
    }
}
/// One open socket's place, counted against the server and its sender, and
/// from its hello against its session and its site; dropping it frees them.
struct Slot {
    app: App,
    sender: String,
    session: Option<String>,
    site: Option<String>,
}
impl Slot {
    fn admit(app: &App, sender: String, policy: &Policy) -> Option<Self> {
        let mut sockets = app
            .visitor
            .sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let held = sockets.per_sender.get(&sender).copied().unwrap_or(0);
        if sockets.total >= policy.sockets_total || held >= policy.sockets_per_sender {
            return None;
        }
        sockets.total += 1;
        sockets.per_sender.insert(sender.clone(), held + 1);
        Some(Self {
            app: app.clone(),
            sender,
            session: None,
            site: None,
        })
    }
    /// Counts this socket against its session and its site, or refuses at
    /// either limit.
    fn bind(&mut self, scope: &VisitorScope, policy: &Policy) -> bool {
        let site = format!("{}:{}:{}", scope.tenant(), scope.channel(), scope.site());
        let mut sockets = self
            .app
            .visitor
            .sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let in_session = sockets
            .per_session
            .get(scope.session())
            .copied()
            .unwrap_or(0);
        let on_site = sockets.per_site.get(&site).copied().unwrap_or(0);
        if in_session >= policy.sockets_per_session || on_site >= policy.sockets_per_site {
            return false;
        }
        sockets
            .per_session
            .insert(scope.session().to_owned(), in_session + 1);
        sockets.per_site.insert(site.clone(), on_site + 1);
        self.session = Some(scope.session().to_owned());
        self.site = Some(site);
        true
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut sockets = self
            .app
            .visitor
            .sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sockets.total -= 1;
        if let Some(held) = sockets.per_sender.get_mut(&self.sender) {
            *held -= 1;
            if *held == 0 {
                sockets.per_sender.remove(&self.sender);
            }
        }
        if let Some(session) = &self.session {
            if let Some(held) = sockets.per_session.get_mut(session) {
                *held -= 1;
                if *held == 0 {
                    sockets.per_session.remove(session);
                }
            }
        }
        if let Some(site) = &self.site {
            if let Some(held) = sockets.per_site.get_mut(site) {
                *held -= 1;
                if *held == 0 {
                    sockets.per_site.remove(site);
                }
            }
        }
    }
}

pub fn router() -> Router<App> {
    use axum::routing::{get, post};
    Router::new()
        .route(SESSIONS, post(boxed(open)))
        .route(RENEW, post(boxed(renew)))
        .route(END, post(boxed(end)))
        .route(DOWNLOAD, post(boxed(download)))
        .route(LIVE, get(boxed(upgrade)))
        .route(CLIENT, get(boxed(client)))
}

/// The embeddable script, versioned by its path (`v1`). A page on another
/// origin loads it with a script tag, so it is marked cross-origin readable.
async fn client() -> Response {
    let mut response = (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        bilibi_base::visitor::CLIENT_V1,
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
    response
}

/// How a request is refused. Every refusal of a credential or a site is the
/// same `403 refused`, so a caller learns nothing about which part failed.
struct Refusal {
    status: StatusCode,
    code: &'static str,
    busy: bool,
}
impl Refusal {
    const LIMITED: Self = Self {
        status: StatusCode::TOO_MANY_REQUESTS,
        code: "rate_limited",
        busy: false,
    };
}
impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        match error {
            Error::Unauthorized
            | Error::Forbidden
            | Error::NotFound
            | Error::StepUpRequired { .. } => Self {
                status: StatusCode::FORBIDDEN,
                code: "refused",
                busy: false,
            },
            Error::Invalid | Error::Refused(_) | Error::Conflict | Error::Stale { .. } => Self {
                status: StatusCode::BAD_REQUEST,
                code: "invalid",
                busy: false,
            },
            error => {
                if crate::server_fault(&error) {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: visitor edge failed: {error:?}"
                    );
                }
                Self {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "unavailable",
                    busy: matches!(error, Error::Busy),
                }
            }
        }
    }
}
impl From<tokio_postgres::Error> for Refusal {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}
/// A JSON reply that a browser on `origin` may read; `None` for a refusal.
fn reply(status: StatusCode, origin: Option<&str>, body: Value) -> Response {
    let mut response = (status, body.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin.and_then(|origin| HeaderValue::from_str(origin).ok()) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    response
}
fn refused(refusal: Refusal) -> Response {
    let mut response = reply(refusal.status, None, json!({"error": refusal.code}));
    if refusal.busy {
        crate::retry_shortly(response.headers_mut());
    }
    response
}
fn origin_of(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())
}
/// The key a sender is counted under on this edge ([`api::sender_key`]).
fn sender(peer: &Option<Extension<ConnectInfo<SocketAddr>>>, headers: &HeaderMap) -> String {
    api::sender_key(api::client_address(
        peer.as_ref().map(|Extension(ConnectInfo(p))| *p),
        headers,
    ))
}
async fn policy(db: &Db, app: &App) -> Result<Policy, Refusal> {
    let client = db.get().await.map_err(Error::from)?;
    Ok(app.visitor.visitors.policy(&**client).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenRequest {
    channel: String,
    site: String,
    #[serde(default)]
    details: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    token: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadRequest {
    token: String,
    file: String,
}

async fn open(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match open_session(db, &app, &headers, &peer, &body).await {
        Ok((body, origin)) => reply(StatusCode::OK, Some(&origin), body),
        Err(refusal) => refused(refusal),
    }
}
async fn open_session(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    peer: &Option<Extension<ConnectInfo<SocketAddr>>>,
    body: &[u8],
) -> Result<(Value, String), Refusal> {
    let boundary = &app.visitor;
    let sender = sender(peer, headers);
    let policy = policy(db, app).await?;
    if !boundary.senders.allow_among(
        &format!("open:{sender}"),
        policy.sessions_per_sender,
        SENDER_KEYS,
    ) {
        return Err(Refusal::LIMITED);
    }
    let request: OpenRequest = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
    if serde_json::to_vec(&request.details).map_or(true, |d| d.len() > DETAILS_LIMIT) {
        return Err(Error::Invalid.into());
    }
    let channel = boundary.channel(&request.channel)?;
    let site = channel
        .0
        .site(db, &request.site)
        .await?
        .filter(|site| {
            app.public_scope()
                .is_ok_and(|public| public.tenant() == site.tenant())
        })
        .ok_or(Error::Forbidden)?;
    // The origin first: only a page the site lists may spend the site's own
    // budget; any other caller is bounded by its address alone.
    let admission = site.admit(origin_of(headers))?;
    if !boundary.sites.allow(
        &format!("open:{}:{}", request.channel, site.key()),
        policy.sessions_per_site,
    ) {
        return Err(Refusal::LIMITED);
    }
    let hello = Hello {
        remote: api::client_address(peer.as_ref().map(|Extension(ConnectInfo(p))| *p), headers),
        details: request.details,
    };
    let subject = channel.0.admit(db, &site, &hello).await?;
    let client = db.get().await.map_err(Error::from)?;
    let opened = boundary
        .visitors
        .open(&**client, &admission, &request.channel, &subject)
        .await?;
    Ok((
        json!({"token": opened.token, "session": opened.session, "expires_in": opened.expires_in}),
        origin_of(headers).unwrap_or_default().to_owned(),
    ))
}

/// A token proved for the browser origin that presents it, then the site
/// proved again: the Domain still has it, for the same tenant, and the origin
/// is still on its allow-list. The site comes back for its file size limit.
async fn authenticate(
    db: &mut Db,
    app: &App,
    token: &str,
    origin: Option<&str>,
) -> Result<(VisitorScope, Arc<ChannelService>, Site), Error> {
    let scope = {
        let client = db.get().await.map_err(Error::from)?;
        app.visitor.visitors.check(&**client, token, origin).await?
    };
    let channel = app.visitor.channel(scope.channel())?;
    let site = channel
        .0
        .site(db, scope.site())
        .await?
        .ok_or(Error::Unauthorized)?;
    if app
        .public_scope()
        .map_or(true, |public| public.tenant() != scope.tenant())
        || site.tenant() != scope.tenant()
    {
        return Err(Error::Unauthorized);
    }
    site.admit(origin)?;
    Ok((scope, channel, site))
}

async fn renew(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match with_session(db, &app, &headers, &peer, &body, false).await {
        Ok((body, origin)) => reply(StatusCode::OK, Some(&origin), body),
        Err(refusal) => refused(refusal),
    }
}
async fn end(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match with_session(db, &app, &headers, &peer, &body, true).await {
        Ok((body, origin)) => reply(StatusCode::OK, Some(&origin), body),
        Err(refusal) => refused(refusal),
    }
}
async fn with_session(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    peer: &Option<Extension<ConnectInfo<SocketAddr>>>,
    body: &[u8],
    ending: bool,
) -> Result<(Value, String), Refusal> {
    let boundary = &app.visitor;
    let policy = policy(db, app).await?;
    if !boundary.senders.allow_among(
        &format!("session:{}", sender(peer, headers)),
        policy.sessions_per_sender.saturating_mul(RECONNECTS),
        SENDER_KEYS,
    ) {
        return Err(Refusal::LIMITED);
    }
    let request: TokenRequest = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
    let origin = origin_of(headers);
    let (scope, _, _) = authenticate(db, app, &request.token, origin).await?;
    let client = db.get().await.map_err(Error::from)?;
    let body = if ending {
        boundary.visitors.end(&**client, &scope).await?;
        json!({"ended": true})
    } else {
        let renewed = boundary.visitors.renew(&**client, &scope).await?;
        json!({"expires_in": renewed.expires_in})
    };
    Ok((body, origin.unwrap_or_default().to_owned()))
}

async fn download(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match download_file(db, &app, &headers, &peer, &body).await {
        Ok((file, origin)) => {
            db.release();
            attachment_reply(file, &origin)
        }
        Err(refusal) => refused(refusal),
    }
}
async fn download_file(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    peer: &Option<Extension<ConnectInfo<SocketAddr>>>,
    body: &[u8],
) -> Result<(Download, String), Refusal> {
    let boundary = &app.visitor;
    let policy = policy(db, app).await?;
    if !boundary.senders.allow_among(
        &format!("download:{}", sender(peer, headers)),
        policy.sessions_per_sender.saturating_mul(RECONNECTS),
        SENDER_KEYS,
    ) {
        return Err(Refusal::LIMITED);
    }
    let request: DownloadRequest = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
    if !(1..=128).contains(&request.file.chars().count())
        || request.file.chars().any(char::is_control)
    {
        return Err(Error::Invalid.into());
    }
    let origin = origin_of(headers);
    let (scope, channel, _) = authenticate(db, app, &request.token, origin).await?;
    if !boundary.frames.allow_among(
        &format!("download:{}", scope.session()),
        policy.messages_per_minute,
        frame_keys(&policy),
    ) {
        return Err(Refusal::LIMITED);
    }
    let file = channel.0.download(db, &scope, &request.file).await?;
    // A successful download is visitor activity; a refused lookup never extends
    // the session.
    let client = db.get().await.map_err(Error::from)?;
    boundary.visitors.renew(&**client, &scope).await?;
    Ok((file, origin.unwrap_or_default().to_owned()))
}
fn clean_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).take(255).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".into()
    } else {
        trimmed.to_owned()
    }
}
fn attachment_reply(file: Download, origin: &str) -> Response {
    let stream = bilibi_base::media::StreamFile {
        bytes: file.bytes,
        filename: clean_filename(&file.filename),
        mime_type: None,
    };
    let delivery = stream.delivery(true);
    let len = stream.bytes.len();
    let mut response = (StatusCode::OK, stream.bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(value) = HeaderValue::from_str(&delivery.content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    for (name, value) in delivery.headers {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Disposition"),
    );
    response
}

async fn upgrade(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ws: WebSocketUpgrade,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    // A browser always names the page's origin on a socket; a missing or
    // opaque one is not a browser a site's allow-list could have admitted.
    let Some(origin) = origin_of(&headers).and_then(bilibi_base::visitor::parse_origin) else {
        return refused(Refusal::from(Error::Forbidden));
    };
    let policy = match policy(db, &app).await {
        Ok(policy) => policy,
        Err(refusal) => return refused(refusal),
    };
    let sender = sender(&peer, &headers);
    if !app.visitor.senders.allow_among(
        &format!("live:{sender}"),
        policy.sessions_per_sender.saturating_mul(RECONNECTS),
        SENDER_KEYS,
    ) {
        return refused(Refusal::LIMITED);
    }
    let Some(slot) = Slot::admit(&app, sender, &policy) else {
        return refused(Refusal::LIMITED);
    };
    let Ok(site) = app.public_scope() else {
        return refused(Refusal::from(Error::NotFound));
    };
    // The socket admits the larger of a text frame and an upload chunk; a
    // text frame is held to `FRAME_LIMIT` where it is read.
    ws.max_message_size(SOCKET_LIMIT)
        .max_frame_size(SOCKET_LIMIT)
        .on_upgrade(move |socket| {
            // The socket runs in its own task: it keeps the site it opened on.
            crate::public::PUBLIC_SITE.scope(site, run(app, socket, origin, slot))
        })
        .into_response()
}

/// What the browser sends as text. A binary frame is an upload chunk.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Inbound {
    Hello {
        token: String,
        #[serde(default)]
        cursor: Option<String>,
    },
    Message {
        #[serde(default)]
        id: Option<u64>,
        body: Value,
    },
    Typing {
        body: Value,
    },
    Upload {
        id: u32,
        name: String,
        size: u64,
    },
    UploadCancel {},
}
/// A file being received: bytes arrive in order and the channel is handed the
/// whole, so no half-file ever reaches a Domain.
struct Receiving {
    id: u32,
    name: String,
    size: usize,
    bytes: Vec<u8>,
    started: Instant,
    touched: Instant,
    /// The bytes held so far; freed when this is dropped, however the upload
    /// ends.
    reserved: Reserved,
}
impl Receiving {
    fn deadline(&self) -> Instant {
        (self.touched + UPLOAD_IDLE).min(self.started + UPLOAD_WAIT)
    }
}
/// Resolves when the file being received has stalled; never without one.
async fn stalled(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}
/// `false` when the peer is gone or does not take the frame in time.
async fn put(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(SEND_WAIT, socket.send(message)).await,
        Ok(Ok(()))
    )
}
async fn send(socket: &mut WebSocket, message: Value) -> bool {
    put(socket, Message::Text(message.to_string().into())).await
}
async fn close(socket: &mut WebSocket, reason: &str) {
    if send(socket, json!({"type": "closed", "reason": reason})).await {
        put(socket, Message::Close(None)).await;
    }
}
fn code(refusal: &Refusal) -> &'static str {
    refusal.code
}
/// The next event of a subscription: `Some` with it, `None` when events were
/// missed. A subscription whose sender is gone is dropped and never wakes
/// again, so a closed one cannot spin the socket's loop.
async fn heard<T: Clone>(receiver: &mut Option<broadcast::Receiver<T>>) -> Option<T> {
    use broadcast::error::RecvError;
    loop {
        let Some(open) = receiver else {
            return std::future::pending().await;
        };
        match open.recv().await {
            Ok(event) => return Some(event),
            Err(RecvError::Lagged(_)) => return None,
            Err(RecvError::Closed) => *receiver = None,
        }
    }
}
/// Whether a revocation names this socket's session or its conversation.
fn names(event: &Revoked, scope: &VisitorScope) -> bool {
    event.tenant == scope.tenant()
        && event.channel == scope.channel()
        && (event.session.as_deref() == Some(scope.session())
            || event.subject.as_deref() == Some(scope.subject()))
}

async fn run(app: App, mut socket: WebSocket, origin: String, mut slot: Slot) {
    let boundary = &app.visitor;
    // Who is this? The first frame says, or the socket closes.
    let first = tokio::time::timeout(HELLO_WAIT, socket.recv()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return close(&mut socket, "refused").await;
    };
    if text.len() > FRAME_LIMIT {
        return close(&mut socket, "refused").await;
    }
    let Ok(Inbound::Hello { token, cursor }) = serde_json::from_str(&text) else {
        return close(&mut socket, "refused").await;
    };
    if cursor.as_ref().is_some_and(|c| c.len() > 128) {
        return close(&mut socket, "refused").await;
    }
    let mut hello = app.pool.open();
    let first = authenticate(&mut hello, &app, &token, Some(&origin)).await;
    let Ok((mut scope, channel, mut site)) = first else {
        drop(hello);
        return close(&mut socket, "refused").await;
    };
    let policy = policy(&hello, &app).await;
    drop(hello);
    let Ok(policy) = policy else {
        return close(&mut socket, "unavailable").await;
    };
    if !slot.bind(&scope, &policy) {
        return close(&mut socket, "rate_limited").await;
    }
    let mut cursor = cursor;
    let mut watch = channel.0.watch(&scope);
    let mut revoked = Some(boundary.visitors.subscribe_revocations());
    let mut recheck = tokio::time::interval(RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    recheck.tick().await;
    let mut renewed_at = Instant::now();
    let mut receiving: Option<Receiving> = None;
    let mut refusals = 0u32;
    // The file size limit at this moment, the site's own if it is smaller:
    // `0` tells the browser client to offer no attach button.
    if !send(
        &mut socket,
        json!({"type": "ready", "session": scope.session(), "upload_max_bytes": for_site(policy, &site).upload_max_bytes}),
    )
    .await
        || !deliver(&app, &channel, &scope, &mut cursor, &mut socket).await
    {
        return;
    }
    loop {
        let message = tokio::select! {
            message = socket.recv() => message,
            _ = heard(&mut watch) => {
                if !deliver(&app, &channel, &scope, &mut cursor, &mut socket).await { return; }
                continue;
            }
            event = heard(&mut revoked) => {
                // Another session's ending is not this socket's business;
                // missed events could have been, so they are checked.
                if event.is_some_and(|event| !names(&event, &scope)) {
                    continue;
                }
                let checked = authenticate(&mut app.pool.open(), &app, &token, Some(&origin)).await;
                match checked {
                    Ok(_) => continue,
                    Err(_) => return close(&mut socket, "ended").await,
                }
            }
            _ = stalled(receiving.as_ref().map(Receiving::deadline)) => {
                let Some(file) = receiving.take() else { continue };
                if !send(&mut socket, failure(Some(file.id.into()), Error::Invalid)).await {
                    return;
                }
                continue;
            }
            _ = recheck.tick() => {
                let checked = authenticate(&mut app.pool.open(), &app, &token, Some(&origin)).await;
                match checked {
                    Ok(_) => continue,
                    Err(_) => return close(&mut socket, "ended").await,
                }
            }
        };
        let mut unit = app.pool.open();
        let reply = match message {
            Some(Ok(Message::Text(text))) => {
                let policy = self::policy(&unit, &app).await;
                let Ok(policy) = policy else {
                    unit.release();
                    return close(&mut socket, "unavailable").await;
                };
                // The budget first, as for a chunk below: a frame over it is
                // refused before the session, the site or the channel is
                // read, so a flood of them costs the database nothing.
                if !boundary.frames.allow_among(
                    &format!("frame:{}", scope.session()),
                    policy.messages_per_minute,
                    frame_keys(&policy),
                ) {
                    unit.release();
                    refusals += 1;
                    if refusals >= REFUSALS_BEFORE_CLOSE {
                        return close(&mut socket, "rate_limited").await;
                    }
                    if !send(
                        &mut socket,
                        json!({"type": "error", "id": named(&text), "code": "rate_limited"}),
                    )
                    .await
                    {
                        return;
                    }
                    continue;
                }
                refusals = 0;
                // The session must still hold, and the site still admit it,
                // before any frame acts.
                let checked = authenticate(&mut unit, &app, &token, Some(&origin)).await;
                match checked {
                    Ok((fresh, _, now)) => (scope, site) = (fresh, now),
                    Err(_) => {
                        unit.release();
                        return close(&mut socket, "ended").await;
                    }
                }
                if renewed_at.elapsed() >= Duration::from_secs(policy.session_seconds / 2) {
                    let renewed = async {
                        let client = unit.get().await?;
                        boundary.visitors.renew(&**client, &scope).await
                    }
                    .await;
                    {
                        if let Ok(done) = renewed {
                            renewed_at = Instant::now();
                            unit.release();
                            if !send(
                                &mut socket,
                                json!({"type": "renewed", "expires_in": done.expires_in}),
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                }
                frame(
                    &mut unit,
                    &slot,
                    &channel,
                    &scope,
                    &for_site(policy, &site),
                    &text,
                    &mut receiving,
                )
                .await
            }
            Some(Ok(Message::Binary(chunk))) => {
                let policy = self::policy(&unit, &app).await;
                let Ok(policy) = policy else {
                    unit.release();
                    return close(&mut socket, "unavailable").await;
                };
                let chunks =
                    policy.uploads_per_minute as u64 * (policy.upload_max_bytes / CHUNK as u64 + 1);
                if !boundary.frames.allow_among(
                    &format!("chunk:{}", scope.session()),
                    u32::try_from(chunks).unwrap_or(u32::MAX),
                    frame_keys(&policy),
                ) {
                    unit.release();
                    return close(&mut socket, "rate_limited").await;
                }
                let checked = authenticate(&mut unit, &app, &token, Some(&origin)).await;
                match checked {
                    Ok((fresh, _, now)) => (scope, site) = (fresh, now),
                    Err(_) => {
                        unit.release();
                        return close(&mut socket, "ended").await;
                    }
                }
                let policy = for_site(policy, &site);
                chunked(&mut unit, &channel, &scope, &policy, &chunk, &mut receiving).await
            }
            Some(Ok(Message::Ping(data))) => {
                if !put(&mut socket, Message::Pong(data)).await {
                    return;
                }
                continue;
            }
            Some(Ok(Message::Pong(_))) => continue,
            _ => return,
        };
        drop(unit);
        if let Some(reply) = reply {
            if !send(&mut socket, reply).await {
                return;
            }
        }
        if !deliver(&app, &channel, &scope, &mut cursor, &mut socket).await {
            return;
        }
    }
}

/// Sends what the channel has for the visitor since `cursor`, if anything.
/// `false` when the socket is gone.
async fn deliver(
    app: &App,
    channel: &ChannelService,
    scope: &VisitorScope,
    cursor: &mut Option<String>,
    socket: &mut WebSocket,
) -> bool {
    // Read on a unit of its own, ended before the socket is written.
    let since = channel
        .0
        .since(&mut app.pool.open(), scope, cursor.as_deref())
        .await;
    let outbox = match since {
        Ok(outbox) => outbox,
        Err(error) => {
            let refusal = Refusal::from(error);
            return send(socket, json!({"type": "error", "code": code(&refusal)})).await;
        }
    };
    let next = outbox
        .cursor
        .filter(|next| next.len() <= bilibi_base::visitor::SUBJECT_MAX);
    if outbox.items.is_empty() && next == *cursor {
        return true;
    }
    if next.is_some() {
        *cursor = next;
    }
    send(
        socket,
        json!({"type": "items", "items": outbox.items, "cursor": cursor}),
    )
    .await
}

/// The operator's limits with the site's own file size limit applied, which
/// can only lower it.
fn for_site(policy: Policy, site: &Site) -> Policy {
    Policy {
        upload_max_bytes: site.upload_max_bytes(policy.upload_max_bytes),
        ..policy
    }
}
/// Keys the per-session counters may hold in one minute: three for each
/// session the server has room for, twice over for sessions that came and
/// went, so raising `visitor.sockets_total` never starves a new session.
fn frame_keys(policy: &Policy) -> usize {
    (policy.sockets_total as usize).saturating_mul(6).max(4_096)
}
/// The `id` of a message or a file announcement, so a frame refused before
/// it acts still tells the browser which one was refused.
fn named(text: &str) -> Option<u64> {
    if text.len() > FRAME_LIMIT {
        return None;
    }
    match serde_json::from_str::<Inbound>(text).ok()? {
        Inbound::Message { id, .. } => id,
        Inbound::Upload { id, .. } => Some(id.into()),
        _ => None,
    }
}
fn failure(id: Option<u64>, error: Error) -> Value {
    let refusal = Refusal::from(error);
    json!({"type": "error", "id": id, "code": code(&refusal)})
}
fn ack(id: Option<u64>, reply: Option<Value>) -> Value {
    json!({"type": "ack", "id": id, "reply": reply})
}
/// One text frame of an open session. A refusal never closes the socket; the
/// session check before it does that. `policy` carries the site's file size
/// limit ([`for_site`]).
async fn frame(
    db: &mut Db,
    slot: &Slot,
    channel: &ChannelService,
    scope: &VisitorScope,
    policy: &Policy,
    text: &str,
    receiving: &mut Option<Receiving>,
) -> Option<Value> {
    if text.len() > FRAME_LIMIT {
        return Some(failure(None, Error::Invalid));
    }
    let inbound: Inbound = match serde_json::from_str(text) {
        Ok(inbound) => inbound,
        Err(_) => return Some(failure(None, Error::Invalid)),
    };
    match inbound {
        Inbound::Hello { .. } => Some(failure(None, Error::Invalid)),
        Inbound::Message { id, body } => {
            if serde_json::to_vec(&body).map_or(true, |b| b.len() > MESSAGE_LIMIT) {
                return Some(failure(id, Error::Invalid));
            }
            Some(
                match channel.0.receive(db, scope, Frame::Message(body)).await {
                    Ok(reply) => ack(id, reply),
                    Err(error) => failure(id, error),
                },
            )
        }
        Inbound::Typing { body } => {
            if serde_json::to_vec(&body).map_or(true, |b| b.len() > TYPING_LIMIT) {
                return Some(failure(None, Error::Invalid));
            }
            match channel.0.receive(db, scope, Frame::Typing(body)).await {
                Ok(_) => None,
                Err(error) => Some(failure(None, error)),
            }
        }
        Inbound::Upload { id, name, size } => {
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            let name_ok =
                (1..=255).contains(&name.chars().count()) && !name.chars().any(char::is_control);
            if receiving.is_some()
                || !name_ok
                || size == 0
                || size as u64 > policy.upload_max_bytes
                || !slot.app.visitor.frames.allow_among(
                    &format!("upload:{}", scope.session()),
                    policy.uploads_per_minute,
                    frame_keys(policy),
                )
            {
                return Some(failure(Some(id.into()), Error::Invalid));
            }
            let now = Instant::now();
            *receiving = Some(Receiving {
                id,
                name,
                size,
                bytes: Vec::with_capacity(size.min(CHUNK)),
                started: now,
                touched: now,
                reserved: Reserved::empty(&slot.app, &slot.sender),
            });
            Some(json!({"type": "upload_ready", "id": id}))
        }
        Inbound::UploadCancel {} => {
            *receiving = None;
            None
        }
    }
}
/// One binary frame: `[entry id u32][offset u32][bytes]`, in order. The file
/// reaches the channel only when every byte is here; its bytes are counted
/// against the memory budget as they arrive ([`Reserved`]). `policy` carries
/// the site's file size limit ([`for_site`]): a file the site, as just read,
/// no longer admits is dropped.
async fn chunked(
    db: &mut Db,
    channel: &ChannelService,
    scope: &VisitorScope,
    policy: &Policy,
    frame: &[u8],
    receiving: &mut Option<Receiving>,
) -> Option<Value> {
    let Some(file) = receiving.as_mut() else {
        return Some(failure(None, Error::Invalid));
    };
    let id = file.id;
    let bytes = frame.get(HEADER..).unwrap_or_default();
    let header_id = frame
        .get(..4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let offset = frame
        .get(4..HEADER)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    if header_id != Some(id)
        || offset != Some(file.bytes.len())
        || bytes.is_empty()
        || bytes.len() > CHUNK
        || file.bytes.len() + bytes.len() > file.size
        || file.size as u64 > policy.upload_max_bytes
    {
        *receiving = None;
        return Some(failure(Some(id.into()), Error::Invalid));
    }
    // Every byte in flight on this server fits one budget, and a sender's
    // bytes one file's worth of it, so open sockets cannot each hold a
    // file's worth of memory. A file refused here may be sent again.
    if !file.reserved.grow(bytes.len() as u64, policy) {
        *receiving = None;
        return Some(json!({"type": "error", "id": id, "code": Refusal::LIMITED.code}));
    }
    file.bytes.extend_from_slice(bytes);
    file.touched = Instant::now();
    if file.bytes.len() < file.size {
        return None;
    }
    let done = receiving.take()?;
    let upload = Upload {
        name: done.name,
        bytes: done.bytes,
    };
    // The reservation is held until the channel has taken the file.
    let _reserved = done.reserved;
    Some(
        match channel.0.receive(db, scope, Frame::Upload(upload)).await {
            Ok(reply) => ack(Some(id.into()), reply),
            Err(error) => failure(Some(id.into()), error),
        },
    )
}
