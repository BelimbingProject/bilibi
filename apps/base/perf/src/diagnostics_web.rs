//! Operator-only diagnostics list and status-bar panel.
use crate::{
    diagnostics::{Provider, Row, PROVIDERS, ROW_LIMIT},
    Recorder, MANAGE, VIEW,
};
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_module_registry::Catalog;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, Subscription,
    },
    params, ActionLink, Alert, BuiltinColumn, Button, ButtonVariant, Card, ConfirmDialog,
    CopyButton, FlashGroup, FlashMap, FlexRow, FlexTable, Header, Html, IconButton, InstantView,
    ListColumns, StatusKind, StatusbarPanel, StatusbarTag, TableEmpty,
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

bilibi_table_columns::table_columns! { "base/perf",
    static DIAGNOSTICS = bilibi_table_columns::TableColumns::new("base_perf_diagnostics")
        .unscoped("The installation's own errors; the page is for its operator")
        .key(&["severity", "source", "kind"])
        .labels(&[("kind", "Error code"), ("first_seen", "First seen")])
        .shown(&[("last_seen", "last")]);
}

pub const DIAGNOSTICS_PATH: &str = "/system/diagnostics";
pub const DIAGNOSTICS_CLEAR: &str = "base.system_agent.diagnostics.clear";
fn clear_denied() -> String {
    bilibi_ui::forbidden_server_owner("clear server diagnostics")
}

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
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    recorder: Arc<Recorder>,
    providers: Arc<Vec<&'static Provider>>,
    display: Arc<bilibi_datetime::DisplayPolicy>,
    locales: Arc<bilibi_locale::Locales>,
    writer: Arc<dyn DiagnosticsWriter>,
}

impl DiagnosticsPages {
    pub fn new(
        recorder: Arc<Recorder>,
        display: Arc<bilibi_datetime::DisplayPolicy>,
        locales: Arc<bilibi_locale::Locales>,
        views: Arc<bilibi_grid::PageViews>,
        catalog: &Catalog,
        writer: Arc<dyn DiagnosticsWriter>,
    ) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            views,
            recorder,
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
        self.recorder.list_diagnostics(db, &self.providers).await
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

fn severity_group_counts(rows: &[Row]) -> (i64, i64) {
    let errors = rows.iter().filter(|r| r.severity == "error").count() as i64;
    let warnings = rows.iter().filter(|r| r.severity == "warning").count() as i64;
    (errors, warnings)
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
    let (error_groups, warning_groups) = severity_group_counts(&rows);
    let (errors, warnings) = severity_counts(&rows);
    let (count, word, state) = if error_groups > 0 {
        (error_groups, "error", "error")
    } else {
        (warning_groups, "warning", "warning")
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
    let actions = Html::EMPTY;
    let tools = if rows.is_empty() {
        Html::EMPTY
    } else {
        let payload = copy_payload(&rows, errors, warnings, unavailable)?;
        Html::render(&CopyButton {
            id: "app-diagnostics-copy",
            text: &payload,
            label: "Copy diagnostics",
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
            icon: "fas-arrow-up-right-from-square",
            title: "See all diagnostics",
            href: DIAGNOSTICS_PATH,
            method: "",
            body: Html::text("See all"),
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
        tools,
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
    columns: KeptColumns,
    confirm_clear: bool,
    flash: Option<(StatusKind, String)>,
}

impl State {
    fn new(pages: DiagnosticsPages, panel: bool) -> Result<Self> {
        // columns: DIAGNOSTICS
        let columns = ListColumns::mount(
            "diagnostics-table",
            vec![
                BuiltinColumn::new("num", "#"),
                BuiltinColumn::new("severity", "Severity"),
                BuiltinColumn::new("source", "Source"),
                BuiltinColumn::new("message", "Message"),
                BuiltinColumn::new("count", "Count"),
                BuiltinColumn::new("last", "Last seen"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::later(
            pages.views.clone(),
            "base-perf-diagnostics",
            columns,
            &Default::default(),
        );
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

    async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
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
        let actions = if can_manage && has_recorded {
            Html::render(&Button {
                id: "diagnostics-clear",
                variant: ButtonVariant::Danger,
                event: "request_clear_diagnostics",
                body: Html::text("Clear diagnostics"),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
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
                let mut flex_row = FlexRow::new(i.to_string())
                    .slot("num", Html::text(&(i + 1).to_string()))
                    .slot("severity", Html::text(&row.severity))
                    .slot("source", Html::text(&row.source))
                    .slot("message", Html::text(&row.message))
                    .slot("count", Html::text(&row.count.to_string()))
                    .cell("last", bilibi_ui::Cell::instant(instant));
                if can_manage {
                    if let Some(ref kind) = row.kind {
                        let key = serde_json::to_string(&(&row.severity, &row.source, kind))
                            .map_err(|_| Error::Internal)?;
                        let id = format!("diagnostic-clear-{i}");
                        let mut icon_btn = IconButton::delete("Clear error");
                        icon_btn.id = &id;
                        icon_btn.title = "Clear this error";
                        icon_btn.event = "clear_diagnostic";
                        icon_btn.data_role = "write";
                        icon_btn.name = "value";
                        icon_btn.value = &key;
                        flex_row.actions = Html::render(&icon_btn).map_err(|_| Error::Internal)?;
                    }
                }
                Ok(flex_row)
            })
            .collect::<Result<Vec<_>>>()?;
        // A live check's row is not stored, so it has no kind and no more columns.
        let keys = rows
            .iter()
            .take(ROW_LIMIT)
            .enumerate()
            .filter_map(|(i, row)| {
                let kind = row.kind.as_ref()?;
                let stored = bilibi_table_columns::composite(&[&row.severity, &row.source, kind]);
                Some((i.to_string(), stored))
            });
        DIAGNOSTICS
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        let mut table = FlexTable::new("diagnostics-table", self.columns.flex_columns(), entries);
        table.event = "diagnostics_grid";
        table.caption = "Diagnostics";
        table.framed = false;
        table.actions = can_manage && has_recorded;
        self.columns.apply_to(&mut table);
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
                &Html::render(&(ConfirmDialog{ id: "diagnostics-clear-confirm",
                    consequence: "Clear recorded server diagnostics?",
                    detail: "Removes all recorded server errors and warnings and clears the status-bar warning for operators. New errors and warnings will continue to be recorded. This cannot be undone.",
                    confirm: "Clear",
                    working: "Clearing…",
                    confirm_event: "confirm_clear_diagnostics",
                    cancel_event: "cancel_clear_diagnostics",
                }.destructive()))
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
            let mut state = State::new(self.clone(), panel)?;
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
            let mut notice = None;
            match req.input {
                LiveInput::Refresh => (),
                LiveInput::Event(v) if !self.panel => match v.get("type").and_then(Value::as_str) {
                    Some("clear-flash") => {
                        self.flash = None;
                    }
                    Some("diagnostics_grid") => {
                        let values = params::string_values_checked(v, params::FIELD_LIMIT)
                            .map_err(Error::refused)?;
                        self.columns.handle(db, req.scope, &values).await;
                    }
                    Some("clear_diagnostic") => {
                        let raw = v.get("value").and_then(Value::as_str).unwrap_or("");
                        let Ok((severity, source, kind)) =
                            serde_json::from_str::<(String, String, String)>(raw)
                        else {
                            return Err(Error::Invalid);
                        };
                        let result = self
                            .pages
                            .writer
                            .submit(
                                db,
                                req.scope,
                                req.credential,
                                "clear_diagnostic",
                                DIAGNOSTICS_CLEAR,
                                json!({
                                    "severity": severity,
                                    "source": source,
                                    "kind": kind,
                                }),
                            )
                            .await;
                        let (kind, message) = match result {
                            Ok(()) => (StatusKind::Success, "Diagnostic cleared.".to_owned()),
                            Err(Error::Forbidden) => (StatusKind::Error, clear_denied()),
                            Err(_) => (StatusKind::Error, "Could not clear diagnostic.".to_owned()),
                        };
                        self.flash = Some((kind, message.clone()));
                        notice = Some((kind, message));
                    }
                    Some("request_clear_diagnostics") => {
                        let client = db.get().await?;
                        match authorize_operator(&**client, req.scope, MANAGE).await {
                            Ok(_) => self.confirm_clear = true,
                            Err(Error::Forbidden) => {
                                self.confirm_clear = false;
                                let denied = clear_denied();
                                self.flash = Some((StatusKind::Error, denied.clone()));
                                notice = Some((StatusKind::Error, denied));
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
                            Ok(()) => (
                                StatusKind::Success,
                                "Server diagnostics cleared.".to_owned(),
                            ),
                            Err(Error::Forbidden) => (StatusKind::Error, clear_denied()),
                            Err(_) => (
                                StatusKind::Error,
                                "Could not clear server diagnostics.".to_owned(),
                            ),
                        };
                        self.flash = Some((kind, message.clone()));
                        notice = Some((kind, message));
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
    bilibi_menu::MenuItem::page("admin.system.diagnostics", "Diagnostics", DIAGNOSTICS_PATH)
        .under("admin.system")
        .icon("information-circle")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(20)
);
