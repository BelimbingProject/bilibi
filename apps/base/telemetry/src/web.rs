//! The pages (`base/telemetry.pages`): `/system/machines` lists the machines
//! and the brokers, `/system/machines/{id}` one machine's values and
//! `/system/machines/metrics/{id}` one value over time. Broker changes go
//! through the `base.telemetry.broker.*` contracts agents call.
mod detail;
mod index;

use crate::{records::MachineStatus, Telemetry};
use askama::Template;
use bilibi_agent_api::page::PageContracts;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_locale::Locales;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest},
    Badge, BadgeKind, FlashMap, Html, Instant, InstantView, StatusKind, NO_FLASH,
};
use std::{sync::Arc, time::SystemTime};

pub(crate) const INDEX: &str = "/system/machines";
pub(crate) const MACHINE: &str = "/system/machines/{id}";
pub(crate) const METRIC: &str = "/system/machines/metrics/{id}";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub telemetry: Arc<Telemetry>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
}

impl Pages {
    async fn context(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<DisplayContext> {
        let locale = self.locales.resolve(client, scope, None).await?.locale;
        self.display.display(client, scope, None, locale).await
    }
}

#[derive(Template)]
#[template(path = "page.html")]
struct View<'a> {
    id: &'a str,
    flash: FlashMap<'a>,
    parts: Vec<Html>,
}

type Flash = Option<(StatusKind, String)>;

fn view(id: &str, flash: &Flash, parts: Vec<Html>) -> Result<String> {
    View {
        id,
        flash: flash_map(flash),
        parts,
    }
    .render()
    .map_err(|_| Error::Internal)
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

fn flash_map(flash: &Flash) -> FlashMap<'_> {
    let mut map = NO_FLASH;
    if let Some((kind, message)) = flash {
        match kind {
            StatusKind::Success => map.success = message,
            StatusKind::Error => map.error = message,
            StatusKind::Warning => map.warning = message,
            StatusKind::Info => map.info = message,
        }
    }
    map
}

/// The shared dismiss, kept for every page that shows a flash.
fn clear_flash(flash: &mut Flash, key: Option<&str>) {
    if flash
        .as_ref()
        .is_some_and(|(kind, _)| Some(kind.name()) == key)
    {
        *flash = None;
    }
}

fn instant(display: &DisplayContext, at: SystemTime) -> Result<Html> {
    let at = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let rendered = display.render(at, Format::DateTime, Precision::Second);
    let mut instant = Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    );
    instant.precision = "second";
    render(InstantView {
        id: "",
        instant: &instant,
    })
}

fn machine_badge(status: MachineStatus) -> Result<Html> {
    let (kind, text) = match status {
        MachineStatus::Online => (BadgeKind::Success, "Online"),
        MachineStatus::Offline => (BadgeKind::Warning, "Offline"),
        MachineStatus::Unknown => (BadgeKind::Neutral, "No connection"),
    };
    render(Badge::status(kind, text))
}

/// A value and its unit as one text.
/// A metric's value as a person reads it. `datatype` is Sparkplug's.
fn measurement(value: Option<&str>, datatype: i32, unit: &str) -> String {
    const BOOLEAN: i32 = 11;
    match value {
        None => "—".into(),
        Some(value) if datatype == BOOLEAN => if value == "true" { "Yes" } else { "No" }.into(),
        Some(value) if unit.is_empty() => value.to_owned(),
        Some(value) => format!("{value} {unit}"),
    }
}

impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        if operation == "index" {
            &["mqtt broker", "machine telemetry", "sparkplug"]
        } else {
            &[]
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Machines")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let id = || -> Result<i64> {
                request
                    .path
                    .get("id")
                    .and_then(|id| id.parse().ok())
                    .ok_or(Error::NotFound)
            };
            let (html, title) = match request.operation {
                "index" => (
                    index::Index::new(self.clone(), request.query, request.framed)?
                        .render(request.db, scope)
                        .await?,
                    None,
                ),
                "machine" => {
                    let mut page = detail::MachinePage::new(
                        self.clone(),
                        id()?,
                        request.query,
                        request.framed,
                    )?;
                    let html = page.render(request.db, scope).await?;
                    (html, Some(page.title))
                }
                "metric" => {
                    let mut page = detail::MetricPage::new(self.clone(), id()?, request.query)?;
                    let html = page.render(request.db, scope).await?;
                    (html, Some(page.title))
                }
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
            let id = || -> Result<i64> {
                request
                    .path
                    .get("id")
                    .and_then(|id| id.parse().ok())
                    .ok_or(Error::NotFound)
            };
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "index" => Box::new(index::Index::new(
                    self.clone(),
                    request.query,
                    request.framed,
                )?),
                "machine" => Box::new(detail::MachinePage::new(
                    self.clone(),
                    id()?,
                    request.query,
                    request.framed,
                )?),
                "metric" => Box::new(detail::MetricPage::new(self.clone(), id()?, request.query)?),
                _ => return Ok(None),
            };
            Ok(Some(state))
        })
    }
}
