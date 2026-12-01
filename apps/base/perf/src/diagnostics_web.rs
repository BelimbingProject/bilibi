//! Operator-only diagnostics list and status-bar panel.
use crate::{
    diagnostics::{sort_rows, Provider, Row, PROVIDERS, PROVIDER_TIMEOUT, ROW_LIMIT},
    Recorder, MANAGE, VIEW,
};
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::Catalog;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, Subscription,
    },
    params, ActionLink, Alert, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card,
    ConfirmDialog, CopyTextButton, FlashGroup, FlashMap, FlexRow, FlexTable, Header, Html,
    InstantView, ListColumns, StatusKind, StatusbarPanel, StatusbarTag, TableEmpty,
};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

pub const DIAGNOSTICS_PATH: &str = "/system/diagnostics";
pub const DIAGNOSTICS_CLEAR: &str = "base.system_agent.diagnostics.clear";
const CLEAR_DENIED: &str = "You do not have permission to clear server diagnostics.";

pub type DiagnosticsWrite<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Page write seam implemented by `base/system_agent` so `/system/diagnostics`
/// executes through `PageContracts` while `base/perf` stays below `base/agent_api`.
pub trait DiagnosticsWriter: Send + Sync {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> DiagnosticsWrite<'a>;
}

#[derive(Clone)]
pub struct DiagnosticsPages {
    recorder: Arc<Recorder>,
    settings: Arc<bilibi_settings::Settings>,
    providers: Arc<Vec<&'static Provider>>,
    display: Arc<bilibi_datetime::DisplayPolicy>,
    locales: Arc<bilibi_locale::Locales>,
    writer: Arc<dyn DiagnosticsWriter>,
}

impl DiagnosticsPages {
    pub fn new(
        recorder: Arc<Recorder>,
        settings: Arc<bilibi_settings::Settings>,
        display: Arc<bilibi_datetime::DisplayPolicy>,
        locales: Arc<bilibi_locale::Locales>,
        catalog: &Catalog,
        writer: Arc<dyn DiagnosticsWriter>,
    ) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            recorder,
            settings,
            providers: Arc::new(diagnostic_providers(catalog)?),
            display,
            locales,
            writer,
        })
    }

    async fn authorize(&self, db: &Db, scope: &Scope) -> Result<()> {
        let c = db.get().await?;
        authorize_operator(&**c, scope, VIEW).await?;
        Ok(())
    }

    async fn rows(&self, db: &mut Db) -> (Vec<Row>, bool) {
        let mut rows = Vec::new();
        let mut unavailable = false;
        let settings = self.settings.clone();
        let reads = db
            .parallel(
                self.providers.as_ref().clone(),
                4,
                tokio::time::Instant::now() + PROVIDER_TIMEOUT,
                move |db, provider| {
                    let settings = settings.clone();
                    Box::pin(async move {
                        let result = std::panic::AssertUnwindSafe((provider.read)(db, &settings))
                            .catch_unwind()
                            .await;
                        if result.is_err() {
                            db.discard();
                        }
                        result
                    })
                },
            )
            .await;
        let reads = reads.unwrap_or_default();
        unavailable |= reads.len() != self.providers.len();
        for result in reads {
            match result {
                Ok(Ok(found)) => rows.extend(found),
                _ => unavailable = true,
            }
        }
        sort_rows(&mut rows);
        (rows, unavailable)
    }
}

pub fn diagnostic_providers(
    catalog: &Catalog,
) -> bilibi_module_registry::Result<Vec<&'static Provider>> {
    catalog
        .entries::<Provider>(PROVIDERS)?
        .iter()
        .map(|entry| entry.get::<Provider>())
        .collect()
}

fn severity_counts(rows: &[Row]) -> (i64, i64) {
    let errors = rows
        .iter()
        .filter(|r| r.severity == "error")
        .map(|r| r.count)
        .sum();
    let warnings = rows
        .iter()
        .filter(|r| r.severity == "warning")
        .map(|r| r.count)
        .sum();
    (errors, warnings)
}

fn copy_payload(rows: &[Row], errors: i64, warnings: i64, unavailable: bool) -> Result<String> {
    let mut lines = vec![
        "Bilibi server diagnostics".to_owned(),
        format!(
            "Summary: {errors} error{}, {warnings} warning{} ({} group{})",
            if errors == 1 { "" } else { "s" },
            if warnings == 1 { "" } else { "s" },
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
        ),
    ];
    if unavailable {
        lines.push("Availability: partial (some diagnostic providers could not be loaded)".into());
    }
    lines.push(String::new());
    for (index, row) in rows.iter().enumerate() {
        let first = row.first_seen_rfc3339()?;
        let last = row.last_seen_rfc3339()?;
        lines.push(format!(
            "{}. [{}] {} — {} (count: {}, first seen: {first}, last seen: {last})",
            index + 1,
            row.severity,
            row.source,
            row.message,
            row.count,
        ));
    }
    Ok(lines.join("\n"))
}

fn panel(
    rows: Vec<Row>,
    unavailable: bool,
    display: &bilibi_datetime::DisplayContext,
) -> Result<String> {
    let (errors, warnings) = severity_counts(&rows);
    let (count, word, state) = if errors > 0 {
        (errors, "error", "error")
    } else {
        (warnings, "warning", "warning")
    };
    let label = if count == 0 && unavailable {
        "Diagnostics unavailable".to_owned()
    } else {
        format!("{count} {word}{}", if count == 1 { "" } else { "s" })
    };
    let visible = unavailable || !rows.is_empty();
    let tag = Html::render(&StatusbarTag {
        id: "app-diagnostics-tag",
        label: &label,
        title: &label,
        controls: "app-diagnostics-panel",
        state,
        quiet: false,
    })
    .map_err(|_| Error::Internal)?;
    let actions = if rows.is_empty() {
        Html::EMPTY
    } else {
        let payload = copy_payload(&rows, errors, warnings, unavailable)?;
        Html::render(&CopyTextButton {
            id: "app-diagnostics-copy",
            text: &payload,
            label: "Copy",
        })
        .map_err(|_| Error::Internal)?
    };
    let mut body = availability(unavailable, "")?;
    for (index, row) in rows.into_iter().take(ROW_LIMIT).enumerate() {
        let at = jiff::Timestamp::try_from(row.last_seen).map_err(|_| Error::Internal)?;
        let rendered = display.render(
            at,
            bilibi_datetime::Format::DateTime,
            bilibi_datetime::Precision::Minute,
        );
        let instant = bilibi_ui::Instant::new(
            &rendered.iso,
            &rendered.text,
            &rendered.company,
            &rendered.utc,
            rendered.mode.as_str(),
        );
        let mut content = Html::text(&format!("{} · {} · ", row.message, row.count));
        content.push(
            &Html::render(&InstantView {
                id: &format!("diagnostic-{index}-last"),
                instant: &instant,
            })
            .map_err(|_| Error::Internal)?,
        );
        body.push(
            &Html::render(&Card {
                title: &row.source,
                body: content,
                ..Default::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    body.push(
        &Html::render(&ActionLink {
            id: "app-diagnostics-all",
            icon: "",
            title: "Open diagnostics",
            href: DIAGNOSTICS_PATH,
            method: "",
            body: Html::text("All diagnostics"),
        })
        .map_err(|_| Error::Internal)?,
    );
    Ok(Html::render(&StatusbarPanel {
        id: "app-diagnostics",
        panel_id: "app-diagnostics-panel",
        label: "Diagnostics",
        visible,
        align_left: true,
        tag,
        actions,
        body,
    })
    .map_err(|_| Error::Internal)?
    .to_string())
}

fn availability(unavailable: bool, class: &str) -> Result<Html> {
    if !unavailable {
        return Ok(Html::EMPTY);
    }
    Html::render(&Alert {
        kind: StatusKind::Warning,
        class,
        body: Html::text("Some diagnostics could not be loaded."),
        ..Default::default()
    })
    .map_err(|_| Error::Internal)
}

struct State {
    pages: DiagnosticsPages,
    panel: bool,
    columns: ListColumns,
    confirm_clear: bool,
    flash: Option<(StatusKind, String)>,
}

impl State {
    fn new(pages: DiagnosticsPages, panel: bool) -> Result<Self> {
        let columns = ListColumns::mount(
            "diagnostics-table",
            vec![
                BuiltinColumn::new("severity", "Severity"),
                BuiltinColumn::new("source", "Source"),
                BuiltinColumn::new("message", "Message"),
                BuiltinColumn::new("count", "Count"),
                BuiltinColumn::new("last", "Last seen"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            pages,
            panel,
            columns,
            confirm_clear: false,
            flash: None,
        })
    }

    fn flash_map(&self) -> FlashMap<'_> {
        let mut map = FlashMap::default();
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => map.success = message,
                StatusKind::Error => map.error = message,
                StatusKind::Warning => map.warning = message,
                StatusKind::Info => map.info = message,
            }
        }
        map
    }

    async fn body(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.pages.authorize(db, scope).await?;
        let (display, can_manage, has_recorded) = {
            let client = db.get().await?;
            let locale = self
                .pages
                .locales
                .resolve(&**client, scope, None)
                .await?
                .locale;
            let display = self
                .pages
                .display
                .display(&**client, scope, None, locale)
                .await?;
            let can_manage = if self.panel {
                false
            } else {
                effective_capabilities(&**client, scope)
                    .await?
                    .contains(MANAGE)
            };
            let has_recorded = if can_manage {
                self.pages
                    .recorder
                    .has_recorded_diagnostics(&**client)
                    .await
                    .unwrap_or(false)
            } else {
                false
            };
            (display, can_manage, has_recorded)
        };
        let (rows, unavailable) = self.pages.rows(db).await;
        if self.panel {
            return panel(rows, unavailable, &display);
        }
        let mut actions = Html::EMPTY;
        if !rows.is_empty() {
            let (errors, warnings) = severity_counts(&rows);
            let payload = copy_payload(&rows, errors, warnings, unavailable)?;
            actions.push(
                &Html::render(&CopyTextButton {
                    id: "diagnostics-copy",
                    text: &payload,
                    label: "Copy",
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        if can_manage && has_recorded {
            actions.push(
                &Html::render(&Button {
                    id: "diagnostics-clear",
                    variant: ButtonVariant::Danger,
                    event: "request_clear_diagnostics",
                    body: Html::text("Clear diagnostics"),
                    ..Button::default()
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        let mut body = Html::render(&FlashGroup {
            id: "diagnostics-flash",
            flash: self.flash_map(),
        })
        .map_err(|_| Error::Internal)?;
        body.push(
            &Html::render(&Header {
                title: Html::text("Diagnostics"),
                subtitle: DESCRIPTION,
                actions,
                ..Header::default()
            })
            .map_err(|_| Error::Internal)?,
        );
        body.push(&availability(unavailable, "mb-2")?);
        let entries = rows
            .iter()
            .take(ROW_LIMIT)
            .enumerate()
            .map(|(i, row)| {
                let at = jiff::Timestamp::try_from(row.last_seen).map_err(|_| Error::Internal)?;
                let rendered = display.render(
                    at,
                    bilibi_datetime::Format::DateTime,
                    bilibi_datetime::Precision::Minute,
                );
                let instant = bilibi_ui::Instant::new(
                    &rendered.iso,
                    &rendered.text,
                    &rendered.company,
                    &rendered.utc,
                    rendered.mode.as_str(),
                );
                let severity = Html::render(&Badge::status(
                    if row.severity == "error" {
                        BadgeKind::Danger
                    } else {
                        BadgeKind::Warning
                    },
                    &row.severity,
                ))
                .map_err(|_| Error::Internal)?;
                Ok(FlexRow::new(i.to_string())
                    .slot("severity", severity)
                    .slot("source", Html::text(&row.source))
                    .slot("message", Html::text(&row.message))
                    .slot("count", Html::text(&row.count.to_string()))
                    .cell("last", bilibi_ui::Cell::instant(instant)))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut table = FlexTable::new("diagnostics-table", self.columns.flex_columns(), entries);
        table.event = "diagnostics_grid";
        table.caption = "Diagnostics";
        table.framed = false;
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.empty = Some(TableEmpty::Content(Html::text(if unavailable {
            "No results are available."
        } else {
            "No diagnostics have been recorded."
        })));
        let table_html = Html::render(&table).map_err(|_| Error::Internal)?;
        body.push(
            &Html::render(&Card {
                id: "diagnostics-list",
                inner_class: "p-0",
                body: table_html,
                ..Card::default()
            })
            .map_err(|_| Error::Internal)?,
        );
        if self.confirm_clear {
            body.push(
                &Html::render(&ConfirmDialog {
                    id: "diagnostics-clear-confirm",
                    consequence: "Clear recorded server diagnostics?",
                    detail: "Removes all recorded server errors and warnings and clears the status-bar warning for operators. New errors and warnings will continue to be recorded. This cannot be undone.",
                    confirm: "Clear",
                    working: "Clearing…",
                    confirm_event: "confirm_clear_diagnostics",
                    cancel_event: "cancel_clear_diagnostics",
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        Ok(Html::render(&bilibi_ui::Page {
            id: "diagnostics-index",
            body,
            ..bilibi_ui::Page::default()
        })
        .map_err(|_| Error::Internal)?
        .to_string())
    }
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Review recent server errors and warnings.";

impl Page<Scope, Error> for DiagnosticsPages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Diagnostics")
    }
    fn render<'a>(&'a self, req: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        let db = req.db;
        Box::pin(async move {
            let panel = match req.operation {
                "index" => false,
                "status" => true,
                _ => return Err(Error::NotFound),
            };
            let state = State::new(self.clone(), panel)?;
            Ok(PageBody {
                html: state
                    .body(db, req.scope.ok_or(Error::Unauthorized)?)
                    .await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, req: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        let db = req.db;
        Box::pin(async move {
            self.authorize(db, req.scope.ok_or(Error::Unauthorized)?)
                .await?;
            let panel = match req.operation {
                "index" => false,
                "status" => true,
                _ => return Err(Error::NotFound),
            };
            Ok(Some(
                Box::new(State::new(self.clone(), panel)?) as Box<dyn LiveState<Scope, Error>>
            ))
        })
    }
}

impl LiveState<Scope, Error> for State {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: self.pages.recorder.subscribe_diagnostics(),
        }]
    }

    fn update<'a>(&'a mut self, req: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = req.db;
        Box::pin(async move {
            let mut notice = String::new();
            match req.input {
                LiveInput::Refresh => (),
                LiveInput::Event(v) if !self.panel => match v.get("type").and_then(Value::as_str) {
                    Some("clear-flash") => {
                        self.flash = None;
                    }
                    Some("diagnostics_grid") => {
                        let values = params::string_values_checked(v, params::FIELD_LIMIT)
                            .map_err(|_| Error::Invalid)?;
                        self.columns.handle(&values);
                    }
                    Some("request_clear_diagnostics") => {
                        let client = db.get().await?;
                        match authorize_operator(&**client, req.scope, MANAGE).await {
                            Ok(_) => self.confirm_clear = true,
                            Err(Error::Forbidden) => {
                                self.confirm_clear = false;
                                self.flash = Some((StatusKind::Error, CLEAR_DENIED.into()));
                                notice = CLEAR_DENIED.into();
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Some("cancel_clear_diagnostics") => {
                        self.confirm_clear = false;
                    }
                    Some("confirm_clear_diagnostics") => {
                        self.confirm_clear = false;
                        let result = self
                            .pages
                            .writer
                            .submit(
                                db,
                                req.scope,
                                req.credential,
                                "confirm_clear_diagnostics",
                                DIAGNOSTICS_CLEAR,
                                json!({}),
                            )
                            .await;
                        let (kind, message) = match result {
                            Ok(()) => (StatusKind::Success, "Server diagnostics cleared."),
                            Err(Error::Forbidden) => (StatusKind::Error, CLEAR_DENIED),
                            Err(_) => (StatusKind::Error, "Could not clear server diagnostics."),
                        };
                        self.flash = Some((kind, message.into()));
                        notice = message.into();
                    }
                    _ => return Err(Error::Invalid),
                },
                _ => return Err(Error::Invalid),
            }
            Ok(LiveBody {
                html: self.body(db, req.scope).await?,
                notice,
                ..LiveBody::default()
            })
        })
    }
}

bilibi_menu::contribute!(
    "base/perf",
    bilibi_menu::MenuItem::page(
        "admin.system.diagnostics-list",
        "Diagnostics",
        DIAGNOSTICS_PATH
    )
    .under("admin.system.diagnostics")
    .icon("information-circle")
    .requires(bilibi_menu::Requirement::Capability(VIEW))
    .order(5)
);
