//! The open workspace where a person's AI chat tile is showing.
//!
//! The show-page operation asks this registry to move that workspace. The
//! registry is process-local, the same limit as other live wakes: a workspace
//! open on another process is not a target. One person has one current
//! workspace, the latest tab that mounted `/workspace`.
use crate::layout::page_path;
use bilibi_module_registry::contributions::Viewer;
use bilibi_ui::page::{Change, Subscription};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// The existing tile's share when the chat opens beside a page.
pub(crate) const BESIDE_SHARE: f64 = 0.68;

const MAX_QUEUED: usize = 8;
const STANDALONE_TTL: Duration = Duration::from_secs(30 * 60);
const STANDALONE_CAP: usize = 4_096;

/// Where the bot asked the page to appear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Replace the main tile. Only after the person asked to be shown a page.
    Main,
    /// Open a new tile.
    Tile,
    /// Offer a Show link in the chat. The workspace does not move.
    Link,
}

/// Whether this person may open `path` in a tile, by the same route access a
/// tile checks when it loads. Display only: the workspace checks again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Open,
    Forbidden,
    Unserved,
}

/// What [`deliver`] did with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The chat window accepted it. `place` is `main`, `tile` or `link`.
    Accepted { place: &'static str },
    /// No workspace with the chat tile is open for this person.
    NoWindow,
}

/// A page the bot offered as a Show link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: u64,
    pub path: String,
}

/// A move waiting for the workspace's next refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued {
    pub path: String,
    pub place: &'static str,
    pub anchor: String,
}

struct Command {
    path: String,
    place: &'static str,
    anchor: String,
}

/// One tile currently mounted in a person's tiled workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileRef {
    pub id: String,
    pub path: String,
    pub title: String,
    pub focused: bool,
}

/// The page a person is currently viewing, either in an open workspace or on a
/// standalone browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentView {
    pub path: String,
    pub company: Option<i64>,
    pub in_workspace: bool,
    pub open_tiles: Vec<TileRef>,
}

struct Window {
    generation: u64,
    company: Option<i64>,
    paths: Vec<String>,
    tiles: Vec<TileRef>,
    commands: VecDeque<Command>,
    offers: VecDeque<Offer>,
    next_offer: u64,
}

struct StandalonePage {
    path: String,
    company: Option<i64>,
    at: Instant,
}

/// The workspace tab that registered. Dropping it removes the window only
/// when a newer tab has not replaced it.
///
/// `/workspace` holds one while the page is mounted. A walkthrough holds one
/// to prove the show-page operation without a browser socket. The registry is
/// process-local: a workspace on another process is not a target.
pub struct Desk {
    key: (i64, i64),
    generation: u64,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static WINDOWS: OnceLock<Mutex<HashMap<(i64, i64), Window>>> = OnceLock::new();
static STANDALONE: OnceLock<Mutex<HashMap<(i64, i64), StandalonePage>>> = OnceLock::new();
static WAKE: OnceLock<broadcast::Sender<Change>> = OnceLock::new();
static VIEW: OnceLock<broadcast::Sender<Change>> = OnceLock::new();

fn windows() -> &'static Mutex<HashMap<(i64, i64), Window>> {
    WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn standalone() -> &'static Mutex<HashMap<(i64, i64), StandalonePage>> {
    STANDALONE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn wake() -> &'static broadcast::Sender<Change> {
    WAKE.get_or_init(|| broadcast::channel(64).0)
}

fn view() -> &'static broadcast::Sender<Change> {
    VIEW.get_or_init(|| broadcast::channel(64).0)
}

/// Wakes [`subscribe_view`] when `(tenant, user)` turns to another page.
fn viewed((tenant, user): (i64, i64), before: Option<String>, after: Option<String>) {
    if before != after {
        let _ = view().send(Change {
            tenant,
            user: Some(user),
        });
    }
}

fn pathname(path: &str) -> String {
    path.split(['?', '#']).next().unwrap_or(path).to_owned()
}

/// The page [`current_view`] answers with for these tiles.
fn shown(tiles: &[TileRef]) -> Option<String> {
    let mut pages = tiles
        .iter()
        .filter(|tile| page_target(&tile.path) && !ignored_context_page(&tile.path));
    let first = pages.clone().next();
    pages
        .find(|tile| tile.focused)
        .or(first)
        .map(|tile| pathname(&tile.path))
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<(i64, i64), Window>> {
    windows()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn lock_standalone() -> std::sync::MutexGuard<'static, HashMap<(i64, i64), StandalonePage>> {
    standalone()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn ignored_context_page(path: &str) -> bool {
    let pathname = path.split(['?', '#']).next().unwrap_or(path);
    [
        "/workspace",
        "/ai/chat",
        "/oauth",
        "/ai/reviews",
        "/ai/confirm",
    ]
    .iter()
    .any(|prefix| under_anchor(pathname, prefix))
}

/// Records the standalone page `(tenant, user, company)` is currently viewing.
/// Workspace, chat, OAuth, review and confirmation pages are ignored so the
/// last real work page stays known.
pub fn note_page(tenant: i64, user: i64, company: Option<i64>, path_with_query: &str) {
    if !page_target(path_with_query) || ignored_context_page(path_with_query) {
        return;
    }
    let now = Instant::now();
    let mut guard = lock_standalone();
    if guard.len() >= STANDALONE_CAP && !guard.contains_key(&(tenant, user)) {
        guard.retain(|_, entry| now.saturating_duration_since(entry.at) <= STANDALONE_TTL);
        if guard.len() >= STANDALONE_CAP {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| *key)
            {
                guard.remove(&oldest);
            }
        }
    }
    let before = guard.insert(
        (tenant, user),
        StandalonePage {
            path: path_with_query.to_owned(),
            company,
            at: now,
        },
    );
    drop(guard);
    viewed(
        (tenant, user),
        before.map(|page| pathname(&page.path)),
        Some(pathname(path_with_query)),
    );
}

/// The page `(tenant, user)` is currently viewing. Prefers the focused
/// non-chat tile of an open workspace (falling back to the first non-chat
/// tile), then the latest standalone page seen in this process.
pub fn current_view(tenant: i64, user: i64, anchor: &str) -> Option<CurrentView> {
    {
        let guard = lock();
        if let Some(window) = guard.get(&(tenant, user)) {
            let open_tiles: Vec<TileRef> = window
                .tiles
                .iter()
                .filter(|tile| {
                    page_target(&tile.path)
                        && !under_anchor(&tile.path, anchor)
                        && !ignored_context_page(&tile.path)
                })
                .cloned()
                .collect();
            if let Some(chosen) = open_tiles
                .iter()
                .find(|tile| tile.focused)
                .or_else(|| open_tiles.first())
            {
                return Some(CurrentView {
                    path: chosen.path.clone(),
                    company: window.company,
                    in_workspace: true,
                    open_tiles,
                });
            }
        }
    }
    let guard = lock_standalone();
    let entry = guard.get(&(tenant, user))?;
    if entry.at.elapsed() > STANDALONE_TTL {
        return None;
    }
    Some(CurrentView {
        path: entry.path.clone(),
        company: entry.company,
        in_workspace: false,
        open_tiles: Vec::new(),
    })
}

/// A tile path is the chat page, or a conversation under it.
pub fn under_anchor(path: &str, anchor: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    !anchor.is_empty() && (path == anchor || path.starts_with(&format!("{anchor}/")))
}

/// Whether `path` is a framed page this viewer may open.
pub fn admit_page(
    capabilities: &BTreeSet<&'static str>,
    operator: bool,
    owner: bool,
    path: &str,
) -> Admit {
    let Ok(layouts) = crate::agent::layouts() else {
        return Admit::Unserved;
    };
    let Some(route) = layouts.route(path).filter(|route| route.framed) else {
        return Admit::Unserved;
    };
    let viewer = Viewer {
        capabilities,
        operator,
        owner,
    };
    if route.access.admits(&viewer) {
        Admit::Open
    } else {
        Admit::Forbidden
    }
}

/// A same-origin page path a tile can show. The workspace itself is not one.
pub fn page_target(path: &str) -> bool {
    page_path(path)
        && path.len() <= 2048
        && path != "/workspace"
        && !path.starts_with("/workspace/")
}

impl Desk {
    /// Registers this tab as the person's current workspace.
    ///
    /// `paths` are the tile paths. A window is a chat window when one path is
    /// `/ai/chat` or a page under it.
    pub fn attach(tenant: i64, user: i64, paths: &[String]) -> Self {
        let tiles = paths
            .iter()
            .enumerate()
            .map(|(idx, path)| TileRef {
                id: format!("t{idx}"),
                path: path.clone(),
                title: String::new(),
                focused: idx == 0,
            })
            .collect();
        Self::attach_tiles(tenant, user, None, tiles)
    }

    /// Registers this tab with full tile metadata (ids, paths, titles and focus)
    /// and the active company scope.
    pub fn attach_tiles(tenant: i64, user: i64, company: Option<i64>, tiles: Vec<TileRef>) -> Self {
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let paths = tiles.iter().map(|tile| tile.path.clone()).collect();
        let after = shown(&tiles);
        let before = lock().insert(
            (tenant, user),
            Window {
                generation,
                company,
                paths,
                tiles,
                commands: VecDeque::new(),
                offers: VecDeque::new(),
                next_offer: 1,
            },
        );
        viewed(
            (tenant, user),
            before.and_then(|window| shown(&window.tiles)),
            after,
        );
        Self {
            key: (tenant, user),
            generation,
        }
    }

    pub(crate) fn sync_tiles(&self, company: Option<i64>, tiles: Vec<TileRef>) {
        let mut guard = lock();
        let Some(window) = guard
            .get_mut(&self.key)
            .filter(|window| window.generation == self.generation)
        else {
            return;
        };
        let (before, after) = (shown(&window.tiles), shown(&tiles));
        window.company = company;
        window.paths = tiles.iter().map(|tile| tile.path.clone()).collect();
        window.tiles = tiles;
        drop(guard);
        viewed(self.key, before, after);
    }

    /// The next move for this tab, if it is still the current one.
    pub(crate) fn take(&self) -> Option<Queued> {
        let mut guard = lock();
        let window = guard.get_mut(&self.key)?;
        if window.generation != self.generation {
            return None;
        }
        window.commands.pop_front().map(|command| Queued {
            path: command.path,
            place: command.place,
            anchor: command.anchor,
        })
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let mut guard = lock();
        if guard
            .get(&self.key)
            .is_some_and(|window| window.generation == self.generation)
        {
            guard.remove(&self.key);
        }
    }
}

/// Asks the workspace that has the chat tile open to show `path`.
///
/// `anchor` is the chat page (`/ai/chat`). A window counts only when one of
/// its tiles is that page or a page under it. `NoWindow` is the answer when
/// none is open: the caller says so, and does not treat it as a fault.
pub fn deliver(tenant: i64, user: i64, anchor: &str, path: &str, place: Place) -> Delivery {
    let mut guard = lock();
    let Some(window) = guard.get_mut(&(tenant, user)) else {
        return Delivery::NoWindow;
    };
    if !window.paths.iter().any(|tile| under_anchor(tile, anchor)) {
        return Delivery::NoWindow;
    }
    let only_chat = window.paths.iter().all(|tile| under_anchor(tile, anchor));
    let place = match place {
        Place::Link => "link",
        Place::Tile => "tile",
        Place::Main if only_chat => "tile",
        Place::Main => "main",
    };
    if place == "link" {
        let id = window.next_offer;
        window.next_offer = window.next_offer.saturating_add(1);
        window.offers.push_back(Offer {
            id,
            path: path.to_owned(),
        });
        while window.offers.len() > MAX_QUEUED {
            window.offers.pop_front();
        }
    } else {
        window.commands.push_back(Command {
            path: path.to_owned(),
            place,
            anchor: anchor.to_owned(),
        });
        while window.commands.len() > MAX_QUEUED {
            window.commands.pop_front();
        }
    }
    drop(guard);
    let _ = wake().send(Change {
        tenant,
        user: Some(user),
    });
    Delivery::Accepted { place }
}

/// Show links waiting in the chat. They stay until a newer offer replaces them.
pub fn offers(tenant: i64, user: i64) -> Vec<Offer> {
    lock()
        .get(&(tenant, user))
        .map(|window| window.offers.iter().cloned().collect())
        .unwrap_or_default()
}

/// The next move, without taking it. The workspace takes it on refresh.
pub fn queued(tenant: i64, user: i64) -> Option<Queued> {
    lock().get(&(tenant, user)).and_then(|window| {
        window.commands.front().map(|command| Queued {
            path: command.path.clone(),
            place: command.place,
            anchor: command.anchor.clone(),
        })
    })
}

/// Wakes the workspace and the chat page when a show request lands.
pub fn subscribe() -> Subscription {
    Subscription {
        receiver: wake().subscribe(),
    }
}

/// Wakes the chat page when the person turns to another page, so it can name
/// the record the next message is about ([`current_view`]).
pub fn subscribe_view() -> Subscription {
    Subscription {
        receiver: view().subscribe(),
    }
}
