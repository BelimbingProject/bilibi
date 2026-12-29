//! Module-owned live state. Web only owns routing, guards, targeting and transport.
//! Session rechecks: an expired scope
//! returns through the page's HTTP guard so it can redirect to sign-in with a flash.
//! One transport serves both sides (ADR 16): the staff application on `/live`
//! and a tenant's customer portal on `/portal/live`; a [`Side`] supplies what
//! differs (the session, routes, access and chrome).
mod metadata;
mod receipts;
mod record_panels;
use receipts::Receipts;

use crate::{live_frame, routes, App};
use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket};
use bilibi_base::agent_api::page::{self, PageContracts};
use bilibi_base::media::{Media, StagedUpload, Staging, StagingRequest};
use bilibi_base::perf::{Finish, Kind, Outcome};
use bilibi_database::Db;
use bilibi_database::{page_load, page_write, Error, Result};
use bilibi_module_registry::contributions::{Access, Embed, Route, EMBEDS};
use bilibi_security::Scope;
use bilibi_ui::inline::InlineRead;
use bilibi_ui::page::{
    Change, LiveBody, LiveInput, LiveRequest, LiveState, PageChrome, PageRequest, PanelSpec,
};
use bilibi_ui::params;
use bilibi_ui::upload::{ClientEntry, Registration, UploadError, CHUNK_SIZE, MAX_ENTRIES};
use bilibi_ui::{LIVE_EVENT_LIMIT, LIVE_EVENT_TOO_LARGE};
use futures_util::future::Either;
use metadata::metadata;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet};

type State<C> = Box<dyn LiveState<C, Error>>;
/// A hard allocation cap above the accepted JSON-event budget. The headroom
/// lets stale clients receive an acknowledged refusal without disconnecting.
/// Upload chunks retain their separate CHUNK_SIZE check in `Session::chunk`.
pub const FRAME_LIMIT: usize = LIVE_EVENT_LIMIT * 2;
/// The header of a binary upload frame: the entry id and the offset the bytes
/// start at, both big-endian `u32`.
const CHUNK_HEADER: usize = 8;
type Service<C> = bilibi_ui::page::PageService<C, Error>;
type MessageWindows = HashMap<(String, bool), (u64, u32)>;

/// The live boundary's limits, shared by both sides and read from Session's
/// operator settings (`session.live.*`): open sockets per session and on this
/// server, and messages per session per minute. A socket is counted from its
/// upgrade until it closes; a message is counted before it is decoded, so an
/// excess one reaches no route admission, Authz decision, owner or session
/// activity. Counts are per server, as the HTTP throttles' are.
#[derive(Default)]
pub struct Limits {
    sockets: std::sync::Mutex<Sockets>,
    messages: [std::sync::Mutex<MessageWindows>; 2],
    /// The upload bytes every page's `Uploads` on this server holds in
    /// memory, staff and portal together, bounded by
    /// `session.live.upload_buffer_bytes`.
    uploads: bilibi_ui::UploadBudget,
    /// The page state a dropped socket left for a reconnect to pick up.
    resumes: Resumes,
    /// Set when this server stops on purpose (Ctrl-C, a systemd stop, an
    /// update): every open socket says so and closes with a restart code, so
    /// the page shows "Bilibi is updating" instead of a fault. Made on first
    /// use so all sockets of this server share one sender.
    stopping: std::sync::OnceLock<tokio::sync::watch::Sender<bool>>,
}

/// State a dropped socket leaves behind for its page to pick up again.
///
/// A reconnect remounts the address, and a fresh mount forgets what the page
/// held: an open dialog with its typed values, a list's columns. The browser
/// names its page instance on each mount, so the state that instance last
/// mounted is kept here for a short while and resumed instead of mounted
/// again. Keeping it on the server is what lets the page, not the browser,
/// still decide whether a dialog is open.
const RESUME_TTL: Duration = Duration::from_secs(120);
/// Most kept pages on one server. A kept page can hold a large upload, so this
/// stays small; the oldest entry makes room for a new one.
const RESUMES_MAX: usize = 32;
#[derive(Default)]
struct Resumes {
    entries: std::sync::Mutex<HashMap<(String, String), ResumeEntry>>,
    /// The socket serving each page instance now, so a newer socket can ask
    /// it to hand over instead of racing its final save.
    active: std::sync::Mutex<HashMap<(String, String), Active>>,
}
struct ResumeEntry {
    receipts: Receipts,
    at: Instant,
    seq: u64,
    path: String,
    query: HashMap<String, String>,
    identity: Identity,
    framed: bool,
    state: Box<dyn Any + Send>,
}
/// The socket now serving one page instance. `stop` carries the newest
/// requested sequence; `saved` is raised once that socket has kept its state.
struct Active {
    seq: u64,
    /// A newer socket is waiting for this one's state, so its late save is
    /// the handover rather than a stale snapshot.
    handover: bool,
    /// Wakes the socket serving this page so it hands over and exits.
    stop: mpsc::Sender<Wake>,
    saved: Arc<tokio::sync::Notify>,
}
/// What a kept page must match to be resumed: the page instance, its address,
/// the identity that mounted it and how it was framed.
struct ResumeKey<'a> {
    session: &'a str,
    id: &'a str,
    seq: u64,
    path: &'a str,
    query: &'a HashMap<String, String>,
    identity: &'a Identity,
    framed: bool,
}
impl Resumes {
    /// Drops entries past their life. Called under the lock.
    fn prune(entries: &mut HashMap<(String, String), ResumeEntry>) {
        entries.retain(|_, entry| entry.at.elapsed() < RESUME_TTL);
    }
    /// The state kept for this page instance when it is still the same page,
    /// address, identity and framing; taken so only one socket resumes it.
    fn take(&self, wanted: ResumeKey<'_>, receipts: &mut Receipts) -> Option<Box<dyn Any + Send>> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune(&mut entries);
        let key = (wanted.session.to_owned(), wanted.id.to_owned());
        let entry = entries.get(&key)?;
        if entry.seq >= wanted.seq
            || entry.path != wanted.path
            || entry.identity != *wanted.identity
            || entry.framed != wanted.framed
        {
            return None;
        }
        // A redirect can change the canonical query before its reply
        // reaches the browser. The old URL mounts fresh, but the action
        // still belongs to this page instance and identity.
        let entry = entries.remove(&key)?;
        *receipts = entry.receipts;
        (entry.query == *wanted.query).then_some(entry.state)
    }
    /// Keeps a page's state, replacing an older one for the same instance and
    /// evicting the oldest when full.
    fn put(&self, wanted: ResumeKey<'_>, state: Box<dyn Any + Send>, receipts: Receipts) {
        // A newer socket has taken this page instance over: this late state
        // must not replace what it mounted.
        if self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(wanted.session.to_owned(), wanted.id.to_owned()))
            .is_some_and(|active| active.seq > wanted.seq && !active.handover)
        {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune(&mut entries);
        if entries
            .get(&(wanted.session.to_owned(), wanted.id.to_owned()))
            .is_some_and(|entry| entry.seq >= wanted.seq)
        {
            return;
        }
        if entries.len() >= RESUMES_MAX {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            (wanted.session.to_owned(), wanted.id.to_owned()),
            ResumeEntry {
                receipts,
                at: Instant::now(),
                seq: wanted.seq,
                path: wanted.path.to_owned(),
                query: wanted.query.clone(),
                identity: wanted.identity.clone(),
                framed: wanted.framed,
                state,
            },
        );
    }
    /// Forgets what a session left behind: it ended, so nothing of it resumes.
    fn forget(&self, session: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.retain(|(key, _), _| key != session);
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        active.retain(|(key, _), _| key != session);
    }
    /// Takes this page instance for sequence `seq`, asking an older socket to
    /// hand its state over and waiting briefly for it. The returned receiver
    /// stops this socket when a newer one takes over.
    async fn claim(&self, session: &str, id: &str, seq: u64, stop: &mpsc::Sender<Wake>) {
        let key = (session.to_owned(), id.to_owned());
        let waiting = {
            let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            match active.get_mut(&key) {
                Some(old) if old.seq < seq => {
                    old.seq = seq;
                    old.handover = true;
                    Some((old.stop.clone(), old.saved.clone()))
                }
                _ => None,
            }
        };
        if let Some((stop, saved)) = waiting {
            if stop.send(Wake::takeover()).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(2), saved.notified()).await;
            }
        }
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        if active.get(&key).is_none_or(|current| current.seq <= seq) {
            active.insert(
                key,
                Active {
                    seq,
                    handover: false,
                    stop: stop.clone(),
                    saved: Arc::new(tokio::sync::Notify::new()),
                },
            );
        }
    }
    /// Says this socket is leaving sequence `seq`: a newer socket waiting on
    /// it is woken, and it is forgotten when it is still the newest.
    fn release(&self, session: &str, id: &str, seq: u64) {
        let key = (session.to_owned(), id.to_owned());
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let Some(current) = active.get(&key) else {
            return;
        };
        if current.seq > seq {
            current.saved.notify_one();
        } else if current.seq == seq {
            active.remove(&key);
        }
    }
}
#[derive(Default)]
struct Sockets {
    total: [u32; 2],
    per_session: HashMap<String, u32>,
    per_customer: HashMap<(i64, i64), u32>,
}
/// One admitted socket; dropping it frees its place.
pub struct Slot {
    limits: Arc<Limits>,
    token: String,
    side: usize,
    customer: Option<(i64, i64)>,
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut sockets = self
            .limits
            .sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sockets.total[self.side] -= 1;
        if let Some(count) = sockets.per_session.get_mut(&self.token) {
            *count -= 1;
            if *count == 0 {
                sockets.per_session.remove(&self.token);
            }
        }
        if let Some(customer) = self.customer {
            if let Some(count) = sockets.per_customer.get_mut(&customer) {
                *count -= 1;
                if *count == 0 {
                    sockets.per_customer.remove(&customer);
                }
            }
        }
    }
}
/// The operator's live limits: sockets per session, sockets in total and
/// messages per session per minute.
pub struct Policy {
    pub per_session: u32,
    pub total: u32,
    pub messages: u32,
    pub per_customer: u32,
    pub chunks: u32,
    /// Most upload bytes the server holds in memory (`Limits::uploads`).
    pub upload_buffer: u64,
}
impl Policy {
    pub async fn read(db: &Db, app: &App) -> Result<Self> {
        use bilibi_base::session::{
            LIVE_CHUNKS_PER_MINUTE_KEY, LIVE_MESSAGES_PER_MINUTE_KEY,
            LIVE_SOCKETS_PER_CUSTOMER_KEY, LIVE_SOCKETS_PER_SESSION_KEY, LIVE_SOCKETS_TOTAL_KEY,
            LIVE_UPLOAD_BUFFER_BYTES_KEY,
        };
        let keys = [
            LIVE_SOCKETS_PER_SESSION_KEY,
            LIVE_SOCKETS_TOTAL_KEY,
            LIVE_MESSAGES_PER_MINUTE_KEY,
            LIVE_SOCKETS_PER_CUSTOMER_KEY,
            LIVE_CHUNKS_PER_MINUTE_KEY,
            LIVE_UPLOAD_BUFFER_BYTES_KEY,
        ];
        let client = db.get().await?;
        let values = app.settings.get_globals(&**client, &keys).await?;
        let u32_of = |key: &str| -> Result<u32> {
            values
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|limit| u32::try_from(limit).ok())
                .ok_or(Error::Internal)
        };
        let upload_buffer = values
            .get(LIVE_UPLOAD_BUFFER_BYTES_KEY)
            .and_then(Value::as_u64)
            .ok_or(Error::Internal)?;
        Ok(Self {
            per_session: u32_of(LIVE_SOCKETS_PER_SESSION_KEY)?,
            total: u32_of(LIVE_SOCKETS_TOTAL_KEY)?,
            messages: u32_of(LIVE_MESSAGES_PER_MINUTE_KEY)?,
            per_customer: u32_of(LIVE_SOCKETS_PER_CUSTOMER_KEY)?,
            chunks: u32_of(LIVE_CHUNKS_PER_MINUTE_KEY)?,
            upload_buffer,
        })
    }
}
/// The refusal of a socket over either limit.
pub const TOO_MANY_SOCKETS: &str =
    "Too many pages are open. Close some tabs, then reload this page.";
/// The refusal of a message over the session's budget; nothing acted.
const TOO_MANY_MESSAGES: &str = "Too many actions at once. Wait a moment and try again.";
/// Refused messages in a row after which a socket is closed: a page that
/// keeps sending past its budget is not an ordinary one.
const REFUSALS_BEFORE_CLOSE: u32 = 100;
/// How often the server pings an open socket. A quiet page sends nothing for
/// minutes, and a proxy between the browser and this server (Cloudflare closes
/// a WebSocket after about 100 seconds without a frame) drops it, which the
/// person sees as the page reconnecting. A ping every 30 seconds keeps the
/// connection busy; the browser answers it on its own, with no script.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// How long a socket may say nothing, not even answer a ping, before it is
/// closed as dead: checked at each ping, so the third unanswered one (90
/// seconds in) ends it and its slot and subscriptions are freed.
const SILENCE: Duration = Duration::from_secs(75);
/// The longest one ping may wait to be written to a peer that stopped reading.
const PING_WAIT: Duration = Duration::from_secs(10);
impl Limits {
    /// The planned-stop sender, made once per server.
    fn stop_sender(&self) -> &tokio::sync::watch::Sender<bool> {
        self.stopping
            .get_or_init(|| tokio::sync::watch::channel(false).0)
    }
    /// One socket's view of the planned stop: it resolves once the server
    /// stops on purpose, and never on an ordinary dropped connection.
    pub fn stopping(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop_sender().subscribe()
    }
    /// Tells every open socket this server is stopping on purpose.
    pub fn announce_stop(&self) {
        let _ = self.stop_sender().send(true);
    }
    /// A place for one more socket of the session `token`, or `None` when the
    /// session, customer account or side already holds its limit. Portal
    /// customers never consume the staff side's reserved capacity.
    pub fn admit(self: &Arc<Self>, token: &str, scope: &Scope, policy: &Policy) -> Option<Slot> {
        let customer = (scope.actor().kind() == bilibi_tenancy::AccountKind::Customer)
            .then_some((scope.tenant(), scope.user()));
        let side = usize::from(customer.is_some());
        let mut sockets = self.sockets.lock().unwrap_or_else(|p| p.into_inner());
        let held = sockets.per_session.get(token).copied().unwrap_or(0);
        if held >= policy.per_session
            || sockets.total[side] >= policy.total
            || customer.is_some_and(|key| {
                sockets.per_customer.get(&key).copied().unwrap_or(0) >= policy.per_customer
            })
        {
            return None;
        }
        sockets.total[side] += 1;
        sockets.per_session.insert(token.to_owned(), held + 1);
        if let Some(key) = customer {
            *sockets.per_customer.entry(key).or_default() += 1;
        }
        Some(Slot {
            limits: self.clone(),
            token: token.to_owned(),
            side,
            customer,
        })
    }
    /// Whether the session `token` may send one more message this minute.
    /// Memory is bounded: a full map keeps only the current minute's keys.
    fn message(&self, token: &str, per_minute: u32, upload: bool, side: usize) -> bool {
        const MAX_KEYS: usize = 16_384;
        let minute = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() / 60)
            .unwrap_or(0);
        let mut windows = self.messages[side]
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let key = (token.to_owned(), upload);
        if windows.len() >= MAX_KEYS {
            windows.retain(|_, (window, _)| *window == minute);
            if windows.len() >= MAX_KEYS && !windows.contains_key(&key) {
                return false;
            }
        }
        let entry = windows.entry(key).or_insert((minute, 0));
        if entry.0 != minute {
            *entry = (minute, 0);
        }
        if entry.1 >= per_minute {
            return false;
        }
        entry.1 += 1;
        true
    }
}

/// A path resolved to one side's page route.
pub struct Resolved<C: 'static> {
    pub route: &'static Route,
    pub page: Arc<Service<C>>,
    pub params: HashMap<String, String>,
}
/// What a route or embed access concluded for this socket's session: open
/// (with the proven context), a step-up owed, or an onboarding redirect.
pub enum Gate<C> {
    Open(Option<C>),
    StepUp,
    Reload(String),
}
/// The side a live socket serves (ADR 16). The staff side reads `/live`
/// with the staff session and draws the shell; the portal side reads
/// `/portal/live` with a customer session, serves only portal routes and
/// draws the portal layout. A session of the other kind never resolves.
pub trait Side: Send + Sync + 'static {
    type Context: Send + Sync + 'static;
    /// Whether the shell's own panels (bell, search, AI tag) mount.
    const SHELL: bool;
    fn resolve(app: &App, path: &str) -> Result<Resolved<Self::Context>>;
    fn admit(
        db: &Db,
        app: &App,
        route: &Route,
        token: &str,
        path: &str,
        address: &str,
    ) -> impl std::future::Future<Output = Result<Gate<Self::Context>>> + Send;
    /// Checks `access` against an already-proven `context` without re-proving
    /// the session.
    fn check_scope(
        db: &Db,
        app: &App,
        access: Access,
        context: &Self::Context,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
    /// Records the session's activity after an accepted event for an already
    /// proven context.
    fn touch(
        db: &Db,
        app: &App,
        token: &str,
        context: &Self::Context,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
    fn scope(context: &Self::Context) -> &Scope;
    /// Whether opening a record page on this side is remembered for home.
    fn records_opens() -> bool {
        false
    }
    /// Whether this page's chrome places the page body directly inside
    /// `<main id="app-content">` so same-path `params` updates can patch
    /// `#app-content` without re-rendering the shell.
    fn supports_body_only(app: &App, path: &str, framed: bool) -> bool;
    /// The page's chrome around a reply's html.
    fn chrome(
        db: &mut Db,
        app: &App,
        context: &Self::Context,
        path: &str,
        framed: bool,
        html: &str,
    ) -> impl std::future::Future<Output = Result<Chrome>> + Send;
    /// Where a step-up the page's facade asked for is confirmed, if anywhere.
    fn prompt(
        app: &App,
        context: &Self::Context,
        back: &str,
    ) -> impl std::future::Future<Output = Option<String>> + Send;
}
/// A page reply's html inside its chrome.
pub struct Chrome {
    pub html: String,
    /// The brand whose name ends the tab's title, where pages open in place.
    pub brand: Option<bilibi_ui::Brand>,
}
/// The staff application's side: the shell around every page.
pub struct Staff;
impl Side for Staff {
    type Context = Scope;
    const SHELL: bool = true;
    fn resolve(app: &App, path: &str) -> Result<Resolved<Scope>> {
        let (bound, params) = routes::resolve(app, path)?;
        Ok(Resolved {
            route: bound.route,
            page: bound.page,
            params,
        })
    }
    async fn admit(
        db: &Db,
        app: &App,
        route: &Route,
        token: &str,
        _path: &str,
        _address: &str,
    ) -> Result<Gate<Scope>> {
        Ok(
            match routes::admit(db, app, route.access, Some(token), None).await? {
                routes::Admission::Admitted(scope) => Gate::Open(scope),
                routes::Admission::StepUp(_) => Gate::StepUp,
            },
        )
    }
    async fn check_scope(db: &Db, app: &App, access: Access, context: &Scope) -> Result<()> {
        match routes::admit_scope(db, app, access, context, None).await? {
            true => Ok(()),
            false => Err(Error::Forbidden),
        }
    }
    async fn touch(db: &Db, app: &App, token: &str, context: &Scope) -> Result<()> {
        let client = db.get().await?;
        app.security.sessions.touch(&**client, token, context).await
    }
    fn scope(context: &Scope) -> &Scope {
        context
    }
    fn records_opens() -> bool {
        true
    }
    fn supports_body_only(app: &App, path: &str, framed: bool) -> bool {
        framed
            || routes::resolve(app, path).is_ok_and(|(bound, _)| {
                bound.page.0.chrome(bound.route.operation) != PageChrome::StandaloneReview
            })
    }
    async fn chrome(
        db: &mut Db,
        app: &App,
        context: &Scope,
        path: &str,
        framed: bool,
        html: &str,
    ) -> Result<Chrome> {
        let bound = routes::resolve(app, path)?.0;
        let topbar_actions = routes::topbar_actions(&bound, framed);
        let shell = crate::shell::render(
            db,
            app,
            Some(context),
            path,
            if framed {
                PageChrome::Framed
            } else {
                bound.page.0.chrome(bound.route.operation)
            },
            crate::shell::LiveMode::Live { body_digest: None },
            html,
            topbar_actions,
        )
        .await?;
        Ok(Chrome {
            html: shell.html,
            brand: Some(shell.brand),
        })
    }
    async fn prompt(app: &App, context: &Scope, back: &str) -> Option<String> {
        app.step_up.prompt(context, back).await.ok()
    }
}
fn page_target() -> String {
    "page".into()
}
/// A browser page instance asking to resume, and which of its mounts this is:
/// a newer sequence takes over an older socket of the same instance.
#[derive(Deserialize)]
struct Resume {
    id: String,
    seq: u64,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Mount {
        path: String,
        #[serde(default)]
        params: HashMap<String, String>,
        /// Present only for the host-rendered 2FA cover. The socket verifies
        /// that this address still owes step-up before mounting the prompt.
        #[serde(default)]
        step_up_return: Option<String>,
        /// Short digest of the server-rendered HTTP body held by the browser on
        /// initial mount, allowing the server to skip re-rendering the shell.
        #[serde(default)]
        body_digest: Option<String>,
        /// The browser page instance, unchanged across its reconnects, so a
        /// remount can resume the state the last socket left.
        #[serde(default)]
        resume: Option<Resume>,
    },
    Navigate {
        path: String,
        #[serde(default)]
        params: HashMap<String, String>,
        #[serde(default)]
        step_up_complete: bool,
        /// A link, Back or Forward the browser opens in place (ADR 49). A
        /// page that cannot be shown that way is answered with a full load of
        /// its address, where HTTP draws the refusal, the 2FA cover or the
        /// page itself.
        #[serde(default)]
        in_place: bool,
    },
    /// `path` is the browser's pathname after Back or Forward inside a page
    /// marked `data-history="params"`; the host keeps the mounted state when
    /// that path belongs to the same page and remounts otherwise.
    Params {
        params: HashMap<String, String>,
        #[serde(default)]
        path: Option<String>,
    },
    #[serde(rename = "event")]
    Action {
        #[serde(default)]
        retry: bool,
        #[serde(default = "page_target")]
        target: String,
        payload: Value,
    },
    /// The files chosen in one of the target's file inputs (upload
    /// preflight): the target's `Uploads` registers each or refuses it, and
    /// the reply names the id to stream each accepted one under.
    Upload {
        #[serde(default = "page_target")]
        target: String,
        upload: String,
        entries: Vec<ClientEntry>,
        /// A resumable input's files' SHA-256, by entry `ref`.
        #[serde(default)]
        sha256: HashMap<String, String>,
    },
    /// The person removed an entry before acting on it.
    UploadCancel {
        #[serde(default = "page_target")]
        target: String,
        id: u64,
    },
    /// Opens the factor provider's setup/prompt inside `StepUpGate` on this
    /// page without leaving it (`[data-step-up-setup]`).
    StepUpSetup {},
    /// The tab went out of view or came back (`visibilitychange`). A hidden
    /// tab's page is not refreshed on the timer; coming back refreshes it at
    /// once. Transport state only: no page sees it and it is not activity.
    Visibility { hidden: bool },
}
impl Event {
    /// Whether it only opens or moves a page: one page load. An action, and
    /// the redraw that answers it, asks every access question again.
    fn opens_page(&self) -> bool {
        matches!(
            self,
            Self::Mount { .. } | Self::Navigate { .. } | Self::Params { .. }
        )
    }
}

fn decode(text: &str) -> (Option<u64>, Result<Event>) {
    // Separate transport metadata before decoding the strict module intent. Keep
    // valid request IDs even on rejection so the browser can acknowledge errors.
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return (None, Err(Error::Invalid));
    };
    let Some(object) = value.as_object_mut() else {
        return (None, Err(Error::Invalid));
    };
    let request_id = match object.remove("request_id") {
        None | Some(Value::Null) => None,
        Some(value) => match serde_json::from_value::<u64>(value) {
            Ok(id) => Some(id),
            Err(_) => return (None, Err(Error::Invalid)),
        },
    };
    (
        request_id,
        serde_json::from_value(value).map_err(|_| Error::Invalid),
    )
}

/// Who a live socket acts for: the session's account, its operator while
/// impersonating, the company it works in and the CSRF secret the page was
/// rendered with. The secret rotates on every impersonation switch, so a
/// socket left over from before one (another tab of the same session) is
/// stale even when it switched back. The company is bound the same way: a
/// page shows and acts on the company it was opened in, so when the session
/// switches company in another tab (or loses its reach), the next event here
/// is refused before it acts and the page reloads under the new company. No
/// write started on one company can land on another.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    tenant: i64,
    user: i64,
    impersonator: Option<i64>,
    company: Option<i64>,
    csrf: String,
    tenant_switched: bool,
}
impl Identity {
    pub fn of(scope: &Scope) -> Self {
        Self {
            tenant: scope.tenant(),
            user: scope.user(),
            impersonator: scope.impersonator().map(|operator| operator.user()),
            company: scope.current_company().map(|company| company.get()),
            csrf: scope.csrf.clone(),
            tenant_switched: false,
        }
    }
    /// The identity a page was rendered under: the proven session's account,
    /// operator and secret, with the tenant and company the page stamped on
    /// its shell (`data-tenant-id`, `data-company-id`, sent by `live.js` when
    /// it opens the socket) in place of the session's current ones. The stamp
    /// narrows, never widens: every event still acts on the session's own
    /// scope, a company mismatch reloads the page at the first event, and a
    /// tenant mismatch resolves the active page against the new tenant (or
    /// `/dashboard`).
    pub fn rendered(scope: &Scope, tenant: Option<i64>, company: Option<i64>) -> Self {
        let tenant_switched = tenant.is_some_and(|rendered| rendered != scope.tenant());
        Self {
            tenant: tenant.unwrap_or_else(|| scope.tenant()),
            company,
            tenant_switched,
            ..Self::of(scope)
        }
    }
}

struct Wake {
    generation: u64,
    target: String,
    change: Option<Change>,
    /// A newer socket of this page instance asks this one to hand over.
    takeover: bool,
}
impl Wake {
    fn takeover() -> Self {
        Self {
            generation: u64::MAX,
            target: String::new(),
            change: None,
            takeover: true,
        }
    }
}
/// Whom a socket's subscriptions are for. A change for another tenant, or for
/// another person of this one, is dropped where it is heard, before it becomes
/// a [`Wake`]: a wake costs a session guard and a capability check, and one
/// tenant's notifications must not spend them on every other open tab.
#[derive(Clone, Copy)]
struct Audience {
    tenant: i64,
    user: i64,
}
impl Audience {
    fn of(scope: &Scope) -> Self {
        Self {
            tenant: scope.tenant(),
            user: scope.user(),
        }
    }
    fn hears(self, change: &Change) -> bool {
        change.tenant == self.tenant && change.user.is_none_or(|user| user == self.user)
    }
}
/// The next wake to act on, with every wake already waiting merged into one
/// per mounted target (and generation), so a burst refreshes a panel once and
/// the subscriptions behind it are not held up by a full queue. `None` when
/// the socket's senders are gone. Cancel-safe: nothing is taken from `wakes`
/// that is not kept in `waiting`.
async fn next_wake(waiting: &mut VecDeque<Wake>, wakes: &mut mpsc::Receiver<Wake>) -> Option<Wake> {
    if waiting.is_empty() {
        waiting.push_back(wakes.recv().await?);
    }
    while let Ok(wake) = wakes.try_recv() {
        let same = waiting
            .iter_mut()
            .find(|held| held.generation == wake.generation && held.target == wake.target);
        match same {
            // Missed events (`None`) concern anyone, so they win the merge.
            Some(held) if wake.change.is_none() => held.change = None,
            Some(_) => {}
            None => waiting.push_back(wake),
        }
    }
    waiting.pop_front()
}
/// The page-write permit of one live event (ADR 01, `base/agent_api`
/// `page`): while the owner handles it, a business write its page writes
/// declaration does not cover is refused. Refresh and params write nothing.
fn page_event(
    app: &App,
    service: &'static str,
    input: &LiveInput<'_>,
) -> Result<Option<page_write::Event>> {
    let LiveInput::Event(value) = input else {
        return Ok(None);
    };
    let name = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let pages: Arc<PageContracts> = app.services.get(bilibi_base::agent_api::page::SERVICE)?;
    Ok(Some(page_write::Event {
        service,
        permit: pages.permit(service, &name),
        name,
    }))
}
/// A plain function, not an `async fn`, so `update` is held once (#965).
fn permitted<F: std::future::Future>(
    event: Option<page_write::Event>,
    update: F,
) -> impl std::future::Future<Output = F::Output> {
    match event {
        Some(event) => Either::Left(page_write::during(event, update)),
        None => Either::Right(update),
    }
}

/// What a target's owner answered, and whether an event it handled may have
/// written (`page_write::watched`). A refresh or params change is no event.
struct Updated {
    body: LiveBody,
    wrote: bool,
}

async fn update_state<S: Side>(
    db: &mut Db,
    app: &App,
    state: &mut Mounted<S::Context>,
    scope: &S::Context,
    token: &str,
    input: LiveInput<'_>,
) -> Result<Updated> {
    // A refresh or params change is not an action.
    let LiveInput::Event(payload) = input else {
        let body = dispatch::<S>(db, app, state, scope, token, input).await?;
        return Ok(Updated { body, wrote: false });
    };
    // The refusal recorded below is evidence, not the event's own write.
    let ((answer, refusal), wrote) = page_write::watched(Box::pin(page::watching(
        event_state::<S>(db, app, state, scope, token, payload),
    )))
    .await;
    let event = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    page::record(db, S::scope(scope), state.service, event, &answer, refusal).await;
    answer.map(|body| Updated { body, wrote })
}

/// One event the person sent, with an inline field's save retried while
/// only the record's version moved.
async fn event_state<S: Side>(
    db: &mut Db,
    app: &App,
    state: &mut Mounted<S::Context>,
    scope: &S::Context,
    token: &str,
    payload: &Value,
) -> Result<LiveBody> {
    if payload.get("fact").is_none() {
        return dispatch::<S>(db, app, state, scope, token, LiveInput::Event(payload)).await;
    }
    let get = |key| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(Error::Invalid)
    };
    let fact = InlineRead {
        fact: get("fact")?,
        id: get("id")?,
        field: get("field")?,
        event: get("type")?,
        original: get("original")?,
        ..InlineRead::default()
    };
    let mut payload = payload.clone();
    for attempt in 0..=3 {
        let (body, read) = fact
            .clone()
            .during(dispatch::<S>(
                db,
                app,
                state,
                scope,
                token,
                LiveInput::Refresh,
            ))
            .await;
        let body = body?;
        if read.conflict {
            page::note_conflict();
        }
        if read.conflict || body.redirect.is_some() {
            return Ok(body);
        }
        if attempt == 3 {
            break;
        }
        let version = read.version.ok_or_else(|| {
            Error::refused("This field is no longer available. The change was not saved.")
        })?;
        payload["version"] = Value::String(version);
        page::retrying();
        let (result, write) = InlineRead {
            writing: true,
            ..fact.clone()
        }
        .during(dispatch::<S>(
            db,
            app,
            state,
            scope,
            token,
            LiveInput::Event(&payload),
        ))
        .await;
        match result {
            Err(error) if error.is_conflict() => {}
            Ok(body) if write.stale && body.redirect.is_none() => {}
            result => return result,
        }
    }
    Err(Error::refused(
        "The record kept changing. Try saving this field again.",
    ))
}

async fn dispatch<S: Side>(
    db: &mut Db,
    app: &App,
    state: &mut Mounted<S::Context>,
    scope: &S::Context,
    token: &str,
    input: LiveInput<'_>,
) -> Result<LiveBody> {
    let event = page_event(app, state.service, &input)?;
    permitted(
        event,
        crate::render_fields(db, Some(S::scope(scope)), async |db| {
            state
                .state
                .update(LiveRequest {
                    db,
                    scope,
                    credential: token,
                    input,
                })
                .await
        }),
    )
    .await
}

struct Mounted<C: 'static> {
    state: State<C>,
    access: Access,
    /// The page or panel service, whose page writes declaration permits
    /// this state's event writes.
    service: &'static str,
    jobs: JoinSet<()>,
    generation: u64,
}
impl<C: 'static> Mounted<C> {
    fn new(
        mut state: State<C>,
        access: Access,
        service: &'static str,
        generation: u64,
        target: &str,
        sender: &mpsc::Sender<Wake>,
        audience: Audience,
    ) -> Self {
        let mut jobs = JoinSet::new();
        for mut subscription in state.subscriptions() {
            let sender = sender.clone();
            let target = target.to_owned();
            jobs.spawn(async move {
                loop {
                    let change = match subscription.receiver.recv().await {
                        Ok(change) if !audience.hears(&change) => continue,
                        Ok(change) => Some(change),
                        // Missed events may have been this socket's.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    if sender
                        .send(Wake {
                            generation,
                            target: target.clone(),
                            change,
                            takeover: false,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        Self {
            state,
            access,
            service,
            jobs,
            generation,
        }
    }
}
/// One mounted target without its socket: what a reconnect resumes.
struct SavedMounted<C: 'static> {
    state: State<C>,
    access: Access,
    service: &'static str,
    generation: u64,
}
impl<C: 'static> Mounted<C> {
    /// Stops this target's subscriptions and hands its state over.
    fn save(mut self) -> SavedMounted<C> {
        self.jobs.abort_all();
        SavedMounted {
            state: self.state,
            access: self.access,
            service: self.service,
            generation: self.generation,
        }
    }
    /// Subscribes a saved state again on the socket now serving it.
    fn resume(
        saved: SavedMounted<C>,
        target: &str,
        sender: &mpsc::Sender<Wake>,
        audience: Audience,
    ) -> Self {
        Mounted::new(
            saved.state,
            saved.access,
            saved.service,
            saved.generation,
            target,
            sender,
            audience,
        )
    }
}
/// The page a dropped socket left behind, keyed to the browser instance and
/// the exact address, identity and framing that mounted it.
struct Saved<C: 'static> {
    session: String,
    id: String,
    path: String,
    route: String,
    page_route: Option<&'static Route>,
    query: HashMap<String, String>,
    canonical: String,
    address: Option<HashMap<String, String>>,
    generation: u64,
    uploads: u64,
    staged: HashMap<u64, StagedUpload>,
    page: Option<SavedMounted<C>>,
    panels: Vec<(PanelSpec, SavedMounted<C>)>,
}
struct Panel<C: 'static> {
    spec: PanelSpec,
    mounted: Mounted<C>,
}
struct StepUpView {
    prompt: String,
    return_to: String,
    path: String,
    title: String,
}
struct Session<S: Side> {
    receipts: Receipts,
    /// The stored session id (the cookie's digest), naming this session's
    /// kept page state without holding its token.
    session_key: String,
    /// The browser page instance's name, kept across its reconnects so the
    /// state it last mounted can be resumed; set by a mount intent.
    resume_id: Option<String>,
    /// Which mount of that instance this socket serves.
    resume_seq: u64,
    identity: Identity,
    /// Set when the session no longer holds `identity`: the socket then
    /// reloads its page under the session's current identity instead of
    /// acting, and closes.
    stale: bool,
    framed: bool,
    path: String,
    /// Route template of the mounted page, the stable identity Perf records.
    route: String,
    /// The discovered route the page mounted under, which decides whether a
    /// path the page or the browser names is still this page.
    page_route: Option<&'static bilibi_module_registry::contributions::Route>,
    page: Option<Mounted<S::Context>>,
    /// The factor prompt is mounted as the live owner while the requested
    /// page remains only shell chrome and placeholders.
    step_up: Option<StepUpView>,
    panels: HashMap<String, Panel<S::Context>>,
    /// `EmbedContext::Shell` panels (the bell), keyed by their element id.
    /// They outlive navigation and are never mounted in a framed page.
    shell: HashMap<String, Panel<S::Context>>,
    generation: u64,
    sender: mpsc::Sender<Wake>,
    /// The address the page last answered with: path and canonical query.
    canonical: String,
    /// Page-owned keys and the disjoint namespaces owned by live page panels.
    query: HashMap<String, String>,
    /// The browser's own query on a mount or a Back step, which the next
    /// page reply keeps in place of the canonical one when that only adds
    /// values the address left out (the URL is patched only on change).
    address: Option<HashMap<String, String>>,
    /// The last upload entry id handed out; ids are unique per socket, so a
    /// frame can never reach another state's entry.
    uploads: u64,
    /// The open staging files of resumable entries, by entry id. A file goes
    /// when its entry does (consumed, removed, replaced or its state
    /// dropped), and stays when the socket does, so a reconnect resumes it.
    staged: HashMap<u64, StagedUpload>,
    /// The server's count of upload bytes held in memory and the operator's
    /// limit on it, as read when the socket opened.
    upload_budget: (bilibi_ui::UploadBudget, u64),
    /// Set while the timer or a wake renders: nobody is waiting for the
    /// reply, so a render equal to what the browser holds is not sent.
    background: bool,
    /// A digest of what the browser last received for the page body (`page`)
    /// and for each panel, by target. A sent page forgets the panels', since
    /// the shell around it carries the shell panels' markup again.
    sent: HashMap<String, u64>,
    /// The page panels whose [`anchored`] target the browser's page body
    /// holds: a body patch keeps what they show, so an event that wrote
    /// nothing need not refresh them.
    anchored: HashSet<String>,
    /// Set while the page on its way to the browser has yet to get its panels
    /// ([`Self::owed_panels`]).
    owed: Option<Owed>,
}
impl<S: Side> Session<S> {
    /// Hands this socket's page state to the resume cache, if it is one a
    /// reconnect should pick up: a mounted page of a named browser instance,
    /// not a step-up prompt or an ended session.
    fn keep(self, resumes: &Resumes) {
        let Some(id) = self.resume_id.clone() else {
            return;
        };
        if self.page.is_none() || self.step_up.is_some() {
            return;
        }
        let session = self.session_key.clone();
        let path = self.path.clone();
        let query = self.query.clone();
        // What the browser holds: its own query until the page answers, the
        // page's canonical one after.
        let browser = self.address.clone().unwrap_or_else(|| query.clone());
        let identity = self.identity.clone();
        let framed = self.framed;
        let saved = Saved {
            session,
            id: id.clone(),
            path: path.clone(),
            route: self.route,
            page_route: self.page_route,
            query: query.clone(),
            canonical: self.canonical,
            address: Some(browser.clone()),
            generation: self.generation,
            uploads: self.uploads,
            staged: self.staged,
            page: self.page.map(Mounted::save),
            panels: self
                .panels
                .into_values()
                .map(|panel| (panel.spec, panel.mounted.save()))
                .collect(),
        };
        let (session, saved_id) = (saved.session.clone(), saved.id.clone());
        resumes.put(
            ResumeKey {
                session: &session,
                id: &saved_id,
                seq: self.resume_seq,
                path: &path,
                query: &browser,
                identity: &identity,
                framed,
            },
            Box::new(saved),
            self.receipts,
        );
    }
    /// Replaces this fresh socket's page with the state a previous one kept.
    fn resume(
        &mut self,
        saved: Saved<S::Context>,
        sender: &mpsc::Sender<Wake>,
        scope: &S::Context,
    ) {
        let audience = Audience::of(S::scope(scope));
        self.page = saved
            .page
            .map(|page| Mounted::resume(page, "page", sender, audience));
        self.panels = saved
            .panels
            .into_iter()
            .map(|(spec, panel)| {
                let mounted = Mounted::resume(panel, &spec.id, sender, audience);
                (spec.id.clone(), Panel { spec, mounted })
            })
            .collect();
        self.path = saved.path;
        self.route = saved.route;
        self.page_route = saved.page_route;
        self.query = saved.query;
        self.canonical = saved.canonical;
        self.address = saved.address;
        self.generation = saved.generation;
        self.uploads = saved.uploads;
        self.staged = saved.staged;
        self.resume_id = Some(saved.id);
        self.step_up = None;
        self.sent.clear();
        self.anchored.clear();
        self.background = false;
    }
}
/// Whether `html` holds the shared target of panel `id` (`live_panel_anchor`
/// in `base/ui`), whose content the browser keeps through a page patch. A
/// target a page wrote by hand is emptied by one, so it never counts.
fn anchored(html: &str, id: &str) -> bool {
    html.contains(&format!("data-live-panel-slot><div id=\"{id}\"></div>"))
}
/// A digest of rendered parts, to tell an unchanged render from a new one.
fn digest(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}
/// What a page body shows and the address state it answers with.
fn body_digest(body: &LiveBody) -> u64 {
    let mut query: Vec<(&str, &str)> = body
        .query
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    query.sort_unstable();
    let rows = body.rows.to_string();
    let mut parts = vec![body.html.as_str(), rows.as_str()];
    for (key, value) in query {
        parts.push(key);
        parts.push(value);
    }
    digest(&parts)
}
enum PageReply {
    Full,
    /// The page a loaded document already shows, by the digest of its body.
    InitialMount(String),
    BodyOnly,
    /// A page opened in place: shown at once, its panels after it.
    InPlace,
}
/// What a page sent ahead of its panels still owes: the page's own query, to
/// settle the address once the panels have named theirs, and its row count.
struct Owed {
    specs: Vec<PanelSpec>,
    query: HashMap<String, String>,
    rows: usize,
}

impl<S: Side> Session<S> {
    /// Whether the browser needs `message`. A panel fragment nobody asked for
    /// that equals what its target already shows is dropped; an unchanged
    /// page body never becomes a message (`update`).
    fn changed(&mut self, message: &Value) -> bool {
        let target = message["target"].as_str().unwrap_or_default();
        match message["type"].as_str() {
            Some("fragment") => {
                let rows = message["rows"].to_string();
                let digest = digest(&[message["html"].as_str().unwrap_or_default(), rows.as_str()]);
                let quiet = self.background
                    && message["redirect"].is_null()
                    && message.get("url").is_none_or(Value::is_null)
                    && message["notice"].is_null()
                    && message["events"].as_array().is_none_or(Vec::is_empty);
                if quiet && self.sent.get(target) == Some(&digest) {
                    return false;
                }
                self.sent.insert(target.to_owned(), digest);
            }
            // A failed render may not match the last digest.
            Some("error") => {
                self.sent.remove(target);
            }
            _ => {}
        }
        true
    }
    async fn scope(&mut self, db: &Db, app: &App, token: &str) -> Result<S::Context> {
        let route = self.page_route.ok_or(Error::Invalid)?;
        let path = self.path.clone();
        let address = self.step_up.as_ref().map_or_else(
            || params::address(&self.path, &self.query),
            |gate| gate.return_to.clone(),
        );
        let scope = self.admit(db, app, route, token, &path, address).await?;
        self.bound(scope)
    }
    /// A page route's access for this socket. A step-up the session owes
    /// (never confirmed, or the window ran out while the page was open) sends
    /// the browser through `path` over HTTP, whose guard shows the prompt and
    /// comes back; nothing acts on the request.
    async fn admit(
        &mut self,
        db: &Db,
        app: &App,
        route: &Route,
        token: &str,
        path: &str,
        address: String,
    ) -> Result<S::Context> {
        let admission = S::admit(db, app, route, token, path, &address).await;
        match admission {
            Err(Error::Unauthorized) => {
                // Unlike a page-owned refusal, an ended session must leave the
                // live error view. Reload through HTTP, whose route guard sends
                // the browser to sign-in and preserves the expiry feedback.
                self.path = address;
                self.canonical.clear();
                self.query.clear();
                self.stale = true;
                Err(Error::Unauthorized)
            }
            Err(error) => Err(error),
            Ok(Gate::Open(scope)) => scope.ok_or(Error::Forbidden),
            Ok(Gate::Reload(destination)) => {
                self.path = destination;
                self.canonical.clear();
                self.query.clear();
                self.stale = true;
                Err(Error::Unauthorized)
            }
            Ok(Gate::StepUp) => {
                self.path = address;
                self.canonical.clear();
                self.query.clear();
                self.stale = true;
                Err(Error::Unauthorized)
            }
        }
    }
    fn step_up_back(&self) -> String {
        if let Some(gate) = &self.step_up {
            return gate.return_to.clone();
        }
        if bilibi_user::safe_return(&self.path).is_none() {
            return self
                .query
                .get("return")
                .and_then(|back| bilibi_user::safe_return(back))
                .unwrap_or_default();
        }
        if self.canonical.is_empty() {
            bilibi_ui::params::address(&self.path, &self.query)
        } else {
            self.canonical.clone()
        }
    }
    /// Where this page's browser confirms a step-up and comes back.
    async fn prompt(&mut self, db: &Db, app: &App, token: &str) -> Option<(String, String)> {
        let scope = self.scope(db, app, token).await.ok()?;
        let back = self.step_up_back();
        let destination = S::prompt(app, &scope, &back).await?;
        Some((destination, back))
    }
    /// An embed's access for an already-proven scope: a step-up still owed is
    /// a refusal, since a panel has no prompt to send anyone to.
    async fn check(db: &Db, app: &App, access: Access, scope: &S::Context) -> Result<()> {
        S::check_scope(db, app, access, scope).await
    }
    /// The address a reload returns the browser to, keeping query parameters
    /// such as the active tab unless an admission gate replaced `path`.
    fn reload_address(&self) -> String {
        if !self.canonical.is_empty() {
            self.canonical.clone()
        } else if self.query.is_empty() {
            self.path.clone()
        } else {
            bilibi_ui::params::address(&self.path, &self.query)
        }
    }
    /// Refuses a scope the socket was not opened for; nothing acts on it.
    fn bound(&mut self, scope: S::Context) -> Result<S::Context> {
        if Identity::of(S::scope(&scope)) != self.identity {
            self.stale = true;
            return Err(Error::Unauthorized);
        }
        Ok(scope)
    }
    async fn mount(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        path: String,
        query: HashMap<String, String>,
        step_up_return: Option<String>,
        reply: PageReply,
        resume: Option<Resume>,
    ) -> Result<(Vec<Value>, S::Context)> {
        let bound = S::resolve(app, &path)?;
        let params = &bound.params;
        if self.framed && !bound.route.framed {
            return Err(Error::Forbidden);
        }
        let address = params::address(&path, &query);
        let scope = self
            .admit(db, app, bound.route, token, &path, address.clone())
            .await?;
        let scope = match self.bound(scope) {
            Ok(scope) => scope,
            // The session switched company elsewhere: the reload goes to the
            // page asked for, not back to the one on screen.
            Err(error) => {
                self.path = address;
                self.canonical.clear();
                self.query.clear();
                return Err(error);
            }
        };
        let step_up = if let Some(return_to) = step_up_return {
            let (return_path, _) = routes::local_address(&return_to)?;
            let return_path = return_path.to_owned();
            let requested = S::resolve(app, &return_path)?;
            let expected = S::prompt(app, &scope, &return_to)
                .await
                .ok_or(Error::Forbidden)?;
            let (expected_path, expected_query) = routes::local_address(&expected)?;
            let prompt = if expected_path == path && expected_query == query {
                expected
            } else {
                let methods = app.step_up.methods(S::scope(&scope), &return_to).await?;
                methods
                    .into_iter()
                    .map(|method| {
                        if method.enrolled {
                            method.prompt
                        } else {
                            method.setup
                        }
                    })
                    .find(|destination| {
                        routes::local_address(destination)
                            .is_ok_and(|(candidate, values)| candidate == path && values == query)
                    })
                    .ok_or(Error::Forbidden)?
            };
            Some(StepUpView {
                prompt,
                return_to,
                path: return_path,
                title: requested
                    .page
                    .0
                    .step_up_title(requested.route.operation, &requested.params)
                    .unwrap_or_else(|| "Protected page".to_owned()),
            })
        } else {
            None
        };
        if let Some(resume) = &resume {
            self.resume_id = Some(resume.id.clone());
            self.resume_seq = resume.seq;
        }
        // A reconnect to the same page, address, identity and framing picks up
        // the state its last socket kept, instead of mounting the page anew.
        // Taking the instance over first makes a socket that has not noticed
        // its drop yet hand its state over, rather than save it late.
        if step_up.is_none() {
            if let Some(resume) = &resume {
                app.live
                    .resumes
                    .claim(&self.session_key, &resume.id, resume.seq, &self.sender)
                    .await;
                if let Some(state) = app.live.resumes.take(
                    ResumeKey {
                        session: &self.session_key,
                        id: &resume.id,
                        seq: resume.seq,
                        path: &path,
                        query: &query,
                        identity: &self.identity,
                        framed: self.framed,
                    },
                    &mut self.receipts,
                ) {
                    if let Ok(saved) = state.downcast::<Saved<S::Context>>() {
                        let sender = self.sender.clone();
                        self.resume(*saved, &sender, &scope);
                        self.path = path;
                        if S::records_opens() {
                            crate::recents::remember(app, db, S::scope(&scope), &self.path).await;
                            if !self.framed {
                                crate::recents::note_page_address(
                                    S::scope(&scope),
                                    &self.path,
                                    &self.query,
                                );
                            }
                        }
                        self.route = bound.route.path.to_owned();
                        self.page_route = Some(bound.route);
                        self.sync_shell(db, app, &scope).await?;
                        return self
                            .update_with_scope(
                                db,
                                app,
                                token,
                                &scope,
                                "page",
                                LiveInput::Refresh,
                                PageReply::Full,
                            )
                            .await
                            .map(|messages| (messages, scope));
                    }
                }
            }
        }
        let messages = crate::render_fields(db, Some(S::scope(&scope)), async |db| {
            let state = bound
                .page
                .0
                .mount(PageRequest {
                    db,
                    operation: bound.route.operation,
                    scope: Some(&scope),
                    path: params,
                    query: &query,
                    body: &[],
                    framed: self.framed,
                })
                .await?
                .ok_or(Error::Invalid)?;
            // Old state/subscribers cannot survive a route change or receive queued wakes.
            self.panels.clear();
            self.generation += 1;
            self.page = Some(Mounted::new(
                state,
                bound.route.access,
                bound.route.service,
                self.generation,
                "page",
                &self.sender,
                Audience::of(S::scope(&scope)),
            ));
            self.step_up = step_up;
            self.path = path;
            self.query = query.clone();
            self.address = Some(query);
            if S::records_opens() {
                crate::recents::remember(app, db, S::scope(&scope), &self.path).await;
                if !self.framed {
                    crate::recents::note_page_address(S::scope(&scope), &self.path, &self.query);
                }
            }
            self.route = bound.route.path.to_owned();
            self.page_route = Some(bound.route);
            self.sync_shell(db, app, &scope).await?;
            let reply = if self.step_up.is_none() {
                reply
            } else {
                PageReply::Full
            };
            self.update_with_scope(db, app, token, &scope, "page", LiveInput::Refresh, reply)
                .await
        })
        .await?;
        Ok((messages, scope))
    }
    /// Moves the mounted page to `path` without remounting, when that path is
    /// served by the same service and operation (a shared layout's address under
    /// the workspace), guarding the new route's access first. Returns the
    /// route's path parameters and proven scope, or `None` when the path is
    /// another page's.
    async fn relocate(
        &mut self,
        db: &Db,
        app: &App,
        token: &str,
        path: &str,
    ) -> Result<Option<(HashMap<String, String>, S::Context)>> {
        let bound = S::resolve(app, path)?;
        let current = self.page_route.ok_or(Error::Invalid)?;
        if bound.route.service != current.service
            || bound.route.operation != current.operation
            || (self.framed && !bound.route.framed)
        {
            return Ok(None);
        }
        let scope = self
            .admit(
                db,
                app,
                bound.route,
                token,
                path,
                params::address(path, &self.query),
            )
            .await?;
        let scope = self.bound(scope)?;
        self.path = path.to_owned();
        if S::records_opens() {
            crate::recents::remember(app, db, S::scope(&scope), path).await;
            if !self.framed {
                crate::recents::note_page_address(S::scope(&scope), path, &self.query);
            }
        }
        self.route = bound.route.path.to_owned();
        self.page_route = Some(bound.route);
        Ok(Some((bound.params, scope)))
    }
    /// Mounts each shell embed the actor may see, once per socket, and drops
    /// one whose access is gone. A refused embed renders nothing in the shell.
    async fn sync_shell(&mut self, db: &mut Db, app: &App, scope: &S::Context) -> Result<()> {
        let visible_path = self
            .step_up
            .as_ref()
            .map_or(self.path.as_str(), |gate| gate.path.as_str());
        let standalone = S::SHELL
            && S::resolve(app, visible_path).is_ok_and(|bound| {
                bound.page.0.chrome(bound.route.operation)
                    == bilibi_ui::page::PageChrome::StandaloneReview
            });
        if self.framed || !S::SHELL || standalone {
            self.shell.clear();
            return Ok(());
        }
        for slot in crate::shell::embeds(app)? {
            let mounted = self.shell.contains_key(&slot.id);
            let state = crate::shell::read_shell_embed(&slot.id, async {
                Self::check(db, app, slot.embed.access, scope).await?;
                if mounted {
                    return Ok(None);
                }
                let service: Arc<Service<S::Context>> = app.services.get(slot.embed.service)?;
                let empty = HashMap::new();
                let state = crate::render_fields(db, Some(S::scope(scope)), async |db| {
                    service
                        .0
                        .mount(PageRequest {
                            db,
                            operation: slot.embed.operation,
                            scope: Some(scope),
                            path: &empty,
                            query: &empty,
                            body: &[],
                            framed: false,
                        })
                        .await
                })
                .await?
                .ok_or(Error::Invalid)?;
                Ok(Some(state))
            })
            .await;
            let state = match state {
                Ok(Some(state)) => state,
                Ok(None) => continue,
                Err(Error::Unauthorized) => return Err(Error::Unauthorized),
                Err(Error::Forbidden) => {
                    self.shell.remove(&slot.id);
                    continue;
                }
                Err(_) if slot.id == crate::shell::DIAGNOSTICS_TARGET => continue,
                Err(error) => return Err(error),
            };
            self.generation += 1;
            let mounted = Mounted::new(
                state,
                slot.embed.access,
                slot.embed.service,
                self.generation,
                &slot.id,
                &self.sender,
                Audience::of(S::scope(scope)),
            );
            let spec = PanelSpec {
                id: slot.id.clone(),
                embed: slot.embed_id.to_owned(),
                path: HashMap::new(),
                query: HashMap::new(),
            };
            self.shell.insert(slot.id, Panel { spec, mounted });
        }
        Ok(())
    }
    async fn refresh_target(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        target: &str,
    ) -> Result<Vec<Value>> {
        let scope = self.scope(db, app, token).await?;
        self.refresh_target_with_scope(db, app, token, &scope, target)
            .await
    }
    async fn refresh_target_with_scope(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        scope: &S::Context,
        target: &str,
    ) -> Result<Vec<Value>> {
        let mut redraw = async |db: &mut Db| {
            self.update_with_scope(
                db,
                app,
                token,
                scope,
                target,
                LiveInput::Refresh,
                PageReply::Full,
            )
            .await
        };
        // Share labels across the page, its panels and the shell for this read
        // only. An isolated panel loads its own labels after its access check.
        if target == "page" {
            crate::render_fields(db, Some(S::scope(scope)), redraw).await
        } else {
            redraw(db).await
        }
    }
    async fn update_with_scope(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        scope: &S::Context,
        target: &str,
        input: LiveInput<'_>,
        reply: PageReply,
    ) -> Result<Vec<Value>> {
        if target == "page" {
            let opened = matches!(input, LiveInput::Event(_));
            let page = self.page.as_mut().ok_or(Error::Invalid)?;
            let Updated { mut body, wrote } =
                update_state::<S>(db, app, page, scope, token, input).await?;
            if opened && S::records_opens() {
                crate::recents::remember(app, db, S::scope(scope), &self.path).await;
            }
            hold_flash(app, token, &mut body);
            let moved = body.path.as_deref().is_some_and(|path| path != self.path);
            // A page may move only among its own routes; any other path is a
            // module bug, not a navigation.
            if let Some(path) = body.path.as_deref().filter(|path| *path != self.path) {
                if self.relocate(db, app, token, path).await?.is_none() {
                    return Err(Error::Invalid);
                }
            }
            let mut specs = self.page.as_ref().ok_or(Error::Invalid)?.state.panels();
            if S::records_opens() && body.redirect.is_none() {
                record_panels::complete(app, &self.path, &mut body, &mut specs)?;
            }
            // A person's event that wrote nothing cannot have changed the
            // shell or a panel beside the page: it is answered with the page
            // body, and they follow their own wakes and the timer.
            let quiet = opened && !wrote && !moved && body.redirect.is_none();
            let reply = if quiet { PageReply::BodyOnly } else { reply };
            let untouched = if quiet && self.address.is_none() {
                self.anchored
                    .iter()
                    .filter(|id| anchored(&body.html, id))
                    .cloned()
                    .collect()
            } else {
                HashSet::new()
            };
            if matches!(reply, PageReply::InPlace) && body.redirect.is_none() && !specs.is_empty() {
                return Ok(vec![self.page_ahead(db, app, scope, body, specs).await?]);
            }
            // Canonicalize child namespaces before the combined URL, but send
            // the parent first so its anchors exist when fragments arrive.
            let fragments = self
                .sync_panels(db, app, token, scope, &untouched, specs)
                .await?;
            self.anchored = self
                .panels
                .keys()
                .filter(|id| anchored(&body.html, id))
                .cloned()
                .collect();
            // A timer or wake render whose body is what the browser already
            // holds sends no page and does not render the shell around it:
            // the shell is drawn on a mount, a navigation and a person's own
            // event that may have written, and a shell panel follows its own
            // wakes.
            let digest = body_digest(&body);
            let unchanged = self.background
                && !moved
                && body.redirect.is_none()
                && !has_notice(&body.notice)
                && body.events.is_empty()
                && self.sent.get("page") == Some(&digest);
            let mut messages = Vec::new();
            if !unchanged {
                let can_skip_chrome = self.step_up.is_none() && !moved && body.redirect.is_none();
                match reply {
                    PageReply::InitialMount(ref client_digest)
                        if can_skip_chrome
                            && !has_notice(&body.notice)
                            && body.events.is_empty()
                            && client_digest == &bilibi_ui::body_digest(&body.html) =>
                    {
                        let (url, panel_params) = self.finalize_page_url(scope, &mut body)?;
                        messages.push(unchanged_page(url, panel_params, body.rows));
                        self.sent.insert("page".into(), digest);
                    }
                    PageReply::BodyOnly
                        if can_skip_chrome
                            && S::supports_body_only(app, &self.path, self.framed) =>
                    {
                        let (url, panel_params) = self.finalize_page_url(scope, &mut body)?;
                        messages.push(json!({
                            "type": "page",
                            "target": "app-content",
                            "body_only": true,
                            "html": body.html,
                            "url": url,
                            "panel_params": panel_params,
                            "notice": notice_value(&body.notice),
                            "rows": body.rows,
                            "redirect": Value::Null,
                            "events": events(&body.events)
                        }));
                        self.sent.insert("page".into(), digest);
                    }
                    _ => {
                        messages.push(self.page_message(db, app, scope, body).await?);
                        self.sent.clear();
                        self.sent.insert("page".into(), digest);
                    }
                }
            }
            messages.extend(fragments);
            return Ok(messages);
        }
        let panel = match self.shell.get_mut(target) {
            Some(panel) => panel,
            None => self.panels.get_mut(target).ok_or(Error::Invalid)?,
        };
        let access = panel.mounted.access;
        Self::check(db, app, access, scope).await?;
        let panel = match self.shell.get_mut(target) {
            Some(panel) => panel,
            None => self.panels.get_mut(target).ok_or(Error::Invalid)?,
        };
        let Updated { mut body, .. } =
            update_state::<S>(db, app, &mut panel.mounted, scope, token, input).await?;
        hold_flash(app, token, &mut body);
        let owns_query = self.merge_panel_query(target, &body.query)?;
        let mut message = fragment(target, body);
        if owns_query {
            message["url"] = json!(self.url());
        }
        Ok(vec![message])
    }
    /// The page a link opens, before its panels are drawn: they can take
    /// longer than the page itself, and a loaded document does not wait for
    /// them either. The socket loop sends them next ([`Self::owed_panels`]).
    async fn page_ahead(
        &mut self,
        db: &mut Db,
        app: &App,
        scope: &S::Context,
        mut body: LiveBody,
        specs: Vec<PanelSpec>,
    ) -> Result<Value> {
        let digest = body_digest(&body);
        let anchors: HashSet<String> = specs
            .iter()
            .filter(|spec| anchored(&body.html, &spec.id))
            .map(|spec| spec.id.clone())
            .collect();
        let owed = Owed {
            specs,
            query: body.query.clone(),
            rows: body.rows,
        };
        // Which values of the address belong to a panel is known once the
        // panels are mounted. Until then the address keeps all it asked for.
        let (query, address) = (self.query.clone(), self.address.clone());
        for (key, value) in &query {
            body.query
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        let message = self.page_message(db, app, scope, body).await?;
        self.query = query;
        self.address = address;
        self.sent.clear();
        self.sent.insert("page".into(), digest);
        self.anchored = anchors;
        self.owed = Some(owed);
        Ok(message)
    }
    /// The panels of the page last sent ahead of them, and then the address
    /// the page and its panels settle on together.
    async fn owed_panels(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        owed: Owed,
    ) -> Result<Vec<Value>> {
        let scope = self.scope(db, app, token).await?;
        crate::render_fields(db, Some(S::scope(&scope)), async |db| {
            let mut messages = self
                .sync_panels(db, app, token, &scope, &HashSet::new(), owed.specs)
                .await?;
            self.anchored.retain(|id| self.panels.contains_key(id));
            let mut body = LiveBody {
                query: owed.query,
                ..LiveBody::default()
            };
            let (url, panel_params) = self.finalize_page_url(&scope, &mut body)?;
            messages.push(unchanged_page(url, panel_params, owed.rows));
            Ok(messages)
        })
        .await
    }
    async fn refresh_shell_panel(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        scope: &S::Context,
        id: &str,
    ) -> Result<Vec<Value>> {
        let read = self.update_with_scope(
            db,
            app,
            token,
            scope,
            id,
            LiveInput::Refresh,
            PageReply::Full,
        );
        match crate::shell::read_shell_embed(id, read).await {
            Ok(fragments) => Ok(fragments),
            Err(Error::Unauthorized) => Err(Error::Unauthorized),
            Err(error) if id == crate::shell::DIAGNOSTICS_TARGET => {
                if matches!(error, Error::Forbidden) {
                    self.shell.remove(id);
                }
                Ok(vec![fragment(
                    id,
                    LiveBody {
                        html: crate::shell::empty_diagnostics().to_string(),
                        ..LiveBody::default()
                    },
                )])
            }
            // An embed the account lost stops refreshing; the next drawn
            // shell leaves it out.
            Err(Error::Forbidden) => {
                self.shell.remove(id);
                Ok(Vec::new())
            }
            Err(error) => {
                if crate::server_fault(&error) {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: live shell panel {id} failed to refresh: {error:?}"
                    );
                }
                Ok(Vec::new())
            }
        }
    }
    /// The timer's render: the page and its panels, then each shell panel by
    /// itself when no page went out (a sent page carries the shell, drawn
    /// again). So a notification another process wrote still reaches the bell
    /// without the whole shell being rendered for every open tab.
    async fn refresh(&mut self, db: &mut Db, app: &App, token: &str) -> Result<Vec<Value>> {
        let scope = self.scope(db, app, token).await?;
        crate::render_fields(db, Some(S::scope(&scope)), async |db| {
            let mut messages = self
                .update_with_scope(
                    db,
                    app,
                    token,
                    &scope,
                    "page",
                    LiveInput::Refresh,
                    PageReply::Full,
                )
                .await?;
            if messages.iter().any(|message| message["type"] == "page") {
                return Ok(messages);
            }
            let ids: Vec<String> = self.shell.keys().cloned().collect();
            for id in ids {
                messages.extend(
                    self.refresh_shell_panel(db, app, token, &scope, &id)
                        .await?,
                );
            }
            Ok(messages)
        })
        .await
    }
    fn finalize_page_url(
        &mut self,
        scope: &S::Context,
        body: &mut LiveBody,
    ) -> Result<(Option<String>, bool)> {
        let prefixes: Vec<_> = self
            .panels
            .values()
            .map(|p| p.mounted.state.query_prefix())
            .filter(|prefix| !prefix.is_empty())
            .collect();
        if body
            .query
            .keys()
            .any(|key| prefixes.iter().any(|prefix| key.starts_with(prefix)))
        {
            return Err(Error::Invalid);
        }
        let before = self.query.clone();
        self.query
            .retain(|key, _| prefixes.iter().any(|prefix| key.starts_with(prefix)));
        self.query.extend(std::mem::take(&mut body.query));
        // A tab that only refreshes in the background was not turned to.
        if self.query != before && !self.framed && S::records_opens() {
            crate::recents::note_page_address(S::scope(scope), &self.path, &self.query);
        }
        let panel_params = !prefixes.is_empty();
        Ok((self.url(), panel_params))
    }
    async fn page_message(
        &mut self,
        db: &mut Db,
        app: &App,
        scope: &S::Context,
        mut body: LiveBody,
    ) -> Result<Value> {
        let (path, page_html) = match &self.step_up {
            Some(gate) => {
                let html = bilibi_ui::Html::render(&bilibi_ui::StepUpGate::rendered_page(
                    gate.prompt.clone(),
                    gate.return_to.clone(),
                    gate.title.clone(),
                    body.html.clone(),
                ))
                .map_err(|_| Error::Internal)?;
                (gate.path.as_str(), html.as_str().to_owned())
            }
            None => (self.path.as_str(), body.html.clone()),
        };
        let Chrome { html, brand } =
            S::chrome(db, app, scope, path, self.framed, &page_html).await?;
        if self.step_up.is_some() {
            return Ok(
                json!({"type":"page", "target":"app", "html":html, "url":Value::Null, "panel_params":false, "notice":notice_value(&body.notice), "rows":body.rows, "redirect":body.redirect, "events":events(&body.events)}),
            );
        }
        // What the tab is called once the page is opened in place. A page of
        // one record leaves its name out: the browser takes it from the
        // page's heading, as it does for a pin.
        let title = brand.map(|brand| {
            let page = S::resolve(app, &self.path).ok();
            let name = page
                .as_ref()
                .filter(|bound| bound.params.is_empty())
                .and_then(|bound| bound.page.0.title(bound.route.operation));
            json!({"page": name, "product": brand.product()})
        });
        let (url, panel_params) = self.finalize_page_url(scope, &mut body)?;
        Ok(
            json!({"type":"page", "target":"app", "html":html, "title":title, "assets":bilibi_ui::Assets::document_version(), "url":url, "panel_params":panel_params, "notice":notice_value(&body.notice), "rows":body.rows, "redirect":body.redirect, "events":events(&body.events)}),
        )
    }
    /// Whether a link from the page on screen to `path` may open in place:
    /// both are workspace pages of a side with a shell, outside a frame and
    /// with no 2FA cover up. Anything else keeps its full load. So does a
    /// page behind 2FA, whose HTTP guard audits each visit and extends the
    /// 2FA window; this socket only reads the window.
    fn opens_in_place(&self, app: &App, path: &str) -> bool {
        S::SHELL
            && S::resolve(app, path).is_ok_and(|bound| bound.route.access.step_up().is_none())
            && !self.framed
            && self.page.is_some()
            && self.step_up.is_none()
            && S::supports_body_only(app, path, false)
            && S::supports_body_only(app, &self.path, false)
    }
    /// Replace exactly one panel's namespace; never let a child overwrite its
    /// parent or another panel. Shell state deliberately has no URL ownership.
    fn merge_panel_query(&mut self, id: &str, query: &HashMap<String, String>) -> Result<bool> {
        let Some(panel) = self.panels.get(id) else {
            return Ok(false);
        };
        let prefix = panel.mounted.state.query_prefix();
        if prefix.is_empty() {
            return Ok(false);
        }
        if !prefix.ends_with('_')
            || !prefix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || query.keys().any(|key| !key.starts_with(prefix))
            || self.panels.iter().any(|(other_id, other)| {
                let other_prefix = other.mounted.state.query_prefix();
                other_id != id
                    && !other_prefix.is_empty()
                    && (prefix.starts_with(other_prefix) || other_prefix.starts_with(prefix))
            })
        {
            return Err(Error::Invalid);
        }
        self.query.retain(|key, _| !key.starts_with(prefix));
        self.query.extend(query.clone());
        Ok(true)
    }
    fn url(&mut self) -> Option<String> {
        let canonical = params::address(&self.path, &self.query);
        // A list's first render keeps a clean address: the browser's own query
        // stands while every value it carries is the page's too, and only a
        // reply whose state moved writes the canonical query. A value the page dropped or corrected is rewritten, as
        // the workspace's consumed `open` is.
        let url = match self.address.take() {
            Some(address)
                if address
                    .iter()
                    .all(|(key, value)| self.query.get(key) == Some(value)) =>
            {
                Some(params::address(&self.path, &address))
            }
            Some(_) => Some(canonical.clone()),
            None => (canonical != self.canonical).then(|| canonical.clone()),
        };
        self.canonical = canonical;
        url
    }
    /// Mounts, refreshes and drops page panels to match what the page now
    /// declares. An unchanged panel named in `untouched` is left as it is.
    async fn sync_panels(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        scope: &S::Context,
        untouched: &HashSet<String>,
        specs: Vec<PanelSpec>,
    ) -> Result<Vec<Value>> {
        if specs.len() > PanelSpec::MAX_PER_PAGE {
            return Err(Error::Invalid);
        }
        let mut ids = HashSet::new();
        for spec in &specs {
            if spec.id.is_empty()
                || spec.id.len() > 128
                || ["page", "shell", "app"].contains(&spec.id.as_str())
                || self.shell.contains_key(&spec.id)
                || !spec
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                || !ids.insert(&spec.id)
            {
                return Err(Error::Invalid);
            }
        }
        self.panels
            .retain(|id, panel| specs.iter().any(|s| &s.id == id && s == &panel.spec));
        let mut messages = Vec::new();
        for spec in specs {
            let id = spec.id.clone();
            if untouched.contains(&id) && self.panels.contains_key(&id) {
                continue;
            }
            let result = async {
                let newly_mounted = !self.panels.contains_key(&id);
                if newly_mounted {
                    let embed = app
                        .services
                        .catalog()?
                        .entries::<Embed>(EMBEDS)?
                        .iter()
                        .find(|e| e.id == spec.embed)
                        .ok_or(Error::NotFound)?
                        .get::<Embed>()?;
                    Self::check(db, app, embed.access, scope).await?;
                    let service: Arc<Service<S::Context>> = app.services.get(embed.service)?;
                    let state = crate::render_fields(db, Some(S::scope(scope)), async |db| {
                        service
                            .0
                            .mount(PageRequest {
                                db,
                                operation: embed.operation,
                                scope: Some(scope),
                                path: &spec.path,
                                query: &spec.query,
                                body: &[],
                                framed: self.framed,
                            })
                            .await
                    })
                    .await?
                    .ok_or(Error::Invalid)?;
                    self.generation += 1;
                    let mounted = Mounted::new(
                        state,
                        embed.access,
                        embed.service,
                        self.generation,
                        &id,
                        &self.sender,
                        Audience::of(S::scope(scope)),
                    );
                    self.panels.insert(id.clone(), Panel { spec, mounted });
                } else {
                    let access = self.panels.get(&id).ok_or(Error::Internal)?.mounted.access;
                    Self::check(db, app, access, scope).await?;
                }
                let panel = self.panels.get_mut(&id).ok_or(Error::Internal)?;
                let input = if !panel.mounted.state.query_prefix().is_empty()
                    && (newly_mounted || self.address.is_some())
                {
                    LiveInput::Params(&self.query)
                } else {
                    LiveInput::Refresh
                };
                crate::render_fields(db, Some(S::scope(scope)), async |db| {
                    panel
                        .mounted
                        .state
                        .update(LiveRequest {
                            db,
                            scope,
                            credential: token,
                            input,
                        })
                        .await
                })
                .await
            }
            .await;
            let result = result.and_then(|body| {
                self.merge_panel_query(&id, &body.query)?;
                Ok(body)
            });
            match result {
                Ok(body) => messages.push(fragment(&id, body)),
                Err(Error::Unauthorized) => return Err(Error::Unauthorized),
                Err(error) => {
                    if crate::server_fault(&error) {
                        bilibi_module_registry::server_log!(
                            Error,
                            "error: live panel {id} on {} failed: {error:?}",
                            crate::redacted(&app.credential_paths, &self.path)
                        );
                    }
                    // A refused panel is not the parent's failure: it becomes
                    // an empty anchor, quietly, beside the parent's own reply.
                    // A notice here would repeat on every parent event and
                    // refresh, for a panel the person did not touch.
                    if matches!(error, Error::Forbidden | Error::NotFound) {
                        self.panels.remove(&id);
                        messages.push(fragment(
                            &id,
                            LiveBody {
                                html: format!("<div id=\"{id}\"></div>"),
                                ..LiveBody::default()
                            },
                        ));
                    } else {
                        messages.push(json!({"type":"error", "target":id, "message":live_error(&error), "clear":false}));
                    }
                }
            }
        }
        Ok(messages)
    }
    /// The mounted state a target names: the page, a shell panel or a page
    /// panel. A panel's access is rechecked by the caller through `update`.
    fn mounted_mut(&mut self, target: &str) -> Result<&mut Mounted<S::Context>> {
        if target == "page" {
            return self.page.as_mut().ok_or(Error::Invalid);
        }
        match self.shell.get_mut(target) {
            Some(panel) => Ok(&mut panel.mounted),
            None => self
                .panels
                .get_mut(target)
                .map(|panel| &mut panel.mounted)
                .ok_or(Error::Invalid),
        }
    }
    /// The target whose `Uploads` holds the entry `id`, if any still does.
    fn upload_owner(&mut self, id: u64) -> Option<String> {
        let holds = |mounted: &mut Mounted<S::Context>| {
            mounted
                .state
                .uploads()
                .is_some_and(|uploads| uploads.contains(id))
        };
        if self.page.as_mut().is_some_and(holds) {
            return Some("page".into());
        }
        for (target, panel) in self.shell.iter_mut().chain(self.panels.iter_mut()) {
            if holds(&mut panel.mounted) {
                return Some(target.clone());
            }
        }
        None
    }
    /// Registers the files chosen in one input of `target` (upload
    /// preflight), then re-renders the target so the rows appear. The page's
    /// guard runs first; a panel's own access is rechecked by the render.
    async fn upload(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        target: &str,
        upload: &str,
        entries: Vec<ClientEntry>,
        sha256: HashMap<String, String>,
    ) -> Result<(Vec<Value>, S::Context)> {
        if entries.is_empty()
            || entries.len() > MAX_ENTRIES
            || entries.iter().any(|entry| {
                entry.name.is_empty() || entry.name.len() > 255 || entry.content_type.len() > 255
            })
            || sha256.len() > entries.len()
            || sha256.values().any(|digest| digest.len() != 64)
        {
            return Err(Error::Invalid);
        }
        let scope = self.scope(db, app, token).await?;
        let resumable = self
            .mounted_mut(target)?
            .state
            .uploads()
            .and_then(|uploads| uploads.spec(upload))
            .is_some_and(|spec| spec.resumable);
        // Resolved once, and the connection is back in the pool before any
        // staging file is opened or hashed.
        let staging = if resumable {
            let media = app.services.get::<Media>(bilibi_base::media::SERVICE)?;
            let client = db.get().await?;
            media.staging(&**client).await.ok().flatten()
        } else {
            None
        };
        let mut next = self.uploads;
        let uploads = self
            .mounted_mut(target)?
            .state
            .uploads()
            .ok_or(Error::Invalid)?;
        let mut registrations = uploads
            .register(upload, entries, &mut next)
            .ok_or(Error::Invalid)?;
        // A resumable input's files are staged when the installation can and
        // the browser named their SHA-256; a refusal replaces the acceptance.
        if resumable {
            for registration in &mut registrations {
                if let Registration::Accepted { client_ref, id, .. } = registration {
                    let digest = sha256.get(client_ref.as_str()).map(String::as_str);
                    if let Some(error) =
                        uploads.place(*id, digest, staging.as_ref().map(Staging::limit))
                    {
                        *registration = Registration::Refused {
                            client_ref: std::mem::take(client_ref),
                            error,
                        };
                    }
                }
            }
        }
        self.uploads = next;
        if let Some(staging) = &staging {
            for registration in &mut registrations {
                self.stage(staging, S::scope(&scope), target, registration)
                    .await?;
            }
        }
        let mut messages = vec![
            json!({"type":"upload", "target":target, "upload":upload, "entries":registrations}),
        ];
        messages.extend(
            self.update_with_scope(
                db,
                app,
                token,
                &scope,
                target,
                LiveInput::Refresh,
                PageReply::Full,
            )
            .await?,
        );
        Ok((messages, scope))
    }
    /// Opens the staging file of a staged entry the browser just announced
    /// and answers where to continue: the bytes a dropped connection left
    /// there, or, when every byte is there and hashes as announced, nothing.
    async fn stage(
        &mut self,
        staging: &Staging,
        scope: &Scope,
        target: &str,
        registration: &mut Registration,
    ) -> Result<()> {
        let Registration::Accepted {
            client_ref,
            id,
            received,
            done,
            ..
        } = registration
        else {
            return Ok(());
        };
        let mounted = self.mounted_mut(target)?;
        let service = mounted.service;
        let Some((upload, size, sha256)) = mounted
            .state
            .uploads()
            .and_then(|uploads| uploads.staging(*id))
            .map(|(upload, size, sha256)| (upload.to_owned(), size, sha256))
        else {
            return Ok(());
        };
        let request = StagingRequest {
            owner: service,
            upload: &upload,
            size,
            sha256,
        };
        let outcome = match staging.stage(scope, request).await {
            Ok(mut file) => {
                let outcome = self.settle_staged(target, *id, &mut file).await?;
                if outcome.is_some() {
                    self.staged.insert(*id, file);
                } else if let Some(file) = self.unshared(file) {
                    file.remove().await;
                }
                outcome
            }
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Error,
                    "error: an upload could not be staged: {error:?}"
                );
                None
            }
        };
        match outcome {
            Some(outcome) => {
                *received = outcome.received;
                *done = outcome.done;
            }
            None => {
                if let Some(uploads) = self.mounted_mut(target)?.state.uploads() {
                    uploads.interrupt(*id);
                }
                *registration = Registration::Refused {
                    client_ref: std::mem::take(client_ref),
                    error: UploadError::Interrupted,
                };
            }
        }
        Ok(())
    }
    /// Records what a staging file holds on its entry: the bytes staged so
    /// far, or, once all of them are there, the checked bytes themselves (a
    /// first hash mismatch empties the file and starts again from zero).
    /// `None` interrupts the entry.
    async fn settle_staged(
        &mut self,
        target: &str,
        id: u64,
        file: &mut StagedUpload,
    ) -> Result<Option<bilibi_ui::ChunkOutcome>> {
        let size = self
            .mounted_mut(target)?
            .state
            .uploads()
            .and_then(|uploads| uploads.staging(id))
            .map(|(_, size, _)| size);
        let Some(size) = size else {
            return Ok(None);
        };
        let finished = if file.received() == size {
            match file.finish().await {
                Ok(bytes) => bytes,
                Err(_) => return Ok(None),
            }
        } else {
            None
        };
        let (budget, limit) = self.upload_budget.clone();
        let uploads = self
            .mounted_mut(target)?
            .state
            .uploads()
            .ok_or(Error::Invalid)?;
        Ok(match finished {
            Some(bytes) => uploads.complete(id, bytes, &budget, limit),
            None => uploads.staged(id, file.received()),
        })
    }
    /// Removes the staging files whose entries are gone from every state.
    async fn prune_staged(&mut self) {
        let ids: Vec<u64> = self.staged.keys().copied().collect();
        for id in ids {
            if self.upload_owner(id).is_none() {
                if let Some(file) = self.staged.remove(&id).and_then(|file| self.unshared(file)) {
                    file.remove().await;
                }
            }
        }
    }
    /// A staging file whose entry is done with it, to remove: none while
    /// another entry on this socket still stages into it (the same file
    /// chosen again), and dropping it then only closes it.
    fn unshared(&self, file: StagedUpload) -> Option<StagedUpload> {
        (!self.staged.values().any(|other| other.same_file(&file))).then_some(file)
    }
    async fn upload_cancel(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        target: &str,
        id: u64,
    ) -> Result<(Vec<Value>, S::Context)> {
        let scope = self.scope(db, app, token).await?;
        let cancelled = self
            .mounted_mut(target)?
            .state
            .uploads()
            .is_some_and(|uploads| uploads.cancel(id));
        if !cancelled {
            return Err(Error::Invalid);
        }
        let messages = self
            .update_with_scope(
                db,
                app,
                token,
                &scope,
                target,
                LiveInput::Refresh,
                PageReply::Full,
            )
            .await?;
        Ok((messages, scope))
    }
    /// Appends one binary frame to the entry it names. The reply carries the
    /// bytes now held, so the browser sends the next chunk; a completed or
    /// refused entry also re-renders its owner, under the owner's guard.
    async fn chunk(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        frame: &[u8],
    ) -> Result<Vec<Value>> {
        if frame.len() <= CHUNK_HEADER || frame.len() > CHUNK_HEADER + CHUNK_SIZE {
            return Err(Error::Invalid);
        }
        let id = u64::from(u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]));
        let offset = u64::from(u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]));
        let Some(target) = self.upload_owner(id) else {
            // Removed or consumed meanwhile; the hook stops streaming it.
            return Ok(vec![json!({"type":"chunk", "id":id, "error":"unknown"})]);
        };
        let (budget, limit) = self.upload_budget.clone();
        let uploads = self
            .mounted_mut(&target)?
            .state
            .uploads()
            .ok_or(Error::Invalid)?;
        let outcome = if uploads.staging(id).is_some() {
            self.stage_chunk(&target, id, offset, &frame[CHUNK_HEADER..])
                .await?
        } else {
            uploads.append(id, offset, &frame[CHUNK_HEADER..], &budget, limit)
        };
        match outcome {
            Ok(outcome) => {
                let mut messages = vec![
                    json!({"type":"chunk", "id":id, "received":outcome.received, "size":outcome.size, "done":outcome.done}),
                ];
                if outcome.done {
                    messages.extend(self.refresh_target(db, app, token, &target).await?);
                }
                Ok(messages)
            }
            Err(error) => {
                let code = error.map_or("unknown", |error| error.code());
                let mut messages = vec![json!({"type":"chunk", "id":id, "error":code})];
                if error.is_some() {
                    messages.extend(self.refresh_target(db, app, token, &target).await?);
                }
                Ok(messages)
            }
        }
    }
    /// Writes one chunk of a staged entry to its staging file; a refused or
    /// failed write interrupts the entry and removes the file.
    async fn stage_chunk(
        &mut self,
        target: &str,
        id: u64,
        offset: u64,
        bytes: &[u8],
    ) -> Result<std::result::Result<bilibi_ui::ChunkOutcome, Option<UploadError>>> {
        let settled = match self.staged.remove(&id) {
            Some(mut file) => match file.write(offset, bytes.to_vec()).await {
                Ok(_) => match self.settle_staged(target, id, &mut file).await? {
                    Some(outcome) => {
                        self.staged.insert(id, file);
                        Some(outcome)
                    }
                    None => {
                        if let Some(file) = self.unshared(file) {
                            file.remove().await;
                        }
                        None
                    }
                },
                Err(_) => {
                    if let Some(file) = self.unshared(file) {
                        file.remove().await;
                    }
                    None
                }
            },
            None => None,
        };
        Ok(settled.ok_or_else(|| {
            if let Ok(mounted) = self.mounted_mut(target) {
                if let Some(uploads) = mounted.state.uploads() {
                    uploads.interrupt(id);
                }
            }
            Some(UploadError::Interrupted)
        }))
    }
    /// Perf identity for an accepted event: the page it mounts, or the page it
    /// acts on. No identity (an unroutable path, nothing mounted) is not recorded.
    fn identity(&self, app: &App, event: &Event) -> Option<String> {
        let route = match event {
            Event::Mount { path, .. } | Event::Navigate { path, .. } => {
                S::resolve(app, path).ok()?.route.path.to_owned()
            }
            _ => self.route.clone(),
        };
        (!route.is_empty()).then(|| format!("event:{route}"))
    }
    async fn event(
        &mut self,
        db: &mut Db,
        app: &App,
        token: &str,
        event: Event,
        request_id: Option<u64>,
    ) -> Result<Vec<Value>> {
        let held = self.page.as_ref().map(|page| page.generation);
        let (mut messages, scope) = match event {
            Event::Mount {
                path,
                params,
                step_up_return,
                body_digest,
                resume,
            } => {
                if let Some(resume) = &resume {
                    if resume.id.is_empty()
                        || resume.id.len() > 64
                        || resume.seq == 0
                        || !resume
                            .id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    {
                        return Err(Error::Invalid);
                    }
                }
                self.mount(
                    db,
                    app,
                    token,
                    path,
                    params,
                    step_up_return,
                    match body_digest {
                        Some(digest) if !digest.is_empty() => PageReply::InitialMount(digest),
                        _ => PageReply::Full,
                    },
                    resume,
                )
                .await?
            }
            Event::Navigate {
                path,
                params,
                step_up_complete,
                in_place,
            } => {
                let address = params::address(&path, &params);
                if in_place && !self.opens_in_place(app, &path) {
                    return Ok(vec![in_full(&address)]);
                }
                let held = self.generation;
                let reply = if in_place {
                    PageReply::InPlace
                } else {
                    PageReply::Full
                };
                let mounted = self
                    .mount(db, app, token, path.clone(), params, None, reply, None)
                    .await;
                let (mut messages, scope) = match mounted {
                    Ok(mounted) => mounted,
                    // An ended session or an owed 2FA check already reloads
                    // through the address (`admit`).
                    Err(Error::Unauthorized) => return Err(Error::Unauthorized),
                    // Whatever else stops a page opening in place is HTTP's
                    // to draw: a refusal's card, a missing record's redirect,
                    // a 2FA cover the page's facade asked for, or a page with
                    // no live state.
                    Err(error) if in_place => {
                        if crate::server_fault(&error) {
                            bilibi_module_registry::server_log!(
                                Error,
                                "error: live page {} failed to open in place: {error:?}",
                                crate::redacted(&app.credential_paths, &path)
                            );
                        }
                        if self.generation == held {
                            // Nothing was mounted: the page on screen stays
                            // usable until the browser leaves it.
                            return Ok(vec![in_full(&address)]);
                        }
                        // The state here is no longer the page on screen, so
                        // this socket ends with the reload.
                        self.path = address;
                        self.canonical.clear();
                        self.query.clear();
                        self.stale = true;
                        return Err(Error::Unauthorized);
                    }
                    Err(error) => return Err(error),
                };
                if step_up_complete {
                    if let Some(page) = messages
                        .iter_mut()
                        .find(|message| message["type"] == "page" && message["redirect"].is_null())
                    {
                        if let Some((kind, message)) = app.landing.take(token, &path) {
                            page["flash"] = json!(routes::redirect_flash(kind, &message)?.as_str());
                        }
                    }
                }
                (messages, scope)
            }
            // Back or Forward inside a `data-history="params"` page: the
            // historical path stays this page's state (its route parameters
            // join the params, after the query so the path wins) or, when it
            // names another page, mounts that page.
            Event::Params { params, path } => {
                self.query = params.clone();
                self.address = Some(params.clone());
                match path {
                    Some(path)
                        if path != self.path
                            && self
                                .panels
                                .values()
                                .any(|panel| !panel.mounted.state.query_prefix().is_empty()) =>
                    {
                        // A child query belongs to this record, not another
                        // record served by the same page service/operation.
                        self.mount(db, app, token, path, params, None, PageReply::Full, None)
                            .await?
                    }
                    Some(path) => {
                        let same_path = path == self.path;
                        match self.relocate(db, app, token, &path).await? {
                            Some((route_params, scope)) => {
                                let mut params = params;
                                params.extend(route_params);
                                let reply = if same_path {
                                    PageReply::BodyOnly
                                } else {
                                    PageReply::Full
                                };
                                let messages = self
                                    .update_with_scope(
                                        db,
                                        app,
                                        token,
                                        &scope,
                                        "page",
                                        LiveInput::Params(&params),
                                        reply,
                                    )
                                    .await?;
                                (messages, scope)
                            }
                            None => {
                                self.mount(
                                    db,
                                    app,
                                    token,
                                    path,
                                    params,
                                    None,
                                    PageReply::Full,
                                    None,
                                )
                                .await?
                            }
                        }
                    }
                    None => {
                        let scope = self.scope(db, app, token).await?;
                        let messages = self
                            .update_with_scope(
                                db,
                                app,
                                token,
                                &scope,
                                "page",
                                LiveInput::Params(&params),
                                PageReply::BodyOnly,
                            )
                            .await?;
                        (messages, scope)
                    }
                }
            }
            Event::Action {
                target,
                payload,
                retry,
            } => {
                let scope = self.scope(db, app, token).await?;
                // Recheck page access even on a retry. Re-render current data
                // rather than retaining a copy of the page in the receipt.
                let receipt = self.receipts.begin(request_id, &target, &payload, retry)?;
                if let Some(saved) = receipt {
                    if let Some(redirect) = saved.redirect {
                        return Ok(vec![
                            json!({"type":"page","target":"app","redirect":redirect}),
                        ]);
                    }
                    let mut current = self
                        .update_with_scope(
                            db,
                            app,
                            token,
                            &scope,
                            &target,
                            LiveInput::Refresh,
                            PageReply::Full,
                        )
                        .await?;
                    if let Some(first) = current.first_mut() {
                        first["notice"] = saved.notice;
                    }
                    return Ok(current);
                }
                let messages = self
                    .update_with_scope(
                        db,
                        app,
                        token,
                        &scope,
                        &target,
                        LiveInput::Event(&payload),
                        PageReply::Full,
                    )
                    .await?;
                self.receipts.finish(request_id, &messages);
                (messages, scope)
            }
            Event::Upload {
                target,
                upload,
                entries,
                sha256,
            } => {
                self.upload(db, app, token, &target, &upload, entries, sha256)
                    .await?
            }
            Event::UploadCancel { target, id } => {
                self.upload_cancel(db, app, token, &target, id).await?
            }
            Event::StepUpSetup {} => {
                let scope = self.scope(db, app, token).await?;
                if S::scope(&scope).impersonator().is_some() {
                    return Err(Error::Refused(
                        "2FA is unavailable while viewing as someone else.".into(),
                    ));
                }
                let back = self.step_up_back();
                let destination = S::prompt(app, &scope, &back)
                    .await
                    .ok_or_else(|| Error::Refused("No 2FA method is available.".into()))?;
                let (path, query) = routes::local_address(&destination)?;
                let gate_return = (!back.is_empty()).then_some(back);
                self.mount(
                    db,
                    app,
                    token,
                    path.to_owned(),
                    query,
                    gate_return,
                    PageReply::Full,
                    None,
                )
                .await?
            }
            // Answered by the socket loop; it never reaches a page.
            Event::Visibility { .. } => return Err(Error::Invalid),
        };
        // A page mounted anew by this event: the browser replaces the page
        // it leaves instead of reconciling one page into another.
        if self.page.as_ref().map(|page| page.generation) != held {
            for message in &mut messages {
                if message["type"] == "page" && message["redirect"].is_null() {
                    message["mounted"] = json!(true);
                }
            }
        }
        S::touch(db, app, token, &scope).await?;
        Ok(messages)
    }
}
/// The answer to a page the browser already shows: only its address may move.
fn unchanged_page(url: Option<String>, panel_params: bool, rows: usize) -> Value {
    json!({"type":"page", "target":"app", "unchanged":true, "assets":bilibi_ui::Assets::document_version(), "url":url, "panel_params":panel_params, "notice":Value::Null, "rows":rows, "redirect":Value::Null, "events":[]})
}
/// The answer to a page that cannot be opened in place: the browser loads
/// `address` in full.
fn in_full(address: &str) -> Value {
    json!({"type":"page", "target":"app", "html":"", "url":Value::Null, "notice":Value::Null, "rows":0, "redirect":address, "in_full":true})
}
/// Holds the message a redirecting reply carries for the page it lands on.
fn hold_flash(app: &App, token: &str, body: &mut LiveBody) {
    if let (Some(to), Some((kind, message))) = (&body.redirect, body.flash.take()) {
        app.landing.hold(token, to, kind, message);
    }
}
fn has_notice(notice: &Option<(bilibi_ui::StatusKind, String)>) -> bool {
    matches!(notice, Some((_, message)) if !message.is_empty())
}
fn notice_value(notice: &Option<(bilibi_ui::StatusKind, String)>) -> Value {
    match notice {
        Some((kind, message)) if !message.is_empty() => {
            json!({"kind": kind.name(), "message": message})
        }
        _ => Value::Null,
    }
}
fn fragment(id: &str, body: LiveBody) -> Value {
    json!({"type":"fragment", "target":id, "html":body.html, "notice":notice_value(&body.notice), "rows":body.rows, "redirect":body.redirect, "events":events(&body.events)})
}
/// Owner pushes for browser hooks, dispatched by live.js after the patch.
fn events(pushes: &[(&'static str, Value)]) -> Value {
    pushes
        .iter()
        .map(|(name, detail)| json!({"name":name, "detail":detail}))
        .collect()
}
fn live_error(error: &Error) -> String {
    match error {
        Error::Forbidden => bilibi_ui::forbidden("perform this action"),
        Error::NotFound => "This item is no longer available. Check your selection.".into(),
        _ if crate::server_fault(error) => {
            "The server could not confirm the result. Check the record before trying again.".into()
        }
        _ => error.to_string(),
    }
}

/// Sends the browser back through the address it holds: the page's own guard
/// then decides, under the session's current identity (or none).
async fn reload(socket: &mut WebSocket, path: &str) {
    let path = if path.is_empty() { "/" } else { path };
    let message = json!({"type":"page", "target":"app", "html":"", "url":Value::Null, "notice":Value::Null, "rows":0, "redirect":path, "request_id":Value::Null, "history":"replace"});
    let _ = socket.send(Message::Text(message.to_string().into())).await;
}

/// Tells another tab whose session moved to a different tenant to reconnect
/// once the switching tab's replacement cookie is in place; the new socket
/// resolves its active page against the new tenant on mount.
async fn reconnect_tenant_switch(socket: &mut WebSocket) {
    let message = json!({"type":"tenant_switch"});
    let _ = socket.send(Message::Text(message.to_string().into())).await;
}

/// The next frame from the browser, noting when anything (a pong included)
/// last arrived: that is what tells a live peer from a dead one.
async fn heard(
    socket: &mut WebSocket,
    last: &mut Instant,
) -> Option<std::result::Result<Message, axum::Error>> {
    let message = socket.recv().await;
    if matches!(message, Some(Ok(_))) {
        *last = Instant::now();
    }
    message
}

/// Sends one request's replies, or as many as the browser is there to take.
async fn deliver<S: Side>(
    socket: &mut WebSocket,
    session: &mut Session<S>,
    messages: Vec<Value>,
    request_id: Option<u64>,
    history: &str,
    deflate: bool,
) {
    for mut message in messages {
        if !session.changed(&message) {
            continue;
        }
        message["request_id"] = json!(request_id);
        if message["type"] == "page" || message["type"] == "fragment" {
            message["history"] = json!(history);
        }
        let reply = live_frame::frame(message.to_string(), &session.identity.csrf, deflate);
        if socket.send(reply).await.is_err() {
            break;
        }
    }
}

pub async fn run<S: Side>(
    app: App,
    token: String,
    identity: Identity,
    mut socket: WebSocket,
    framed: bool,
    deflate: bool,
    slot: Slot,
    policy: Policy,
) {
    let tenant_switched = identity.tenant_switched;
    // Held for the socket's life: its place among the session's sockets.
    let _slot = slot;
    let mut refused = 0u32;
    let (sender, mut wakes) = mpsc::channel(64);
    let mut waiting = VecDeque::new();
    // Endings name the stored id, the cookie's digest: hashed once here, and
    // it also names this session's kept page state.
    let stored = bilibi_base::session::session_id(&token);
    let mut session = Session::<S> {
        receipts: Receipts::default(),
        session_key: stored.clone(),
        resume_id: None,
        resume_seq: 0,
        identity,
        stale: false,
        framed,
        path: String::new(),
        route: String::new(),
        page_route: None,
        page: None,
        step_up: None,
        panels: HashMap::new(),
        shell: HashMap::new(),
        generation: 0,
        sender,
        canonical: String::new(),
        query: HashMap::new(),
        address: None,
        uploads: 0,
        staged: HashMap::new(),
        upload_budget: (app.live.uploads.clone(), policy.upload_buffer),
        background: false,
        sent: HashMap::new(),
        anchored: HashSet::new(),
        owed: None,
    };
    // Whether the browser said its tab is out of view (`Event::Visibility`).
    let mut hidden = false;
    // A termination of this socket's session (logout elsewhere, an operator,
    // a credential change, the expiry sweep) signs this page out at once: the
    // browser is sent back through the page it holds, whose guard forwards it
    // to sign-in with the expired-session message. A signed-out staff page
    // goes to `/` instead, so its address is not kept for whoever signs in
    // next. A lagged receiver is covered by the next guarded action or
    // refresh, which refuses an ended session anyway.
    let mut terminations = app.security.sessions.subscribe_terminations();
    // A planned stop of this server: the page is told before its socket goes.
    let mut stopping = app.live.stopping();
    let mut refresh = tokio::time::interval(Duration::from_secs(15));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    refresh.tick().await;
    // Keep-alive: a ping on a timer, and the time the browser last said
    // anything, so a socket whose peer went away without closing is let go.
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;
    let mut last_heard = Instant::now();
    // Whether this socket's page state may wait for a reconnect. An ended
    // session, a tenant switch or a cleared page keeps nothing.
    let mut keep = true;
    loop {
        // Each event, wake or refresh is one unit of work (ADR 38), opened
        // here and ended before the answer goes out to the browser.
        let mut unit = app.pool.open();
        let db = &mut unit;
        let mut request_id = None;
        let mut target = "page".to_owned();
        let mut history = "replace";
        session.background = false;
        let mut result = tokio::select! {
            message = heard(&mut socket, &mut last_heard) => match message {
                Some(Ok(Message::Text(text))) => {
                    // Over the session's budget: refused before it is decoded,
                    // so nothing is admitted, decided, mounted or extended.
                    if !app.live.message(&token, policy.messages, false, usize::from(!S::SHELL)) {
                        refused += 1;
                        if refused > REFUSALS_BEFORE_CLOSE {break;}
                        let message = json!({"type":"error", "target":"page", "message":TOO_MANY_MESSAGES, "clear":false, "request_id":metadata(&text).request_id});
                        if socket.send(Message::Text(message.to_string().into())).await.is_err() {break;}
                        continue;
                    }
                    refused = 0;
                    if text.len() > LIVE_EVENT_LIMIT {
                        let metadata = metadata(&text);
                        let message = json!({"type":"error", "target":metadata.target.as_deref().unwrap_or("page"), "message":LIVE_EVENT_TOO_LARGE, "clear":false, "request_id":metadata.request_id});
                        if socket.send(Message::Text(message.to_string().into())).await.is_err() {break;}
                        continue;
                    }
                    let (id, event) = decode(&text);
                    request_id = id;
                    match event {
                        Ok(Event::Visibility { hidden: now }) => {
                            hidden = now;
                            if now || session.page.is_none() {
                                Ok(vec![json!({"type":"ack", "target":"page"})])
                            } else {
                                // Back in view: the page catches up at once.
                                page_load::during(true, session.refresh_target(db, &app, &token, "page")).await
                            }
                        },
                        Ok(event) if tenant_switched => {
                            let active = match &event {
                                Event::Mount {
                                    path,
                                    step_up_return,
                                    ..
                                } => step_up_return.as_deref().unwrap_or(path.as_str()),
                                Event::Navigate { path, .. } => path.as_str(),
                                _ => session.path.as_str(),
                            };
                            let destination = if S::SHELL {
                                match app.security.guard(db, &token).await {
                                    Ok(scope) => {
                                        crate::shell::tenant_destination(
                                            db,
                                            &app,
                                            &scope,
                                            Some(active),
                                        )
                                        .await
                                    }
                                    Err(_) => crate::shell::DASHBOARD_PATH.to_owned(),
                                }
                            } else {
                                crate::shell::DASHBOARD_PATH.to_owned()
                            };
                            keep = false;
                            reload(&mut socket, &destination).await;
                            break;
                        },
                        Ok(event) => {
                            match &event {
                                Event::Action {target: id, ..} | Event::Upload {target: id, ..} | Event::UploadCancel {target: id, ..} => target = id.clone(),
                                _ => {}
                            }
                            if matches!(event, Event::Navigate {..} | Event::Params {path: None, ..} | Event::Action {..}) {history = "push";}
                            let identity = session.identity(&app, &event);
                            let work = page_load::during(event.opens_page(), session.event(db, &app, &token, event, id));
                            app.perf.observe(Kind::Event, identity.as_deref(), work, |result| {
                                Finish::outcome(if result.is_ok() { Outcome::Ok } else { Outcome::Error })
                            }).await
                        },
                        Err(error) => Err(error),
                    }
                },
                // An upload chunk: bytes for an entry the socket registered.
                Some(Ok(Message::Binary(frame))) => {
                    // A separate budget preserves ordinary large uploads while
                    // bounding invalid chunks before storage or owner work.
                    if !app.live.message(&token, policy.chunks, true, usize::from(!S::SHELL)) {break;}
                    session.chunk(db, &app, &token, &frame).await
                },
                Some(Ok(Message::Ping(data))) => { if socket.send(Message::Pong(data)).await.is_err() {break;} continue; },
                Some(Ok(Message::Pong(_))) => continue,
                Some(Err(_)) => {
                    // A malformed peer can exceed even the hard allocation cap.
                    // Try to report the refusal before closing; the browser also
                    // keeps drafts on an unconfirmed disconnect if sending fails.
                    let message = json!({"type":"error", "target":"page", "message":"This request could not be received. Your draft is kept. Shorten the text or reconnect and try again.", "clear":false, "request_id":Value::Null});
                    let _ = socket.send(Message::Text(message.to_string().into())).await;
                    break;
                },
                _ => break,
            },
            wake = next_wake(&mut waiting, &mut wakes) => {
                let Some(wake) = wake else {break;};
                if wake.takeover { break; }
                let mounted = if wake.target == "page" { session.page.as_ref() } else { session.shell.get(&wake.target).or_else(|| session.panels.get(&wake.target)).map(|p| &p.mounted) };
                if !mounted.is_some_and(|m| m.generation == wake.generation) {continue;}
                target = wake.target;
                let drawn = page_load::during(true, async {
                    let scope = match session.scope(db, &app, &token).await {
                        Ok(scope) => scope,
                        Err(error) => return Some(Err(error)),
                    };
                    let audience = S::scope(&scope);
                    if wake.change.as_ref().is_some_and(|c| c.tenant != audience.tenant() || c.user.is_some_and(|user| user != audience.user())) {return None;}
                    session.background = true;
                    Some(if session.shell.contains_key(&target) {
                        session.refresh_shell_panel(db, &app, &token, &scope, &target).await
                    } else {
                        session.refresh_target_with_scope(db, &app, &token, &scope, &target).await
                    })
                }).await;
                match drawn {
                    Some(drawn) => drawn,
                    // The change was another person's.
                    None => continue,
                }
            },
            _ = keepalive.tick() => {
                if last_heard.elapsed() >= SILENCE {break;}
                let ping = socket.send(Message::Ping(Vec::new().into()));
                if !matches!(tokio::time::timeout(PING_WAIT, ping).await, Ok(Ok(()))) {break;}
                continue;
            },
            _ = refresh.tick() => {
                // A hidden tab waits: coming back into view refreshes it.
                if session.page.is_none() || hidden {continue;}
                session.background = true;
                page_load::during(true, session.refresh(db, &app, &token)).await
            },
            _ = async { let _ = stopping.wait_for(|stopping| *stopping).await; } => {
                // The server is stopping on purpose (an update, a release
                // switch, Ctrl-C): close with the restart code, which the page
                // reads as "Bilibi is updating", not as a lost connection.
                let close = CloseFrame { code: close_code::RESTART, reason: "Bilibi is updating".into() };
                let _ = socket.send(Message::Close(Some(close))).await;
                break;
            },
            terminated = terminations.recv() => {
                match terminated {
                    Ok(event) if event.id == stored => {
                        keep = false;
                        app.live.resumes.forget(&stored);
                        if event.tenant_switch {
                            reconnect_tenant_switch(&mut socket).await;
                        } else {
                            let destination = if S::SHELL && event.signed_out {
                                "/".to_owned()
                            } else {
                                session.reload_address()
                            };
                            reload(&mut socket, &destination).await;
                        }
                        break;
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => continue,
                }
            },
        };
        // A stale socket's request is refused before it acted; the page is
        // reloaded rather than told of an error it did not cause. Any lost
        // authorization also returns through the HTTP guard, which sends an
        // ended session to sign-in with its expiry feedback. A step-up the
        // session owes reloads the same way, through the page's address.
        // A failed render may have counted a page the browser never got.
        if result.is_err() {
            session.sent.clear();
            session.anchored.clear();
            session.owed = None;
        }
        // An owner's facade asked for step-up during this event: the
        // browser confirms (or enrolls) and comes back to this address, where
        // the person repeats the action. Nothing acted.
        if let Err(Error::StepUpRequired { reason, .. }) = &result {
            if !session.stale && *reason != "impersonating" {
                if let Some((destination, return_to)) = session.prompt(db, &app, &token).await {
                    if let Ok((path, query)) = routes::local_address(&destination) {
                        result = session
                            .mount(
                                db,
                                &app,
                                &token,
                                path.to_owned(),
                                query,
                                Some(return_to),
                                PageReply::Full,
                                None,
                            )
                            .await
                            .map(|(messages, _)| messages);
                    }
                }
            }
        }
        if !session.stale
            && matches!(&result, Err(Error::Unauthorized))
            && S::SHELL
            && app.security.guard(db, &token).await.is_ok()
        {
            result = Err(Error::Forbidden);
        }
        if session.stale || matches!(&result, Err(Error::Unauthorized)) {
            keep = false;
            drop(unit);
            reload(&mut socket, &session.reload_address()).await;
            break;
        }
        let messages = match result {
            Ok(messages) => messages,
            Err(error) => {
                if crate::server_fault(&error) {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: live {target} event on {} failed: {error:?}",
                        crate::redacted(&app.credential_paths, &session.path)
                    );
                }
                // Refusing a write does not withdraw access to the page. Only
                // a denied route or a lost session goes back through HTTP.
                let parent_denied = session.page.is_some()
                    && matches!(
                        session.scope(db, &app, &token).await,
                        Err(Error::Forbidden | Error::Unauthorized | Error::NotFound)
                    );
                // A background read can also discover that the record
                // itself is no longer visible under a still-allowed route.
                let lost_record = session.background
                    && target == "page"
                    && matches!(error, Error::Forbidden | Error::NotFound);
                if session.stale || parent_denied || lost_record {
                    keep = false;
                    drop(unit);
                    reload(&mut socket, &session.reload_address()).await;
                    break;
                }
                let clear = target != "page"
                    && target != "shell"
                    && matches!(error, Error::Forbidden | Error::NotFound);
                if clear {
                    session.panels.remove(&target);
                    session.shell.remove(&target);
                }
                let message = if session.page.is_none() && crate::server_fault(&error) {
                    "The page could not connect. Reload to try again.".into()
                } else {
                    live_error(&error)
                };
                vec![json!({"type":"error", "target":target, "message":message, "clear":clear})]
            }
        };
        // The unit ends before the answer goes out: a slow browser never
        // holds a connection.
        drop(unit);
        // After a failed panel is gone, so its entries' staging goes too.
        session.prune_staged().await;
        deliver(
            &mut socket,
            &mut session,
            messages,
            request_id,
            history,
            deflate,
        )
        .await;
        // The page is on its way; its panels follow. Whatever stops them is
        // HTTP's to draw, as it is for the page itself.
        if let Some(owed) = session.owed.take() {
            let mut unit = app.pool.open();
            let identity = format!("event:{}", session.route);
            let panels = app
                .perf
                .observe(
                    Kind::Event,
                    Some(&identity),
                    session.owed_panels(&mut unit, &app, &token, owed),
                    |result| {
                        Finish::outcome(if result.is_ok() {
                            Outcome::Ok
                        } else {
                            Outcome::Error
                        })
                    },
                )
                .await;
            drop(unit);
            match panels {
                Ok(panels) => {
                    deliver(
                        &mut socket,
                        &mut session,
                        panels,
                        request_id,
                        "replace",
                        deflate,
                    )
                    .await;
                }
                Err(error) => {
                    if crate::server_fault(&error) {
                        bilibi_module_registry::server_log!(
                            Error,
                            "error: live panels of {} failed: {error:?}",
                            crate::redacted(&app.credential_paths, &session.path)
                        );
                    }
                    keep = false;
                    reload(&mut socket, &session.reload_address()).await;
                    break;
                }
            }
        }
    }
    // A page that is still usable waits briefly for its browser to reconnect;
    // otherwise dropping Session aborts the subscriptions and drops the state.
    let (session_key, resume, seq) = (
        session.session_key.clone(),
        session.resume_id.clone(),
        session.resume_seq,
    );
    if keep {
        session.keep(&app.live.resumes);
    }
    if let Some(id) = resume {
        app.live.resumes.release(&session_key, &id, seq);
    }
}
