//! Module-owned page adapters. Web establishes access before calling an adapter.
//! Framing is presentation only: it never grants a capability or an identity.
pub use crate::upload::Uploads;
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

pub type PageFuture<'a, Error> = Pin<Box<dyn Future<Output = Result<PageBody, Error>> + Send + 'a>>;

pub struct PageRequest<'a, Context> {
    pub operation: &'static str,
    pub scope: Option<&'a Context>,
    pub path: &'a HashMap<String, String>,
    pub query: &'a HashMap<String, String>,
    pub body: &'a [u8],
    pub framed: bool,
    /// This request's unit of work (ADR 38): the one connection everything
    /// the page calls shares. Pass it down; never keep it in mounted state.
    pub db: &'a mut bilibi_database::Db,
}

/// The host chrome around a signed-in page. Most pages use the workspace;
/// reviews that must keep the person's attention use the credential-style
/// standalone layout while retaining the same guarded live transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageChrome {
    #[default]
    Workspace,
    StandaloneReview,
    /// The host's minimal document root for embedded pages.
    Framed,
}

/// HTML must be rendered/escaped by the owner. Enable live only with a mount adapter.
pub struct PageBody {
    pub html: String,
    pub live: bool,
    /// The document title when it names the record shown (a role's name, a
    /// query's name); `None` defers to `Page::title` for the operation. The
    /// host appends the product suffix, so a title never carries it.
    pub title: Option<String>,
}
pub trait Page<Context, Error>: Send + Sync {
    fn render<'a>(&'a self, request: PageRequest<'a, Context>) -> PageFuture<'a, Error>;
    /// The document title for a discovered page, when its owner supplies one:
    /// the page name alone (`"Roles"`); the host adds the brand's name
    /// (" · Bilibi" unless the installation set its own) and falls back to
    /// that name alone.
    fn title(&self, _operation: &str) -> Option<&'static str> {
        None
    }
    /// The one line under the page's title (the `Header` subtitle), when it is
    /// the same for every visit. Page search matches it after the page name, so
    /// a page is found by the words that describe it. Declare the text once as
    /// a `const` and pass it to both this and the `Header`. A line that names
    /// the installation (`Brand::product()`) is returned without the name.
    /// The walkthrough `apps/web/examples/page-search-descriptions.rs` opens
    /// every listed page and fails when one shows a fixed line it does not
    /// return here.
    fn description(&self, _operation: &str) -> Option<&'static str> {
        None
    }
    /// Plain task phrases people type in page search to find this page
    /// (`"change password"`, `"log a call"`, `"exchange rate"`). Matched
    /// alongside the page's names and description without changing what the
    /// search row shows. Keep `description` for the visible subtitle under the
    /// page title.
    fn keywords(&self, _operation: &str) -> &'static [&'static str] {
        &[]
    }
    /// The title retained behind a step-up cover. The default is the static
    /// document title; an owner may derive a more specific title only from
    /// route parameters, never by reading the protected record or store.
    fn step_up_title(&self, operation: &str, _path: &HashMap<String, String>) -> Option<String> {
        self.title(operation).map(str::to_owned)
    }
    /// Selects the host-owned chrome for this operation. This is presentation
    /// only; route access, CSRF and the owner's authorization are unchanged.
    fn chrome(&self, _operation: &str) -> PageChrome {
        PageChrome::Workspace
    }
    /// Controls the shell shows in its top bar, left of the bell, while this
    /// page is open. Buttons raise events to
    /// the page with `data-event`; the shell omits them from a framed render.
    fn topbar_actions(&self, _operation: &str) -> Option<crate::Html> {
        None
    }
    /// An owner may finish an authorized HTTP action with a 303 redirect.
    /// The host calls this only after `render` succeeds; live updates use LiveBody.redirect.
    fn redirect(&self, _operation: &str) -> Option<&'static str> {
        None
    }

    /// Each mount creates independent state, including for two instances of a panel.
    fn mount<'a>(&'a self, _request: PageRequest<'a, Context>) -> MountFuture<'a, Context, Error> {
        Box::pin(async { Ok(None) })
    }
}
/// Registry service type (Web uses Tenancy Scope and Database Error): contribute its service ID in Route.service.
pub struct PageService<Context, Error>(pub Arc<dyn Page<Context, Error>>);

pub type MountFuture<'a, Context, Error> = Pin<
    Box<dyn Future<Output = Result<Option<Box<dyn LiveState<Context, Error>>>, Error>> + Send + 'a>,
>;
pub type LiveFuture<'a, Error> = Pin<Box<dyn Future<Output = Result<LiveBody, Error>> + Send + 'a>>;

/// Only the mounted owner decodes its events. The host never interprets business payloads.
pub enum LiveInput<'a> {
    Refresh,
    Params(&'a HashMap<String, String>),
    Event(&'a serde_json::Value),
}
pub struct LiveRequest<'a, Context> {
    pub scope: &'a Context,
    pub credential: &'a str,
    pub input: LiveInput<'a>,
    /// This event's unit of work (ADR 38), opened by the host for the event
    /// and dropped after it. Pass it down; never keep it in the state.
    pub db: &'a mut bilibi_database::Db,
}
#[derive(Default)]
pub struct LiveBody {
    pub html: String,
    /// Canonical query values; the host supplies the discovered route's path.
    pub query: HashMap<String, String>,
    /// The route path the page now answers at, when it moved between routes
    /// its own service and operation serve (the workspace opening a published
    /// layout at `/workspace/shared/{shared}`). The host resolves and guards it and
    /// refuses any other page's route; `None` keeps the mounted path.
    pub path: Option<String>,
    /// One-shot outcome notice for this reply (`Some((StatusKind::Error, ...))`
    /// for refusals and failures, `Some((StatusKind::Success, ...))` for
    /// completed writes, `Some((StatusKind::Info, ...))` for information).
    /// Take or clear it once sent so refreshes and unrelated actions never
    /// revive a stale notice.
    pub notice: Option<(crate::StatusKind, String)>,
    pub rows: usize,
    /// A full browser navigation instead of installing `html`, for a page that
    /// hands the person to an external callback (an OAuth client's redirect).
    pub redirect: Option<String>,
    /// The message the page `redirect` lands on shows. The host holds it for the visitor's next navigation to
    /// that path; set it only with a local `redirect` and word it as the source
    /// does (`Some((StatusKind::Success, "Company created.".into()))`).
    pub flash: Option<(crate::StatusKind, String)>,
    /// Pushes to browser hooks, dispatched after the patch as `window` events
    /// `bilibi:<name>` with `detail`. Names are fixed
    /// by the owner; a hook must ignore detail not addressed to its element.
    pub events: Vec<(&'static str, serde_json::Value)>,
}

impl LiveBody {
    /// Place the host's extra panel targets below the page the owner already
    /// rendered. Only the escaped page body crosses the markup boundary.
    pub fn append_panels(&mut self, panels: &[PanelSpec]) -> askama::Result<()> {
        use askama::Template;
        if !panels.is_empty() {
            let panel_ids: Vec<_> = panels.iter().map(|spec| spec.id.as_str()).collect();
            self.html = crate::LivePanelStack {
                parts: &[crate::Html::raw(std::mem::take(&mut self.html))],
                panel_ids: &panel_ids,
            }
            .render()?;
        }
        Ok(())
    }
}

/// Server-owned child mounts. Client events cannot pick an arbitrary embed/service.
/// `id` must name the HTML element containing this panel's complete fragment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelSpec {
    pub id: String,
    pub embed: String,
    pub path: HashMap<String, String>,
    pub query: HashMap<String, String>,
}

impl PanelSpec {
    pub const MAX_PER_PAGE: usize = 32;
}

/// Broadcast after commit. None means tenant-wide; Some(user) means recipient-only.
#[derive(Clone, Debug)]
pub struct Change {
    pub tenant: i64,
    pub user: Option<i64>,
}
pub struct Subscription {
    pub receiver: tokio::sync::broadcast::Receiver<Change>,
}
/// State and subscriptions are dropped on navigation/disconnect. Every call receives
/// freshly guarded scope. Background refresh never records session activity.
pub trait LiveState<Context, Error>: Send {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Context>) -> LiveFuture<'a, Error>;
    /// A page panel may own a stable, non-overlapping query namespace ending
    /// in `_`. Web restores it through Params and merges only its prefixed
    /// LiveBody.query keys into the parent address. Empty keeps local state.
    /// Shell panels never own the page's query.
    fn query_prefix(&self) -> &str {
        ""
    }
    fn panels(&self) -> Vec<PanelSpec> {
        Vec::new()
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        Vec::new()
    }
    /// The file inputs this state accepts: the
    /// [`Uploads`] it declared at mount, which the host fills from the
    /// browser's frames and the owner consumes in the event that acts on the
    /// files. `None` refuses every upload aimed at this state.
    fn uploads(&mut self) -> Option<&mut Uploads> {
        None
    }
}
