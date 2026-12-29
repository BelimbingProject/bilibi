//! The tenant's import history, the person's export history and the company's
//! bulk update history.
use super::{dismiss, is_run, render, status, view, when, Confirmation, Pages, NEW};
use crate::{ExportRun, Run, RunState, UpdateRun, CREATE};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_authz::effective_capabilities;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::{ListState, PageCounts, FILTERS_FORM},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, BuiltinColumn, Card, ColumnType, ColumnsOutcome, CreateButton, FlexRow, FlexTable,
    Header, Html, IconButton, IconKind, ListColumns, ListSpec, Pagination, RecordLink, StatusKind,
    TableEmpty,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

const ARTIFACT: &str = "Where the server keeps the file";
const ERASED: &str = "People whose data was erased from the file";
bilibi_table_columns::table_columns! { "base/bulk_data",
    static IMPORTS = bilibi_table_columns::TableColumns::new("base_bulk_data_runs")
        .labels(&[
            ("format", "File format"),
            ("pass", "Step"),
            ("row_count", "Rows in the file"),
            ("next_row", "Next row"),
            ("undo_next_row", "Next row to undo"),
            ("cleaned_at", "File removed"),
            // "Updated" is the built-in count of updated records.
            ("updated_at", "Last updated"),
        ])
        .references(&[("company_id", "companies"), ("started_by", "users")])
        .shown(&[
            ("file_name", "file"),
            ("record_type", "type"),
            ("company_id", "company"),
            ("created_at", "started"),
        ])
        .exclude(&[
            ("erased_for", ERASED),
            ("source_artifact", ARTIFACT),
        ]);
    static EXPORTS = bilibi_table_columns::TableColumns::new("base_bulk_data_exports")
        .labels(&[
            ("access", "Permission used"),
            ("cleaned_at", "File removed"),
            ("expires_at", "File kept until"),
        ])
        .references(&[("company_id", "companies"), ("started_by", "users")])
        .shown(&[
            ("record_type", "export"),
            ("company_id", "company"),
            ("row_count", "rows"),
            ("created_at", "started"),
        ])
        .exclude(&[("erased_for", ERASED), ("artifact", ARTIFACT)]);
    static UPDATES = bilibi_table_columns::TableColumns::new("base_bulk_data_updates")
        .labels(&[
            ("chosen", "Rows chosen by"),
            ("next_row", "Next row"),
            ("updated_at", "Last updated"),
        ])
        .references(&[("company_id", "companies"), ("started_by", "users")])
        .shown(&[
            ("record_type", "update"),
            ("field", "sets"),
            ("created_at", "started"),
        ]);
}

const PAGE_SIZES: [u64; 3] = [25, 50, 100];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum History {
    Imports,
    Exports,
    Updates,
}

impl History {
    pub(super) fn operation(operation: &str) -> Option<Self> {
        match operation {
            "index" => Some(Self::Imports),
            "exports" => Some(Self::Exports),
            "updates" => Some(Self::Updates),
            _ => None,
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Imports => "Imports",
            Self::Exports => "Exports",
            Self::Updates => "Bulk updates",
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::Imports => {
                "Every import in the tenant: follow progress, check results and undo created records."
            }
            Self::Exports => "Download CSV files you exported from record lists.",
            Self::Updates => "See which records changed when you or your colleagues updated them together.",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Imports => "imports",
            Self::Exports => "exports",
            Self::Updates => "bulk-updates",
        }
    }

    fn columns(self, reports_actions: bool, company_scoped: bool) -> Vec<BuiltinColumn> {
        match self {
            Self::Imports => builtins(reports_actions, company_scoped),
            Self::Exports => export_builtins(company_scoped),
            Self::Updates => update_builtins(),
        }
    }
}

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

fn builtins(actions: bool, company_scoped: bool) -> Vec<BuiltinColumn> {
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
    ];
    // No mounted type belongs to one company, so every run's company is
    // empty: the column would only add an empty line to each touch card.
    if company_scoped {
        columns.push(BuiltinColumn::new("company", "Company"));
    }
    columns.extend([
        BuiltinColumn::new("state", "Status"),
        number("rows", "Rows"),
        number("created", "Created"),
        number("updated", "Updated"),
    ]);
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

fn export_builtins(company_scoped: bool) -> Vec<BuiltinColumn> {
    let mut started = BuiltinColumn::new("started", "Started");
    started.kind = ColumnType::Datetime;
    let mut rows = BuiltinColumn::new("rows", "Rows");
    rows.kind = ColumnType::Integer;
    let mut columns = vec![BuiltinColumn::new("export", "Export")];
    // No mounted exportable type belongs to one company, so every export's
    // company is empty: the column would only add an empty line to each touch card.
    if company_scoped {
        columns.push(BuiltinColumn::new("company", "Company"));
    }
    columns.extend([BuiltinColumn::new("state", "Status"), rows, started]);
    columns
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
    history: History,
    framed: bool,
    rows_changed: bool,
    runs: Vec<Run>,
    confirm: Option<(RowConfirm, i64)>,
    flash: Option<(StatusKind, String)>,
}

impl Index {
    pub(super) fn new(
        pages: Pages,
        history: History,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let actions = pages.bulk.any_reports_actions();
        let company_scoped = match history {
            History::Imports => pages.bulk.any_company_scoped(),
            History::Exports => pages.bulk.any_company_scoped_export(),
            History::Updates => false,
        };
        Ok(Self {
            pages,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: EXPORTS, IMPORTS, UPDATES
            columns: ListColumns::mount(history.id(), history.columns(actions, company_scoped))
                .map_err(|_| Error::Internal)?,
            history,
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

    fn row_actions(&self, run: &Run, may_create: bool, can_undo: bool) -> Result<Html> {
        if !may_create {
            return Ok(Html::EMPTY);
        }
        let key = run.id.to_string();
        let run_pass = is_run(run);
        let mut actions = Html::EMPTY;
        if run.state.pausable() && !run.stopped && !run.held {
            actions.push(&render(IconButton {
                id: &format!("imports-pause-{key}"),
                kind: IconKind::Neutral,
                event: "pause",
                data_role: "write",
                name: "run",
                value: &key,
                ..IconButton::new(
                    "pause",
                    if run_pass {
                        "Pause import"
                    } else {
                        "Pause check"
                    },
                )
            })?);
            actions.push(&render(IconButton {
                id: &format!("imports-cancel-{key}"),
                kind: IconKind::Danger,
                event: if run_pass { "request_cancel" } else { "cancel" },
                data_role: if run_pass { "" } else { "write" },
                name: "run",
                value: &key,
                ..IconButton::new(
                    "stop",
                    if run_pass {
                        "Stop import"
                    } else {
                        "Stop check"
                    },
                )
            })?);
        } else if run.state == RunState::Paused || (run.state.pausable() && run.held) {
            if run.source.is_some() {
                actions.push(&render(IconButton {
                    id: &format!("imports-resume-{key}"),
                    kind: IconKind::Neutral,
                    event: "resume",
                    data_role: "write",
                    name: "run",
                    value: &key,
                    ..IconButton::new(
                        "play",
                        match (run.held, run_pass) {
                            (true, true) => "Resume import",
                            (true, false) => "Resume check",
                            (false, true) => "Continue import",
                            (false, false) => "Continue check",
                        },
                    )
                })?);
            }
            actions.push(&render(IconButton {
                id: &format!("imports-cancel-{key}"),
                kind: IconKind::Danger,
                event: if run_pass { "request_cancel" } else { "cancel" },
                data_role: if run_pass { "" } else { "write" },
                name: "run",
                value: &key,
                ..IconButton::new(
                    "stop",
                    if run_pass {
                        "Stop import"
                    } else {
                        "Stop check"
                    },
                )
            })?);
        } else if can_undo {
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
                self.say(StatusKind::Error, bilibi_ui::forbidden("change imports"));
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
            Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                self.say(StatusKind::Error, bilibi_ui::stale_record());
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
        let object = db.get_mut_to_read().await?;
        let client: &tokio_postgres::Client = object;
        if self.history != History::Imports {
            return self.render_history(db, scope).await;
        }
        let display = pages.display(client, scope).await?;
        let may_create = effective_capabilities(client, scope)
            .await?
            .contains(CREATE);
        let size = self.state.page_size as i64;
        let (mut runs, total) = pages
            .bulk
            .runs(client, scope, self.state.offset() as i64, size)
            .await?;
        if self.clamp(total) {
            runs = pages
                .bulk
                .runs(client, scope, self.state.offset() as i64, size)
                .await?
                .0;
        }
        let mut undoable = std::collections::HashSet::new();
        if may_create {
            for run in &runs {
                if pages
                    .bulk
                    .undo_availability(client, scope, run)
                    .await?
                    .available
                {
                    undoable.insert(run.id);
                }
            }
        }
        let companies = pages.bulk.run_companies(client, scope, &runs).await?;
        db.release();
        self.runs = runs.clone();
        if self.rows_changed {
            self.columns.load(&runs, |run: &Run| run.id.to_string());
        }
        let header = render(Header {
            title: Html::text("Imports"),
            subtitle: self.history.description(),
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
                .slot(
                    "company",
                    Html::text(companies.get(&run.id).map_or("—", String::as_str)),
                )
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
            row.actions = self.row_actions(run, may_create, undoable.contains(&run.id))?;
            row.dom_id = Some(format!("imports-{key}"));
            rows.push(row);
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let ids = runs.iter().map(|run| run.id);
        IMPORTS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new("imports", self.columns.flex_columns(), rows)
            .pagination(Pagination::new("imports-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = "Imports";
        table.framed = false;
        table.actions = may_create;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if may_create {
                "No imports yet. Use + Import to upload a CSV or JSONL file."
            } else {
                "No imports yet."
            })));
        }
        let card = render(Card {
            id: "imports-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let mut parts = vec![header, card];
        if let Some((confirm, id)) = self.confirm {
            if let Some(run) = runs.iter().find(|run| {
                run.id == id
                    && match confirm {
                        RowConfirm::Cancel => is_run(run),
                        RowConfirm::Undo => undoable.contains(&id),
                    }
            }) {
                let (consequence, detail, confirm_label, working, event) = match confirm {
                    RowConfirm::Cancel => (
                        format!("Stop importing {}?", run.file_name),
                        "Changes already saved will remain.".to_owned(),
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
                })?);
            } else {
                self.confirm = None;
            }
        }
        view("imports-index", &self.flash, parts)
    }

    /// Moves a page past the end, from a stale link or Back, to the last
    /// page; true when the rows must be read again.
    fn clamp(&mut self, total: i64) -> bool {
        let pages = (total.max(0) as u64).div_ceil(self.state.page_size);
        self.state.clamp_to_last_page(pages, true)
    }

    async fn render_history(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let client = db.get_mut_to_read().await?;
        let display = self.pages.display(client, scope).await?;
        let limit = self.state.page_size as i64;
        let (rows, total, empty) = match self.history {
            History::Exports => {
                let (mut runs, total) = self
                    .pages
                    .bulk
                    .export_history(client, scope, self.state.offset() as i64, limit, None)
                    .await?;
                if self.clamp(total) {
                    runs = self
                        .pages
                        .bulk
                        .export_history(client, scope, self.state.offset() as i64, limit, None)
                        .await?
                        .0;
                }
                let reader: &tokio_postgres::Client = client;
                let companies = self
                    .pages
                    .bulk
                    .export_run_companies(reader, scope, &runs)
                    .await?;
                if self.rows_changed {
                    self.columns
                        .load(&runs, |run: &ExportRun| run.id.to_string());
                }
                let ids = runs.iter().map(|run| run.id);
                EXPORTS.load(db, scope, &mut self.columns, ids).await?;
                (
                    self.exports(&runs, &companies, &display)?,
                    total,
                    "No exports yet. Use Export CSV on a record list.",
                )
            }
            History::Updates => {
                let client: &tokio_postgres::Client = client;
                let (mut runs, total) = self
                    .pages
                    .bulk
                    .update_history(client, scope, self.state.offset() as i64, limit)
                    .await?;
                if self.clamp(total) {
                    runs = self
                        .pages
                        .bulk
                        .update_history(client, scope, self.state.offset() as i64, limit)
                        .await?
                        .0;
                }
                if self.rows_changed {
                    self.columns
                        .load(&runs, |run: &UpdateRun| run.id.to_string());
                }
                let ids = runs.iter().map(|run| run.id);
                UPDATES.load(db, scope, &mut self.columns, ids).await?;
                (
                    self.updates(&runs, &display)?,
                    total,
                    "No bulk updates yet. Select records on a list and choose a bulk action.",
                )
            }
            History::Imports => return Err(Error::Internal),
        };
        let id = self.history.id();
        let pagination_id = format!("{id}-pagination");
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let mut table = FlexTable::new(id, self.columns.flex_columns(), rows)
            .pagination(Pagination::new(&pagination_id, counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = self.history.title();
        table.framed = false;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(empty)));
        }
        let body = render(table)?;
        let header = render(Header {
            title: Html::text(self.history.title()),
            subtitle: self.history.description(),
            ..Header::default()
        })?;
        let card = render(Card {
            id: &format!("{id}-card"),
            inner_class: "p-0",
            body,
            ..Card::default()
        })?;
        view(&format!("{id}-index"), &self.flash, vec![header, card])
    }

    fn exports(
        &self,
        exports: &[ExportRun],
        companies: &std::collections::BTreeMap<i64, String>,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Vec<FlexRow>> {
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
                .slot(
                    "company",
                    Html::text(companies.get(&run.id).map_or("—", String::as_str)),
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
        Ok(rows)
    }

    fn updates(
        &self,
        updates: &[UpdateRun],
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Vec<FlexRow>> {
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
                    super::update::sets(
                        &self.pages.bulk,
                        &format!("bulk-updates-sets-{key}"),
                        field,
                        run,
                    )?,
                )
                .slot("state", super::update::status(run)?)
                .slot("updated", Html::text(&run.counts.update.to_string()))
                .slot("skipped", Html::text(&run.counts.skip.to_string()))
                .slot("errors", Html::text(&run.counts.error.to_string()))
                .slot("started", when(display, &started_id, run.created_at)?);
            row.dom_id = Some(format!("bulk-updates-{key}"));
            rows.push(row);
        }
        Ok(rows)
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
                        FILTERS_FORM => self.state.apply_filters(
                            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ),
                        "grid" => match self.columns.handle(
                            &params::string_values_checked(value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ) {
                            ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                            ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                self.rows_changed = false
                            }
                        },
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
                                    is_run(run)
                                        && matches!(run.state, RunState::Running | RunState::Paused)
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
                                .map(|run| run.id);
                            if let Some(run_id) = target {
                                let client = &**request.db.get().await?;
                                if effective_capabilities(client, request.scope)
                                    .await?
                                    .contains(CREATE)
                                {
                                    let bulk = &self.pages.bulk;
                                    let run = bulk.run(client, request.scope, run_id).await?;
                                    if bulk
                                        .undo_availability(client, request.scope, &run)
                                        .await?
                                        .available
                                    {
                                        self.flash = None;
                                        self.confirm = Some((RowConfirm::Undo, run_id));
                                    }
                                }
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
                            let target = if let Some(id) = get("run") {
                                id.parse()
                                    .ok()
                                    .and_then(|id| self.run(id))
                                    .filter(|run| !is_run(run))
                            } else if let Some((RowConfirm::Cancel, id)) = self.confirm.take() {
                                self.run(id).filter(|run| is_run(run))
                            } else {
                                None
                            }
                            .cloned();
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
                                        if is_run(&run) {
                                            format!("Stopped importing {}.", run.file_name)
                                        } else {
                                            "Check stopped. File returned to draft.".into()
                                        },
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
