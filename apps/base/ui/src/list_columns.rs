//! Built-in and offered column arrangement with optional URL persistence
//! (`cols` and `z`). No Grid dependency, queries or account-level storage.
//! FlexTable consumes `flex_columns()` and `load()`; the owning list handles
//! `ColumnsOutcome::Sort` through ListState so its query remains the row order.
//! The zoom steps are FlexTable's (`crate::flex_table`).
pub use crate::flex_table::{
    normalize_zoom, parse_zoom, row_class, row_mode, step_zoom, ColumnType, RowMode, DEFAULT_ZOOM,
    ZOOM_STEPS,
};
use crate::flex_table::{Cell, ColumnKind, FlexColumn, FlexTable};
use crate::list_state::SpecError;
use crate::table_tab::ColumnOrder;
use std::collections::{BTreeMap, HashMap};

const MAX_PARAM_SPECS: usize = 400;
const MAX_PARAM_SPEC_TEXT: usize = 200;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinColumn {
    pub id: String,
    pub field: String,
    pub label: String,
    pub short_label: String,
    pub kind: ColumnType,
    pub sort: Option<String>,
    pub sort_id: Option<String>,
    pub align_right: bool,
    /// What the column means, shown beside its heading (`FlexColumn::hint`).
    pub hint: String,
}
impl BuiltinColumn {
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.into(),
            field: String::new(),
            label: label.into(),
            short_label: label.into(),
            kind: ColumnType::String,
            sort: None,
            sort_id: None,
            align_right: false,
            hint: String::new(),
        }
    }
    pub fn grid_field(mut self, identity: impl Into<String>) -> Self {
        self.field = identity.into();
        self
    }
    pub fn label_text(&self) -> String {
        crate::field_labels::field_label(&self.field, &self.label)
    }
    pub fn sortable(mut self, key: &str) -> Self {
        self.sort = Some(key.into());
        self
    }
    pub fn right(mut self) -> Self {
        self.align_right = true;
        self
    }
    /// Explain the column in a short sentence beside its heading.
    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = hint.into();
        self
    }
    pub fn sortable_column(&self) -> bool {
        self.sort.is_some()
    }
}
pub struct BuiltinRow<'a, T> {
    pub key: String,
    pub record: &'a T,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ListColumns {
    pub id: String,
    builtins: Vec<BuiltinColumn>,
    /// Columns of the list's database table and its linked records, refreshed
    /// on every render for the current reader (`set_offers`).
    offers: Vec<FlexColumn>,
    /// The offered columns' cells for the rows of this render, by row key.
    cells: HashMap<String, BTreeMap<String, Cell>>,
    columns: Vec<String>,
    order: ColumnOrder,
    defaults: Vec<String>,
    unavailable: Vec<String>,
    pub zoom: u16,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ColumnsOutcome {
    Update,
    Sort(String),
    Noop,
}
impl ListColumns {
    pub fn mount(id: &str, builtins: Vec<BuiltinColumn>) -> Result<Self, SpecError> {
        Self::bounded(id, builtins, 64)
    }
    /// SQL result projections may be wider than an operational list. Keep the
    /// same arrangement and event contract, with a separate bounded vocabulary.
    pub fn projection(id: &str, builtins: Vec<BuiltinColumn>) -> Result<Self, SpecError> {
        Self::bounded(id, builtins, 2048)
    }
    fn bounded(
        id: &str,
        mut builtins: Vec<BuiltinColumn>,
        limit: usize,
    ) -> Result<Self, SpecError> {
        if id.is_empty() || builtins.is_empty() || builtins.len() > limit {
            return Err(SpecError(
                "a list needs an id and bounded, nonempty built-in columns",
            ));
        }
        for column in &mut builtins {
            if column.field.is_empty() {
                column.field = format!("{id}.{}", column.id);
            }
        }
        let mut ids = Vec::new();
        for col in &builtins {
            if col.id.is_empty()
                || !col
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                || ids.contains(&col.id)
            {
                return Err(SpecError(
                    "built-in column ids must be unique DOM-safe strings",
                ));
            }
            ids.push(col.id.clone());
        }
        Ok(Self {
            id: id.into(),
            defaults: builtins.iter().map(|column| column.id.clone()).collect(),
            unavailable: Vec::new(),
            offers: Vec::new(),
            cells: HashMap::new(),
            builtins,
            columns: vec![],
            order: ColumnOrder::default(),
            zoom: DEFAULT_ZOOM,
        })
    }
    /// Extend the picker from the detail schema, retaining the original defaults.
    /// Pass only fields the scope may read, including on an empty result page.
    pub fn with_record_fields(
        mut self,
        fields: impl IntoIterator<Item = crate::RecordField>,
    ) -> Self {
        for field in fields {
            let Some(column) = field.builtin() else {
                continue;
            };
            if let Some(existing) = self.builtins.iter_mut().find(|c| c.id == column.id) {
                existing.label.clone_from(&column.label);
                existing.short_label.clone_from(&column.short_label);
                existing.field.clone_from(&column.field);
            } else {
                self.builtins.push(column);
            }
        }
        self
    }
    /// Refresh scoped availability even on an empty page. Restrictions prune
    /// selected columns and offers; lifting one restores its picker entry.
    pub fn set_available(
        &mut self,
        fields: &[crate::RecordField],
        visible: impl Fn(&crate::RecordField) -> bool,
    ) {
        self.unavailable = fields
            .iter()
            .filter(|field| !visible(field))
            .filter_map(|field| field.column.map(str::to_owned))
            .collect();
        self.columns.retain(|id| !self.unavailable.contains(id));
    }
    /// Update the default visible columns to a valid subset of built-in column
    /// IDs without replacing reader customizations. Omitted built-ins stay in
    /// the table tab, and an empty valid subset keeps the current
    /// defaults.
    pub fn set_defaults(&mut self, ids: &[&str]) {
        let mut defaults = Vec::with_capacity(ids.len());
        for &id in ids {
            if self.builtins.iter().any(|column| column.id == id)
                && !defaults.iter().any(|seen: &String| seen == id)
            {
                defaults.push(id.to_owned());
            }
        }
        if !defaults.is_empty() {
            self.defaults = defaults;
        }
    }
    /// What the table tab offers beside the built-ins, for this reader and
    /// this render. `bilibi_table_columns::TableColumns::load` calls it; a
    /// column no longer offered leaves the table.
    pub fn set_offers(&mut self, offers: Vec<FlexColumn>) {
        self.offers = offers;
        self.cells.clear();
        let known = |id: &String| {
            self.builtins.iter().any(|column| &column.id == id)
                || self.offers.iter().any(|column| &column.spec == id)
        };
        self.columns.retain(known);
    }
    /// The shown offers' cells, by the key of the `FlexRow` they belong to.
    pub fn set_cells(&mut self, cells: HashMap<String, BTreeMap<String, Cell>>) {
        self.cells = cells;
    }
    /// Finish a table built over `flex_columns()`: its row height, what the
    /// table tab lists and offers, and the added columns' cells.
    pub fn apply_to(&self, table: &mut FlexTable<'_>) {
        table.zoom = self.zoom;
        table.suggestions = self.flex_suggestions();
        table.order = self.tab_order();
        for row in &mut table.rows {
            if let Some(cells) = self.cells.get(&row.key) {
                row.cells
                    .extend(cells.iter().map(|(id, cell)| (id.clone(), cell.clone())));
            }
        }
    }
    pub fn builtins(&self) -> &[BuiltinColumn] {
        &self.builtins
    }
    pub fn visible_ids(&self) -> Vec<&str> {
        let is_known = |id: &String| {
            !self.unavailable.contains(id)
                && (self.builtins.iter().any(|c| &c.id == id)
                    || self.offers.iter().any(|c| &c.spec == id))
        };
        let custom: Vec<&str> = self
            .columns
            .iter()
            .filter(|id| is_known(id))
            .map(String::as_str)
            .collect();
        if !custom.is_empty() {
            return custom;
        }
        self.defaults
            .iter()
            .filter(|id| !self.unavailable.contains(id))
            .map(String::as_str)
            .collect()
    }
    /// Read `cols` and `z` from URL params so column arrangement and row height
    /// survive reload and Back. Unknown specs are ignored when rendering or
    /// pruned once table offers load; malformed values fall back to defaults.
    pub fn from_params(&mut self, params: &HashMap<String, String>) {
        self.from_prefixed_params("", params);
    }
    /// Prefixed variant of [`Self::from_params`] for pages hosting multiple
    /// independent `ListColumns` tables in one URL.
    pub fn from_prefixed_params(&mut self, prefix: &str, params: &HashMap<String, String>) {
        let cols_key = format!("{prefix}cols");
        let zoom_key = format!("{prefix}z");
        self.columns = match params.get(&cols_key).map(String::as_str) {
            None | Some("") => Vec::new(),
            Some(text) => {
                let mut seen = Vec::new();
                for spec in text
                    .split(',')
                    .map(str::trim)
                    .filter(|spec| !spec.is_empty())
                {
                    let spec: String = spec.chars().take(MAX_PARAM_SPEC_TEXT).collect();
                    if !seen.contains(&spec) {
                        seen.push(spec);
                    }
                    if seen.len() == MAX_PARAM_SPECS {
                        break;
                    }
                }
                seen
            }
        };
        self.zoom = params
            .get(&zoom_key)
            .map_or(DEFAULT_ZOOM, |text| parse_zoom(text));
        self.order.clear();
    }
    /// Encode non-default `cols` and `z` as URL params to merge into
    /// `LiveBody.query`. Defaults are omitted to keep addresses short.
    pub fn to_params(&self) -> HashMap<String, String> {
        self.to_prefixed_params("")
    }
    /// Prefixed variant of [`Self::to_params`] for pages hosting multiple
    /// independent `ListColumns` tables in one URL.
    pub fn to_prefixed_params(&self, prefix: &str) -> HashMap<String, String> {
        let mut params = HashMap::new();
        let shown = self.visible_ids();
        let defaults: Vec<&str> = self
            .defaults
            .iter()
            .filter(|id| !self.unavailable.contains(id))
            .map(String::as_str)
            .collect();
        if !shown.is_empty() && shown != defaults {
            params.insert(format!("{prefix}cols"), shown.join(","));
        }
        if self.zoom != DEFAULT_ZOOM {
            params.insert(format!("{prefix}z"), self.zoom.to_string());
        }
        params
    }
    /// The visible built-ins: slot/value columns, removable, with no
    /// alternative lenses.
    pub fn column_views(&self) -> Vec<&BuiltinColumn> {
        self.visible_ids()
            .iter()
            .filter_map(|id| self.builtins.iter().find(|c| &c.id == id))
            .collect()
    }
    /// The visible columns as `FlexTable` takes them: a built-in is drawn by
    /// the list's own fragment of the same id (`FlexRow::slot`), an offered
    /// one by the cell loaded with it.
    pub fn flex_columns(&self) -> Vec<FlexColumn> {
        self.visible_ids()
            .iter()
            .filter_map(|id| {
                let builtin = self.builtins.iter().find(|column| &column.id == id);
                let mut column = builtin.map(flex_column).or_else(|| {
                    let offer = self.offers.iter().find(|column| &column.spec == id);
                    offer.cloned().map(FlexColumn::unsortable)
                })?;
                column.added = !self.defaults.iter().any(|default| default == id);
                Some(column)
            })
            .collect()
    }
    /// The table tab's columns in order, hidden ones included.
    fn tab_order(&self) -> Vec<String> {
        let offered = self.offers.iter().filter(|column| !column.linked());
        let own: Vec<String> = self
            .builtins
            .iter()
            .map(|column| &column.id)
            .chain(offered.map(|column| &column.spec))
            .cloned()
            .collect();
        let shown: Vec<String> = self.visible_ids().into_iter().map(str::to_owned).collect();
        self.order.specs(&self.defaults, &own, &shown)
    }
    /// The columns not shown, as `FlexTable` takes them.
    pub fn flex_suggestions(&self) -> Vec<FlexColumn> {
        let shown = self.visible_ids();
        self.builtins
            .iter()
            .filter(|column| {
                !self.unavailable.contains(&column.id) && !shown.contains(&column.id.as_str())
            })
            .map(flex_column)
            .chain(
                self.offers
                    .iter()
                    .filter(|column| !shown.contains(&column.spec.as_str()))
                    .cloned(),
            )
            .collect()
    }
    pub fn mode(&self) -> RowMode {
        row_mode(self.zoom)
    }
    pub fn load<'a, T>(
        &mut self,
        records: &'a [T],
        key: impl Fn(&T) -> String,
    ) -> Vec<BuiltinRow<'a, T>> {
        records
            .iter()
            .map(|record| BuiltinRow {
                key: key(record),
                record,
            })
            .collect()
    }
    /// The grid event of a list that keeps its sort in a
    /// [`ListState`](crate::ListState): arranges the columns, or moves the
    /// sort when a heading was pressed. `None` when the event names a sort the
    /// list does not offer.
    pub fn handle_sort(
        &mut self,
        params: &HashMap<String, String>,
        list: &mut crate::ListState,
    ) -> Option<ColumnsOutcome> {
        match self.handle(params) {
            ColumnsOutcome::Sort(key) if !list.next_sort(&key) => None,
            outcome => Some(outcome),
        }
    }
    /// Invalid/unknown operations are a no-op; never hide the last column.
    pub fn handle(&mut self, params: &HashMap<String, String>) -> ColumnsOutcome {
        let get = |key| params.get(key).map(String::as_str).unwrap_or("");
        let spec = get("spec");
        let mut visible: Vec<String> = self.visible_ids().into_iter().map(str::to_owned).collect();
        match get("op") {
            "sort" => {
                return self
                    .builtins
                    .iter()
                    .find(|c| c.id == get("sort") && !self.unavailable.contains(&c.id))
                    .and_then(|c| c.sort.clone())
                    .map_or(ColumnsOutcome::Noop, ColumnsOutcome::Sort)
            }
            op @ ("add" | "remove" | "move") => {
                let known = self
                    .builtins
                    .iter()
                    .any(|c| c.id == spec && !self.unavailable.contains(&c.id))
                    || self.offers.iter().any(|c| c.spec == spec);
                let order = self.tab_order();
                if !known
                    || !self
                        .order
                        .apply(order, &mut visible, op, spec, get("before"))
                {
                    return ColumnsOutcome::Noop;
                }
            }
            "zoom" if matches!(get("dir"), "in" | "out") => {
                self.zoom = step_zoom(self.zoom, get("dir") == "in");
                return ColumnsOutcome::Update;
            }
            "zoom_preset" if RowMode::parse(get("preset")).is_some() => {
                self.zoom = RowMode::parse(get("preset")).map_or(DEFAULT_ZOOM, RowMode::zoom);
                return ColumnsOutcome::Update;
            }
            "reset" => {
                self.columns.clear();
                self.order.clear();
                self.zoom = DEFAULT_ZOOM;
                return ColumnsOutcome::Update;
            }
            _ => return ColumnsOutcome::Noop,
        }
        self.columns = visible;
        ColumnsOutcome::Update
    }
}

/// A built-in column as `FlexTable` takes it: a slot the list draws itself.
pub fn flex_column(builtin: &BuiltinColumn) -> FlexColumn {
    let mut column = FlexColumn::new(&builtin.id, &builtin.id, &builtin.label)
        .short(&builtin.short_label)
        .typed(builtin.kind)
        .kind(ColumnKind::Slot);
    let word = crate::field_labels::field_label(&builtin.field, "");
    if !word.is_empty() {
        column.label.clone_from(&word);
        column.short_label = word;
    }
    column.sortable = builtin.sortable_column();
    column.sort_key = builtin.sort.clone();
    column.align_right = builtin.align_right;
    column.sort_id = builtin.sort_id.clone();
    column.hint.clone_from(&builtin.hint);
    column
}
