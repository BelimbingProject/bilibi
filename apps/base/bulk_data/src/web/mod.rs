//! Administration › Bulk data has three histories: `/imports`, `/exports`,
//! and `/updates`. Upload and map files through `/imports/new` and
//! `/imports/{id}`, then follow their progress and row results. Export and
//! update results open at `/exports/{id}` and `/updates/{id}` respectively.
//!
//! Every write is a `base.bulk_data.*` contract (ADR 01), as agents call them,
//! except receiving the file: Artifacts takes the bytes outside a contract,
//! so the `receive` event is a listed allowance (`Pending::Temporary`).
mod detail;
mod export;
mod index;
mod new;
mod update;

use crate::{BulkData, Run, RunState, CREATE, VIEW};
use askama::Template;
use bilibi_agent_api::page::PageContracts;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{
        Access, Download, Method, PageWrites, Pending, Route, DOWNLOADS, PAGE_WRITES, ROUTES,
    },
    Contribution, Services,
};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{MountFuture, Page, PageBody, PageFuture, PageRequest},
    Badge, BadgeKind, FlashMap, Html, Instant, StatusKind, NO_FLASH,
};
use jiff::Timestamp;
use std::sync::Arc;

pub(crate) const PAGES: &str = "base/bulk_data.pages";
pub(crate) const FILES: &str = "base/bulk_data.files";
pub(crate) const TEMPLATES: &str = "base/bulk_data.templates";
pub(crate) const EXPORT_FILES: &str = "base/bulk_data.export-files";
pub(crate) const INDEX: &str = "/imports";
pub(crate) const EXPORTS: &str = "/exports";
pub(crate) const UPDATES: &str = "/updates";
const NEW: &str = "/imports/new";

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    views: Arc<bilibi_grid::PageViews>,
    bulk: Arc<BulkData>,
    contracts: Arc<PageContracts>,
    display: Arc<DisplayPolicy>,
    locales: Arc<Locales>,
    records: Arc<bilibi_records::Records>,
}

impl Pages {
    pub(crate) fn new(services: &Services) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            views: services.get(bilibi_grid::PAGE_VIEWS)?,
            bulk: services.get(crate::SERVICE)?,
            contracts: services.get(bilibi_agent_api::page::SERVICE)?,
            display: services.get("base/datetime.display")?,
            locales: services.get("base/locale.locales")?,
            records: services.get(bilibi_records::SERVICE)?,
        })
    }
    async fn display(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
    ) -> Result<DisplayContext> {
        let locale = self.locales.resolve(client, scope, None).await?.locale;
        self.display.display(client, scope, None, locale).await
    }
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

/// A confirmation: the shared confirm dialog.
#[derive(Template)]
#[template(
    source = r#"{% import "dialog.html" as dialog %}{% call dialog::confirm_dialog(id=id, consequence=consequence, detail=detail, confirm=confirm, working=working, confirm_event=confirm_event, cancel_event=cancel_event) %}{% endcall %}"#,
    ext = "html"
)]
struct Confirmation<'a> {
    id: &'a str,
    consequence: &'a str,
    detail: &'a str,
    confirm: &'a str,
    working: &'a str,
    confirm_event: &'a str,
    cancel_event: &'a str,
}

/// One Imports page: its flash, then its parts in order.
#[derive(Template)]
#[template(path = "bulk_data_page.html")]
struct View<'a> {
    id: &'a str,
    flash: FlashMap<'a>,
    parts: Vec<Html>,
}
fn view(id: &str, flash: &Option<(StatusKind, String)>, parts: Vec<Html>) -> Result<String> {
    let mut messages = NO_FLASH;
    if let Some((kind, message)) = flash {
        match kind {
            StatusKind::Success => messages.success = message,
            StatusKind::Error => messages.error = message,
            StatusKind::Warning => messages.warning = message,
            StatusKind::Info => messages.info = message,
        }
    }
    View {
        id,
        flash: messages,
        parts,
    }
    .render()
    .map_err(|_| Error::Internal)
}

/// Clears the flash when its own dismiss control asks.
fn dismiss(flash: &mut Option<(StatusKind, String)>, key: Option<&str>) {
    if flash
        .as_ref()
        .is_some_and(|(kind, _)| Some(kind.name()) == key)
    {
        *flash = None;
    }
}

fn instant(display: &DisplayContext, at: Timestamp) -> Instant {
    let rendered = display.render(at, Format::DateTime, Precision::Minute);
    Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    )
}

#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}{% call flex::instant(id=id, i=i) %}{% endcall %}"#,
    ext = "html"
)]
struct When<'a> {
    id: &'a str,
    i: Instant,
}
fn when(display: &DisplayContext, id: &str, at: Timestamp) -> Result<Html> {
    render(When {
        id,
        i: instant(display, at),
    })
}

/// The run's state as people read it.
fn status(run: &Run) -> Result<Html> {
    status_parts(run.state, run.stopped, run.held)
}

/// Why a held run waits, to finish "is waiting because ...": the reason Queue
/// held its job for.
fn held_because(reason: Option<&str>) -> &'static str {
    use bilibi_queue::AiConnectionEnd;
    match reason {
        Some(code) if code == AiConnectionEnd::Revoked.code() => {
            "the AI bot that started it was disconnected"
        }
        Some(code) if code == AiConnectionEnd::SwitchedOff.code() => {
            "the AI bot that started it was switched off"
        }
        _ => "AI Connect was turned off",
    }
}

/// Whether the run's current or latest pass writes records rather than checking them.
fn is_run(run: &Run) -> bool {
    run.pass == Some(crate::Pass::Run) || run.state == RunState::Running
}

fn status_parts(state: RunState, stopped: bool, held: bool) -> Result<Html> {
    render(match (state, stopped, held) {
        (_, _, true) => Badge::status(BadgeKind::Warning, "Held"),
        (_, true, _) => Badge::status(BadgeKind::Danger, "Stopped"),
        (RunState::Draft, _, _) => Badge::status(BadgeKind::Neutral, "To map"),
        (RunState::Previewing, _, _) => Badge::status(BadgeKind::Plain, "Checking"),
        (RunState::Previewed, _, _) => Badge::status(BadgeKind::Neutral, "Checked"),
        (RunState::Running, _, _) => Badge::status(BadgeKind::Plain, "Importing"),
        (RunState::Paused, _, _) => Badge::status(BadgeKind::Warning, "Paused"),
        (RunState::Completed, _, _) => Badge::status(BadgeKind::Success, "Imported"),
        (RunState::Undoing, _, _) => Badge::status(BadgeKind::Plain, "Undoing"),
        (RunState::Undone, _, _) => Badge::status(BadgeKind::Neutral, "Undo finished"),
        (RunState::Cancelled, _, _) => Badge::status(BadgeKind::Warning, "Cancelled"),
    })
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "index" | "exports" | "updates" => {
                index::History::operation(operation).and_then(index::History::description)
            }
            "new" => Some(new::DESCRIPTION),
            _ => None,
        }
    }
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "index" => &["import csv", "bulk import", "import results", "undo import"],
            "new" => &["import csv", "bulk import"],
            "exports" => &["export csv"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "index" | "exports" | "updates" => {
                index::History::operation(operation).map(index::History::title)
            }
            "new" => Some("New import"),
            "detail" => Some("Import"),
            "export" => Some("Export"),
            "update" => Some("Bulk update"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let (html, title) = match request.operation {
                operation @ ("index" | "exports" | "updates") => (
                    index::Index::new(
                        self.clone(),
                        index::History::operation(operation).ok_or(Error::NotFound)?,
                        request.query,
                        request.framed,
                    )?
                    .render(request.db, scope)
                    .await?,
                    None,
                ),
                "new" => (
                    new::Upload::new(self.clone(), request.query)
                        .render(request.db, scope)
                        .await?,
                    None,
                ),
                "detail" => {
                    let mut detail =
                        detail::Detail::new(self.clone(), request.path, request.query)?;
                    let html = detail.render(request.db, scope).await?;
                    (html, detail.title())
                }
                "export" => (
                    export::ExportPage::new(self.clone(), request.path)?
                        .render(request.db, scope)
                        .await?,
                    None,
                ),
                "update" => (
                    update::UpdatePage::new(
                        self.clone(),
                        request.path,
                        request.query,
                        request.framed,
                    )?
                    .render(request.db, scope)
                    .await?,
                    None,
                ),
                _ => return Err(Error::NotFound),
            };
            Ok(PageBody {
                html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(Some(match request.operation {
                operation @ ("index" | "exports" | "updates") => Box::new(index::Index::new(
                    self.clone(),
                    index::History::operation(operation).ok_or(Error::NotFound)?,
                    request.query,
                    request.framed,
                )?)
                    as Box<dyn bilibi_ui::page::LiveState<Scope, Error>>,
                "new" => Box::new(new::Upload::new(self.clone(), request.query)),
                "detail" => Box::new(detail::Detail::new(
                    self.clone(),
                    request.path,
                    request.query,
                )?),
                "export" => Box::new(export::ExportPage::new(self.clone(), request.path)?),
                "update" => Box::new(update::UpdatePage::new(
                    self.clone(),
                    request.path,
                    request.query,
                    request.framed,
                )?),
                _ => return Ok(None),
            }))
        })
    }
}

macro_rules! provenance {
    () => {
        crate::provenance!()
    };
}
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.index", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: INDEX, service: PAGES, operation: "index",
    access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.exports", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: EXPORTS, service: PAGES, operation: "exports",
    access: Access::Capability(crate::EXPORT_VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.updates", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: UPDATES, service: PAGES, operation: "updates",
    access: Access::Capability(crate::UPDATE_VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.new", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: NEW, service: PAGES, operation: "new",
    access: Access::Capability(CREATE), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.detail", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/imports/{id}", service: PAGES, operation: "detail",
    access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "base/bulk_data.failed-rows", provenance!(), &Download {
    path: "/imports/{id}/failed-rows", service: FILES, operation: "failed-rows", access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "base/bulk_data.template", provenance!(), &Download {
    path: "/imports/template", service: TEMPLATES, operation: "template", access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.export", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/exports/{id}", service: PAGES, operation: "export",
    access: Access::Capability(crate::EXPORT_VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/bulk_data.update", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/updates/{id}", service: PAGES, operation: "update",
    access: Access::Capability(crate::UPDATE_VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "base/bulk_data.export-file", provenance!(), &Download {
    path: "/exports/{id}/file", service: EXPORT_FILES, operation: "export-file", access: Access::Capability(crate::EXPORT_VIEW),
}) }
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("preview", "base.bulk_data.import.preview"),
        ("start", "base.bulk_data.import.start"),
        ("pause", "base.bulk_data.import.pause"),
        ("resume", "base.bulk_data.import.resume"),
        ("cancel", "base.bulk_data.import.cancel"),
        ("undo", "base.bulk_data.import.undo"),
        ("save_mapping", "base.bulk_data.mapping.save"),
        ("cancel_update", "base.bulk_data.update.cancel"),
    ],
    pending: Pending::Multiple(&[
        Pending::Temporary { events: &["receive"], reason: "Receiving a CSV stores it as a private artifact and opens its run: Artifacts takes bytes outside a contract, whose input is bounded at 1 MiB. Agent-supplied files come later (issue 133).", issue: "https://github.com/BelimbingProject/bilibi/issues/1011" },
        Pending::HumanOnly { events: &["resume_update"], reason: "Resuming a held AI-queued bulk update is browser-only." },
    ]),
}) }
