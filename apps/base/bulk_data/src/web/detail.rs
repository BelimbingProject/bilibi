//! `/imports/{id}`: one run. While it waits it shows the mapping (which
//! column, or fixed value, fills each field; the source key; what a match
//! does) with Check file and Import; while a job works it shows progress and
//! Cancel; and it lists each row's result for the dry run or the real run,
//! with the file of failed rows. The mapping is kept here as the person edits
//! it, and sent with the contract that starts a pass.
use super::{dismiss, is_run, render, status, view, when, Confirmation, Pages, INDEX};
use crate::load::auto_mapping;
use crate::{
    mapping::FieldErrors, FieldMap, Format, Kind, Mapping, Outcome, Pass, Policy, RowQuery, Run,
    RunState, SampleRows, TypeInfo, CREATE,
};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_authz::effective_capabilities;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, forbidden,
    list_state::{Filter, ListState, PageCounts, FILTERS_FORM},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, ActionLink, Alert, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant,
    Card, Cluster, ColumnType, ColumnsOutcome, Fact, Facts, FilterToolbar, FlexColumn, FlexRow,
    FlexTable, Form, Header, Html, InputKind, ListColumns, ListSpec, Pagination, ProgressBar,
    RadioGroup, RowMode, SectionHeading, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/bulk_data",
    static ROWS = bilibi_table_columns::TableColumns::new("base_bulk_data_rows")
        .key(&["run_id", "pass", "row_number"])
        .labels(&[("undone_at", "Undone"), ("record_version", "Record version")])
        .shown(&[
            ("row_number", "row"),
            ("record_id", "record"),
            ("source_key", "key"),
            ("undo_outcome", "undo"),
            ("undo_message", "message"),
        ])
        .exclude(&[
            ("run_id", "Every row is of the import this page shows"),
            ("pass", "The page shows one step's rows at a time"),
            ("row_data", "Structured data; the import's own page reads it"),
        ]);
}

const SERVICE: &str = super::PAGES;
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const FIXED: &str = "fixed";
const MAX_DATA_COLUMNS: usize = 6;
const SAMPLE_ROWS_LIMIT: usize = 5;

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([
            (
                "pass".into(),
                Filter::one_of(&["latest", "preview", "run"], "latest"),
            ),
            (
                "outcome".into(),
                Filter::one_of(
                    &["all", "error", "create", "update", "action", "skip"],
                    "all",
                ),
            ),
            (
                "undo".into(),
                Filter::one_of(&["all", "left", "removed", "edited", "error"], "all"),
            ),
        ]),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("import row list spec")
});

fn row_builtins(
    data_cols: &[(String, String)],
    show_key: bool,
    show_undo: bool,
) -> Vec<BuiltinColumn> {
    let mut row = BuiltinColumn::new("row", "Row");
    row.kind = ColumnType::Integer;
    let mut columns = vec![row];
    for (index, (_, label)) in data_cols.iter().enumerate() {
        columns.push(BuiltinColumn::new(&format!("d_{index}"), label));
    }
    columns.push(BuiltinColumn::new("outcome", "Result"));
    columns.push(BuiltinColumn::new("record", "Record"));
    if show_key {
        columns.push(BuiltinColumn::new("key", "Key"));
    }
    if show_undo {
        columns.push(BuiltinColumn::new("undo", "Undo result"));
    }
    columns.push(BuiltinColumn::new("message", "Why"));
    columns
}

fn field_label(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => words,
    }
}

fn choose_data_columns<'a>(
    info: Option<&TypeInfo>,
    rows: impl Iterator<Item = &'a serde_json::Map<String, Value>> + Clone,
) -> Vec<(String, String)> {
    let mut present = std::collections::BTreeSet::new();
    for map in rows {
        for (key, value) in map {
            if !value.is_null() && !matches!(value, Value::String(s) if s.trim().is_empty()) {
                present.insert(key.clone());
            }
        }
    }
    if present.is_empty() {
        return Vec::new();
    }
    let mut chosen = Vec::new();
    if let Some(info) = info {
        for field in &info.fields {
            if present.remove(&field.name) {
                chosen.push((field.name.clone(), field.label.clone()));
                if chosen.len() >= MAX_DATA_COLUMNS {
                    return chosen;
                }
            }
        }
    }
    for key in present {
        let label = field_label(&key);
        chosen.push((key, label));
        if chosen.len() >= MAX_DATA_COLUMNS {
            break;
        }
    }
    chosen
}

fn cell_text(value: Option<&Value>, compact: bool) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    let text = match value {
        Value::Null => return "—".into(),
        Value::Bool(true) => "Yes".into(),
        Value::Bool(false) => "No".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return "—".into();
            }
            trimmed.to_owned()
        }
        Value::Array(items) => {
            if items.is_empty() {
                return "—".into();
            }
            let flat: Vec<String> = items
                .iter()
                .take(3)
                .filter_map(|item| match item {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(if *b { "Yes" } else { "No" }.into()),
                    _ => None,
                })
                .collect();
            if flat.len() == items.len().min(3) {
                let mut joined = flat.join(", ");
                if items.len() > 3 {
                    joined.push_str(&format!(" (+{})", items.len() - 3));
                }
                joined
            } else {
                format!("{} items", items.len())
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "—".into();
            }
            format!("{} fields", map.len())
        }
    };
    let limit = if compact { 44 } else { 72 };
    if text.chars().count() > limit {
        format!("{}…", text.chars().take(limit - 1).collect::<String>())
    } else {
        text
    }
}

enum Confirm {
    Cancel,
    Undo,
}

pub(super) struct Detail {
    pages: Pages,
    id: i64,
    state: ListState,
    columns: ListColumns,
    data_cols: Vec<(String, String)>,
    show_key: bool,
    show_undo: bool,
    rows_changed: bool,
    run: Option<Run>,
    info: Option<TypeInfo>,
    sample: Option<SampleRows>,
    saved: Vec<(String, String)>,
    parents: BTreeMap<&'static str, Vec<Run>>,
    /// The mapping as the person is editing it.
    draft: Option<Mapping>,
    errors: FieldErrors,
    confirm: Option<Confirm>,
    flash: Option<(StatusKind, String)>,
}

fn dom(name: &str) -> String {
    name.replace(['_', '.'], "-")
}

fn row_count_text(count: i32) -> String {
    let unit = if count == 1 { "row" } else { "rows" };
    format!("{count} {unit}")
}

fn redact_draft(draft: &mut Mapping, info: &TypeInfo, previous: Option<&TypeInfo>) {
    draft.redact_fixed_values(|field, value| {
        info.restricted.iter().any(|name| name == field)
            || info
                .fields
                .iter()
                .find(|offered| offered.name == field)
                .is_some_and(|offered| {
                    let previously_offered = previous
                        .and_then(|info| info.fields.iter().find(|offered| offered.name == field));
                    previously_offered.is_none_or(|previous| {
                        !offered
                            .blocked_properties
                            .is_subset(&previous.blocked_properties)
                    }) && crate::mapping::fixed_contains_restricted(
                        value,
                        &offered.blocked_properties,
                    )
                })
    });
}

impl Detail {
    pub(super) fn new(
        pages: Pages,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let id = path
            .get("id")
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or(Error::NotFound)?;
        Ok(Self {
            pages,
            id,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: ROWS
            columns: ListColumns::mount("import-rows", row_builtins(&[], false, false))
                .map_err(|_| Error::Internal)?,
            data_cols: Vec::new(),
            show_key: false,
            show_undo: false,
            rows_changed: true,
            run: None,
            info: None,
            sample: None,
            saved: Vec::new(),
            parents: BTreeMap::new(),
            draft: None,
            errors: FieldErrors::new(),
            confirm: None,
            flash: None,
        })
    }
    pub(super) fn title(&self) -> Option<String> {
        self.run.as_ref().map(|run| run.file_name.clone())
    }
    fn say(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    /// The mapping from the form's current values.
    fn read_form(&mut self, value: &Value) {
        let (Some(run), Some(info)) = (&self.run, &self.info) else {
            return;
        };
        let Some(object) = value.as_object() else {
            return;
        };
        let form: HashMap<&str, &str> = object
            .iter()
            .filter_map(|(key, value)| {
                let key = key.strip_prefix("map[")?.strip_suffix(']')?;
                Some((key, value.as_str()?))
            })
            .collect();
        let column = |choice: &str| {
            choice
                .strip_prefix('c')
                .and_then(|index| index.parse::<usize>().ok())
                .and_then(|index| run.header.get(index).cloned())
        };
        let mut fields = Vec::new();
        for field in &info.fields {
            let choice = form
                .get(format!("f_{}", field.name).as_str())
                .copied()
                .unwrap_or("");
            let entry = if choice == FIXED {
                FieldMap {
                    field: field.name.clone(),
                    value: Some(
                        form.get(format!("v_{}", field.name).as_str())
                            .copied()
                            .unwrap_or(
                                if matches!(
                                    field.kind,
                                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                                ) {
                                    "false"
                                } else {
                                    ""
                                },
                            )
                            .to_owned(),
                    ),
                    ..FieldMap::default()
                }
            } else if let Some(column) = column(choice) {
                FieldMap {
                    field: field.name.clone(),
                    column: Some(column),
                    parent_run: form
                        .get(format!("p_{}", field.name).as_str())
                        .and_then(|run| run.parse::<i64>().ok()),
                    ..FieldMap::default()
                }
            } else {
                continue;
            };
            fields.push(entry);
        }
        if let Some(draft) = &self.draft {
            fields.extend(
                draft
                    .fields
                    .iter()
                    .filter(|entry| {
                        !info.fields.iter().any(|field| field.name == entry.field)
                            && form.get(format!("f_{}", entry.field).as_str()).copied() != Some("")
                    })
                    .cloned(),
            );
        }
        self.draft = Some(Mapping {
            fields,
            source_key: if run.format == Format::Jsonl {
                self.draft
                    .as_ref()
                    .and_then(|mapping| mapping.source_key.clone())
            } else {
                form.get("source_key").copied().and_then(column)
            },
            duplicates: match form.get("duplicates").copied() {
                Some("update") => Policy::Update,
                Some("create") => Policy::Create,
                _ => Policy::Skip,
            },
        });
    }

    /// Runs one contract as the page's person; true when it went through.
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
            service: SERVICE,
            event,
            contract,
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                self.errors.clear();
                Ok(true)
            }
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.say(StatusKind::Error, forbidden("change this import"));
                Ok(false)
            }
            Err(ContractError::InvalidInput(fields)) => {
                let mut mapped = FieldErrors::new();
                for (key, messages) in fields {
                    let field = key
                        .strip_prefix("mapping.fields.")
                        .and_then(|path| path.strip_suffix(".value"))
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| self.draft.as_ref()?.fields.get(index));
                    let key = field.map_or(key, |entry| format!("fields.{}", entry.field));
                    mapped.entry(key).or_default().extend(messages);
                }
                let fields = mapped;
                let general: Vec<String> = fields
                    .iter()
                    .filter(|(key, _)| {
                        !key.starts_with("fields.") && *key != "source_key" && *key != "duplicates"
                    })
                    .flat_map(|(key, messages)| {
                        messages.iter().map(move |message| match key.as_str() {
                            "company" | "company_id" | "run_id" => message.clone(),
                            key => format!("{}: {message}", key.replace('_', " ")),
                        })
                    })
                    .collect();
                self.errors = fields;
                self.say(
                    StatusKind::Error,
                    if general.is_empty() {
                        "The mapping needs fixing first; see the fields marked below.".to_owned()
                    } else {
                        general.join(" ")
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

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let event = get("type").ok_or(Error::Invalid)?;
        match event {
            "map" => {
                self.read_form(value);
                self.rows_changed = false;
            }
            "preview" | "start" => {
                let (Some(run), Some(mapping)) = (&self.run, &self.draft) else {
                    return Ok(());
                };
                let input = json!({"run_id": run.id, "version": run.version, "mapping": mapping});
                let (rows, file) = (row_count_text(run.row_count), run.file_name.clone());
                self.confirm = None;
                let (event, contract) = if event == "preview" {
                    ("preview", "base.bulk_data.import.preview")
                } else {
                    ("start", "base.bulk_data.import.start")
                };
                if self
                    .submit(db, scope, credential, event, contract, input)
                    .await?
                {
                    self.state.filters.insert("pass".into(), "latest".into());
                    self.state.put_page(None);
                    self.say(
                        StatusKind::Success,
                        if event == "preview" {
                            format!("Checking {rows} from {file}. The check writes no records. Each row's result appears below.")
                        } else {
                            format!("Importing {rows} from {file}. You get a notice when it finishes.")
                        },
                    );
                }
            }
            "request_cancel"
                if self.run.as_ref().is_some_and(|run| {
                    matches!(
                        run.state,
                        RunState::Previewing | RunState::Running | RunState::Paused
                    )
                }) =>
            {
                self.flash = None;
                self.confirm = Some(Confirm::Cancel);
            }
            "request_undo"
                if self.run.as_ref().is_some_and(|run| {
                    matches!(run.state, RunState::Completed | RunState::Cancelled)
                        || (run.state == RunState::Undoing && (run.stopped || run.held))
                }) =>
            {
                self.flash = None;
                self.confirm = Some(Confirm::Undo);
            }
            "request_cancel" | "request_undo" => {}
            "dismiss_confirm" => self.confirm = None,
            "pause" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "pause",
                        "base.bulk_data.import.pause",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Info,
                        if running {
                            "Import paused."
                        } else {
                            "Check paused."
                        },
                    );
                }
            }
            "resume" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "resume",
                        "base.bulk_data.import.resume",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        if running {
                            "Import resumed."
                        } else {
                            "Check resumed."
                        },
                    );
                }
            }
            "cancel" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "cancel",
                        "base.bulk_data.import.cancel",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        if running {
                            "Import stopped."
                        } else {
                            "Check stopped."
                        },
                    );
                }
            }
            "undo" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "undo",
                        "base.bulk_data.import.undo",
                        input,
                    )
                    .await?
                {
                    self.state.filters.insert("pass".into(), "run".into());
                    self.state.filters.insert("undo".into(), "left".into());
                    self.state.put_page(None);
                    self.say(StatusKind::Success, "Undo started.");
                }
            }
            "apply_mapping" => {
                let chosen = params::form_values_checked(value, "saved", params::FIELD_LIMIT)
                    .map_err(Error::refused)?
                    .get("id")
                    .and_then(|id| id.parse::<i64>().ok());
                let client = db.get().await?;
                let run = self.pages.bulk.run(&**client, scope, self.id).await?;
                let at = self.pages.bulk.run_scope(&**client, scope, &run).await?;
                let viewer = at.as_ref().unwrap_or(scope);
                let saved = if run.state.open() && !run.erased {
                    match self
                        .pages
                        .bulk
                        .mappings(&**client, viewer, &run.record_type, Some(&run.header))
                        .await
                    {
                        Ok(mappings) => mappings.into_iter().find(|saved| Some(saved.id) == chosen),
                        Err(Error::Forbidden | Error::NotFound) => None,
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                match saved {
                    Some(saved) => {
                        let info = match self
                            .pages
                            .bulk
                            .record_type(&**client, viewer, &run.record_type)
                            .await
                        {
                            Ok(info) => info,
                            Err(Error::Forbidden | Error::NotFound) => {
                                self.say(
                                    StatusKind::Info,
                                    "This saved mapping is no longer available.",
                                );
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        };
                        let mut mapping = saved.mapping;
                        redact_draft(&mut mapping, &info, None);
                        // Keep the parent imports this run already names.
                        if let Some(draft) = &self.draft {
                            for entry in &mut mapping.fields {
                                entry.parent_run = draft
                                    .fields
                                    .iter()
                                    .find(|old| old.field == entry.field)
                                    .and_then(|old| old.parent_run);
                            }
                        }
                        let name = saved.name;
                        self.errors = mapping
                            .check(
                                &info.fields,
                                &[],
                                Some(&run.header),
                                !info.matches.is_empty(),
                            )
                            .err()
                            .unwrap_or_default();
                        self.info = Some(info);
                        self.draft = Some(mapping);
                        self.say(
                            if self.errors.is_empty() { StatusKind::Info } else { StatusKind::Error },
                            if self.errors.is_empty() { format!(
                                "Applied saved mapping {name}, so review before importing."
                            ) } else { format!("The saved mapping {name} needs fixing first; see the fields marked below.") },
                        );
                    }
                    None => self.say(StatusKind::Info, "Choose a saved mapping first."),
                }
            }
            "save_mapping" => {
                let name = params::form_values_checked(value, "save", params::FIELD_LIMIT)
                    .map_err(Error::refused)?
                    .get("name")
                    .map(|name| name.trim().to_owned())
                    .unwrap_or_default();
                let (Some(run), Some(draft)) = (&self.run, &self.draft) else {
                    return Ok(());
                };
                if name.is_empty() {
                    self.errors
                        .insert("name".into(), vec!["Name the mapping to save it.".into()]);
                    return Ok(());
                }
                let mut mapping = draft.clone();
                for entry in &mut mapping.fields {
                    entry.parent_run = None;
                }
                let input = json!({"run_id": run.id, "record_type": run.record_type, "name": name, "mapping": mapping});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_mapping",
                        "base.bulk_data.mapping.save",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        format!(
                            "Saved the mapping {name}. It is offered for files with these columns."
                        ),
                    );
                }
            }
            FILTERS_FORM => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => dismiss(&mut self.flash, get("key")),
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let pages = self.pages.clone();
        let object = db.get_mut_to_read().await?;
        let client: &tokio_postgres::Client = object;
        let mut run = pages.bulk.run(client, scope, self.id).await?;
        // The start message is about work in progress; once the run ends it
        // would sit on the finished page as if nothing had happened.
        let finished_message = self.flash.as_ref().is_some_and(|(kind, message)| {
            *kind == StatusKind::Success
                && (message.starts_with("Importing ") || message.starts_with("Checking "))
        });
        if finished_message
            && matches!(
                run.state,
                RunState::Previewed | RunState::Completed | RunState::Cancelled | RunState::Undone
            )
        {
            self.flash = None;
        }
        let at = pages.bulk.run_scope(client, scope, &run).await?;
        let viewer = at.as_ref().unwrap_or(scope);
        let company = pages
            .bulk
            .run_companies(client, scope, std::slice::from_ref(&run))
            .await?
            .remove(&run.id);
        let info = match pages
            .bulk
            .record_type(client, viewer, &run.record_type)
            .await
        {
            Ok(info) => Some(info),
            Err(Error::Forbidden | Error::NotFound) => None,
            Err(error) => return Err(error),
        };
        let may_create = effective_capabilities(client, scope)
            .await?
            .contains(CREATE);
        self.saved.clear();
        self.parents.clear();
        if info.is_some() && run.state.open() && !run.erased {
            match pages
                .bulk
                .mappings(client, viewer, &run.record_type, Some(&run.header))
                .await
            {
                Ok(mappings) => {
                    self.saved = mappings
                        .into_iter()
                        .map(|saved| (saved.name, saved.id.to_string()))
                        .collect();
                    self.parents = pages.bulk.parents(client, viewer, &run.record_type).await?;
                }
                Err(Error::Forbidden | Error::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let display = pages.display(client, scope).await?;
        let undo = pages.bulk.undo_availability(client, scope, &run).await?;
        let pass = match self.state.filters["pass"].as_str() {
            "preview" => Pass::Preview,
            "run" => Pass::Run,
            _ if run.pass == Some(Pass::Run) || run.run.done() > 0 => Pass::Run,
            _ => Pass::Preview,
        };
        let outcome = Outcome::parse(&self.state.filters["outcome"]);
        let undo_shown = self.state.filters["undo"].clone();
        let undo_filter = match undo_shown.as_str() {
            "all" => None,
            value => Some(value),
        };
        let live_stream = run.state.working() || run.state == RunState::Paused;
        let limit = self.state.page_size as i64;
        let query = |offset: u64| RowQuery {
            pass,
            outcome,
            undo: undo_filter,
            offset: offset as i64,
            limit,
            newest_first: live_stream,
        };
        let (mut results, total) = pages
            .bulk
            .rows_query(client, scope, run.id, query(self.state.offset()))
            .await?;
        // A page past the end, from a stale link or Back, moves to the last.
        let last = (total.max(0) as u64).div_ceil(self.state.page_size);
        if self.state.clamp_to_last_page(last, true) {
            results = pages
                .bulk
                .rows_query(client, scope, run.id, query(self.state.offset()))
                .await?
                .0;
        }
        self.sample = None;
        if info.is_some() && run.state.open() && run.source.is_some() {
            let sample = pages
                .bulk
                .sample_rows(db, scope, &run, SAMPLE_ROWS_LIMIT)
                .await?;
            if matches!(sample, SampleRows::None) {
                run.source = None;
            } else {
                self.sample = Some(sample);
            }
        }
        db.release();
        let own = run.started_by == scope.user();
        let stored_mapping = run.mapping.take();
        if run.source.is_none() {
            self.draft = None;
        } else if !own {
            self.draft = stored_mapping;
        } else if let Some(info) = &info {
            if let Some(draft) = &mut self.draft {
                redact_draft(draft, info, self.info.as_ref());
            } else {
                self.draft = Some(match stored_mapping {
                    Some(mut mapping) => {
                        redact_draft(&mut mapping, info, None);
                        mapping
                    }
                    None => auto_mapping(&info.fields, &run.header, Policy::Skip, None),
                });
            }
        }
        let label = pages.bulk.label(&run.record_type).to_owned();
        let back = render(BackLink {
            href: INDEX,
            id: "import-back",
            title: "Back to imports",
            class: "",
        })?;
        let header_actions = match pages.bulk.record_list(&run.record_type) {
            Some((href, list_label)) => render(Cluster {
                parts: vec![
                    render(ActionLink {
                        id: "import-open-list",
                        icon: "",
                        title: &format!("Open {}", list_label.to_lowercase()),
                        href,
                        method: "",
                        body: Html::text(&format!("Open {}", list_label.to_lowercase())),
                    })?,
                    back,
                ],
            })?,
            None => back,
        };
        let mut parts = Vec::new();
        parts.push(render(Header {
            title: Html::text(&run.file_name),
            subtitle: "",
            title_actions: status(&run)?,
            actions: header_actions,
        })?);
        parts.push(self.facts(&run, &label, company.as_deref(), &display)?);
        if run.erased {
            parts.push(render(Alert {
                kind: StatusKind::Info,
                id: "import-erased",
                class: "",
                body: Html::text(
                    "The uploaded file and row data were removed because a person's data was erased. Upload the file again to re-import.",
                ),
            })?);
        }
        if run.state.open() && may_create && !run.erased {
            match &info {
                _ if run.source.is_none() => parts.push(render(Alert {
                    kind: StatusKind::Info,
                    id: "import-source-unavailable",
                    class: "",
                    body: Html::text("The uploaded file is unavailable. Upload it again to check or import its rows."),
                })?),
                Some(info) if !own => parts.push(self.shared_ready_section(&run, info)?),
                Some(info) if run.format == Format::Jsonl => {
                    parts.push(self.structured_ready_section(&run, info)?)
                }
                Some(info) => parts.push(self.mapping_section(&run, info)?),
                None => parts.push(render(Alert {
                    kind: StatusKind::Info,
                    id: "import-no-access",
                    class: "",
                    body: Html::text(&format!(
                        "You no longer have permission to import {}.",
                        label.to_lowercase()
                    )),
                })?),
            }
        }
        if (run.state.working() || run.state == RunState::Paused || run.stopped)
            && run.state != RunState::Undoing
        {
            parts.push(self.working(&run, may_create)?);
        }
        if undo.supported
            && (matches!(
                run.state,
                RunState::Completed | RunState::Undoing | RunState::Undone
            ) || (run.state == RunState::Cancelled
                && run.pass == Some(Pass::Run)
                && run.run.create > 0))
        {
            parts.push(self.undo_section(&run, undo, may_create, &display)?);
        }
        let counts = if pass == Pass::Run {
            run.run
        } else {
            run.preview
        };
        if counts.done() > 0 || live_stream {
            let readable = info.as_ref().filter(|_| own || at.is_some());
            parts.push(
                self.results(db, scope, &run, readable, pass, &results, total, counts)
                    .await?,
            );
        }
        if self.confirm.is_some() {
            if let Some(dialog) = self.dialog(&run)? {
                parts.push(dialog);
            }
        }
        self.run = Some(run);
        self.info = info;
        view("import-detail", &self.flash, parts)
    }

    fn facts(
        &self,
        run: &Run,
        label: &str,
        company: Option<&str>,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let progress = if run.state == RunState::Undoing {
            format!("{} of {} created records", run.undo.done(), run.run.create)
        } else if run.state.working() {
            format!("{} of {}", run.progress(), row_count_text(run.row_count))
        } else {
            run.row_count.to_string()
        };
        let mut items = vec![
            Fact {
                title: "Records",
                id: "import-records",
                value: Html::text(label),
            },
            Fact {
                title: if run.state.working() {
                    "Progress"
                } else {
                    "Rows"
                },
                id: "import-rows-count",
                value: Html::text(&progress),
            },
            Fact {
                title: "Format",
                id: "import-format",
                value: Html::text(match run.format {
                    Format::Csv => "CSV",
                    Format::Jsonl => "JSONL",
                }),
            },
            Fact {
                title: "Columns",
                id: "import-columns",
                value: Html::text(&run.header.join(", ")),
            },
            Fact {
                title: "Uploaded",
                id: "import-uploaded",
                value: when(display, "import-uploaded-at", run.created_at)?,
            },
        ];
        if let Some(company) = company {
            items.insert(
                1,
                Fact {
                    title: "Company",
                    id: "import-company",
                    value: Html::text(company),
                },
            );
        }
        if let Some(finished) = run.finished_at {
            items.push(Fact {
                title: "Finished",
                id: "import-finished",
                value: when(display, "import-finished-at", finished)?,
            });
        }
        if let (Some(trace), Some(Pass::Run)) = (&run.trace_id, run.pass) {
            items.push(Fact {
                title: "Trace ID",
                id: "import-trace",
                value: Html::text(trace),
            });
        }
        render(Card {
            id: "import-facts",
            body: render(Facts {
                id: "import-facts-list",
                items,
            })?,
            ..Card::default()
        })
    }

    fn mapping_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let draft = self.draft.clone().unwrap_or_default();
        let column_choices = |extra: &[(String, String)]| {
            let mut options = extra.to_vec();
            options.extend(
                run.header
                    .iter()
                    .enumerate()
                    .map(|(index, name)| (name.clone(), format!("c{index}"))),
            );
            choices(&options)
        };
        let errors = |key: &str| self.errors.get(key).cloned().unwrap_or_default();
        let mut controls: Vec<(String, String, Html)> = Vec::new();
        for field in &info.fields {
            let entry = draft.fields.iter().find(|entry| entry.field == field.name);
            let choice = match entry {
                Some(FieldMap { value: Some(_), .. }) => FIXED.to_owned(),
                Some(FieldMap {
                    column: Some(column),
                    ..
                }) => run
                    .header
                    .iter()
                    .position(|name| name == column)
                    .map_or(String::new(), |index| format!("c{index}")),
                _ => String::new(),
            };
            let id = format!("import-map-{}", dom(&field.name));
            let mut html = render(
                bilibi_ui::Field::in_form("map", &format!("f_{}", field.name))
                    .id(id.clone())
                    .kind(InputKind::Select)
                    .label("Source")
                    .options(column_choices(&[
                        ("Not imported".into(), String::new()),
                        ("Fixed value".into(), FIXED.into()),
                    ]))
                    .value(choice.clone())
                    .errors(errors(&format!("fields.{}", field.name))),
            )?;
            if choice == FIXED {
                let value = entry
                    .and_then(|entry| entry.value.clone())
                    .unwrap_or_default();
                let value = if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                ) {
                    crate::mapping::convert(field, &value)
                        .ok()
                        .flatten()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or(value)
                } else {
                    value
                };
                let mut input = bilibi_ui::Field::in_form("map", &format!("v_{}", field.name))
                    .id(format!("{id}-value"))
                    .label("Value")
                    .value(value);
                let several = matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Choices)
                );
                input = if several {
                    input.hint(if field.choices.is_empty() {
                        "Pick-list codes, separated by ;".to_owned()
                    } else {
                        format!(
                            "Pick-list codes, separated by ;: {}",
                            field.choices.join(", ")
                        )
                    })
                } else if !field.choices.is_empty() {
                    let options: Vec<(String, String)> = field
                        .choices
                        .iter()
                        .map(|choice| (field.choice_label(choice), choice.clone()))
                        .collect();
                    input
                        .kind(InputKind::Select)
                        .prompt("Choose")
                        .options(choices(&options))
                } else if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                ) {
                    input.kind(InputKind::Switch)
                } else if field.kind == Kind::Boolean {
                    input
                        .kind(InputKind::Select)
                        .prompt("Choose")
                        .options(choices(&[("Yes", "yes"), ("No", "no")]))
                } else if matches!(
                    field.kind,
                    Kind::Date | Kind::Custom(bilibi_custom_fields::Kind::Date)
                ) {
                    input.kind(InputKind::Date)
                } else if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Reference)
                ) {
                    input.hint("The record's number, as on its page address.")
                } else if field.structure == Some(crate::Structure::Object) {
                    input
                        .kind(InputKind::Textarea)
                        .hint("Enter a JSON object, such as {}.")
                } else if field.structure == Some(crate::Structure::Array) {
                    input
                        .kind(InputKind::Textarea)
                        .hint("Enter a JSON array, such as [].")
                } else {
                    input
                };
                html.push(&render(input)?);
            } else if let (Some(reference), false) = (field.reference, choice.is_empty()) {
                if reference.parent.is_some() {
                    let mut options: Vec<(String, String)> = Vec::new();
                    if let Some(lookup) = &reference.lookup {
                        options.push((
                            format!(
                                "Look up the {} by {}",
                                lookup.noun,
                                lookup.by.replace('_', " ")
                            ),
                            String::new(),
                        ));
                    }
                    for parent in self.parents.get(field.name.as_str()).into_iter().flatten() {
                        options.push((
                            format!("Key of import {}: {}", parent.id, parent.file_name),
                            parent.id.to_string(),
                        ));
                    }
                    let selected = entry.and_then(|entry| entry.parent_run);
                    if let Some(parent) = selected {
                        let key = parent.to_string();
                        if !options.iter().any(|(_, value)| value == &key) {
                            options.push((format!("Key of import {parent}"), key));
                        }
                    }
                    let mut select = bilibi_ui::Field::in_form("map", &format!("p_{}", field.name))
                        .id(format!("{id}-parent"))
                        .kind(InputKind::Select)
                        .label("Find it by")
                        .options(choices(&options))
                        .value(selected.map(|run| run.to_string()).unwrap_or_default());
                    if reference.lookup.is_none() {
                        select = select.prompt("Choose the parent import");
                    }
                    html.push(&render(select)?);
                }
            }
            let title = if field.required {
                format!("{} (required)", field.label)
            } else {
                field.label.clone()
            };
            controls.push((title, format!("{id}-fact"), html));
        }
        for entry in &draft.fields {
            if info.fields.iter().any(|field| field.name == entry.field) {
                continue;
            }
            let id = format!("import-map-{}", dom(&entry.field));
            controls.push((
                format!("{} (unavailable)", entry.field),
                format!("{id}-fact"),
                render(
                    bilibi_ui::Field::in_form("map", &format!("f_{}", entry.field))
                        .id(id)
                        .kind(InputKind::Select)
                        .label("Source")
                        .options(choices(&[
                            ("Keep mapping (unavailable)", "keep"),
                            ("Not imported", ""),
                        ]))
                        .value("keep")
                        .hint("Field unavailable, so pick Not imported to remove the mapping or restore access before importing.")
                        .errors(errors(&format!("fields.{}", entry.field))),
                )?,
            ));
        }
        let source = run
            .header
            .iter()
            .position(|name| Some(name) == draft.source_key.as_ref())
            .map_or(String::new(), |index| format!("c{index}"));
        controls.push((
            "Source key".into(),
            "import-map-source-key-fact".into(),
            render(
                bilibi_ui::Field::in_form("map", "source_key")
                    .id("import-map-source-key")
                    .kind(InputKind::Select)
                    .label("Column")
                    .options(column_choices(&[("None".into(), String::new())]))
                    .value(source)
                    .hint("The column a later import of child records uses to name these rows.")
                    .errors(errors("source_key")),
            )?,
        ));
        if !info.matches.is_empty() {
            controls.push((
                "Existing records".into(),
                "import-map-duplicates-fact".into(),
                render(
                    RadioGroup::in_form(
                        "map",
                        "duplicates",
                        choices(&[
                            ("Leave the existing record alone", "skip"),
                            ("Update the existing record", "update"),
                            ("Create a new record anyway", "create"),
                        ]),
                    )
                    .id("import-map-duplicates")
                    .label("When a row matches one existing record")
                    .value(draft.duplicates.as_str())
                    .hint(format!(
                        "Matched on {}, skipping rows with multiple matches.",
                        info.matches.join(" or ").replace('_', " ")
                    )),
                )?,
            ));
        }
        let items = controls
            .iter()
            .map(|(title, id, value)| Fact {
                title,
                id,
                value: value.clone(),
            })
            .collect();
        let mut body = render(Form {
            id: "import-map-form",
            event: "map",
            change: true,
            class: "",
            body: render(Facts {
                id: "import-map-fields",
                items,
            })?,
            actions: Html::EMPTY,
        })?;
        let actions = render(Cluster {
            parts: vec![
                render(Button {
                    id: "import-check",
                    button_type: "button",
                    event: "preview",
                    working: "Starting…",
                    body: Html::text("Check file"),
                    ..Button::default()
                })?,
                render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?,
            ],
        })?;
        body.push(&actions);
        let mut section = render(SectionHeading {
            title: "Columns",
            id: "import-mapping-heading",
            description: "Map each field to a column or fixed value.",
            ..SectionHeading::default()
        })?;
        section.push(&render(Card {
            id: "import-mapping",
            body,
            ..Card::default()
        })?);
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        section.push(&self.saved_mappings()?);
        Ok(section)
    }

    fn saved_mappings(&self) -> Result<Html> {
        let mut body = Html::EMPTY;
        if !self.saved.is_empty() {
            body.push(&render(Form {
                id: "import-apply-form",
                event: "apply_mapping",
                change: false,
                class: "",
                body: render(
                    bilibi_ui::Field::in_form("saved", "id")
                        .id("import-saved-mapping")
                        .kind(InputKind::Select)
                        .label("Saved mapping")
                        .prompt("Choose a mapping saved for these columns")
                        .options(choices(&self.saved)),
                )?,
                actions: render(Button {
                    id: "import-apply",
                    button_type: "submit",
                    working: "Applying…",
                    body: Html::text("Apply"),
                    ..Button::default()
                })?,
            })?);
        }
        body.push(&render(Form {
            id: "import-save-form",
            event: "save_mapping",
            change: false,
            class: "",
            body: render(
                bilibi_ui::Field::in_form("save", "name")
                    .id("import-save-name")
                    .label("Save this mapping as")
                    .hint("Shared with everyone in the tenant for matching columns (reusing a name replaces it).")
                    .errors(self.errors.get("name").cloned().unwrap_or_default()),
            )?,
            actions: render(Button {
                id: "import-save",
                button_type: "submit",
                working: "Saving…",
                body: Html::text("Save mapping"),
                ..Button::default()
            })?,
        })?);
        render(Card {
            id: "import-saved",
            title: "Saved mappings",
            body,
            ..Card::default()
        })
    }

    fn sample_preview(&self, run: &Run, info: &TypeInfo) -> Result<Option<Html>> {
        let Some(sample) = &self.sample else {
            return Ok(None);
        };
        let mut row_col = FlexColumn::new("row", "row", "Row").typed(ColumnType::Integer);
        row_col.sortable = false;
        row_col.removable = false;
        let mut columns = vec![row_col];
        let mut rows = Vec::new();
        match sample {
            SampleRows::None => return Ok(None),
            SampleRows::Csv(csv_rows) => {
                if csv_rows.is_empty() {
                    return Ok(None);
                }
                let Some(draft) = &self.draft else {
                    return Ok(None);
                };
                let mut mapped = Vec::new();
                for field in &info.fields {
                    if let Some(entry) = draft.fields.iter().find(|e| e.field == field.name) {
                        let col_idx = entry
                            .column
                            .as_ref()
                            .and_then(|c| run.header.iter().position(|h| h == c));
                        if col_idx.is_some() || entry.value.is_some() {
                            mapped.push((field, col_idx, entry.value.as_deref()));
                        }
                    }
                    if mapped.len() >= MAX_DATA_COLUMNS {
                        break;
                    }
                }
                if mapped.is_empty() {
                    return Ok(None);
                }
                for (index, (field, _, _)) in mapped.iter().enumerate() {
                    let id = format!("s_{index}");
                    let mut col = FlexColumn::new(&id, &id, &field.label);
                    col.sortable = false;
                    col.removable = false;
                    columns.push(col);
                }
                for (row_idx, raw) in csv_rows.iter().enumerate() {
                    let row_num = (row_idx + 1).to_string();
                    let mut row = FlexRow::new(row_num.clone()).slot("row", Html::text(&row_num));
                    for (col_pos, (_, header_idx, fixed)) in mapped.iter().enumerate() {
                        let value = if let Some(fixed) = fixed {
                            fixed
                        } else if let Some(idx) = header_idx {
                            raw.get(*idx).map(String::as_str).unwrap_or("")
                        } else {
                            ""
                        };
                        let shown = if value.trim().is_empty() {
                            "—"
                        } else {
                            value.trim()
                        };
                        row = row.slot(&format!("s_{col_pos}"), Html::text(shown));
                    }
                    rows.push(row);
                }
            }
            SampleRows::Jsonl(json_rows) => {
                if json_rows.is_empty() {
                    return Ok(None);
                }
                let data_cols = choose_data_columns(Some(info), json_rows.iter());
                for (index, (_, label)) in data_cols.iter().enumerate() {
                    let id = format!("s_{index}");
                    let mut col = FlexColumn::new(&id, &id, label);
                    col.sortable = false;
                    col.removable = false;
                    columns.push(col);
                }
                for (row_idx, map) in json_rows.iter().enumerate() {
                    let row_num = (row_idx + 1).to_string();
                    let mut row = FlexRow::new(row_num.clone()).slot("row", Html::text(&row_num));
                    for (col_pos, (key, _)) in data_cols.iter().enumerate() {
                        row = row.slot(
                            &format!("s_{col_pos}"),
                            Html::text(&cell_text(map.get(key), true)),
                        );
                    }
                    rows.push(row);
                }
            }
        }
        let mut table = FlexTable::new("import-sample", columns, rows);
        table.caption = "Sample rows";
        table.framed = false;
        let title = if (run.row_count as usize) <= SAMPLE_ROWS_LIMIT {
            format!("Sample rows ({})", run.row_count)
        } else {
            format!(
                "Sample rows (first {} of {})",
                SAMPLE_ROWS_LIMIT, run.row_count
            )
        };
        Ok(Some(render(Card {
            id: "import-sample-card",
            title: &title,
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?))
    }

    /// Another person's open run: its mapping is theirs to change.
    fn shared_ready_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let mut body = Html::text(crate::access::OTHER_STARTER);
        if self.draft.is_some() {
            body.push(&render(Cluster {
                parts: vec![render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?],
            })?);
        }
        let mut section = render(Card {
            id: "import-mapping",
            title: "Waiting to import",
            body,
            ..Card::default()
        })?;
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        Ok(section)
    }

    fn structured_ready_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let draft = self.draft.clone().unwrap_or_default();
        let mut body = Html::text(
            "JSONL rows map directly to record fields. Preview the sample below, check the file, or start the import.",
        );
        if !info.matches.is_empty() {
            body.push(&render(Form {
                id: "import-map-form",
                event: "map",
                change: true,
                class: "",
                body: render(
                    RadioGroup::in_form(
                        "map",
                        "duplicates",
                        choices(&[
                            ("Leave the existing record alone", "skip"),
                            ("Update the existing record", "update"),
                            ("Create a new record anyway", "create"),
                        ]),
                    )
                    .id("import-map-duplicates")
                    .label("When a row matches one existing record")
                    .value(draft.duplicates.as_str()),
                )?,
                actions: Html::EMPTY,
            })?);
        }
        body.push(&render(Cluster {
            parts: vec![
                render(Button {
                    id: "import-check",
                    button_type: "button",
                    event: "preview",
                    working: "Starting…",
                    body: Html::text("Check file"),
                    ..Button::default()
                })?,
                render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?,
            ],
        })?);
        let mut section = render(Card {
            id: "import-mapping",
            title: "Ready to import",
            body,
            ..Card::default()
        })?;
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        Ok(section)
    }

    fn working(&self, run: &Run, may_create: bool) -> Result<Html> {
        let is_run = is_run(run);
        let counts = if is_run { run.run } else { run.preview };
        let progress_label = if run.held {
            format!("Held at {} of {} rows", run.progress(), run.row_count)
        } else if run.stopped {
            format!("Stopped at {} of {} rows", run.progress(), run.row_count)
        } else if run.state == RunState::Paused {
            format!("Paused at {} of {} rows", run.progress(), run.row_count)
        } else if is_run {
            format!("Importing {} of {} rows", run.progress(), run.row_count)
        } else {
            format!("Checking {} of {} rows", run.progress(), run.row_count)
        };
        let actions = self.pages.bulk.reports_actions(&run.record_type) || counts.action > 0;
        let caption = match (is_run, actions) {
            (true, true) => format!(
                "{} created · {} updated · {} actions completed · {} skipped · {} errors",
                counts.create, counts.update, counts.action, counts.skip, counts.error
            ),
            (true, false) => format!(
                "{} created · {} updated · {} skipped · {} errors",
                counts.create, counts.update, counts.skip, counts.error
            ),
            (false, true) => format!(
                "{} to create · {} to update · {} actions to complete · {} to skip · {} errors",
                counts.create, counts.update, counts.action, counts.skip, counts.error
            ),
            (false, false) => format!(
                "{} to create · {} to update · {} to skip · {} errors",
                counts.create, counts.update, counts.skip, counts.error
            ),
        };
        let bar_kind = if run.held || run.stopped || run.state == RunState::Paused {
            StatusKind::Warning
        } else {
            StatusKind::Info
        };
        let mut body = render(ProgressBar {
            id: "import-progress-bar",
            label: &progress_label,
            value: i64::from(run.progress()),
            max: i64::from(run.row_count),
            caption: &caption,
            kind: bar_kind,
        })?;
        let text = if run.source.is_none()
            && (run.state == RunState::Paused || run.stopped || run.held)
        {
            if is_run {
                "The uploaded file is unavailable. Upload it again to import the remaining rows."
                    .to_owned()
            } else {
                "The uploaded file is unavailable. Upload it again to check the remaining rows."
                    .to_owned()
            }
        } else if run.held {
            "This run is waiting because AI Connect was turned off. Resume it to continue, or cancel it."
                .to_owned()
        } else if run.stopped {
            format!(
                "Stopped at row {}. Click Continue to resume from row {}, or cancel.",
                run.progress(),
                run.progress() + 1
            )
        } else if run.state == RunState::Paused {
            if is_run {
                format!(
                    "Paused at row {}. Already written rows stay in place.",
                    run.progress()
                )
            } else {
                format!(
                    "Paused at row {}. No records have been written.",
                    run.progress()
                )
            }
        } else {
            "Rows appear below as they are processed, newest first.".to_owned()
        };
        body.push(&render(Alert {
            kind: bar_kind,
            id: "import-progress",
            class: "",
            body: Html::text(&text),
        })?);
        if may_create {
            let mut buttons = Vec::new();
            if (run.state == RunState::Paused || run.stopped || run.held) && run.source.is_some() {
                buttons.push(render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-resume",
                    button_type: "button",
                    event: "resume",
                    working: if run.held {
                        "Resuming…"
                    } else {
                        "Continuing…"
                    },
                    body: Html::text(if run.held { "Resume" } else { "Continue" }),
                    ..Button::default()
                })?);
            } else if run.state.pausable() && !run.stopped && !run.held {
                buttons.push(render(Button {
                    id: "import-pause",
                    button_type: "button",
                    event: "pause",
                    working: "Pausing…",
                    body: Html::text("Pause"),
                    ..Button::default()
                })?);
            }
            buttons.push(render(Button {
                variant: ButtonVariant::Danger,
                id: "import-cancel",
                button_type: "button",
                event: "request_cancel",
                body: Html::text(if is_run {
                    "Cancel import"
                } else {
                    "Cancel check"
                }),
                ..Button::default()
            })?);
            body.push(&render(Cluster { parts: buttons })?);
        }
        render(Card {
            id: "import-working",
            body,
            ..Card::default()
        })
    }

    fn undo_section(
        &self,
        run: &Run,
        availability: crate::undo::Availability,
        may_create: bool,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let mut body = match run.state {
            RunState::Undoing => {
                let mut html = render(ProgressBar {
                    id: "import-undo-progress-bar",
                    label: &format!(
                        "Undoing {} of {} created records",
                        run.undo.done(),
                        run.run.create
                    ),
                    value: run.undo.done(),
                    max: run.run.create,
                    caption: &format!(
                        "{} removed · {} changed · {} errors",
                        run.undo.removed, run.undo.edited, run.undo.error
                    ),
                    kind: if run.stopped || run.held {
                        StatusKind::Warning
                    } else {
                        StatusKind::Info
                    },
                })?;
                html.push(&render(Alert {
                    kind: if run.stopped || run.held {
                        StatusKind::Warning
                    } else {
                        StatusKind::Info
                    },
                    id: "import-undo-progress",
                    class: "",
                    body: Html::text(if run.held {
                        "This undo is waiting because AI Connect was turned off. Resume undo to continue."
                    } else if run.stopped {
                        "Undo stopped before it finished. Records already removed stay removed."
                    } else {
                        "Untouched records created by this import are being removed. Changed records stay."
                    }),
                })?);
                html
            }
            RunState::Undone => render(Alert {
                kind: if run.undo.left() > 0 {
                    StatusKind::Warning
                } else {
                    StatusKind::Info
                },
                id: "import-undo-finished",
                class: "",
                body: Html::text(&format!(
                    "{} removed. {} changed and {} other records were left in place.",
                    run.undo.removed, run.undo.edited, run.undo.error
                )),
            })?,
            RunState::Completed | RunState::Cancelled if run.erased => render(Alert {
                kind: StatusKind::Info,
                id: "import-undo-erased",
                class: "",
                body: Html::text(
                    "This import cannot be undone because its import details were erased.",
                ),
            })?,
            RunState::Completed | RunState::Cancelled if !availability.available => {
                let mut message = Html::text(if availability.deadline.is_some() {
                    "The undo period ended "
                } else {
                    "This import created no records that can be undone."
                });
                if let Some(deadline) = availability.deadline {
                    message.push(&when(display, "import-undo-ended-at", deadline)?);
                    message.push(&Html::text("."));
                }
                render(Alert {
                    kind: StatusKind::Info,
                    id: "import-undo-expired",
                    class: "",
                    body: message,
                })?
            }
            RunState::Completed | RunState::Cancelled => {
                let deadline = availability.deadline.ok_or(Error::Internal)?;
                let mut message = Html::text("Available until ");
                message.push(&when(display, "import-undo-until", deadline)?);
                message.push(&Html::text(
                    " (only unedited records created by this import are removed).",
                ));
                render(Alert {
                    kind: StatusKind::Info,
                    id: "import-undo-available",
                    class: "",
                    body: message,
                })?
            }
            _ => Html::EMPTY,
        };
        if (matches!(run.state, RunState::Completed | RunState::Cancelled)
            || (run.state == RunState::Undoing && (run.stopped || run.held)))
            && availability.available
            && may_create
        {
            body.push(&render(Button {
                variant: ButtonVariant::Danger,
                id: "import-undo",
                button_type: "button",
                event: "request_undo",
                body: Html::text(if run.state == RunState::Undoing {
                    "Resume undo"
                } else {
                    "Undo import"
                }),
                ..Button::default()
            })?);
        }
        render(Card {
            id: "import-undo-card",
            title: "Undo",
            body,
            ..Card::default()
        })
    }

    async fn results(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        run: &Run,
        info: Option<&TypeInfo>,
        pass: Pass,
        results: &[crate::RowResult],
        total: i64,
        counts: crate::Counts,
    ) -> Result<Html> {
        let data_cols = choose_data_columns(info, results.iter().filter_map(|r| r.data.as_ref()));
        let show_key = run.mapping.as_ref().is_some_and(|m| m.source_key.is_some())
            || results.iter().any(|r| r.source_key.is_some());
        let show_undo =
            run.undo_started_at.is_some() || results.iter().any(|r| r.undo_outcome.is_some());
        if data_cols != self.data_cols || show_key != self.show_key || show_undo != self.show_undo {
            self.columns =
                // columns: ROWS
                ListColumns::mount("import-rows", row_builtins(&data_cols, show_key, show_undo))
                    .map_err(|_| Error::Internal)?;
            self.data_cols = data_cols;
            self.show_key = show_key;
            self.show_undo = show_undo;
            self.rows_changed = true;
        }
        if self.rows_changed {
            self.columns
                .load(results, |row: &crate::RowResult| row.row.to_string());
        }
        let preview = pass == Pass::Preview;
        let live_stream = run.state.working() || run.state == RunState::Paused;
        let download = if counts.error > 0 && run.source.is_some() && info.is_some() {
            let href = format!(
                "/imports/{}/failed-rows{}",
                run.id,
                if preview { "?pass=preview" } else { "" }
            );
            render(ActionLink {
                id: "import-failed-rows",
                icon: "arrow-down-tray",
                title: "Download failed rows",
                href: &href,
                method: "",
                body: Html::text("Download failed rows"),
            })?
        } else {
            Html::EMPTY
        };
        let mut html = render(SectionHeading {
            title: if preview {
                "Check results"
            } else {
                "Import results"
            },
            id: "import-results-heading",
            description: match (preview, live_stream) {
                (true, true) => "Dry-run rows, newest first. Nothing is written.",
                (true, false) => "Dry-run results. Nothing was written.",
                (false, true) => "Newest rows first while running.",
                (false, false) => "Processed rows in file order.",
            },
            actions: download,
            ..SectionHeading::default()
        })?;
        let would = |done: &str, will: &str| {
            if preview {
                will.to_owned()
            } else {
                done.to_owned()
            }
        };
        let (created, updated, skipped, failed) = (
            would("Created", "To create"),
            would("Updated", "To update"),
            would("Skipped", "To skip"),
            would("Not imported", "With errors"),
        );
        let count = |n: i64| Html::text(&n.to_string());
        let actions = self.pages.bulk.reports_actions(&run.record_type) || counts.action > 0;
        let mut items = vec![
            Fact {
                title: &created,
                id: "import-count-create",
                value: count(counts.create),
            },
            Fact {
                title: &updated,
                id: "import-count-update",
                value: count(counts.update),
            },
        ];
        if actions {
            items.push(Fact {
                title: if preview {
                    "Actions to complete"
                } else {
                    "Actions completed"
                },
                id: "import-count-action",
                value: count(counts.action),
            });
        }
        items.extend([
            Fact {
                title: &skipped,
                id: "import-count-skip",
                value: count(counts.skip),
            },
            Fact {
                title: &failed,
                id: "import-count-error",
                value: count(counts.error),
            },
        ]);
        html.push(&render(Card {
            id: "import-counts",
            body: render(Facts {
                id: "import-counts-list",
                items,
            })?,
            ..Card::default()
        })?);
        if preview && counts.skip > 0 {
            html.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "import-duplicates-warning",
                class: "",
                body: Html::text(&format!(
                    "{} {} an existing record or an earlier row and would be skipped. To change this, choose another option for matching rows, then check again.",
                    row_count_text(counts.skip as i32),
                    if counts.skip == 1 { "matches" } else { "each match" }
                )),
            })?);
        }
        let mut outcomes = vec![
            ("All results", "all"),
            ("Errors", "error"),
            ("Create", "create"),
            ("Update", "update"),
        ];
        if actions {
            outcomes.push(("Action", "action"));
        }
        outcomes.push(("Skip", "skip"));
        let form = self.state.filters_form();
        let mut filter_controls = vec![
            ToolbarControl::select(
                "import-results-pass",
                "pass",
                "Which pass",
                &form["pass"],
                choices(&[
                    ("Latest pass", "latest"),
                    ("Check pass", "preview"),
                    ("Import pass", "run"),
                ]),
            ),
            ToolbarControl::select(
                "import-results-outcome",
                "outcome",
                "Filter by result",
                &form["outcome"],
                choices(&outcomes),
            ),
        ];
        if self.show_undo || self.state.filters["undo"] != "all" {
            filter_controls.insert(
                1,
                ToolbarControl::select(
                    "import-results-undo",
                    "undo",
                    "Filter by undo result",
                    &form["undo"],
                    choices(&[
                        ("All undo results", "all"),
                        ("Left in place", "left"),
                        ("Removed", "removed"),
                        ("Changed", "edited"),
                        ("Could not remove", "error"),
                    ]),
                ),
            );
        }
        html.push(&render(FilterToolbar::new(
            "import-results-filters",
            filter_controls,
        ))?);
        let compact = self.columns.mode() == RowMode::Compact;
        let path = info.and_then(|info| info.path);
        let mut rows = Vec::with_capacity(results.len());
        for result in results {
            let key = result.row.to_string();
            let badge = match (result.outcome, preview) {
                (Outcome::Create, true) => Badge::status(BadgeKind::Plain, "Would create"),
                (Outcome::Update, true) => Badge::status(BadgeKind::Plain, "Would update"),
                (Outcome::Action, true) => Badge::status(BadgeKind::Plain, "Would complete action"),
                (Outcome::Action, false) => Badge::status(BadgeKind::Success, "Action completed"),
                (Outcome::Skip, true) => Badge::status(BadgeKind::Neutral, "Would skip"),
                (Outcome::Create, false) => Badge::status(BadgeKind::Success, "Created"),
                (Outcome::Update, false) => Badge::status(BadgeKind::Success, "Updated"),
                (Outcome::Skip, false) => Badge::status(BadgeKind::Neutral, "Skipped"),
                (Outcome::Error, true) => Badge::status(BadgeKind::Danger, "Error"),
                (Outcome::Error, false) => Badge::status(BadgeKind::Danger, "Not imported"),
            };
            let mut record = match (&result.record_id, path) {
                (Some(id), Some(path)) => render(ActionLink {
                    id: &format!("import-row-record-{key}"),
                    icon: "",
                    title: "Open the record",
                    href: &path.replace("{id}", id),
                    method: "",
                    body: Html::text(id),
                })?,
                (Some(id), None) => Html::text(id),
                (None, _) => Html::text("—"),
            };
            for (index, link) in result.links.iter().enumerate() {
                if result.record_id.is_some() || index > 0 {
                    record.push(&Html::text(" · "));
                } else {
                    record = Html::EMPTY;
                }
                record.push(&render(ActionLink {
                    id: &format!("import-row-link-{key}-{index}"),
                    icon: "",
                    title: &link.label,
                    href: &link.path,
                    method: "",
                    body: Html::text(&link.label),
                })?);
            }
            let message = result.message.clone().unwrap_or_default();
            let undo = match result.undo_outcome {
                Some(crate::UndoOutcome::Removed) => {
                    render(Badge::status(BadgeKind::Success, "Removed"))?
                }
                Some(crate::UndoOutcome::Edited) => {
                    render(Badge::status(BadgeKind::Warning, "Changed; left in place"))?
                }
                Some(crate::UndoOutcome::Error) => {
                    render(Badge::status(BadgeKind::Danger, "Could not remove"))?
                }
                None => Html::text("—"),
            };
            let message = result.undo_message.clone().unwrap_or(message);
            let message = if compact && message.chars().count() > 80 {
                format!("{}…", message.chars().take(79).collect::<String>())
            } else {
                message
            };
            let mut row = FlexRow::new(key.clone()).slot("row", Html::text(&key));
            for (index, (field_key, _)) in self.data_cols.iter().enumerate() {
                let value = result.data.as_ref().and_then(|map| map.get(field_key));
                row = row.slot(
                    &format!("d_{index}"),
                    Html::text(&cell_text(value, compact)),
                );
            }
            row = row
                .slot("outcome", render(badge)?)
                .slot("record", record)
                .slot("message", Html::text(&message));
            if self.show_key {
                row = row.slot(
                    "key",
                    Html::text(result.source_key.as_deref().unwrap_or("—")),
                );
            }
            if self.show_undo {
                row = row.slot("undo", undo);
            }
            row.dom_id = Some(format!("import-row-{key}"));
            rows.push(row);
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let keys = results.iter().map(|result| {
            let stored = bilibi_table_columns::composite(&[&run.id, &pass.as_str(), &result.row]);
            (result.row.to_string(), stored)
        });
        ROWS.load_keyed(db, scope, &mut self.columns, keys).await?;
        let mut table =
            FlexTable::new("import-rows", self.columns.flex_columns(), rows).pagination(
                Pagination::new("import-rows-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Row results";
        table.framed = false;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if run.state.working() {
                "No rows done yet."
            } else {
                "No rows with this result."
            })));
        }
        html.push(&render(Card {
            id: "import-results",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(html)
    }

    fn dialog(&self, run: &Run) -> Result<Option<Html>> {
        let Some(confirm) = &self.confirm else {
            return Ok(None);
        };
        Ok(Some(match confirm {
            Confirm::Cancel if is_run(run) => render(Confirmation {
                id: "import-cancel-confirm",
                consequence: "Stop this import?",
                detail: "Rows already written stay in place. Remaining rows will not be imported.",
                confirm: "Stop",
                working: "Stopping…",
                confirm_event: "cancel",
                cancel_event: "dismiss_confirm",
            })?,
            Confirm::Cancel => render(Confirmation {
                id: "import-cancel-confirm",
                consequence: "Stop this check?",
                detail: "No records have been written, and remaining rows will not be checked.",
                confirm: "Stop",
                working: "Stopping…",
                confirm_event: "cancel",
                cancel_event: "dismiss_confirm",
            })?,
            Confirm::Undo => render(Confirmation {
                id: "import-undo-confirm",
                consequence: "Undo this import?",
                detail: "Removes untouched records created by this import. Edited or referenced records stay in place.",
                confirm: "Undo import",
                working: "Starting…",
                confirm_event: "undo",
                cancel_event: "dismiss_confirm",
            })?,
        }))
    }
}

impl LiveState<Scope, Error> for Detail {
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
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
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
