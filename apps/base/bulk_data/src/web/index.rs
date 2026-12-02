//! `/imports`: the person's import runs, newest first, then their newest
//! exports and bulk updates, each linked to its own page.
use super::{banner, dismiss, render, status, view, when, Confirmation, Pages, NEW};
use crate::{ExportRun, Pass, Run, RunState, UpdateRun, CREATE};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_authz::effective_capabilities;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::{ListState, PageCounts},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, BuiltinColumn, Card, ColumnType, ColumnsOutcome, CreateButton, FlexRow, FlexTable,
    Header, Html, IconButton, IconKind, ListColumns, ListSpec, Pagination, RecordLink,
    SectionHeading, StatusKind, TableEmpty,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str = "Recent imports, exports, and bulk updates.";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
/// The newest exports and bulk updates shown.
const RECENT: i64 = 25;

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("import list spec")
});

fn builtins(actions: bool) -> Vec<BuiltinColumn> {
    let number = |key: &str, label: &str| {
        let mut column = BuiltinColumn::new(key, label);
        column.kind = ColumnType::Integer;
        column
    };
    let mut started = BuiltinColumn::new("started", "Started");
    started.kind = ColumnType::Datetime;
    let mut columns = vec![
        BuiltinColumn::new("file", "File"),
        BuiltinColumn::new("type", "Records"),
        BuiltinColumn::new("state", "Status"),
        number("rows", "Rows"),
        number("created", "Created"),
        number("updated", "Updated"),
    ];
    if actions {
        columns.push(number("actions", "Actions completed"));
    }
    columns.extend([
        number("skipped", "Skipped"),
        number("errors", "Not imported"),
        started,
    ]);
    columns
}

fn export_builtins() -> Vec<BuiltinColumn> {
    let mut started = BuiltinColumn::new("started", "Started");
    started.kind = ColumnType::Datetime;
    let mut rows = BuiltinColumn::new("rows", "Rows");
    rows.kind = ColumnType::Integer;
    vec![
        BuiltinColumn::new("export", "Export"),
        BuiltinColumn::new("state", "Status"),
        rows,
        started,
    ]
}

fn update_builtins() -> Vec<BuiltinColumn> {
    let number = |key: &str, label: &str| {
        let mut column = BuiltinColumn::new(key, label);
        column.kind = ColumnType::Integer;
        column
    };
    let mut started = BuiltinColumn::new("started", "Started");
    started.kind = ColumnType::Datetime;
    vec![
        BuiltinColumn::new("update", "Update"),
        BuiltinColumn::new("sets", "Sets"),
        BuiltinColumn::new("state", "Status"),
        number("updated", "Updated"),
        number("skipped", "Already set"),
        number("errors", "Not updated"),
        started,
    ]
}

#[derive(Clone, Copy)]
enum RowConfirm {
    Cancel,
    Undo,
}

pub(super) struct Index {
    pages: Pages,
    state: ListState,
    columns: ListColumns,
    export_columns: ListColumns,
    update_columns: ListColumns,
    framed: bool,
    rows_changed: bool,
    runs: Vec<Run>,
    confirm: Option<(RowConfirm, i64)>,
    flash: Option<(StatusKind, String)>,
}

impl Index {
    pub(super) fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        let actions = pages.bulk.any_reports_actions();
        Ok(Self {
            pages,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount("imports", builtins(actions))
                .map_err(|_| Error::Internal)?,
            export_columns: ListColumns::mount("exports", export_builtins())
                .map_err(|_| Error::Internal)?,
            update_columns: ListColumns::mount("bulk-updates", update_builtins())
                .map_err(|_| Error::Internal)?,
            framed,
            rows_changed: true,
            runs: Vec::new(),
            confirm: None,
            flash: None,
        })
    }

    fn say(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    fn run(&self, id: i64) -> Option<&Run> {
        self.runs.iter().find(|run| run.id == id)
    }

    fn can_undo(&self, run: &Run) -> bool {
        self.pages.bulk.has_undo(&run.record_type)
            && run.pass == Some(Pass::Run)
            && run.run.create > 0
            && (matches!(run.state, RunState::Completed | RunState::Cancelled)
                || (run.state == RunState::Undoing && run.stopped))
    }

    fn row_actions(&self, run: &Run, may_create: bool) -> Result<Html> {
        if !may_create {
            return Ok(Html::EMPTY);
        }
        let key = run.id.to_string();
        let mut actions = Html::EMPTY;
        if run.state.pausable() && !run.stopped {
            actions.push(&render(IconButton {
                id: &format!("imports-pause-{key}"),
                kind: IconKind::Neutral,
                event: "pause",
                name: "run",
                value: &key,
                ..IconButton::new("pause", "Pause import")
            })?);
            actions.push(&render(IconButton {
                id: &format!("imports-cancel-{key}"),
                kind: IconKind::Danger,
                event: "request_cancel",
                name: "run",
                value: &key,
                ..IconButton::new("stop", "Cancel import")
            })?);
        } else if run.state == RunState::Paused {
            actions.push(&render(IconButton {
                id: &format!("imports-resume-{key}"),
                kind: IconKind::Neutral,
                event: "resume",
                name: "run",
                value: &key,
                ..IconButton::new("play", "Continue import")
            })?);
            actions.push(&render(IconButton {
                id: &format!("imports-cancel-{key}"),
                kind: IconKind::Danger,
                event: "request_cancel",
                name: "run",
                value: &key,
                ..IconButton::new("stop", "Cancel import")
            })?);
        } else if self.can_undo(run) {
            actions.push(&render(IconButton {
                id: &format!("imports-undo-{key}"),
                kind: IconKind::Danger,
                event: "request_undo",
                name: "run",
                value: &key,
                ..IconButton::new("arrow-uturn-left", "Undo import")
            })?);
        }
        Ok(actions)
    }

    async fn submit(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        contract: &'static str,
        input: Value,
    ) -> Result<bool> {
        let call = Call {
            scope,
            credential,
            service: super::PAGES,
            event,
            contract,
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => Ok(true),
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.say(StatusKind::Error, "You do not have permission to do that.");
                Ok(false)
            }
            Err(ContractError::InvalidInput(fields)) => {
                let message = fields
                    .values()
                    .flat_map(|messages| messages.iter())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ");
                self.say(
                    StatusKind::Error,
                    if message.is_empty() {
                        "That action is not available for this import."
                    } else {
                        &message
                    },
                );
                Ok(false)
            }
            Err(ContractError::Backend(Error::Conflict)) => {
                self.say(
                    StatusKind::Error,
                    "This import changed since the list loaded. Its current state is shown; try again.",
                );
                Ok(false)
            }
            Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                self.say(StatusKind::Error, "This import no longer exists.");
                Ok(false)
            }
            Err(_) => {
                self.say(
                    StatusKind::Error,
                    "Imports are unavailable right now; nothing was changed.",
                );
                Ok(false)
            }
        }
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let pages = self.pages.clone();
        let object = db.get_mut().await?;
        let client: &tokio_postgres::Client = object;
        let display = pages.display(client, scope).await?;
        let may_create = effective_capabilities(client, scope)
            .await?
            .contains(CREATE);
        let size = self.state.page_size as i64;
        let (runs, total) = pages
            .bulk
            .runs(client, scope, self.state.offset() as i64, size)
            .await?;
        let updates = pages.bulk.updates(client, scope, RECENT).await?;
        let exports = pages.bulk.exports(object, scope, RECENT).await?;
        db.release();
        self.runs = runs.clone();
        if self.rows_changed {
            self.columns.load(&runs, |run: &Run| run.id.to_string());
            self.export_columns
                .load(&exports, |run: &ExportRun| run.id.to_string());
            self.update_columns
                .load(&updates, |run: &UpdateRun| run.id.to_string());
        }
        let header = render(Header {
            title: Html::text("Imports"),
            subtitle: DESCRIPTION,
            actions: if may_create {
                render(CreateButton {
                    noun: "Import",
                    href: NEW,
                    id: "imports-new",
                    class: "",
                    event: "",
                    button_type: "",
                })?
            } else {
                Html::EMPTY
            },
            ..Header::default()
        })?;
        let mut rows = Vec::with_capacity(runs.len());
        for run in &runs {
            let key = run.id.to_string();
            let href = format!("/imports/{key}");
            let counts = run.run;
            let count = |n: i64| {
                Html::text(&if run.pass == Some(crate::Pass::Run) {
                    n.to_string()
                } else {
                    "—".into()
                })
            };
            let started_id = format!("imports-started-{key}");
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "file",
                    render(RecordLink {
                        workspace: self.framed,
                        kind: "base/bulk_data.run",
                        record_id: &key,
                        href: &href,
                        class: "",
                        body: Html::text(&run.file_name),
                    })?,
                )
                .slot("type", Html::text(pages.bulk.label(&run.record_type)))
                .slot("state", status(run)?)
                .slot("rows", Html::text(&run.row_count.to_string()))
                .slot("created", count(counts.create))
                .slot("updated", count(counts.update))
                .slot(
                    "actions",
                    if pages.bulk.reports_actions(&run.record_type) || counts.action > 0 {
                        count(counts.action)
                    } else {
                        Html::text("—")
                    },
                )
                .slot("skipped", count(counts.skip))
                .slot("errors", count(counts.error))
                .slot("started", when(&display, &started_id, run.created_at)?);
            row.actions = self.row_actions(run, may_create)?;
            row.dom_id = Some(format!("imports-{key}"));
            rows.push(row);
        }
        let mut table = FlexTable::new("imports", self.columns.flex_columns(), rows);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.caption = "Imports";
        table.framed = false;
        table.actions = may_create;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text("No imports yet.")));
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let mut body = render(table)?;
        body.push(&render(Pagination::new(
            "imports-pagination",
            counts,
            &PAGE_SIZES,
        ))?);
        let card = render(Card {
            id: "imports-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?;
        let mut parts = vec![header, card];
        parts.push(self.exports(&exports, &display)?);
        parts.push(self.updates(&updates, &display)?);
        if let Some((confirm, id)) = self.confirm {
            if let Some(run) = runs.iter().find(|run| run.id == id) {
                let banner = banner(db, &pages, "imports-confirm-instance").await?;
                let (consequence, detail, confirm_label, working, event) = match confirm {
                    RowConfirm::Cancel => (
                        format!("Stop importing {}?", run.file_name),
                        "Rows already written stay in place; any untouched created records can still be undone afterwards."
                            .to_owned(),
                        "Stop import",
                        "Stopping…",
                        "cancel",
                    ),
                    RowConfirm::Undo => {
                        let created = run.run.create;
                        let noun = if created == 1 { "record" } else { "records" };
                        (
                            format!("Undo {}?", run.file_name),
                            format!(
                                "Removes up to {created} untouched {noun} created by this import. Records edited or referenced since the import are left alone. This cannot be undone."
                            ),
                            "Undo import",
                            "Starting undo…",
                            "undo",
                        )
                    }
                };
                parts.push(render(Confirmation {
                    id: "imports-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: confirm_label,
                    working,
                    confirm_event: event,
                    cancel_event: "dismiss_confirm",
                    banner,
                })?);
            } else {
                self.confirm = None;
            }
        }
        view("imports-index", &self.flash, parts)
    }

    fn exports(
        &self,
        exports: &[ExportRun],
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let mut rows = Vec::with_capacity(exports.len());
        for run in exports {
            let key = run.id.to_string();
            let label = self.pages.bulk.label(&run.record_type);
            let what = match run.selected {
                Some(n) => format!("{n} ticked {}", label.to_lowercase()),
                None => label.to_owned(),
            };
            let started_id = format!("exports-started-{key}");
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "export",
                    render(RecordLink {
                        workspace: self.framed,
                        kind: "base/bulk_data.export",
                        record_id: &key,
                        href: &format!("/exports/{key}"),
                        class: "",
                        body: Html::text(&what),
                    })?,
                )
                .slot("state", super::export::status(run)?)
                .slot(
                    "rows",
                    Html::text(&run.row_count.map_or("—".into(), |n| n.to_string())),
                )
                .slot("started", when(display, &started_id, run.created_at)?);
            row.dom_id = Some(format!("exports-{key}"));
            rows.push(row);
        }
        let mut table = FlexTable::new("exports", self.export_columns.flex_columns(), rows);
        table.event = "exports-grid";
        table.zoom = self.export_columns.zoom;
        table.suggestions = self.export_columns.flex_suggestions();
        table.add_query = &self.export_columns.add_query;
        table.caption = "Exports";
        table.framed = false;
        if exports.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No exports yet. Export a list from its page.",
            )));
        }
        let mut html = render(SectionHeading {
            title: "Exports",
            id: "exports-heading",
            description: "Recent CSV exports.",
            ..SectionHeading::default()
        })?;
        html.push(&render(Card {
            id: "exports-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(html)
    }

    fn updates(
        &self,
        updates: &[UpdateRun],
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let mut rows = Vec::with_capacity(updates.len());
        for run in updates {
            let key = run.id.to_string();
            let label = self.pages.bulk.label(&run.record_type);
            let started_id = format!("bulk-updates-started-{key}");
            let field = self.pages.bulk.field_label(&run.record_type, &run.field);
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "update",
                    render(RecordLink {
                        workspace: self.framed,
                        kind: "base/bulk_data.update",
                        record_id: &key,
                        href: &format!("/updates/{key}"),
                        class: "",
                        body: Html::text(&match run.records {
                            Some(n) => format!("{n} {}", label.to_lowercase()),
                            None => label.to_owned(),
                        }),
                    })?,
                )
                .slot(
                    "sets",
                    Html::text(&format!(
                        "{field} to {}",
                        super::update::shown_value(&run.value)
                    )),
                )
                .slot("state", super::update::status(run)?)
                .slot("updated", Html::text(&run.counts.update.to_string()))
                .slot("skipped", Html::text(&run.counts.skip.to_string()))
                .slot("errors", Html::text(&run.counts.error.to_string()))
                .slot("started", when(display, &started_id, run.created_at)?);
            row.dom_id = Some(format!("bulk-updates-{key}"));
            rows.push(row);
        }
        let mut table = FlexTable::new("bulk-updates", self.update_columns.flex_columns(), rows);
        table.event = "updates-grid";
        table.zoom = self.update_columns.zoom;
        table.suggestions = self.update_columns.flex_suggestions();
        table.add_query = &self.update_columns.add_query;
        table.caption = "Bulk updates";
        table.framed = false;
        if updates.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No bulk updates yet. Tick records on a list to change them together.",
            )));
        }
        let mut html = render(SectionHeading {
            title: "Bulk updates",
            id: "bulk-updates-heading",
            description: "Recent bulk updates.",
            ..SectionHeading::default()
        })?;
        html.push(&render(Card {
            id: "bulk-updates-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(html)
    }
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => {
                    let get = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
                    match get("type").ok_or(Error::Invalid)? {
                        "page" => self.state.put_page(get("page")),
                        "grid" => match self.columns.handle(
                            &params::string_values_checked(value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ) {
                            ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                            ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                self.rows_changed = false
                            }
                        },
                        "exports-grid" => {
                            match self.export_columns.handle(
                                &params::string_values_checked(value, params::FIELD_LIMIT)
                                    .map_err(Error::refused)?,
                            ) {
                                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                                ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                    self.rows_changed = false
                                }
                            }
                        }
                        "updates-grid" => {
                            match self.update_columns.handle(
                                &params::string_values_checked(value, params::FIELD_LIMIT)
                                    .map_err(Error::refused)?,
                            ) {
                                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                                ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                    self.rows_changed = false
                                }
                            }
                        }
                        "clear-flash" => dismiss(&mut self.flash, get("key")),
                        "dismiss_confirm" => {
                            self.confirm = None;
                            self.rows_changed = false;
                        }
                        "request_cancel" => {
                            let target = get("run")
                                .and_then(|v| v.parse::<i64>().ok())
                                .and_then(|id| self.run(id))
                                .filter(|run| {
                                    matches!(
                                        run.state,
                                        RunState::Previewing | RunState::Running | RunState::Paused
                                    )
                                })
                                .map(|run| run.id);
                            if let Some(run_id) = target {
                                self.flash = None;
                                self.confirm = Some((RowConfirm::Cancel, run_id));
                            }
                            self.rows_changed = false;
                        }
                        "request_undo" => {
                            let target = get("run")
                                .and_then(|v| v.parse::<i64>().ok())
                                .and_then(|id| self.run(id))
                                .filter(|run| self.can_undo(run))
                                .map(|run| run.id);
                            if let Some(run_id) = target {
                                self.flash = None;
                                self.confirm = Some((RowConfirm::Undo, run_id));
                            }
                            self.rows_changed = false;
                        }
                        "pause" => {
                            self.confirm = None;
                            if let Some(run) = get("run")
                                .and_then(|v| v.parse::<i64>().ok())
                                .and_then(|id| self.run(id))
                                .cloned()
                            {
                                let input = json!({"run_id": run.id, "version": run.version});
                                if self
                                    .submit(
                                        request.db,
                                        request.scope,
                                        request.credential,
                                        "pause",
                                        "base.bulk_data.import.pause",
                                        input,
                                    )
                                    .await?
                                {
                                    self.say(
                                        StatusKind::Info,
                                        format!("Paused {}.", run.file_name),
                                    );
                                }
                            }
                        }
                        "resume" => {
                            self.confirm = None;
                            if let Some(run) = get("run")
                                .and_then(|v| v.parse::<i64>().ok())
                                .and_then(|id| self.run(id))
                                .cloned()
                            {
                                let input = json!({"run_id": run.id, "version": run.version});
                                if self
                                    .submit(
                                        request.db,
                                        request.scope,
                                        request.credential,
                                        "resume",
                                        "base.bulk_data.import.resume",
                                        input,
                                    )
                                    .await?
                                {
                                    self.say(
                                        StatusKind::Success,
                                        format!("Continuing {}.", run.file_name),
                                    );
                                }
                            }
                        }
                        "cancel" => {
                            let target = self.confirm.take().and_then(|(kind, id)| {
                                matches!(kind, RowConfirm::Cancel)
                                    .then(|| self.run(id).cloned())
                                    .flatten()
                            });
                            if let Some(run) = target {
                                let input = json!({"run_id": run.id, "version": run.version});
                                if self
                                    .submit(
                                        request.db,
                                        request.scope,
                                        request.credential,
                                        "cancel",
                                        "base.bulk_data.import.cancel",
                                        input,
                                    )
                                    .await?
                                {
                                    self.say(
                                        StatusKind::Success,
                                        format!("Stopped {}.", run.file_name),
                                    );
                                }
                            }
                        }
                        "undo" => {
                            let target = self.confirm.take().and_then(|(kind, id)| {
                                matches!(kind, RowConfirm::Undo)
                                    .then(|| self.run(id).cloned())
                                    .flatten()
                            });
                            if let Some(run) = target {
                                let input = json!({"run_id": run.id, "version": run.version});
                                if self
                                    .submit(
                                        request.db,
                                        request.scope,
                                        request.credential,
                                        "undo",
                                        "base.bulk_data.import.undo",
                                        input,
                                    )
                                    .await?
                                {
                                    self.say(
                                        StatusKind::Success,
                                        format!("Undo started for {}.", run.file_name),
                                    );
                                }
                            }
                        }
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: self.pages.bulk.subscribe(),
        }]
    }
}
