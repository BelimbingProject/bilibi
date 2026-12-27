//! The `/dashboard` page and its mounted state.
//!
//! The page owns the arrangement and nothing else. Each visible entry is a
//! server-declared panel (`LiveState::panels`) that Web mounts from the entry's
//! discovered embed, so this module names no owner and reads no owner's data.
//! Every update re-derives the arrangement from storage and a freshly guarded
//! scope: an entry whose capability is gone leaves the page (and its panel state
//! is dropped by Web) while its siblings keep running, and returns in its stored
//! place when the capability does. Providers recheck placed entries on every
//! update, but offer unplaced entries only in Customize.
use crate::arrangement::{Arrangement, Arrangements, MAX_PANELS};
use crate::{Item, PanelArgs, LAYOUT, SECTIONS};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PanelSpec,
    },
    ActionLink, Alert, Button, ButtonVariant, Cluster, FlashMap, Html, IconButton, StatusKind,
    NO_FLASH,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

struct Core {
    arrangements: Arc<Arrangements>,
    writer: Arc<dyn ArrangementWriter>,
}
pub type ArrangementWrite<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;

pub trait ArrangementWriter: Send + Sync {
    fn set<'a>(
        &'a self,
        request: &'a mut LiveRequest<'_, Scope>,
        event: &'a str,
        input: Value,
    ) -> ArrangementWrite<'a>;
    fn restore<'a>(
        &'a self,
        request: &'a mut LiveRequest<'_, Scope>,
        event: &'a str,
        input: Value,
    ) -> ArrangementWrite<'a>;
}

pub struct DashboardPage(Arc<Core>);
impl DashboardPage {
    pub fn new(arrangements: Arc<Arrangements>, writer: Arc<dyn ArrangementWriter>) -> Self {
        Self(Arc::new(Core {
            arrangements,
            writer,
        }))
    }
}

impl Core {
    async fn arrangement(&self, db: &Db, scope: &Scope, offers: bool) -> Result<Arrangement> {
        let client = db.get().await?;
        self.arrangements
            .arrangement(client, scope, offers, &[])
            .await
    }

    async fn persist(
        &self,
        request: &mut LiveRequest<'_, Scope>,
        region: (&str, &str),
        entries: &[Item],
    ) -> Result<()> {
        let LiveInput::Event(value) = request.input else {
            return Err(Error::Internal);
        };
        let event = value["type"].as_str().ok_or(Error::Invalid)?;
        let (region, version) = region;
        let region = if region == LAYOUT { "grid" } else { "sections" };
        let ids: Vec<_> = entries.iter().map(|item| &item.id).collect();
        self.writer
            .set(
                request,
                event,
                json!({"region":region,"version":version,"entry_ids":ids}),
            )
            .await
    }

    async fn restore(
        &self,
        request: &mut LiveRequest<'_, Scope>,
        region: (&str, &str),
    ) -> Result<()> {
        let LiveInput::Event(value) = request.input else {
            return Err(Error::Internal);
        };
        let event = value["type"].as_str().ok_or(Error::Invalid)?;
        let (region, version) = region;
        let region = if region == LAYOUT { "grid" } else { "sections" };
        self.writer
            .restore(request, event, json!({"region":region,"version":version}))
            .await
    }
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    ToggleLayoutEdit,
    AddWidget {
        id: String,
    },
    RemoveWidget {
        id: String,
    },
    MoveUp {
        id: String,
    },
    MoveDown {
        id: String,
    },
    /// The drag hook pushes the DOM order after a drop. The browser is not the
    /// source of truth: an order that is not exactly a permutation of the
    /// current ids is ignored, never persisted.
    ReorderWidgets {
        ids: Vec<String>,
    },
    AddSection {
        id: String,
    },
    RemoveSection {
        id: String,
    },
    MoveSectionUp {
        id: String,
    },
    MoveSectionDown {
        id: String,
    },
    ResetLayout,
    #[serde(rename = "clear-flash")]
    ClearFlash {
        key: String,
    },
}

struct Dash {
    core: Arc<Core>,
    editing: bool,
    flash: Option<(StatusKind, String)>,
    specs: Vec<PanelSpec>,
}
impl Dash {
    fn new(core: &Arc<Core>) -> Self {
        Self {
            core: core.clone(),
            editing: false,
            flash: None,
            specs: Vec::new(),
        }
    }
    async fn event(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        arrangement: &mut Arrangement,
        event: Event,
    ) -> Result<()> {
        let grid_version = arrangement.version(request.scope, LAYOUT);
        let section_version = arrangement.version(request.scope, SECTIONS);
        let grid = (LAYOUT, grid_version.as_str());
        let sections = (SECTIONS, section_version.as_str());
        match event {
            Event::ToggleLayoutEdit => self.editing = !self.editing,
            Event::ClearFlash { key } => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| kind.name() == key)
                {
                    self.flash = None;
                }
            }
            Event::AddWidget { .. } | Event::AddSection { .. } if full(arrangement) => {
                self.flash = Some((
                    StatusKind::Error,
                    format!("A dashboard holds at most {MAX_PANELS} panels. Remove one first."),
                ));
            }
            Event::AddWidget { id } => {
                self.add(
                    request,
                    grid,
                    &mut arrangement.grid,
                    &arrangement.spare_grid,
                    &id,
                )
                .await?
            }
            Event::AddSection { id } => {
                self.add(
                    request,
                    sections,
                    &mut arrangement.sections,
                    &arrangement.spare_sections,
                    &id,
                )
                .await?
            }
            Event::RemoveWidget { id } => {
                self.remove(
                    request,
                    grid,
                    &mut arrangement.grid,
                    &id,
                    Some("Widget removed."),
                )
                .await?
            }
            Event::RemoveSection { id } => {
                self.remove(request, sections, &mut arrangement.sections, &id, None)
                    .await?
            }
            Event::MoveUp { id } => {
                self.step(request, grid, &mut arrangement.grid, &id, -1)
                    .await?
            }
            Event::MoveDown { id } => {
                self.step(request, grid, &mut arrangement.grid, &id, 1)
                    .await?
            }
            Event::MoveSectionUp { id } => {
                self.step(request, sections, &mut arrangement.sections, &id, -1)
                    .await?
            }
            Event::MoveSectionDown { id } => {
                self.step(request, sections, &mut arrangement.sections, &id, 1)
                    .await?
            }
            Event::ResetLayout => {
                let mut regions = [grid, sections];
                if arrangement.stored_excess(SECTIONS) > arrangement.stored_excess(LAYOUT) {
                    regions.reverse();
                }
                let mut reset = false;
                for region in regions {
                    if arrangement.is_customised_region(region.0) {
                        self.core.restore(request, region).await?;
                        reset = true;
                    }
                }
                if reset {
                    self.flash = Some((
                        StatusKind::Success,
                        "Dashboard layout reset to default.".into(),
                    ));
                }
            }
            Event::ReorderWidgets { ids } => {
                let current = &arrangement.grid;
                let mut sorted: Vec<_> = ids.iter().map(String::as_str).collect();
                sorted.sort_unstable();
                sorted.dedup();
                let mut known: Vec<_> = current.iter().map(|w| w.id.as_str()).collect();
                known.sort_unstable();
                if sorted.len() == ids.len() && sorted == known {
                    let reordered: Vec<_> = ids
                        .iter()
                        .filter_map(|id| current.iter().find(|w| &w.id == id))
                        .cloned()
                        .collect();
                    if reordered
                        .iter()
                        .map(|w| &w.id)
                        .ne(current.iter().map(|w| &w.id))
                    {
                        self.core.persist(request, grid, &reordered).await?;
                        arrangement.grid = reordered;
                    }
                }
            }
        }
        Ok(())
    }
    async fn add(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        region: (&str, &str),
        placed: &mut Vec<Item>,
        spare: &[Item],
        id: &str,
    ) -> Result<()> {
        // A stale or forged id changes nothing.
        let Some(widget) = spare.iter().find(|w| w.id == id) else {
            return Ok(());
        };
        let mut next = placed.clone();
        next.push(widget.clone());
        self.core.persist(request, region, &next).await?;
        *placed = next;
        self.flash = Some((
            StatusKind::Success,
            format!("{} added to dashboard.", widget.label),
        ));
        Ok(())
    }
    async fn remove(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        region: (&str, &str),
        placed: &mut Vec<Item>,
        id: &str,
        message: Option<&str>,
    ) -> Result<()> {
        let Some(at) = placed.iter().position(|w| w.id == id) else {
            return Ok(());
        };
        let mut next = placed.clone();
        let widget = next.remove(at);
        self.core.persist(request, region, &next).await?;
        *placed = next;
        self.flash = Some((
            StatusKind::Success,
            message.map_or_else(
                || format!("{} removed from dashboard.", widget.label),
                str::to_owned,
            ),
        ));
        Ok(())
    }
    async fn step(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        region: (&str, &str),
        placed: &mut Vec<Item>,
        id: &str,
        direction: isize,
    ) -> Result<()> {
        let Some(at) = placed.iter().position(|w| w.id == id) else {
            return Ok(());
        };
        let Some(to) = at
            .checked_add_signed(direction)
            .filter(|to| *to < placed.len())
        else {
            return Ok(());
        };
        let mut next = placed.clone();
        next.swap(at, to);
        self.core.persist(request, region, &next).await?;
        *placed = next;
        Ok(())
    }
}

fn full(arrangement: &Arrangement) -> bool {
    arrangement.grid.len() + arrangement.sections.len() + arrangement.hidden >= MAX_PANELS
}

struct Placed<'a> {
    id: &'a str,
    label: &'a str,
    panel: String,
    /// Declared size (`small`, `medium`, `large`); ignored by full-width sections.
    size: &'static str,
}
fn placed(entries: &[Item]) -> Vec<Placed<'_>> {
    entries
        .iter()
        .map(|w| Placed {
            id: &w.id,
            label: &w.label,
            panel: crate::panel_id(&w.id),
            size: w.size.name(),
        })
        .collect()
}
struct Spare<'a> {
    id: &'a str,
    label: &'a str,
}
fn spare(entries: &[Item]) -> Vec<Spare<'_>> {
    entries
        .iter()
        .map(|w| Spare {
            id: &w.id,
            label: &w.label,
        })
        .collect()
}
/// The one wording for a region the account may not see.
fn withheld_wording(capabilities: &[&str]) -> String {
    match capabilities {
        [only] => format!("see the dashboard widgets, each of which needs {only}"),
        [rest @ .., last] => format!(
            "see the dashboard widgets; each widget needs its own permission, and these widgets use {} and {last}",
            rest.join(", ")
        ),
        [] => "see the dashboard widgets".into(),
    }
}

const DESK_MANAGE: &str = "admin.user.desk.manage";
const USER_VIEW: &str = "admin.user.view";
const USER_LIST: &str = "admin.user.list";

/// Where a deskless administrator can add a desk (their own user page when they
/// may open it, else the Users list).
async fn desk_setup_href(db: &Db, scope: &Scope) -> Result<Option<String>> {
    if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff
        || scope.current_company().is_some()
    {
        return Ok(None);
    }
    let client = db.get().await?;
    if !bilibi_authz::holds_proof(&**client, scope, DESK_MANAGE).await? {
        return Ok(None);
    }
    if bilibi_authz::holds_proof(&**client, scope, USER_VIEW).await? {
        return Ok(Some(format!("/users/{}", scope.user())));
    }
    if bilibi_authz::holds_proof(&**client, scope, USER_LIST).await? {
        return Ok(Some("/users".to_owned()));
    }
    Ok(None)
}

impl Core {
    async fn missing_desks(&self, db: &Db, scope: &Scope) -> Result<Html> {
        use bilibi_ports::PortError;
        let client = db.get().await?;
        let count = match self
            .arrangements
            .ports
            .call::<_, i64>(&**client, scope, "core/user.missing_desks", &())
            .await
        {
            Ok(0) | Err(PortError::Unavailable(_) | PortError::Refused(Error::Forbidden)) => {
                return Ok(Html::EMPTY)
            }
            Ok(count) => count,
            Err(PortError::Refused(error)) => return Err(error),
            Err(PortError::Shape { .. }) => return Err(Error::Internal),
        };
        let label = if count == 1 {
            "1 active user has no desk".to_string()
        } else {
            format!("{count} active users have no desk")
        };
        let action = Html::render(&Button {
            href: "/users?resetRequested=without_desk",
            body: Html::text("Open Users"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let body = Html::render(&Cluster {
            parts: vec![Html::text(&label), action],
        })
        .map_err(|_| Error::Internal)?;
        Html::render(&Alert {
            id: "dashboard-missing-desks",
            kind: StatusKind::Error,
            body,
            ..Alert::default()
        })
        .map_err(|_| Error::Internal)
    }
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct View<'a> {
    subtitle: String,
    customize: Html,
    no_desk: Html,
    missing_desks: Html,
    editing: bool,
    flash: FlashMap<'a>,
    widgets: Vec<Placed<'a>>,
    sections: Vec<Placed<'a>>,
    spare_widgets: Vec<Spare<'a>>,
    spare_sections: Vec<Spare<'a>>,
    nothing_placed: bool,
    all_withheld: bool,
    withheld: String,
    catalogue_empty: bool,
    empty_action: Html,
}
fn render(
    scope: &Scope,
    editing: bool,
    flash: Option<&(StatusKind, String)>,
    arrangement: &Arrangement,
    no_desk_href: Option<&str>,
    missing_desks: Html,
) -> Result<String> {
    let mut messages = NO_FLASH;
    if let Some((kind, message)) = flash {
        match kind {
            StatusKind::Success => messages.success = message,
            StatusKind::Error => messages.error = message,
            StatusKind::Warning => messages.warning = message,
            StatusKind::Info => messages.info = message,
        }
    }
    let button = |id: &str, label: &str| {
        Html::render(&Button {
            variant: ButtonVariant::Secondary,
            id,
            event: "toggle_layout_edit",
            body: Html::text(label),
            ..Button::default()
        })
    };
    let render_error = |_| Error::Internal;
    let no_desk = if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
        && scope.current_company().is_none()
    {
        let body = if let Some(href) = no_desk_href {
            let mut html = Html::text("Your account has no desk yet. ");
            html.push(
                &Html::render(&ActionLink {
                    id: "dashboard-no-desk-action",
                    href,
                    body: Html::text("Add a desk"),
                    ..ActionLink::default()
                })
                .map_err(render_error)?,
            );
            html.push(&Html::text(" to work in a company."));
            html
        } else {
            Html::text("Your account has no desk yet. Ask your administrator for a desk.")
        };
        Html::render(&Alert {
            id: "dashboard-no-desk-notice",
            kind: StatusKind::Error,
            class: "",
            body,
        })
        .map_err(render_error)?
    } else {
        Html::EMPTY
    };
    let widgets_empty = arrangement.grid.is_empty();
    let spare_grid_empty = arrangement.spare_grid.is_empty() && !arrangement.provider_offers;
    View {
        subtitle: format!("{} · {}", scope.tenant_name, scope.user_name),
        customize: if editing {
            let mut actions = Html::EMPTY;
            if arrangement.is_customised() {
                actions.push(
                    &Html::render(&Button {
                        variant: ButtonVariant::Secondary,
                        id: "reset-layout",
                        event: "reset_layout",
                        working: "Resetting…",
                        body: Html::text("Reset layout"),
                        ..Button::default()
                    })
                    .map_err(render_error)?,
                );
            }
            actions.push(
                &Html::render(&IconButton {
                    id: "close-customize",
                    class: "icon-only",
                    event: "toggle_layout_edit",
                    ..IconButton::new("close", "Close")
                })
                .map_err(render_error)?,
            );
            actions
        } else {
            button("customize-layout", "Customise").map_err(render_error)?
        },
        no_desk,
        missing_desks,
        editing,
        flash: messages,
        widgets: placed(&arrangement.grid),
        sections: placed(&arrangement.sections),
        spare_widgets: spare(&arrangement.spare_grid),
        spare_sections: spare(&arrangement.spare_sections),
        nothing_placed: widgets_empty && !spare_grid_empty,
        all_withheld: widgets_empty && spare_grid_empty && !arrangement.catalogue_empty,
        withheld: withheld_wording(&arrangement.withheld),
        catalogue_empty: arrangement.catalogue_empty,
        empty_action: button("dashboard-widgets-customize", "Customise dashboard")
            .map_err(render_error)?,
    }
    .render()
    .map_err(render_error)
}

impl Page<Scope, Error> for DashboardPage {
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Dashboard")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            if request.operation != "index" || !request.query.is_empty() {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let arrangement = self.0.arrangement(db, scope, false).await?;
            let no_desk_href = desk_setup_href(db, scope).await?;
            Ok(PageBody {
                html: render(
                    scope,
                    false,
                    None,
                    &arrangement,
                    no_desk_href.as_deref(),
                    self.0.missing_desks(db, scope).await?,
                )?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Dash::new(&self.0));
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for Dash {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope;
            let mut arrangement = self
                .core
                .arrangement(request.db, scope, self.editing)
                .await?;
            let before = self.flash.clone();
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) if values.is_empty() => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    let event: Event =
                        serde_json::from_value(value.clone()).map_err(|_| Error::Invalid)?;
                    match self.event(&mut request, &mut arrangement, event).await {
                        Ok(()) => {}
                        Err(error) if error.is_conflict() => {
                            self.flash =
                                Some((StatusKind::Error, bilibi_ui::stale_record().into()));
                        }
                        Err(Error::Forbidden) if scope.impersonator().is_some() => {
                            self.flash = Some((
                                StatusKind::Error,
                                "Only the account holder can change this dashboard.".into(),
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                    // Re-read so what was removed is offered again at once,
                    // not after the next refresh.
                    arrangement = self
                        .core
                        .arrangement(request.db, scope, self.editing)
                        .await?;
                }
            }
            self.specs = arrangement
                .grid
                .iter()
                .chain(&arrangement.sections)
                .map(|widget| PanelArgs::spec(widget, self.editing))
                .collect();
            // The status region announces a message once, when it is new.
            let notice = match &self.flash {
                Some((StatusKind::Success, message)) if self.flash != before => {
                    Some((StatusKind::Success, message.clone()))
                }
                _ => None,
            };
            let no_desk_href = desk_setup_href(request.db, scope).await?;
            Ok(LiveBody {
                html: render(
                    scope,
                    self.editing,
                    self.flash.as_ref(),
                    &arrangement,
                    no_desk_href.as_deref(),
                    self.core.missing_desks(request.db, scope).await?,
                )?,
                notice,
                rows: arrangement.grid.len() + arrangement.sections.len(),
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        self.specs.clone()
    }
}
