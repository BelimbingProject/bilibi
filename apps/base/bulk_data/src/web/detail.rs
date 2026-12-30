//! `/imports/{id}`: one run. While it waits it shows the mapping (which
//! column, or fixed value, fills each field; the source key; what a match
//! does) with Check file and Import; while a job works it shows progress and
//! Stop; and it lists each row's result for the dry run or the real run,
//! with the file of failed rows. The mapping is kept here as the person edits
//! it, and sent with the contract that starts a pass.
mod events;
mod mapping_view;
mod progress;
mod render;
mod results;

use super::{
    dismiss, held_because, is_run, render, status, view, when, Confirmation, Pages, INDEX,
};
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

fn duplicate_choices(info: &TypeInfo, policy: Policy) -> Result<Html> {
    let fields = crate::mapping::match_labels(&info.fields, &info.matches);
    let mut group = RadioGroup::in_form(
        "map",
        "duplicates",
        choices(&[
            ("Skip matching rows", "skip"),
            ("Update matching records", "update"),
            (
                "Create a new record for every row, even if it matches",
                "create",
            ),
        ]),
    )
    .id("import-map-duplicates")
    .label(format!("Matching fields: {fields}"))
    .value(policy.as_str());
    if policy != Policy::Create {
        group = group.hint("Correct rows that match more than one record.");
    }
    render(group)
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

fn show_working(run: &Run) -> bool {
    (run.state.working() || run.state == RunState::Paused || run.stopped)
        && run.state != RunState::Undoing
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
}
