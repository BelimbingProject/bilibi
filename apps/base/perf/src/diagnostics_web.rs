//! Operator-only diagnostics list and status-bar panel.
use crate::{
    diagnostics::{Provider, Row, PROVIDERS},
    VIEW,
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES},
    Catalog, Contribution, Provenance,
};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    BuiltinColumn, Card, CopyTextButton, FlexRow, FlexTable, Header, Html, ListColumns,
    StatusbarCopy, StatusbarTag, TableEmpty,
};
use futures_util::FutureExt;
use std::{collections::HashMap, sync::Arc};
const PATH: &str = "/system/diagnostics";
const ROW_LIMIT: usize = 100;
const PROVIDER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);
const SERVICE: &str = "base/perf.diagnostics-pages";

#[derive(Clone)]
pub(crate) struct Pages {
    pub settings: Arc<bilibi_settings::Settings>,
    pub providers: Arc<Vec<&'static Provider>>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
impl Pages {
    async fn authorize(&self, db: &Db, scope: &Scope) -> Result<()> {
        let c = db.get().await?;
        bilibi_authz::authorize_operator(&**c, scope, VIEW).await?;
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
        rows.sort_by_key(|r| (r.severity != "error", std::cmp::Reverse(r.last_seen)));
        (rows, unavailable)
    }
}
pub(crate) fn providers(
    catalog: &Catalog,
) -> bilibi_module_registry::Result<Vec<&'static Provider>> {
    catalog
        .entries::<Provider>(PROVIDERS)?
        .iter()
        .map(|entry| entry.get::<Provider>())
        .collect()
}
fn copy_payload(
    rows: &[Row],
    unavailable: bool,
    display: &bilibi_datetime::DisplayContext,
) -> Result<String> {
    let errors: i64 = rows
        .iter()
        .filter(|r| r.severity == "error")
        .map(|r| r.count)
        .sum();
    let warnings: i64 = rows
        .iter()
        .filter(|r| r.severity == "warning")
        .map(|r| r.count)
        .sum();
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
    if rows.is_empty() {
        lines.push(if unavailable {
            "No diagnostic groups were loaded.".into()
        } else {
            "No diagnostics have been recorded.".into()
        });
        return Ok(lines.join("\n"));
    }
    lines.push(String::new());
    for (index, row) in rows.iter().take(ROW_LIMIT).enumerate() {
        let first = jiff::Timestamp::try_from(row.first_seen).map_err(|_| Error::Internal)?;
        let last = jiff::Timestamp::try_from(row.last_seen).map_err(|_| Error::Internal)?;
        let first_text = display.render(
            first,
            bilibi_datetime::Format::DateTime,
            bilibi_datetime::Precision::Minute,
        );
        let last_text = display.render(
            last,
            bilibi_datetime::Format::DateTime,
            bilibi_datetime::Precision::Minute,
        );
        lines.push(format!(
            "{}. [{}] {} — {} (count: {}, first seen: {} / {}, last seen: {} / {})",
            index + 1,
            row.severity,
            row.source,
            row.message,
            row.count,
            first_text.iso,
            first_text.text,
            last_text.iso,
            last_text.text,
        ));
    }
    if rows.len() > ROW_LIMIT {
        lines.push(format!(
            "(+{} more groups not shown)",
            rows.len() - ROW_LIMIT
        ));
    }
    Ok(lines.join("\n"))
}
fn panel(
    rows: Vec<Row>,
    unavailable: bool,
    display: &bilibi_datetime::DisplayContext,
) -> Result<String> {
    let errors: i64 = rows
        .iter()
        .filter(|r| r.severity == "error")
        .map(|r| r.count)
        .sum();
    let warnings: i64 = rows
        .iter()
        .filter(|r| r.severity == "warning")
        .map(|r| r.count)
        .sum();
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
    let payload = if visible {
        copy_payload(&rows, unavailable, display)?
    } else {
        String::new()
    };
    let tag = Html::render(&StatusbarTag {
        id: "app-diagnostics-tag",
        label: &label,
        title: &label,
        controls: "app-diagnostics-panel",
        state,
        quiet: false,
    })
    .map_err(|_| Error::Internal)?;
    let actions = if visible {
        Html::render(&StatusbarCopy {
            id: "app-diagnostics-copy",
            text: &payload,
            label: "Copy",
        })
        .map_err(|_| Error::Internal)?
    } else {
        Html::EMPTY
    };
    let mut footer = if visible {
        Html::render(&CopyTextButton {
            id: "app-diagnostics-panel-copy",
            text: &payload,
            label: "Copy",
        })
        .map_err(|_| Error::Internal)?
    } else {
        Html::EMPTY
    };
    footer.push(
        &Html::render(&bilibi_ui::ActionLink {
            id: "app-diagnostics-all",
            icon: "",
            title: "Open diagnostics",
            href: PATH,
            method: "",
            body: Html::text("All diagnostics"),
        })
        .map_err(|_| Error::Internal)?,
    );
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
            &Html::render(&bilibi_ui::InstantView {
                id: &format!("diagnostic-{index}-last"),
                instant: &instant,
            })
            .map_err(|_| Error::Internal)?,
        );
        body.push(
            &Html::render(&bilibi_ui::Card {
                title: &row.source,
                body: content,
                ..Default::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    Ok(Html::render(&bilibi_ui::StatusbarPanel {
        id: "app-diagnostics",
        panel_id: "app-diagnostics-panel",
        label: "Diagnostics",
        visible,
        align_left: true,
        tag,
        actions,
        body,
        footer,
    })
    .map_err(|_| Error::Internal)?
    .to_string())
}
fn availability(unavailable: bool, class: &str) -> Result<Html> {
    if !unavailable {
        return Ok(Html::EMPTY);
    }
    Html::render(&bilibi_ui::Alert {
        kind: bilibi_ui::StatusKind::Warning,
        class,
        body: Html::text("Some diagnostics could not be loaded."),
        ..Default::default()
    })
    .map_err(|_| Error::Internal)
}
struct State {
    pages: Pages,
    panel: bool,
    columns: ListColumns,
}
impl State {
    fn new(pages: Pages, panel: bool) -> Result<Self> {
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
        })
    }
    async fn body(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.pages.authorize(db, scope).await?;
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
        let (rows, unavailable) = self.pages.rows(db).await;
        if self.panel {
            return panel(rows, unavailable, &display);
        }
        let actions = if unavailable || !rows.is_empty() {
            let payload = copy_payload(&rows, unavailable, &display)?;
            Html::render(&CopyTextButton {
                id: "diagnostics-copy",
                text: &payload,
                label: "Copy",
            })
            .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        let mut body = Html::render(&Header {
            title: Html::text("Diagnostics"),
            subtitle: DESCRIPTION,
            actions,
            ..Header::default()
        })
        .map_err(|_| Error::Internal)?;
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
                Ok(FlexRow::new(i.to_string())
                    .slot("severity", Html::text(&row.severity))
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
impl Page<Scope, Error> for Pages {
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
    fn update<'a>(&'a mut self, req: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = req.db;
        Box::pin(async move {
            match req.input {
                LiveInput::Refresh => (),
                LiveInput::Event(v)
                    if !self.panel
                        && v.get("type").and_then(|v| v.as_str()) == Some("diagnostics_grid") =>
                {
                    let values: HashMap<String, String> = v
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter_map(|(k, v)| {
                            let value = match v {
                                serde_json::Value::String(s) => s.clone(),
                                serde_json::Value::Number(n) => n.to_string(),
                                _ => return None,
                            };
                            Some((k.clone(), value))
                        })
                        .collect();
                    self.columns.handle(&values);
                }
                _ => return Err(Error::Invalid),
            }
            Ok(LiveBody {
                html: self.body(db, req.scope).await?,
                ..LiveBody::default()
            })
        })
    }
}
const PROV: Provenance = Provenance {
    module: "base/perf",
    source: file!(),
    line: line!(),
};
inventory::submit! { Contribution::new(ROUTES, "base/perf.diagnostics", PROV, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method:Method::Get, path:PATH, service:SERVICE, operation:"index", access:Access::OperatorCapability(VIEW), framed:true }) }
inventory::submit! { Contribution::new(EMBEDS, "base/perf.diagnostics-status", PROV, &Embed { slot:"shell.diagnostics", context:EmbedContext::Shell, service:SERVICE, operation:"status", access:Access::OperatorCapability(VIEW) }) }
bilibi_menu::contribute!(
    "base/perf",
    bilibi_menu::MenuItem::page("admin.system.diagnostics-list", "Diagnostics", PATH)
        .under("admin.system.diagnostics")
        .icon("information-circle")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(5)
);
