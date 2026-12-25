//! The `/system/schedule` operator board.
//!
//! Contributions supply defaults; operators can set a fixed clock time and zone.
//! The board reads tasks, run
//! history and diagnostics through the Schedule API and polls them on the host's
//! refresh. `can_execute`/`can_manage` only choose which controls to draw. Every
//! command re-asks Authz before it acts (`authorize_operator`, the same check
//! the Schedule API repeats inside its transaction), and a refusal flashes the
//! denial and redraws the controls instead of clearing the page.
//!
//! Enable, Pause and Disable confirm through the shared dialog. The request
//! holds the task whose consequence the dialog states and the confirmation
//! acts on that held task, never on a client-supplied key; a confirmation with
//! nothing held is a stale click and does nothing. Resume runs on click.
//!
//! History dates use the shared `bilibi_datetime::PeriodFilter`, bounding
//! calendar days in the zone the Started column displays in (company,
//! browser-local or UTC).
use crate::{
    board::{self, Availability, Diagnostics, DueWork, RunQuery, RunSort, TaskSort},
    phrase, timing, Audience, OwnTenant, Run, Schedule, ScheduleWriter, Task, TenantCounts,
    TenantFacts, Trigger, EXECUTE, MANAGE, TENANT_RUN, VIEW,
};
use askama::Template;
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{
    filter::{Outcome as PeriodOutcome, PeriodFilter},
    Clock, DisplayContext, DisplayPolicy, Format, Mode, Period, Precision,
};
use bilibi_locale::Locales;
use bilibi_settings::{ScopeKind, Settings};
use bilibi_tenancy::{Scope, Tenants};
use bilibi_ui::{
    choices, forbidden,
    forms::{Field, InputKind},
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, stale_record, Alert, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, ColumnType,
    ColumnsOutcome, CommitStates, CommitStatus, ConfirmDialog, ErrorSummary, Filter, FilterToolbar,
    FlashMap, FlexRow, FlexTable, Form, Html, IconButton, IconKind, InlineForm, ListColumns,
    ListSpec, ListState, PageCounts, Pagination, RowMode, SortDir, StatusKind, Tab, TableEmpty,
    Tabs, ToolbarControl, NO_FLASH,
};
use jiff::{tz::TimeZone, Timestamp};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/schedule",
    static RUN_LOG = bilibi_table_columns::TableColumns::new("base_schedule_runs")
        .unscoped("The page read lists a tenant administrator their own tenant's runs only")
        .labels(&[
            ("attempt", "Try"),
            ("expression", "Set to run at"),
            ("key", "Task"),
            ("occurrence_id", "Planned run"),
        ])
        .shown(&[
            ("tenant_id", "tenant"),
            ("trigger", "source"),
            ("triggered_by_name", "source"),
            ("triggered_by_user_id", "source"),
            ("runtime_ms", "runtime"),
        ])
        .exclude(&[("output_excerpt", "Raw job output; the page never reads it")]);
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "See every scheduled task and how its last runs went.";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const PERIOD_KEYS: [&str; 3] = ["period", "from", "to"];
const DENIED: &str = "change schedules";
const TASK_ENABLE: &str = "base.schedule_agent.task.enable";
const TASK_DISABLE: &str = "base.schedule_agent.task.disable";
const TASK_PAUSE: &str = "base.schedule_agent.task.pause";
const TASK_RESUME: &str = "base.schedule_agent.task.resume";
const TASK_RUN_NOW: &str = "base.schedule_agent.task.run_now";
const TENANT_TASK_RUN_NOW: &str = "base.schedule_agent.tenant_task.run_now";
const TASK_SET_TIME: &str = "base.schedule_agent.task.set_time";
const TASK_RESET_TIME: &str = "base.schedule_agent.task.reset_time";
const RETENTION_SET: &str = "base.schedule_agent.retention.set";
const TABS: [(&str, &str); 3] = [
    ("tasks", "Tasks"),
    ("history", "History"),
    ("settings", "Settings"),
];

fn spec(
    sortable: &[(&str, SortDir)],
    default: &str,
    names: [&str; 4],
    size: &str,
    filters: Vec<(&str, Filter)>,
) -> Arc<ListSpec> {
    ListSpec {
        sortable: sortable
            .iter()
            .map(|(key, dir)| ((*key).into(), *dir))
            .collect(),
        default_sort: Some(default.into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: size.into(),
        param_names: bilibi_ui::list_state::ParamNames {
            search: names[0].into(),
            page: names[1].into(),
            sort_by: names[2].into(),
            sort_dir: names[3].into(),
        },
        filters: filters
            .into_iter()
            .map(|(key, filter)| (key.into(), filter))
            .collect(),
        ..ListSpec::default()
    }
    .shared()
    .expect("schedule board list spec")
}
/// Query names: tasks are not paged, so their page keys never reach the URL.
static TASKS: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut statuses = vec![""];
    statuses.extend(board::TASK_STATUSES);
    spec(
        &[
            ("name", SortDir::Asc),
            ("next_due", SortDir::Asc),
            ("last_run", SortDir::Asc),
        ],
        "next_due",
        ["task_search", "task_page", "task_sort", "task_dir"],
        "task_page_size",
        vec![("task_status", Filter::one_of(&statuses, ""))],
    )
});
static RUNS: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut statuses = vec![""];
    statuses.extend(board::RUN_STATUSES);
    spec(
        &[
            ("started_at", SortDir::Desc),
            ("name", SortDir::Asc),
            ("source", SortDir::Asc),
            ("status", SortDir::Asc),
        ],
        "started_at",
        ["run_search", "page", "run_sort", "run_dir"],
        "page_size",
        vec![
            ("run_status", Filter::one_of(&statuses, "")),
            ("run_tenant", Filter::string("")),
        ],
    )
});

/// The board's own columns: a sortable
/// one keeps the source's sort key and button id, so the heading raises the
/// same intent the plain table did.
fn builtin(id: &str, label: &str, kind: ColumnType, sort: Option<(&str, &str)>) -> BuiltinColumn {
    let mut column = BuiltinColumn::new(id, label);
    column.kind = kind;
    if let Some((key, table)) = sort {
        column = column.sortable(key);
        column.sort_id = Some(format!("{table}-sort-{key}"));
    }
    column
}
fn task_builtins() -> Vec<BuiltinColumn> {
    let sortable = |id, label, kind| builtin(id, label, kind, Some((id, "schedule-tasks")));
    vec![
        sortable("name", "Label", ColumnType::String),
        builtin("source", "Source", ColumnType::String, None),
        builtin("cron", "Schedule", ColumnType::String, None),
        sortable("next_due", "Next run", ColumnType::Datetime),
        builtin("status", "Status", ColumnType::String, None),
        sortable("last_run", "Last run", ColumnType::Datetime),
        builtin("result", "Result", ColumnType::String, None),
    ]
}
fn run_builtins() -> Vec<BuiltinColumn> {
    let sortable = |id, label, kind| builtin(id, label, kind, Some((id, "schedule-runs")));
    vec![
        sortable("started_at", "Started", ColumnType::Datetime),
        sortable("name", "Label", ColumnType::String),
        sortable("source", "Source", ColumnType::String),
        sortable("status", "Status", ColumnType::String),
        builtin("tenant", "Tenant", ColumnType::String, None),
        builtin("detail", "Detail", ColumnType::String, None),
    ]
}
fn columns(id: &str, builtins: Vec<BuiltinColumn>) -> Result<ListColumns> {
    // columns: RUN_LOG; a task is declared in code and has no table
    ListColumns::mount(id, builtins).map_err(|_| Error::Internal)
}

struct Core {
    schedule: Arc<Schedule>,
    settings: Arc<Settings>,
    display: Arc<DisplayPolicy>,
    locales: Arc<Locales>,
    tenants: Arc<Tenants>,
    writer: Arc<dyn ScheduleWriter>,
}
pub struct SchedulePage(Arc<Core>);
impl SchedulePage {
    pub fn new(
        schedule: Arc<Schedule>,
        settings: Arc<Settings>,
        display: Arc<DisplayPolicy>,
        locales: Arc<Locales>,
        tenants: Arc<Tenants>,
        writer: Arc<dyn ScheduleWriter>,
    ) -> Self {
        Self(Arc::new(Core {
            schedule,
            settings,
            display,
            locales,
            tenants,
            writer,
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Enable,
    Pause,
    Disable,
    ResetTime,
}
impl Command {
    fn parse(event: &str) -> Option<Self> {
        match event {
            "request_enable" | "enable" => Some(Self::Enable),
            "request_pause" | "pause" => Some(Self::Pause),
            "request_disable" | "disable" => Some(Self::Disable),
            "request_reset_time" | "reset_time" => Some(Self::ResetTime),
            _ => None,
        }
    }
    fn event(self) -> &'static str {
        match self {
            Self::Enable => "enable",
            Self::Pause => "pause",
            Self::Disable => "disable",
            Self::ResetTime => "reset_time",
        }
    }
    fn verb(self) -> &'static str {
        match self {
            Self::Enable => "Enable",
            Self::Pause => "Pause",
            Self::Disable => "Disable",
            Self::ResetTime => "Reset to code default",
        }
    }
    fn working(self) -> &'static str {
        match self {
            Self::Enable => "Enabling…",
            Self::Pause => "Pausing…",
            Self::Disable => "Disabling…",
            Self::ResetTime => "Resetting…",
        }
    }
    /// What the command sets running, or what it does to queued work, which
    /// resuming or re-enabling does not bring back.
    fn consequence(self, task: &Task) -> String {
        if self == Self::ResetTime {
            return format!("Task “{}” will use its code default time again.", task.name);
        }
        let done = match self {
            Self::Enable => "enabled",
            Self::Pause => "paused",
            Self::Disable => "disabled",
            Self::ResetTime => unreachable!(),
        };
        format!("Task “{}” will be {done}.", task.name)
    }
    fn detail(self, task: &Task) -> String {
        match self {
            Self::Enable => match task.waits_to_delete {
                Some(deletes) => format!("It will delete {deletes} for good."),
                None if task.suppressed => "The task stays paused until it is resumed.".into(),
                None => format!(
                    "It runs on its schedule ({}, {}).",
                    task.clock_expression, task.clock_timezone
                ),
            },
            Self::Pause => "Runs already queued are cancelled.".into(),
            Self::Disable => "Runs already queued are cancelled.".into(),
            Self::ResetTime => format!("The default is {}. Runs already queued at the old time are cancelled. Its enabled and paused state stays the same.", phrase::show(task.expression,task.timezone,task.timezone,Timestamp::now()).words),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Loaded {
    Available,
    Unavailable,
    InvalidFilters,
}

struct TimeEditor {
    task: Task,
    zone: String,
    value: String,
}

struct Board {
    core: Arc<Core>,
    tab: &'static str,
    tasks: ListState,
    runs: ListState,
    period_params: HashMap<String, String>,
    period: Option<Period>,
    period_filter: PeriodFilter,
    /// Each table's column arrangement and row height, kept while mounted.
    task_columns: ListColumns,
    run_columns: ListColumns,
    audience: Audience,
    browser_zone: Option<String>,
    /// A fresh server mount must obtain a report even if its DOM hook survives.
    timezone_request: String,
    pending: Option<(Command, Task)>,
    time_editor: Option<TimeEditor>,
    time_outcomes: CommitStates,
    viewer_zone: Option<String>,
    flash: Option<(StatusKind, String)>,
}
impl Board {
    fn new(core: Arc<Core>, query: &HashMap<String, String>) -> Result<Self> {
        let (tab, tasks, runs) = parse(query)?;
        let period_params = period_params(query);
        let clock = DisplayContext::anonymous().clock(None, Timestamp::now());
        let initial_period = Period::parse(|key| period_params.get(key).cloned(), clock.today);
        Ok(Self {
            core,
            tab,
            tasks,
            runs,
            period_params,
            period: None,
            period_filter: PeriodFilter::new("schedule-history-period", initial_period, &clock),
            task_columns: columns("schedule-tasks", task_builtins())?
                .with_record_fields(task_fields::ALL.iter().copied()),
            run_columns: columns("schedule-runs", run_builtins())?
                .with_record_fields(run_fields::ALL.iter().copied()),
            audience: Audience::Operator,
            browser_zone: None,
            timezone_request: uuid::Uuid::new_v4().to_string(),
            pending: None,
            time_editor: None,
            time_outcomes: CommitStates::default(),
            viewer_zone: None,
            flash: None,
        })
    }
}

/// A tenant administrator has no Settings tab: retention is the operator's.
fn tabs_for(audience: Audience) -> &'static [(&'static str, &'static str)] {
    match audience {
        Audience::Operator => &TABS,
        Audience::Tenant => &TABS[..2],
    }
}
fn parse(query: &HashMap<String, String>) -> Result<(&'static str, ListState, ListState)> {
    let tab = TABS
        .iter()
        .find(|(id, _)| query.get("tab").map(String::as_str) == Some(*id))
        .map_or("tasks", |(id, _)| *id);
    let tasks = ListState::parse(query, TASKS.clone()).map_err(|_| Error::Internal)?;
    let runs = ListState::parse(query, RUNS.clone()).map_err(|_| Error::Internal)?;
    Ok((tab, tasks, runs))
}
fn period_params(values: &HashMap<String, String>) -> HashMap<String, String> {
    PERIOD_KEYS
        .iter()
        .filter_map(|key| {
            let value = values.get(*key)?;
            (value.len() <= 32).then(|| ((*key).to_owned(), value.clone()))
        })
        .collect()
}

impl Board {
    async fn clock(&self, db: &Db, scope: &Scope) -> Result<Clock> {
        let client = db.get().await?;
        let locale = self
            .core
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        let display = self
            .core
            .display
            .display(&**client, scope, None, locale)
            .await?;
        Ok(display.clock(self.browser_zone.as_deref(), Timestamp::now()))
    }
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.tasks.to_params();
        query.remove("task_page");
        query.remove("task_page_size");
        query.extend(self.runs.to_params());
        if let Some(period) = &self.period {
            query.extend(period.params().into_iter().map(|(k, v)| (k.to_owned(), v)));
        }
        query.insert("tab".into(), self.tab.into());
        query
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    /// One command's outcome. A refusal is a flash, never a page-clearing error.
    fn outcome(&mut self, result: Result<()>, success: &str) -> Result<()> {
        match result {
            Ok(()) => self.flash(StatusKind::Success, success),
            Err(Error::Forbidden) => self.flash(StatusKind::Error, forbidden(DENIED)),
            Err(Error::Refused(message)) => self.flash(StatusKind::Error, message),
            Err(Error::Conflict | Error::Stale { .. }) => {
                self.flash(StatusKind::Error, stale_record())
            }
            Err(Error::NotFound) => self.flash(
                StatusKind::Error,
                "That schedule definition is no longer installed.",
            ),
            Err(error @ (Error::Unauthorized | Error::StepUpRequired { .. })) => return Err(error),
            Err(_) => self.flash(
                StatusKind::Error,
                "Schedule state is unavailable; no action was confirmed.",
            ),
        }
        Ok(())
    }
    async fn allowed(&self, db: &Db, scope: &Scope, capability: &str) -> Result<bool> {
        let client = db.get().await?;
        match authorize_operator(&**client, scope, capability).await {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn event(&mut self, request: &mut LiveRequest<'_, Scope>, value: &Value) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let key = get("key").unwrap_or_default().to_owned();
        let schedule = self.core.schedule.clone();
        if get("type") != Some("browser_timezone") {
            let client = request.db.get().await?;
            self.audience = schedule.audience(&**client, request.scope).await?;
        }
        match get("type").ok_or(Error::Invalid)? {
            "browser_timezone" => {
                self.browser_zone = Some(
                    get("timezone")
                        .filter(|zone| zone.len() <= 64 && bilibi_datetime::valid_timezone(zone))
                        // company-day: a filter over run times in the reader's own zone.
                        .unwrap_or("Etc/UTC")
                        .to_owned(),
                );
            }
            "filter_tasks" => {
                let posted = params::form_values_checked(value, "task", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let mut mapped = HashMap::new();
                if let Some(search) = posted.get("search") {
                    mapped.insert("search".to_owned(), search.clone());
                }
                if let Some(status) = posted.get("status") {
                    mapped.insert("task_status".to_owned(), status.clone());
                }
                self.tasks.apply_filters(&mapped);
            }
            "sort_tasks" => {
                self.tasks.next_sort(get("sort").unwrap_or_default());
            }
            "grid_tasks" => match self.task_columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(column) => {
                    self.tasks.next_sort(&column);
                }
                ColumnsOutcome::Update | ColumnsOutcome::Noop => {}
            },
            "filter_runs" => {
                self.runs.apply_filters(
                    &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                );
            }
            "sort_runs" => {
                self.runs.next_sort(get("sort").unwrap_or_default());
            }
            "grid_runs" => match self.run_columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(column) => {
                    self.runs.next_sort(&column);
                }
                ColumnsOutcome::Update | ColumnsOutcome::Noop => {}
            },
            "page" => self.runs.put_page(get("page")),
            "clear-flash" => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
                {
                    self.flash = None;
                }
            }
            "edit_time" => {
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let Some(zone) = self.viewer_zone.clone() else {
                    return Ok(());
                };
                let client = request.db.get().await?;
                let task = schedule
                    .tasks(&**client, request.scope, Timestamp::now())
                    .await?
                    .into_iter()
                    .find(|task| task.key == key)
                    .ok_or(Error::NotFound)?;
                let Some(expression) = phrase::editable(
                    &task.clock_expression,
                    &task.clock_timezone,
                    &zone,
                    Timestamp::now(),
                ) else {
                    return Ok(());
                };
                let cron = crate::cron::Cron::parse(&expression).map_err(|_| Error::Invalid)?;
                let time = format!(
                    "{:02}:{:02}",
                    cron.hour_values()[0],
                    cron.minute_values()[0]
                );
                self.time_editor = Some(TimeEditor {
                    task,
                    zone,
                    value: time,
                });
            }
            "cancel_time" => self.time_editor = None,
            "save_time" => {
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.time_editor = None;
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let (task_key, timing_version, zone, time_value) = {
                    let Some(editor) = &mut self.time_editor else {
                        return Ok(());
                    };
                    editor.value =
                        params::form_values_checked(value, "timing", params::FIELD_LIMIT)
                            .map_err(Error::refused)?
                            .get("time")
                            .cloned()
                            .unwrap_or_default();
                    (
                        editor.task.key,
                        editor.task.timing_version.clone(),
                        editor.zone.clone(),
                        editor.value.clone(),
                    )
                };
                let input = json!({
                    "key": task_key,
                    "version": timing_version,
                    "time": time_value,
                    "timezone": zone,
                });
                let result = self
                    .core
                    .writer
                    .submit(request, "save_time", TASK_SET_TIME, input)
                    .await;
                let status = match result {
                    Ok(_) => CommitStatus::Saved,
                    Err(Error::Invalid) => {
                        CommitStatus::Error("Time must be a valid hour and minute.".into())
                    }
                    Err(Error::Refused(message)) => CommitStatus::Error(message),
                    Err(Error::Conflict | Error::Stale { .. }) => {
                        CommitStatus::Error(stale_record().into())
                    }
                    Err(Error::Forbidden) => CommitStatus::Error(forbidden(DENIED)),
                    Err(error @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
                        return Err(error)
                    }
                    Err(_) => CommitStatus::failure(),
                };
                let saved = status == CommitStatus::Saved;
                self.time_outcomes.put(task_key, status);
                if saved {
                    self.time_editor = None;
                    self.flash = None;
                }
            }
            "run_now" => {
                let contract = if self.audience == Audience::Tenant {
                    TENANT_TASK_RUN_NOW
                } else {
                    TASK_RUN_NOW
                };
                let result = self
                    .core
                    .writer
                    .submit(request, "run_now", contract, json!({"key": key}))
                    .await;
                self.outcome(result.map(|_| ()), "Run queued.")?;
            }
            "resume" => {
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let result = self
                    .core
                    .writer
                    .submit(request, "resume", TASK_RESUME, json!({"key": key}))
                    .await;
                self.outcome(result.map(|_| ()), "Task resumed.")?;
            }
            "cancel_command" => self.pending = None,
            event @ ("request_enable" | "request_pause" | "request_disable"
            | "request_reset_time") => {
                let command = Command::parse(event).ok_or(Error::Invalid)?;
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let client = request.db.get().await?;
                match schedule
                    .tasks(&**client, request.scope, Timestamp::now())
                    .await
                {
                    Ok(tasks) => match tasks.into_iter().find(|task| task.key == key) {
                        Some(task) => {
                            self.flash = None;
                            self.pending = Some((command, task));
                        }
                        None => self.outcome(Err(Error::NotFound), "")?,
                    },
                    Err(error) => self.outcome(Err(error), "")?,
                }
            }
            event @ ("enable" | "pause" | "disable" | "reset_time") => {
                let command = Command::parse(event).ok_or(Error::Invalid)?;
                // The refusal comes first, so a revoked operator hears it even
                // from a forged event.
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let Some((held, task)) = self.pending.take() else {
                    return Ok(());
                };
                if held != command {
                    self.pending = Some((held, task));
                    return Ok(());
                }
                let (contract, input, success) = match command {
                    Command::Enable => (TASK_ENABLE, json!({"key": task.key}), "Task enabled."),
                    Command::Disable => (TASK_DISABLE, json!({"key": task.key}), "Task disabled."),
                    Command::ResetTime => (
                        TASK_RESET_TIME,
                        json!({"key": task.key, "version": task.timing_version}),
                        "Task time reset to code default.",
                    ),
                    Command::Pause => (TASK_PAUSE, json!({"key": task.key}), "Task paused."),
                };
                let result = self
                    .core
                    .writer
                    .submit(request, event, contract, input)
                    .await;
                if result.is_ok() && command == Command::ResetTime {
                    if self
                        .time_editor
                        .as_ref()
                        .is_some_and(|editor| editor.task.key == task.key)
                    {
                        self.time_editor = None;
                    }
                    self.time_outcomes.put(task.key, CommitStatus::None);
                }
                let success = match (&result, command) {
                    (Ok(false), Command::Enable) => "Task was already enabled.",
                    (Ok(false), Command::Disable) => "Task was already disabled.",
                    _ => success,
                };
                self.outcome(result.map(|_| ()), success)?;
            }
            "save_retention" => {
                if !self.allowed(request.db, request.scope, MANAGE).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(());
                }
                let days = params::form_values_checked(value, "retention", params::FIELD_LIMIT)
                    .map_err(Error::refused)?
                    .get("days")
                    .and_then(|days| days.trim().parse::<i64>().ok())
                    .filter(|days| (board::KEEP_DAYS_MIN..=board::KEEP_DAYS_MAX).contains(days));
                let Some(days) = days else {
                    self.flash(StatusKind::Error, retention_bounds());
                    return Ok(());
                };
                let result = self
                    .core
                    .writer
                    .submit(
                        request,
                        "save_retention",
                        RETENTION_SET,
                        json!({"days": days}),
                    )
                    .await;
                self.outcome(result.map(|_| ()), "Retention saved.")?;
            }
            kind => {
                let clock = self.clock(request.db, request.scope).await?;
                match self
                    .period_filter
                    .event_checked(kind, value, &clock)
                    .map_err(Error::refused)?
                {
                    Some(PeriodOutcome::Applied(period)) => {
                        self.period_params = period
                            .params()
                            .into_iter()
                            .map(|(k, v)| (k.to_owned(), v))
                            .collect();
                        self.runs.page = 1;
                    }
                    Some(PeriodOutcome::Update) => {}
                    None => return Err(Error::Invalid),
                }
            }
        }
        Ok(())
    }

    /// The Settings page narrowed to the keep periods `key` deletes by. A
    /// period with no installation-wide value is saved on this tenant.
    fn keep_settings(&self, key: &str) -> String {
        let periods = self
            .core
            .schedule
            .definition(key)
            .and_then(|item| item.decision)
            .map_or(&[][..], |decision| decision.periods);
        let per_tenant = self.core.settings.definitions().all().any(|entry| {
            periods.contains(&entry.pattern)
                && entry
                    .setting
                    .definition()
                    .is_some_and(|definition| !definition.scopes.contains(&ScopeKind::Global))
        });
        let scope = if per_tenant { "&company=tenant" } else { "" };
        format!("/system/settings?keys={}{scope}", periods.join(","))
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let core = self.core.clone();
        let client = db.get().await?;
        let now = Timestamp::now();
        let locale = core.locales.resolve(&**client, scope, None).await?.locale;
        let display = core.display.display(&**client, scope, None, locale).await?;
        let capabilities = effective_capabilities(&**client, scope).await?;
        self.audience = if capabilities.contains(VIEW) {
            Audience::Operator
        } else {
            Audience::Tenant
        };
        if self.audience == Audience::Tenant && self.tab == "settings" {
            self.tab = "tasks";
        }
        let can_execute = match self.audience {
            Audience::Operator => capabilities.contains(EXECUTE),
            Audience::Tenant => capabilities.contains(TENANT_RUN),
        };
        let can_manage = capabilities.contains(MANAGE);
        let all_tasks = match core.schedule.tasks(&**client, scope, now).await {
            Ok(tasks) => Some(tasks),
            Err(Error::Unauthorized) => return Err(Error::Unauthorized),
            Err(Error::Forbidden) => return Err(Error::Forbidden),
            Err(_) => None,
        };
        let diagnostics = core
            .schedule
            .diagnostics(&**client, all_tasks.as_deref(), now)
            .await;
        let clock = display.clock(self.browser_zone.as_deref(), now);
        let zone_name = clock.timezone.clone();
        self.viewer_zone =
            (display.mode != Mode::Local || self.browser_zone.is_some()).then(|| zone_name.clone());
        let mut body = Html::default();
        match self.tab {
            "tasks" => body.push(&self.tasks_panel(
                all_tasks.as_deref(),
                &display,
                (&zone_name, now),
                can_execute,
                can_manage,
            )?),
            "history" => {
                let zone = TimeZone::get(&zone_name).unwrap_or(TimeZone::UTC);
                body.push(
                    &self
                        .history_panel(db, &core, scope, &display, &clock, zone)
                        .await?,
                )
            }
            _ => {
                let days = board::keep_days(&core.settings, &**client).await.ok();
                body.push(&retention_panel(days, can_manage)?);
            }
        }
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        // Each tab is the current address with its own `tab`, so a view can be linked and Back returns to it.
        let tab_paths: Vec<(String, String, &str, &str)> = tabs_for(self.audience)
            .iter()
            .map(|(id, label)| {
                let mut query = self.query();
                query.insert("tab".into(), (*id).into());
                (
                    format!("schedule-tab-{id}"),
                    params::address("/system/schedule", &query),
                    *id,
                    *label,
                )
            })
            .collect();
        let tabs = render(Tabs {
            id: "schedule-tabs",
            label: "Schedule views",
            class: "ui-before",
            tabs: tab_paths
                .iter()
                .map(|(dom, href, id, label)| Tab {
                    id: dom,
                    ..Tab::patch(href, label, self.tab == *id)
                })
                .collect(),
        })?;
        let dialog = match &self.pending {
            Some((command, task)) => {
                let (consequence, detail) = (command.consequence(task), command.detail(task));
                render(ConfirmDialog {
                    id: "schedule-command-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: command.verb(),
                    working: command.working(),
                    confirm_event: command.event(),
                    cancel_event: "cancel_command",
                })?
            }
            None => Html::default(),
        };
        BoardView {
            flash,
            // Platform health is the operator's; a tenant administrator sees none.
            diagnostics: if self.audience == Audience::Operator {
                diagnostic_cards(&diagnostics)
            } else {
                Vec::new()
            },
            tabs,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    fn tasks_panel(
        &mut self,
        tasks: Option<&[Task]>,
        display: &DisplayContext,
        (viewer_zone, now): (&str, Timestamp),
        can_execute: bool,
        can_manage: bool,
    ) -> Result<Html> {
        let status = self.tasks.filters["task_status"].clone();
        let sort = match self.tasks.sort_by.as_deref() {
            Some("name") => TaskSort::Name,
            Some("last_run") => TaskSort::LastRun,
            _ => TaskSort::NextDue,
        };
        let shown = tasks.map(|tasks| {
            board::filter_tasks(
                tasks.to_vec(),
                &self.tasks.search,
                (!status.is_empty()).then_some(status.as_str()),
                sort,
                self.tasks.sort_dir == Some(SortDir::Desc),
            )
        });
        let search = Field::in_form("task", "search")
            .id("schedule-task-search")
            .kind(InputKind::Search)
            .label("Search task label")
            .label_class("sr-only")
            .wrapper_class("mb-0")
            .placeholder("Search task label…")
            .attr("maxlength", "255")
            .attr("data-debounce", "300")
            .autocomplete("off")
            .value(self.tasks.search.clone())
            .class("w-full rounded-md border border-control-line bg-surface px-3 py-1.5 text-sm text-ink focus:border-brand-strong focus:outline-none focus:ring-2 focus:ring-brand-strong/30");
        let select = Field::in_form("task", "status")
            .id("schedule-task-status")
            .kind(InputKind::Select)
            .label("Filter task status")
            .label_class("sr-only")
            .wrapper_class("mb-0")
            .value(status.clone())
            .options(choices(&[
                ("All task statuses", ""),
                ("Never run", "never"),
                ("Running", "running"),
                ("Succeeded", "succeeded"),
                ("Failed", "failed"),
                ("Skipped", "skipped"),
                ("Paused", "paused"),
                ("Disabled", "disabled"),
                ("Blocked", "blocked"),
                ("Off", "off"),
            ]))
            .class("rounded-md border border-control-line bg-surface px-3 py-1.5 text-sm text-ink focus:border-brand-strong focus:outline-none");
        let compact = self.task_columns.mode() == RowMode::Compact;
        let mut rows = Vec::new();
        for task in shown.iter().flatten() {
            let dom = format!("schedule-task-{}", dom_key(task.key));
            let next = instant(
                display,
                format!("{dom}-next-due"),
                task.next_due_at.filter(|_| task.waits_to_delete.is_none()),
            );
            let last = instant(display, format!("{dom}-last-started"), task.last_started_at);
            let label = task_status_label(task);
            let time_editable = can_manage
                && self.viewer_zone.is_some()
                && timing::fixed(task.expression)
                && phrase::editable(
                    &task.clock_expression,
                    &task.clock_timezone,
                    viewer_zone,
                    now,
                )
                .is_some();
            let blocker = blocker(
                task,
                self.keep_settings(task.key),
                can_manage,
                time_editable,
            )?;
            let note = blocker.as_ref().map(|blocker| blocker.text.as_str());
            let result = status_label(task.last_status.as_deref().unwrap_or("never"));
            let overlap = format!(
                "{} overlap · {} misfires",
                task.overlap.as_str(),
                task.misfire.as_str()
            );
            let duration = duration(task.last_runtime_ms);
            let schedule = phrase::show(
                &task.clock_expression,
                &task.clock_timezone,
                viewer_zone,
                now,
            );
            // An each-tenant task's second result line says what happened across
            // tenants (or in this one); the runtime stays an optional column.
            let result_detail = tenant_summary(task).unwrap_or_else(|| duration.clone());
            let cells = [
                (
                    "name",
                    Cell::TaskName {
                        name: task.name,
                        key: task.key,
                        note,
                        link: blocker.as_ref().and_then(|blocker| blocker.link.as_ref()),
                    },
                ),
                (
                    "source",
                    Cell::Source {
                        owner: task.owner,
                        route: task.owner_route,
                    },
                ),
                (
                    "cron",
                    Cell::Schedule {
                        words: &schedule.words,
                        tooltip: &schedule.tooltip,
                    },
                ),
                ("next_due", Cell::Instant(&next)),
                (
                    "status",
                    Cell::Status {
                        kind: task_status_kind(task),
                        label: &label,
                        detail: &overlap,
                        note,
                    },
                ),
                ("last_run", Cell::Instant(&last)),
                (
                    "result",
                    Cell::Result {
                        label: &result,
                        detail: &result_detail,
                    },
                ),
            ];
            let mut row = FlexRow::new(task.key);
            row.dom_id = Some(dom.clone());
            for (id, content) in cells {
                row = row.slot(id, cell(content, compact)?);
            }
            row = row
                .slot("overlap", Html::text(task.overlap.as_str()))
                .slot("misfire", Html::text(task.misfire.as_str()))
                .slot("last_runtime", Html::text(&duration));
            if time_editable {
                row = row.slot(
                    "cron",
                    self.time_cell(task, &dom, &schedule.words, compact)?,
                );
            }
            row.actions = actions(task, &dom, can_execute, can_manage)?;
            rows.push(row);
        }
        let mut table = FlexTable::new("schedule-tasks", self.task_columns.flex_columns(), rows)
            .sorted(self.tasks.sort_by.as_deref(), self.tasks.sort_dir);
        self.task_columns.apply_to(&mut table);
        table.event = "grid_tasks";
        table.caption = "Scheduled tasks";
        table.framed = false;
        table.actions = true;
        if shown.as_ref().is_some_and(Vec::is_empty) {
            let text = if self.tasks.search.is_empty() && status.is_empty() {
                "Nothing is scheduled."
            } else {
                "No tasks match the current filters."
            };
            table.empty = Some(TableEmpty::Content(Html::text(text)));
        }
        let unavailable = if tasks.is_none() {
            render(Alert {
                kind: StatusKind::Error,
                id: "schedule-tasks-unavailable",
                class: "ui-before",
                body: Html::text("Scheduled tasks are unavailable."),
            })?
        } else {
            Html::default()
        };
        let card = render(Card {
            id: "schedule-tasks-card",
            class: "ui-before",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        render(TasksPanel {
            timezone_request: if self.browser_zone.is_none() {
                self.timezone_request.clone()
            } else {
                String::new()
            },
            search,
            status: select,
            unavailable,
            card,
        })
    }

    fn time_cell(&self, task: &Task, dom: &str, words: &str, compact: bool) -> Result<Html> {
        let editor = self
            .time_editor
            .as_ref()
            .filter(|editor| editor.task.key == task.key);
        let mut form = Html::default();
        let status = self.time_outcomes.get(task.key);
        if let Some(editor) = editor {
            let field_id = format!("{dom}-time-input");
            let mut field = Field::in_form("timing", "time")
                .id(&field_id)
                .kind(InputKind::Time)
                .label("Time")
                .value(&editor.value)
                .required()
                .wrapper_class("mb-0")
                .attr("step", "60")
                .hint(format!("Time zone: {}", editor.zone));
            let mut errors = ErrorSummary::new(format!("{dom}-time-errors"));
            if let CommitStatus::Error(message) = &status {
                field.errors.push(message.clone());
                errors.push(&field_id, message);
            }
            let mut body = render(errors)?;
            body.push(&render(TimeField { field })?);
            let mut actions = render(Button {
                button_type: "submit",
                working: "Saving…",
                variant: ButtonVariant::Primary,
                body: Html::text("Save time"),
                ..Button::default()
            })?;
            actions.push(&render(Button {
                button_type: "button",
                event: "cancel_time",
                body: Html::text("Cancel"),
                ..Button::default()
            })?);
            form = render(Form {
                id: &format!("{dom}-time-form"),
                event: "save_time",
                body,
                actions,
                ..Form::default()
            })?;
        }
        render(InlineForm {
            compact,
            id: format!("{dom}-time"),
            key: task.key.into(),
            label: format!("time for {}", task.name),
            value: words.to_owned(),
            hint: if task.time_overridden {
                format!("Saved time zone: {}", task.clock_timezone)
            } else {
                String::new()
            },
            editing: editor.is_some(),
            open_event: "edit_time".into(),
            cancel_event: "cancel_time".into(),
            form,
            status,
        })
    }

    async fn history_panel(
        &mut self,
        db: &mut Db,
        core: &Core,
        scope: &Scope,
        display: &DisplayContext,
        clock: &Clock,
        zone: TimeZone,
    ) -> Result<Html> {
        let client: &tokio_postgres::Client = db.get().await?;
        let filters = self.runs.filters.clone();
        let period = Period::parse(|key| self.period_params.get(key).cloned(), clock.today);
        self.period = Some(period);
        self.period_filter.set(period, clock);
        let sort = match self.runs.sort_by.as_deref() {
            Some("name") => RunSort::Name,
            Some("source") => RunSort::Source,
            Some("status") => RunSort::Status,
            _ => RunSort::StartedAt,
        };
        let status = filters["run_status"].clone();
        let operator = self.audience == Audience::Operator;
        let mut query = RunQuery {
            search: self.runs.search.clone(),
            tenant: operator
                .then(|| filters["run_tenant"].trim().parse::<i64>().ok())
                .flatten()
                .filter(|id| *id > 0),
            status: (!status.is_empty()).then(|| status.clone()),
            start: Some(period.from),
            end: Some(period.to),
            zone,
            sort,
            descending: self.runs.sort_dir == Some(SortDir::Desc),
            page: self.runs.page,
            page_size: self.runs.page_size,
        };
        let mut loaded = Loaded::Available;
        let mut page = match core.schedule.run_page(client, scope, &query).await {
            Ok(page) => Some(page),
            Err(Error::Invalid) => {
                loaded = Loaded::InvalidFilters;
                None
            }
            Err(Error::Forbidden) => return Err(Error::Forbidden),
            Err(_) => {
                loaded = Loaded::Unavailable;
                None
            }
        };
        // A page past the end (rows were pruned, or a stale URL) shows the last one.
        if let Some(found) = &page {
            let pages = found.total.div_ceil(self.runs.page_size);
            // Local-mode bounds are provisional until the browser reports.
            // Do not destroy a bookmarked page that exists in the local day.
            if (display.mode != Mode::Local || self.browser_zone.is_some())
                && self.runs.clamp_to_last_page(pages, false)
            {
                query.page = self.runs.page;
                page = core.schedule.run_page(client, scope, &query).await.ok();
                if page.is_none() {
                    loaded = Loaded::Unavailable;
                }
            }
        }
        let form = self.runs.filters_form();
        let mut controls = vec![ToolbarControl::search(
            "schedule-run-search",
            "search",
            "Search run label",
            &form["search"],
            "Search run label…",
        )];
        if operator {
            controls.push(ToolbarControl::search(
                "schedule-run-tenant",
                "run_tenant",
                "Filter by tenant ID",
                &form["run_tenant"],
                "Tenant ID…",
            ));
        }
        controls.push(ToolbarControl::select(
            "schedule-run-status",
            "run_status",
            "Filter run status",
            &form["run_status"],
            choices(&[
                ("All run statuses", ""),
                ("Running", "running"),
                ("Succeeded", "succeeded"),
                ("Failed", "failed"),
                ("Skipped", "skipped"),
            ]),
        ));
        let toolbar = render(FilterToolbar {
            event: "filter_runs",
            class: "mb-0 min-w-0 flex-1",
            ..FilterToolbar::new("schedule-history-filters", controls)
        })?;
        let total = page.as_ref().map_or(0, |page| page.total);
        let entries: &[Run] = page.as_ref().map_or(&[], |page| page.entries.as_slice());
        let compact = self.run_columns.mode() == RowMode::Compact;
        // Names for the tenants on this page, read through Tenancy's own
        // contract (an operator proof); a miss shows the id alone.
        let mut names: HashMap<i64, String> = HashMap::new();
        if operator && matches!(bilibi_authz::holds(client, scope, VIEW).await, Ok(true)) {
            if let Ok(proof) = bilibi_tenancy::prove_operator(client, scope).await {
                for id in entries.iter().filter_map(|run| run.tenant_id) {
                    if let std::collections::hash_map::Entry::Vacant(slot) = names.entry(id) {
                        if let Ok(Some(tenant)) = core.tenants.fetch(db, &proof, id).await {
                            slot.insert(tenant.name);
                        }
                    }
                }
            }
        }
        let mut rows = Vec::with_capacity(entries.len());
        for run in entries {
            let dom = format!("schedule-run-{}", run.id);
            let started = instant(display, format!("{dom}-started-at"), Some(run.started_at));
            let runtime = duration(run.runtime_ms);
            let status = status_label(&run.status);
            let trigger = trigger_label(run);
            let reason = run.reason().unwrap_or_else(|| "—".to_owned());
            let tenant = match (run.tenant_id, operator) {
                (None, _) => "Whole installation".to_owned(),
                (Some(_), false) => "This tenant".to_owned(),
                (Some(id), true) => names
                    .get(&id)
                    .map_or_else(|| format!("Tenant {id}"), |name| format!("{name} (#{id})")),
            };
            let cells = [
                (
                    "started_at",
                    Cell::Started {
                        at: &started,
                        detail: &runtime,
                    },
                ),
                (
                    "name",
                    Cell::TaskName {
                        name: &run.name,
                        key: &run.key,
                        note: None,
                        link: None,
                    },
                ),
                ("source", Cell::RunSource { detail: &trigger }),
                (
                    "status",
                    Cell::Badge {
                        kind: status_kind(&run.status),
                        label: &status,
                    },
                ),
                ("tenant", Cell::Detail(&tenant)),
                ("detail", Cell::Detail(&reason)),
            ];
            let mut row = FlexRow::new(run.id.to_string());
            row.dom_id = Some(dom);
            for (id, content) in cells {
                row = row.slot(id, cell(content, compact)?);
            }
            row = row
                .slot("runtime", Html::text(&runtime))
                .slot("trigger", Html::text(&trigger));
            rows.push(row);
        }
        let counts = (loaded == Loaded::Available)
            .then(|| PageCounts::new(self.runs.page, self.runs.page_size, total));
        let ids = entries.iter().map(|run| run.id);
        RUN_LOG.load(db, scope, &mut self.run_columns, ids).await?;
        let mut table = FlexTable::new("schedule-runs", self.run_columns.flex_columns(), rows)
            .sorted(self.runs.sort_by.as_deref(), self.runs.sort_dir);
        if let Some(counts) = counts {
            table = table.pagination(Pagination {
                filters_event: "filter_runs",
                ..Pagination::new("schedule-history-pagination", counts, &PAGE_SIZES)
            });
        }
        self.run_columns.apply_to(&mut table);
        table.event = "grid_runs";
        table.caption = "Schedule run history";
        table.framed = false;
        if loaded == Loaded::Available && total == 0 {
            let unfiltered =
                self.runs.search.is_empty() && query.tenant.is_none() && status.is_empty();
            table.empty = Some(TableEmpty::Content(Html::text(if unfiltered {
                "No runs recorded in this period."
            } else {
                "No runs match the current filters."
            })));
        }
        let alert = match loaded {
            Loaded::Available => Html::default(),
            Loaded::InvalidFilters => render(Alert {
                kind: StatusKind::Warning,
                id: "schedule-history-invalid",
                class: "ui-before",
                body: Html::text("The start date must not be after the end date."),
            })?,
            Loaded::Unavailable => render(Alert {
                kind: StatusKind::Error,
                id: "schedule-history-unavailable",
                class: "ui-before",
                body: Html::text("Run history is unavailable."),
            })?,
        };
        let card = render(Card {
            id: "schedule-runs-card",
            class: "ui-before",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        render(HistoryPanel {
            timezone_request: if self.browser_zone.is_none() {
                self.timezone_request.clone()
            } else {
                String::new()
            },
            toolbar,
            period: render(self.period_filter.clone())?,
            alert,
            card,
        })
    }
}

/// The second Result line of an each-tenant task: what the last fan-out did in
/// every tenant (operator), or this tenant's standing, said plainly when it has
/// not consented (tenant administrator). `None` for a whole-installation task.
fn tenant_summary(task: &Task) -> Option<String> {
    Some(match task.tenants.as_ref()? {
        TenantFacts::Counts(TenantCounts {
            intended_at: None, ..
        }) => "Not run in any tenant yet".to_owned(),
        TenantFacts::Counts(c) => {
            let mut line = format!("{} of {} tenants succeeded", c.succeeded, c.total());
            for (count, label) in [
                (c.running, "running"),
                (c.queued, "queued"),
                (c.failed, "failed"),
                (c.skipped, "skipped"),
                (c.not_granted, "withdrawn by the tenant"),
            ] {
                if count > 0 {
                    line.push_str(&format!(" · {count} {label}"));
                }
            }
            line
        }
        TenantFacts::Own(OwnTenant { granted: false, .. }) => "Not run here".to_owned(),
        TenantFacts::Own(OwnTenant {
            granted: true,
            latest: None,
        }) => "Allowed here · no run yet".to_owned(),
        TenantFacts::Own(OwnTenant {
            granted: true,
            latest: Some((status, code)),
        }) => {
            let mut line = format!(
                "Allowed here · last {}",
                status_label(status).to_lowercase()
            );
            if let Some(code) = code {
                line.push_str(&format!(" ({})", code.replace('_', " ")));
            }
            line
        }
    })
}

fn retention_bounds() -> String {
    format!(
        "Retention must be a whole number from {} to {}.",
        board::KEEP_DAYS_MIN,
        board::KEEP_DAYS_MAX
    )
}
fn retention_panel(days: Option<i64>, can_manage: bool) -> Result<Html> {
    let current = match days {
        Some(0) => "Keep all recorded runs".to_owned(),
        Some(1) => "1 day".to_owned(),
        Some(days) => format!("{days} days"),
        None => "Unavailable".to_owned(),
    };
    let field = Field::in_form("retention", "days")
        .id("schedule-retention-days")
        .kind(InputKind::Number)
        .label("Days")
        .wrapper_class("mb-0 w-40")
        .attr("min", &board::KEEP_DAYS_MIN.to_string())
        .attr("max", &board::KEEP_DAYS_MAX.to_string())
        .required()
        .value(days.map(|d| d.to_string()).unwrap_or_default());
    let save = render(Button {
        variant: ButtonVariant::Primary,
        id: "schedule-retention-save",
        button_type: "submit",
        working: "Saving…",
        body: Html::text("Save retention"),
        ..Button::default()
    })?;
    let body = render(RetentionBody {
        current,
        can_manage,
        field,
        save,
    })?;
    render(Card {
        id: "schedule-retention",
        title: "History retention",
        body,
        ..Card::default()
    })
    .and_then(|card| render(SettingsPanel { card }))
}

struct Blocker {
    text: String,
    link: Option<(String, &'static str)>,
}

/// Why the job does not run, or what an update changed, with the way to fix it.
/// `keep_settings` is where the keep periods of its decision are saved.
/// `can_manage` and `time_editable` say which of those ways this viewer has.
fn blocker(
    task: &Task,
    keep_settings: String,
    can_manage: bool,
    time_editable: bool,
) -> Result<Option<Blocker>> {
    let plain = |text: &str| Blocker {
        text: text.into(),
        link: None,
    };
    Ok(if task.suppressed {
        Some(plain(
            match (can_manage, task.disabled || task.waits_to_delete.is_some()) {
                (true, true) => "Press Enable, then Resume, to run it.",
                (true, false) => "Press Resume to run it.",
                (false, true) => "The system operator can enable and resume it.",
                (false, false) => "The system operator can resume it.",
            },
        ))
    } else if task.disabled {
        Some(plain(if can_manage {
            "Press Enable to run it."
        } else {
            "The system operator can enable it."
        }))
    } else if let Some(deletes) = task.waits_to_delete {
        let text = if can_manage {
            format!("Press Enable or set a keep time, because it deletes {deletes} for good.")
        } else {
            format!("Set a keep time, because it deletes {deletes} for good.")
        };
        Some(Blocker {
            text,
            link: Some((keep_settings, "Set keep time")),
        })
    } else if !task.denied.is_empty() {
        let vocabulary = bilibi_authz::vocabulary()?;
        let names: Vec<String> = task
            .denied
            .iter()
            .map(|key| vocabulary.capability_name(key))
            .collect();
        Some(Blocker {
            text: format!("Allow in Automation access: {}.", names.join(", ")),
            link: Some((
                "/authz/automation?tab=principals&principals_access=denied".into(),
                "Open Automation access",
            )),
        })
    } else if task.time_dropped {
        Some(plain(if time_editable {
            "An update removed the custom time, so set it again."
        } else {
            "An update removed the custom time."
        }))
    } else {
        None
    })
}

fn actions(task: &Task, dom: &str, can_execute: bool, can_manage: bool) -> Result<Html> {
    let enabled = !task.disabled && task.waits_to_delete.is_none();
    let mut buttons = Html::default();
    let mut add = |shown: bool,
                   suffix: &str,
                   event: &str,
                   icon: &str,
                   kind: IconKind,
                   label: &str|
     -> Result<()> {
        if shown {
            let id = format!("{dom}-{suffix}");
            let aria_label = format!("{label} for {}", task.name);
            buttons.push(&render(IconButton {
                id: &id,
                event,
                name: "key",
                value: task.key,
                kind,
                aria_label: &aria_label,
                // Show labels beside icons on phone cards where tooltips are unavailable.
                class: "ui-named-action",
                ..IconButton::new(icon, label)
            })?);
        }
        Ok(())
    };
    add(
        can_execute && enabled && !task.suppressed,
        "run",
        "run_now",
        "play",
        IconKind::Neutral,
        "Run now",
    )?;
    add(
        can_manage && !enabled,
        "enable",
        "request_enable",
        "power",
        IconKind::Neutral,
        "Enable",
    )?;
    add(
        can_manage && enabled && !task.suppressed,
        "pause",
        "request_pause",
        "pause",
        IconKind::Neutral,
        "Pause",
    )?;
    add(
        can_manage && enabled && task.suppressed,
        "resume",
        "resume",
        "play",
        IconKind::Neutral,
        "Resume",
    )?;
    add(
        can_manage && enabled,
        "disable",
        "request_disable",
        "no-symbol",
        IconKind::Danger,
        "Disable",
    )?;
    add(
        can_manage && task.time_overridden,
        "reset-time",
        "request_reset_time",
        "arrow-uturn-left",
        IconKind::Neutral,
        "Reset to code default",
    )?;
    Ok(buttons)
}

fn status_label(status: &str) -> String {
    let mut chars = status.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}
fn task_status_label(task: &Task) -> String {
    status_label(board::task_status(task))
}
fn status_kind(status: &str) -> BadgeKind {
    match status {
        "succeeded" | "available" => BadgeKind::Success,
        "failed" | "unavailable" => BadgeKind::Danger,
        "running" | "unknown" => BadgeKind::Warning,
        _ => BadgeKind::Neutral,
    }
}
fn task_status_kind(task: &Task) -> BadgeKind {
    match board::task_status(task) {
        "paused" | "blocked" => BadgeKind::Warning,
        "disabled" => BadgeKind::Neutral,
        "off" => BadgeKind::Warning,
        status => status_kind(status),
    }
}
// Schedule board facts: a cell's second line is hidden in compact rows,
// so each scalar it carries is also a column.
bilibi_ui::record_fields! { "base/schedule", mod task_fields {
    OVERLAP: bilibi_ui::RecordField::new("overlap", "Overlap policy", bilibi_ui::RecordFieldType::String),
    MISFIRE: bilibi_ui::RecordField::new("misfire", "Misfire policy", bilibi_ui::RecordFieldType::String),
    LAST_RUNTIME: bilibi_ui::RecordField::new("last_runtime", "Last runtime", bilibi_ui::RecordFieldType::String),
} }
bilibi_ui::record_fields! { "base/schedule", mod run_fields {
    RUNTIME: bilibi_ui::RecordField::new("runtime", "Runtime", bilibi_ui::RecordFieldType::String),
    TRIGGER: bilibi_ui::RecordField::new("trigger", "Trigger", bilibi_ui::RecordFieldType::String),
} }

fn duration(milliseconds: Option<i32>) -> String {
    match milliseconds {
        None => "—".into(),
        Some(ms) if ms < 1_000 => format!("{ms} ms"),
        Some(ms) => format!("{:.1} s", f64::from(ms) / 1_000.0),
    }
}
fn trigger_label(run: &Run) -> String {
    match (
        run.trigger,
        &run.triggered_by_name,
        run.triggered_by_user_id,
    ) {
        (Trigger::Manual, Some(name), _) => format!("Run now by {name}"),
        (Trigger::Manual, None, Some(id)) => format!("Run now by user {id}"),
        (Trigger::Manual, None, None) => "Run now".into(),
        (Trigger::Scheduled, ..) => "Scheduled".into(),
    }
}
fn dom_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

struct DiagnosticCard {
    id: &'static str,
    label: &'static str,
    kind: BadgeKind,
    text: &'static str,
}
fn diagnostic_cards(d: &Diagnostics) -> Vec<DiagnosticCard> {
    let available = |a: Availability| match a {
        Availability::Available => (BadgeKind::Success, "Available"),
        Availability::Unavailable => (BadgeKind::Danger, "Unavailable"),
    };
    let due = match d.due_work {
        DueWork::NoneDue => (BadgeKind::Success, "No work currently due"),
        DueWork::Due => (BadgeKind::Danger, "Work is due"),
        DueWork::Unknown => (BadgeKind::Warning, "Unknown"),
    };
    [
        (
            "schedule-diagnostic-scheduler",
            "Scheduler",
            available(d.scheduler),
        ),
        ("schedule-diagnostic-queue", "Queue", available(d.queue)),
        (
            "schedule-diagnostic-recorder",
            "Run recorder",
            available(d.recorder),
        ),
        ("schedule-diagnostic-due-work", "Due work", due),
    ]
    .into_iter()
    .map(|(id, label, (kind, text))| DiagnosticCard {
        id,
        label,
        kind,
        text,
    })
    .collect()
}

/// One rendered instant, the datetime contract: both
/// server-decidable texts travel with the element for the shell's mode control.
pub(crate) struct Instant {
    id: String,
    value: Option<(String, String, String, String, &'static str)>,
}
fn instant(display: &DisplayContext, id: String, at: Option<Timestamp>) -> Instant {
    Instant {
        id,
        value: at.map(|at| {
            let r = display.render(at, Format::DateTime, Precision::Minute);
            (r.iso, r.text, r.company, r.utc, r.mode.as_str())
        }),
    }
}

pub(crate) enum Cell<'a> {
    TaskName {
        name: &'a str,
        key: &'a str,
        /// Why it cannot run and what to do, under the name so no column widens.
        note: Option<&'a str>,
        /// The page where the note's next step is taken, with its label.
        link: Option<&'a (String, &'static str)>,
    },
    Source {
        owner: &'a str,
        route: Option<&'a str>,
    },
    Schedule {
        words: &'a str,
        tooltip: &'a str,
    },
    Instant(&'a Instant),
    Status {
        kind: BadgeKind,
        label: &'a str,
        detail: &'a str,
        note: Option<&'a str>,
    },
    Result {
        label: &'a str,
        detail: &'a str,
    },
    Started {
        at: &'a Instant,
        detail: &'a str,
    },
    RunSource {
        detail: &'a str,
    },
    Badge {
        kind: BadgeKind,
        label: &'a str,
    },
    Detail(&'a str),
}
#[derive(Template)]
#[template(path = "schedule_cell.html")]
struct CellView<'a> {
    cell: Cell<'a>,
    source: &'a str,
    /// A compact row is one line: the second line a cell draws is left out.
    compact: bool,
}
fn cell(cell: Cell<'_>, compact: bool) -> Result<Html> {
    render(CellView {
        cell,
        source: board::SOURCE,
        compact,
    })
}
#[derive(Template)]
#[template(path = "schedule_time.html")]
struct TimeField {
    field: Field,
}
#[derive(Template)]
#[template(path = "schedule_tasks.html")]
struct TasksPanel {
    timezone_request: String,
    search: Field,
    status: Field,
    unavailable: Html,
    card: Html,
}
#[derive(Template)]
#[template(path = "schedule_history.html")]
struct HistoryPanel {
    timezone_request: String,
    toolbar: Html,
    period: Html,
    alert: Html,
    card: Html,
}
#[derive(Template)]
#[template(path = "schedule_retention.html")]
struct RetentionBody {
    current: String,
    can_manage: bool,
    field: Field,
    save: Html,
}
#[derive(Template)]
#[template(path = "schedule_settings.html")]
struct SettingsPanel {
    card: Html,
}
#[derive(Template)]
#[template(path = "schedule.html")]
struct BoardView<'a> {
    flash: FlashMap<'a>,
    diagnostics: Vec<DiagnosticCard>,
    tabs: Html,
    body: Html,
    dialog: Html,
}
fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

impl Page<Scope, Error> for SchedulePage {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "board").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "board").then_some("Schedule")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            if request.operation != "board" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut board = Board::new(self.0.clone(), request.query)?;
            Ok(PageBody {
                html: board.render(db, scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "board" {
                return Err(Error::NotFound);
            }
            let state: Box<dyn LiveState<Scope, Error>> =
                Box::new(Board::new(self.0.clone(), request.query)?);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for Board {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let before = self.flash.clone();
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    let (tab, tasks, runs) = parse(values)?;
                    (self.tab, self.tasks, self.runs) = (tab, tasks, runs);
                    self.period_params = period_params(values);
                }
                LiveInput::Event(value) => self.event(&mut request, value).await?,
            }
            let html = self.render(request.db, request.scope).await?;
            let notice = match &self.flash {
                Some((StatusKind::Success, message)) if self.flash != before => {
                    Some((StatusKind::Success, message.clone()))
                }
                _ => None,
            };
            Ok(LiveBody {
                html,
                query: self.query(),
                notice,
                ..LiveBody::default()
            })
        })
    }
}
