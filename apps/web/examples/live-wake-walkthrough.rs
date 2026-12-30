//! Running proof that a live subscription wakes only the sockets it is for
//! (issue 546), against an explicitly supplied disposable, migrated
//! DATABASE_URL.
//!
//! A fixture page (`/wake-reference`, which lives only in this executable)
//! subscribes to one process-wide channel, as the bell and the AI status tag
//! do, and counts every refresh it is asked for, by tenant and account. The
//! real host serves `/live` on a free local port. Three accounts each open a
//! socket on the page: two in tenant 1 and one in tenant 2. The run then
//! announces changes and reads the counts:
//!
//! - one person's change refreshes that person's page and nobody else's;
//! - a tenant-wide change refreshes that tenant's pages and no other tenant's;
//! - 100 changes for one person at once refresh that person's page a few
//!   times, not 100: the wakes waiting behind a refresh are merged;
//! - 4,000 more leave every other socket untouched. The send waits while the
//!   queue is within one batch of full, so a subscriber that only drops
//!   messages is never evicted. Waiting would also hide a session guard on
//!   every message, so the burst may read the sessions table only about once
//!   for each refresh of that person's page: a guard per message reads it
//!   once per merged wake on every socket and cannot stay under twice that.
//!   The count is read later in the run, once PostgreSQL has reported it;
//! - a change still passes the session guard: after the person's session has
//!   expired, their next change sends the page back through sign-in.
//!
//! Last, what a refresh nobody asked for sends (issue 550). A second fixture
//! page (`/wake-reference-still`) renders the same body every time:
//!
//! - a wake renders it and sends nothing, since the browser holds that body;
//! - a tab that reports itself out of view is answered and is not refreshed
//!   on the 15-second timer;
//! - back in view it is refreshed at once and answered with the page;
//! - in view, the timer renders it and still sends nothing.
//!
//! Last, the keep-alive (idle sockets behind a proxy that drops a quiet
//! WebSocket): an open page receives a ping on its own about every 30 seconds,
//! and a page that never answers one is closed by the server.
//!
//! Each line says what was announced and what was counted; a line starting
//! `FAIL` makes the run exit non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_LIVE_WAKE_DEMO=yes and DATABASE_URL.
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, CompanyScope, Contribution, Method, Route, ROUTES},
    Layer, Module, Provenance, Service,
};
use bilibi_security::Scope;
use bilibi_ui::page::{
    Change, LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest, PageService, PanelSpec, Subscription,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::broadcast};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/wake_reference";
const SERVICE: &str = "extensions/wake_reference.pages";
const PATH: &str = "/wake-reference";
const STILL_PATH: &str = "/wake-reference-still";
/// The same buffer as the notification and agent-activity channels'.
const BUFFER: usize = 128;
/// Fewer than [`BUFFER`], so no subscriber can miss one: each is a wake.
const VOLLEY: u64 = 100;
const BURST: u64 = 4_000;
/// Messages offered before checking the queue again. Smaller than [`BUFFER`],
/// so one batch cannot evict a subscriber that was caught up.
const BATCH: u64 = 50;
/// How long after a statement its table statistics are certain to be
/// readable. A PostgreSQL backend reports them when a transaction ends, at
/// most once a second, and what is still unreported when it goes idle is
/// reported 10 seconds later.
const STATS_FLUSH: Duration = Duration::from_secs(11);

/// The fixture's one channel and what its pages were asked to do.
struct Wakes {
    changes: broadcast::Sender<Change>,
    /// Refreshes asked of a page, by tenant and account.
    refreshes: Mutex<HashMap<(i64, i64), u64>>,
    /// Refreshes asked of the unchanging page, by tenant and account.
    still: Mutex<HashMap<(i64, i64), u64>>,
}
/// Scans of `sessions` since statistics were reset. One wake reads that table
/// before it can refresh; a change this socket does not hear must not. The
/// count is of the scans reported so far: one made less than [`STATS_FLUSH`]
/// ago may be missing.
async fn session_scans(db: &mut Db) -> Result<i64> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(sum(seq_scan + idx_scan), 0)::bigint FROM pg_stat_user_tables WHERE relname = 'sessions'",
            &[],
        )
        .await?
        .get(0))
}
fn wakes() -> Arc<Wakes> {
    static WAKES: OnceLock<Arc<Wakes>> = OnceLock::new();
    WAKES
        .get_or_init(|| {
            Arc::new(Wakes {
                changes: broadcast::channel(BUFFER).0,
                refreshes: Mutex::default(),
                still: Mutex::default(),
            })
        })
        .clone()
}
impl Wakes {
    fn announce(&self, tenant: i64, user: Option<i64>) {
        let _ = self.changes.send(Change { tenant, user });
    }
    fn refreshes(&self, tenant: i64, user: i64) -> u64 {
        self.refreshes
            .lock()
            .unwrap()
            .get(&(tenant, user))
            .copied()
            .unwrap_or(0)
    }
    fn still(&self, tenant: i64, user: i64) -> u64 {
        self.still
            .lock()
            .unwrap()
            .get(&(tenant, user))
            .copied()
            .unwrap_or(0)
    }
}
struct Reference;
struct ReferenceState;
fn body(count: u64) -> String {
    format!("<section id=wake-reference><h1>Wake reference</h1><p data-count>{count}</p></section>")
}
impl Page<Scope, Error> for Reference {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            Ok(PageBody {
                html: body(0),
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = if request.operation == "still" {
                Box::new(StillState)
            } else {
                Box::new(ReferenceState)
            };
            Ok(Some(state))
        })
    }
}
/// The page that renders the same body on every refresh, and counts them.
struct StillState;
impl LiveState<Scope, Error> for StillState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            let key = (request.scope.tenant(), request.scope.user());
            *wakes().still.lock().unwrap().entry(key).or_default() += 1;
            Ok(LiveBody {
                html: body(0),
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        Vec::new()
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: wakes().changes.subscribe(),
        }]
    }
}
impl LiveState<Scope, Error> for ReferenceState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            let key = (request.scope.tenant(), request.scope.user());
            let count = {
                let wakes = wakes();
                let mut refreshes = wakes.refreshes.lock().unwrap();
                let count = refreshes.entry(key).or_default();
                *count += 1;
                *count
            };
            Ok(LiveBody {
                html: body(count),
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        Vec::new()
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: wakes().changes.subscribe(),
        }]
    }
}
inventory::submit! {
    Module {id: MODULE, layer: Layer::Extensions,
        dependencies: &["base/ui"], migrations: &[], services: &[Service {
            id: SERVICE, factory: |_| Ok(Arc::new(PageService::<Scope, Error>(Arc::new(Reference)))),
        }],
    }
}
inventory::submit! {
    Contribution::new(ROUTES, "extensions/wake_reference.page", Provenance {module: MODULE, source: file!(), line: line!()}, &Route { company_scope: CompanyScope::Tenant,
        method: Method::Get, path: PATH, service: SERVICE, operation: "page", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "extensions/wake_reference.still", Provenance {module: MODULE, source: file!(), line: line!()}, &Route { company_scope: CompanyScope::Tenant,
        method: Method::Get, path: STILL_PATH, service: SERVICE, operation: "still", access: Access::SignedIn, framed: true,
    })
}

struct Run {
    failures: u32,
}
impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}
fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
/// One account's open page: its session, its socket and where it is counted.
struct Tab {
    name: &'static str,
    tenant: i64,
    user: i64,
    token: String,
    socket: Socket,
    /// The count when the last check ended.
    seen: u64,
}
impl Tab {
    /// Refreshes asked of this page since the last check.
    fn fresh(&mut self) -> u64 {
        let now = wakes().refreshes(self.tenant, self.user);
        let fresh = now - self.seen;
        self.seen = now;
        fresh
    }
}
/// A browser session for the account, as sign-in stores it, and a framed
/// socket (no shell panels) with the fixture page mounted.
async fn open(
    db: &mut Db,
    addr: &str,
    host: &str,
    name: &'static str,
    tenant: i64,
    user: i64,
    path: &str,
) -> Result<Tab> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,$2,$3,$4,now()+interval '24 hours','portable')",
        &[&bilibi_base::session::session_id(&token), &tenant, &user, &csrf],
    ).await?;
    db.release();
    let mut request = format!("ws://{addr}/live?framed=true")
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", host.parse().map_err(internal)?);
    headers.insert(
        "Cookie",
        format!("__Host-bilibi_session={token}")
            .parse()
            .map_err(internal)?,
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?;
    let mount = json!({"type": "mount", "path": path, "params": {}, "request_id": 1});
    socket
        .send(Message::text(mount.to_string()))
        .await
        .map_err(internal)?;
    let mounted = next(&mut socket, 10).await;
    if !mounted
        .as_ref()
        .is_some_and(|frame| frame["type"] == "page")
    {
        eprintln!("walkthrough: {name} could not mount {path}: {mounted:?}");
        return Err(Error::Internal);
    }
    Ok(Tab {
        name,
        tenant,
        user,
        token,
        socket,
        seen: wakes().refreshes(tenant, user),
    })
}
/// The next JSON frame within `seconds`, `None` when none came or the socket
/// closed.
async fn next(socket: &mut Socket, seconds: u64) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(seconds), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return serde_json::from_str(&text).ok(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => return None,
        }
    }
}
/// How long until the next ping frame, `None` when none came within `seconds`
/// or the socket closed first. Answering is the client library's own work, as
/// a browser's, whenever the socket is read.
async fn ping_within(socket: &mut Socket, seconds: u64) -> Option<Duration> {
    let started = Instant::now();
    loop {
        let left = Duration::from_secs(seconds).checked_sub(started.elapsed())?;
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) => return Some(started.elapsed()),
            Ok(Some(Ok(_))) => continue,
            _ => return None,
        }
    }
}
/// Waits until every page in `due` has been refreshed since the last check and
/// no page has been refreshed for half a second, or eight seconds have passed.
/// A busy machine can leave more than half a second between two pages' wakes.
async fn settle(due: &[&Tab]) {
    let total = || wakes().refreshes.lock().unwrap().values().sum::<u64>();
    let mut last = total();
    let mut quiet = Instant::now();
    let started = Instant::now();
    while (quiet.elapsed() < Duration::from_millis(500)
        || due
            .iter()
            .any(|tab| wakes().refreshes(tab.tenant, tab.user) == tab.seen))
        && started.elapsed() < Duration::from_secs(8)
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = total();
        if now != last {
            last = now;
            quiet = Instant::now();
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_LIVE_WAKE_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_LIVE_WAKE_DEMO=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let host = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &host)?;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };
    let channel = wakes();

    // A socket refreshes its page by itself every 15 seconds; the counts
    // below are read before the first of those.
    let opened = Instant::now();
    let mut ada = open(db, &addr, &host, "Ada (tenant 1)", 1, 1, PATH).await?;
    let mut lee = open(db, &addr, &host, "Lee (tenant 1)", 1, 2, PATH).await?;
    let mut other = open(db, &addr, &host, "Other (tenant 2)", 2, 5, PATH).await?;
    println!(
        "== three pages are open: {}, {}, {}",
        ada.name, lee.name, other.name
    );

    println!("== who a change wakes");
    channel.announce(1, Some(1));
    settle(&[&ada]).await;
    let saw = (ada.fresh(), lee.fresh(), other.fresh());
    run.expect(
        "a change for Ada refreshes Ada's page only",
        saw == (1, 0, 0),
        format!("refreshes Ada {}, Lee {}, Other {}", saw.0, saw.1, saw.2),
    );
    channel.announce(1, None);
    settle(&[&ada, &lee]).await;
    let saw = (ada.fresh(), lee.fresh(), other.fresh());
    run.expect(
        "a tenant-wide change refreshes tenant 1's pages, not tenant 2's",
        saw == (1, 1, 0),
        format!("refreshes Ada {}, Lee {}, Other {}", saw.0, saw.1, saw.2),
    );
    channel.announce(2, Some(1));
    settle(&[]).await;
    let saw = (ada.fresh(), lee.fresh(), other.fresh());
    run.expect(
        "another tenant's change for the same account number refreshes nobody",
        saw == (0, 0, 0),
        format!("refreshes Ada {}, Lee {}, Other {}", saw.0, saw.1, saw.2),
    );

    println!("== {VOLLEY} changes for one person at once");
    for _ in 0..VOLLEY {
        channel.announce(1, Some(1));
    }
    settle(&[&ada]).await;
    let saw = (ada.fresh(), lee.fresh(), other.fresh());
    run.expect(
        "waiting wakes are merged: Ada's page refreshed a few times, not once per change",
        (1..=10).contains(&saw.0) && saw.1 == 0 && saw.2 == 0,
        format!(
            "refreshes Ada {} for {VOLLEY} changes, Lee {}, Other {}",
            saw.0, saw.1, saw.2
        ),
    );

    println!("== {BURST} more, held to the queue");
    let sessions_before = session_scans(db).await?;
    let burst = Instant::now();
    let mut sent = 0u64;
    while sent < BURST {
        // The queue length is how far the slowest subscriber is behind. A
        // fixed 1 ms per 50 messages still evicts a drop-only subscriber when
        // its thread is not scheduled: missed events refresh that socket even
        // though none of them were for it. Wait until one more batch fits.
        // Two seconds is long enough for a stalled thread to run and short
        // enough that a subscriber which never drains still overflows.
        let wait = Instant::now();
        while channel.changes.len() + BATCH as usize > BUFFER
            && wait.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let end = sent + BATCH.min(BURST - sent);
        while sent < end {
            channel.announce(1, Some(1));
            sent += 1;
        }
    }
    let sending = burst.elapsed();
    settle(&[&ada]).await;
    let burst_ended = Instant::now();
    let saw = (ada.fresh(), lee.fresh(), other.fresh());
    run.expect(
        "the other sockets did nothing: no refresh, so no missed-event catch-up either",
        saw.1 == 0 && saw.2 == 0,
        format!(
            "refreshes Lee {}, Other {} ({BURST} sent in {} ms)",
            saw.1,
            saw.2,
            sending.as_millis()
        ),
    );
    let burst_refreshes = saw.0 as i64;
    run.expect(
        "Ada's page kept up with a fraction of the refreshes",
        saw.0 >= 1 && saw.0 < BURST / 10,
        format!("refreshes Ada {} for {BURST} changes", saw.0),
    );
    run.expect(
        "every count above was read before the page's own 15-second refresh",
        opened.elapsed() < Duration::from_secs(13),
        format!(
            "{} s since the first socket opened",
            opened.elapsed().as_secs()
        ),
    );

    println!("== a change that passes is still guarded");
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET expires_at = now() - interval '1 second' WHERE id = $1",
            &[&bilibi_base::session::session_id(&ada.token)],
        )
        .await?;
    db.release();
    channel.announce(1, Some(1));
    let asked = Instant::now();
    let mut sent_back = None;
    while asked.elapsed() < Duration::from_secs(5) {
        let Some(frame) = next(&mut ada.socket, 5).await else {
            break;
        };
        if frame["type"] == "page" && frame["html"] == "" && frame["redirect"] == PATH {
            sent_back = Some(frame);
            break;
        }
    }
    let refreshed = ada.fresh();
    run.expect(
        "with Ada's session expired, her next change refreshes nothing and sends the page back through sign-in",
        sent_back.is_some() && refreshed == 0,
        format!(
            "redirect {:?} after {} ms, refreshes {refreshed}",
            sent_back.as_ref().map(|frame| frame["redirect"].clone()),
            asked.elapsed().as_millis()
        ),
    );
    channel.announce(1, None);
    settle(&[&lee]).await;
    let saw = (lee.fresh(), other.fresh());
    run.expect(
        "Lee's page, in the same tenant, still hears a tenant-wide change",
        saw == (1, 0),
        format!("refreshes Lee {}, Other {}", saw.0, saw.1),
    );

    println!("== what a refresh nobody asked for sends");
    let mut quiet = open(db, &addr, &host, "Other, unchanging page", 2, 5, STILL_PATH).await?;
    let before = channel.still(2, 5);
    channel.announce(2, Some(5));
    let asked = Instant::now();
    while channel.still(2, 5) == before && asked.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let frame = next(&mut quiet.socket, 1).await;
    run.expect(
        "a wake renders the unchanged page and sends nothing",
        channel.still(2, 5) == before + 1 && frame.is_none(),
        format!(
            "renders {}, frame {:?}",
            channel.still(2, 5) - before,
            frame.as_ref().map(|frame| frame["type"].clone())
        ),
    );
    let visibility = |hidden: bool, id: u64| {
        Message::text(json!({"type": "visibility", "hidden": hidden, "request_id": id}).to_string())
    };
    quiet
        .socket
        .send(visibility(true, 2))
        .await
        .map_err(internal)?;
    let answer = next(&mut quiet.socket, 5).await;
    let before = channel.still(2, 5);
    tokio::time::sleep(Duration::from_secs(17)).await;
    let rendered = channel.still(2, 5) - before;
    run.expect(
        "a tab out of view is answered and not refreshed on the 15-second timer",
        answer
            .as_ref()
            .is_some_and(|frame| frame["type"] == "ack" && frame["request_id"] == 2)
            && rendered == 0,
        format!(
            "answer {:?}, renders in 17 s {rendered}",
            answer.as_ref().map(|frame| frame["type"].clone())
        ),
    );
    println!("== what the burst cost in session guards");
    // Each of Ada's refreshes passed one guard, and a guard is one scan of
    // `sessions`. The rest of the run up to here adds about 20 more. A guard
    // on every message would add Lee's and Other's merged wakes, as many
    // again each. Measured: 74 to 84 scans for 63 refreshes with the drop, 240
    // to 246 with the drop removed (Lee and Other still refreshed nobody).
    // Read at once instead, the same runs counted anything from 48 to 68,
    // and one run counted none: the scans had not been reported yet.
    // So the bound is twice Ada's refreshes and 30 for the rest of the run:
    // it holds however many refreshes the burst took.
    tokio::time::sleep(STATS_FLUSH.saturating_sub(burst_ended.elapsed())).await;
    let sessions = session_scans(db).await? - sessions_before;
    db.release();
    run.expect(
        "no other socket spent a session guard on the burst",
        (burst_refreshes..2 * burst_refreshes + 30).contains(&sessions),
        format!(
            "sessions scanned {sessions} times for {BURST} messages and Ada's {burst_refreshes} refreshes"
        ),
    );
    quiet
        .socket
        .send(visibility(false, 3))
        .await
        .map_err(internal)?;
    let answer = next(&mut quiet.socket, 5).await;
    let rendered = channel.still(2, 5) - before;
    run.expect(
        "back in view it is refreshed at once and answered with the page",
        answer
            .as_ref()
            .is_some_and(|frame| frame["type"] == "page" && frame["request_id"] == 3)
            && rendered == 1,
        format!(
            "answer {:?}, renders {rendered}",
            answer.as_ref().map(|frame| frame["type"].clone())
        ),
    );
    let before = channel.still(2, 5);
    tokio::time::sleep(Duration::from_secs(17)).await;
    let rendered = channel.still(2, 5) - before;
    let frame = next(&mut quiet.socket, 1).await;
    run.expect(
        "in view, the timer renders the unchanged page and sends nothing",
        rendered >= 1 && frame.is_none(),
        format!(
            "renders in 17 s {rendered}, frame {:?}",
            frame.as_ref().map(|frame| frame["type"].clone())
        ),
    );

    println!("== keep-alive");
    // Opened first and never read: it cannot answer a ping.
    let mut deaf = open(
        db,
        &addr,
        &host,
        "Other, a page that never answers",
        2,
        5,
        STILL_PATH,
    )
    .await?;
    let deaf_opened = Instant::now();
    let first = ping_within(&mut quiet.socket, 35).await;
    run.expect(
        "an open page is pinged within 35 seconds without sending anything",
        first.is_some(),
        format!("first ping after {:?}", first.map(|time| time.as_secs())),
    );
    let second = ping_within(&mut quiet.socket, 35).await;
    run.expect(
        "and pinged again, about 30 seconds later",
        second.is_some_and(|time| (25..=35).contains(&time.as_secs())),
        format!("next ping after {:?} s", second.map(|time| time.as_secs())),
    );
    // The answering page is read the whole time the other is left unread, so
    // its client goes on answering every ping.
    let unread = Duration::from_secs(100);
    while let Some(left) = unread.checked_sub(deaf_opened.elapsed()) {
        if ping_within(&mut quiet.socket, left.as_secs() + 1)
            .await
            .is_none()
        {
            break;
        }
    }
    tokio::time::sleep(unread.saturating_sub(deaf_opened.elapsed())).await;
    // Frames the server wrote before it gave up are still in the socket;
    // what counts is that the stream then ends instead of staying open.
    let mut pings = 0;
    let ended = loop {
        match tokio::time::timeout(Duration::from_secs(5), deaf.socket.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) => pings += 1,
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_)) | None) => break true,
            Err(_) => break false,
        }
    };
    run.expect(
        "a page that answers no ping is closed by the server at the third",
        ended && pings >= 2,
        format!("pings it was sent {pings}, closed {ended}"),
    );
    quiet
        .socket
        .send(visibility(true, 9))
        .await
        .map_err(internal)?;
    let answer = next(&mut quiet.socket, 5).await;
    run.expect(
        "the page that answers every ping is still open and answers",
        answer
            .as_ref()
            .is_some_and(|frame| frame["type"] == "ack" && frame["request_id"] == 9),
        format!(
            "answer {:?}",
            answer.as_ref().map(|frame| frame["type"].clone())
        ),
    );

    println!();
    if run.failures == 0 {
        println!("every case behaved as documented");
        Ok(())
    } else {
        println!("{} case(s) failed", run.failures);
        Err(Error::Internal)
    }
}
