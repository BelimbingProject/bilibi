//! Typed models behind the operational-list macros in `templates/lists.html`:
//! `filter_toolbar`, `pagination`, `table` with its sort heading and
//! `empty_state`.
//!
//! The macros own the DOM. State stays in [`crate::list_state::ListState`]:
//! the toolbar and the page-size form post `FILTERS_FORM[key]` fields with
//! the `filters` event, the pager raises `page` with `page`, and a sortable
//! heading raises `sort` with `sort`; the owning page applies them and returns
//! `to_params()` as its canonical query.
use crate::forms::{field_base_class, Choice, Combobox, Field, InputKind, MultiSelect};
use crate::list_state::{PageCounts, SortDir, FILTERS_FORM};
use crate::Html;
use askama::Template;

/// Pagination controls under a list: the summary; the rows-per-page select
/// while the results outnumber the smallest size, so a larger chosen size can
/// be changed back; and previous/numbers/next with more than one page. An
/// empty list shows none.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::pagination(p=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct Pagination<'a> {
    pub id: &'a str,
    pub counts: PageCounts,
    pub page_sizes: &'a [u64],
    pub filters_event: &'a str,
    pub page_event: &'a str,
    /// `data-target` of a mounted panel; empty for the page itself.
    pub target: &'a str,
}

impl<'a> Pagination<'a> {
    pub fn new(id: &'a str, counts: PageCounts, page_sizes: &'a [u64]) -> Self {
        Self {
            id,
            counts,
            page_sizes,
            filters_event: "filters",
            page_event: "page",
            target: "",
        }
    }

    /// The `perPage` select; its form is the pagination's own small form.
    pub fn size_field(&self) -> Field {
        Field::in_form(FILTERS_FORM, "perPage")
            .id(format!("{}-page-size", self.id))
            .kind(InputKind::Select)
            .label("Rows per page")
            .label_class("sr-only")
            .wrapper_class("mb-0")
            .value(self.counts.page_size.to_string())
            .options(
                self.page_sizes
                    .iter()
                    .map(|size| Choice::new(size.to_string(), size.to_string()))
                    .collect(),
            )
            .class("h-7 w-auto rounded-md border border-control-line bg-surface py-0 pl-2 pr-6 text-xs tabular-nums text-ink focus:border-brand-strong focus:outline-none focus:ring-1 focus:ring-brand-strong/30")
    }

    /// True while another size would change what the list shows: more than
    /// one page, or more results than the smallest size holds.
    pub fn shows_size(&self) -> bool {
        self.counts.total_pages > 1
            || self
                .page_sizes
                .iter()
                .min()
                .is_some_and(|smallest| self.counts.total_entries > *smallest)
    }

    pub fn steps(&self) -> Vec<Option<u64>> {
        self.counts.steps()
    }

    pub fn previous(&self) -> u64 {
        self.counts.page.saturating_sub(1)
    }

    pub fn next(&self) -> u64 {
        self.counts.page.saturating_add(1)
    }
}

#[derive(Clone, Debug)]
pub enum ControlKind {
    Search,
    Select,
    MultiSelect(Box<MultiSelect>),
    /// A choice found by typing, posting `filters[key]`.
    Combobox(Box<ToolbarCombobox>),
    Date,
    /// A typed value in the filter sheet (text or a number), unlike the
    /// toolbar's one search box.
    Text,
    /// A field, how it compares and the value, as one filter.
    Condition(Box<ToolbarCondition>),
}

/// The parts of a [`ToolbarControl::condition`] as `templates/lists.html` draws
/// them, each with its screen-reader name, and the button that removes it.
#[derive(Clone, Debug)]
pub struct ToolbarCondition {
    pub parts: Vec<(String, Field)>,
    pub remove_event: String,
    pub remove_value: String,
}

/// A toolbar combobox as `templates/lists.html` draws it: the server-searched
/// box and, beside it, the hidden `filters[key]` value a pick fills.
#[derive(Clone, Debug)]
pub struct ToolbarCombobox {
    pub search: Combobox,
    pub name: String,
    pub picked: Choice,
    pub unset: String,
    pub query: String,
}

/// One toolbar cell. Framing, the magnifier, debounce, length cap and the
/// label presentation are the toolbar's, never the caller's.
#[derive(Clone, Debug)]
pub struct ToolbarControl {
    pub kind: ControlKind,
    pub id: String,
    pub label: String,
    pub hint: String,
    pub field: Field,
    /// The Grid field identity behind `label`; empty keeps the owner's word.
    identity: String,
    /// Set by [`Self::inline_label`] on a date control.
    inline_label: bool,
}

impl ToolbarControl {
    /// A search box posting `filters[key]`.
    pub fn search(id: &str, key: &str, label: &str, value: &str, placeholder: &str) -> Self {
        let field = Field::in_form(FILTERS_FORM, key)
            .id(id)
            .kind(InputKind::Search)
            .wrapper_class("mb-0")
            .value(value)
            .placeholder(placeholder)
            .attr("data-debounce", "300")
            .autocomplete("off")
            .class(field_base_class(false, "pl-8 pr-3"));
        let mut field = field;
        field.attrs.maxlength = Some("255".into());
        Self::new(ControlKind::Search, id, label, field)
    }

    /// A select posting `filters[key]`; `options` are label/value pairs.
    pub fn select(id: &str, key: &str, label: &str, value: &str, options: Vec<Choice>) -> Self {
        let field = Field::in_form(FILTERS_FORM, key)
            .id(id)
            .kind(InputKind::Select)
            .wrapper_class("mb-0")
            .value(value)
            .options(options);
        Self::new(ControlKind::Select, id, label, field)
    }

    /// A choice found by typing, posting `filters[key]`, for a scope or record
    /// with more choices than a list can hold. The typed text posts as
    /// `filters[{key}_search]`, debounced like search, and the owner passes
    /// the `options` it found for that `query`, so the list is never every
    /// record. The box holds only the typed text: `picked`, the choice the
    /// page stands at, reads in the empty box, and its label is
    /// screen-reader only, as every toolbar label is. Away from `unset` it
    /// shows as a chip, whose × returns it to `unset`.
    pub fn combobox(
        id: &str,
        key: &str,
        label: &str,
        picked: &Choice,
        unset: &str,
        query: &str,
        options: Vec<Choice>,
    ) -> Self {
        let mut search = Combobox::new(id, format!("{FILTERS_FORM}[{key}_search]"))
            .value(&picked.value)
            .options(options)
            .placeholder(&picked.label)
            .wrapper_class("mb-0");
        search.attrs.maxlength = Some("255".into());
        Self {
            kind: ControlKind::Combobox(Box::new(ToolbarCombobox {
                search,
                name: format!("{FILTERS_FORM}[{key}]"),
                picked: picked.clone(),
                unset: unset.into(),
                query: query.into(),
            })),
            id: id.into(),
            label: label.into(),
            hint: String::new(),
            field: Field::default(),
            identity: String::new(),
            inline_label: false,
        }
    }

    pub fn date(id: &str, key: &str, label: &str, value: &str) -> Self {
        let field = Field::in_form(FILTERS_FORM, key)
            .id(id)
            .kind(InputKind::Date)
            .wrapper_class("mb-0")
            .value(value);
        Self::new(ControlKind::Date, id, label, field)
    }

    /// A text field in the filter sheet posting `filters[key]`, debounced like
    /// search, for a value the list matches or compares (a custom field's
    /// text, a number bound). Its chip shows the value while it is set.
    pub fn text(id: &str, key: &str, label: &str, value: &str) -> Self {
        let mut field = Field::in_form(FILTERS_FORM, key)
            .id(id)
            .kind(InputKind::Text)
            .wrapper_class("mb-0")
            .value(value)
            .attr("data-debounce", "300")
            .autocomplete("off")
            // A toolbar label is screen-reader only: the empty box says what
            // it filters.
            .placeholder(label);
        field.attrs.maxlength = Some("256".into());
        Self::new(ControlKind::Text, id, label, field)
    }

    /// A text control for a number: keeps its label visible inline inside the
    /// box so adjacent numeric filters stay distinct after entry, and gives a
    /// phone the decimal keypad.
    pub fn numeric(mut self) -> Self {
        self.field = self.field.attr("inputmode", "decimal");
        self.field.attrs.placeholder = None;
        self
    }

    /// A date control that keeps its label visible inline inside the box, as
    /// a numeric control does, so a filled date still says which date it is.
    /// The box keeps the toolbar's 28 px height and the label stays its one
    /// accessible name. Other kinds keep their own label presentation.
    pub fn inline_label(mut self) -> Self {
        self.inline_label = self.is_date();
        self
    }

    /// A multi-select; its label is rendered by the control, screen-reader only.
    pub fn multi_select(control: MultiSelect) -> Self {
        let mut control = control;
        control.label_class = "sr-only".into();
        control.wrapper_class = "mb-0".into();
        let (id, label) = (control.id.clone(), control.label.clone());
        Self {
            kind: ControlKind::MultiSelect(Box::new(control)),
            id,
            label,
            hint: String::new(),
            field: Field::default(),
            identity: String::new(),
            inline_label: false,
        }
    }

    /// The `table.field` Grid identity this filter narrows, so its label and
    /// chip show the tenant's word for that field. The filter key and DOM ID
    /// are not field identities.
    pub fn grid_field(mut self, identity: impl Into<String>) -> Self {
        self.identity = identity.into();
        self
    }

    /// One field condition, drawn and removed as one filter: `field` chooses
    /// what is narrowed (its first choice removes the condition, so the phone
    /// chip's × works), `operator` and `value` follow once a field is chosen.
    /// Each posts the name its [`Field`] carries (`Field::in_form(FILTERS_FORM,
    /// ..)`), and `label` is read to screen readers only. The × raises
    /// `remove_event` with `index` as its value.
    pub fn condition(
        id: &str,
        field: Field,
        operator: Option<Field>,
        value: Option<Field>,
        remove_event: &str,
        index: usize,
    ) -> Self {
        let parts = [Some(field), operator, value]
            .into_iter()
            .flatten()
            .map(|mut part| {
                let label = std::mem::take(&mut part.label);
                (label, part.wrapper_class("mb-0"))
            })
            .collect();
        let condition = ToolbarCondition {
            parts,
            remove_event: remove_event.into(),
            remove_value: index.to_string(),
        };
        Self::new(
            ControlKind::Condition(Box::new(condition)),
            id,
            "Field filter",
            Field::default(),
        )
    }

    pub fn condition_parts(&self) -> Option<&ToolbarCondition> {
        match &self.kind {
            ControlKind::Condition(condition) => Some(condition),
            _ => None,
        }
    }

    pub fn label_text(&self) -> String {
        crate::field_labels::field_label(&self.identity, &self.label)
    }

    /// Helper text below the control.
    pub fn hint(mut self, hint: &str) -> Self {
        match &mut self.kind {
            ControlKind::Search => self.hint = hint.into(),
            ControlKind::MultiSelect(control) => control.hint = hint.into(),
            ControlKind::Combobox(control) => control.search.hint = hint.into(),
            ControlKind::Condition(condition) => {
                if let Some((_, value)) = condition.parts.last_mut() {
                    value.hint = hint.into();
                }
            }
            ControlKind::Select | ControlKind::Date | ControlKind::Text => {
                self.field.hint = hint.into()
            }
        }
        self
    }

    fn new(kind: ControlKind, id: &str, label: &str, field: Field) -> Self {
        Self {
            kind,
            id: id.into(),
            label: label.into(),
            hint: String::new(),
            field,
            identity: String::new(),
            inline_label: false,
        }
    }

    pub fn multi(&self) -> Option<&MultiSelect> {
        match &self.kind {
            ControlKind::MultiSelect(control) => Some(control),
            _ => None,
        }
    }

    pub fn combo(&self) -> Option<&ToolbarCombobox> {
        match &self.kind {
            ControlKind::Combobox(control) => Some(control),
            _ => None,
        }
    }

    pub fn is_search(&self) -> bool {
        matches!(self.kind, ControlKind::Search)
    }

    pub fn is_date(&self) -> bool {
        matches!(self.kind, ControlKind::Date)
    }

    /// A date control that shows its label inline ([`Self::inline_label`]).
    pub fn is_labelled_date(&self) -> bool {
        self.inline_label
    }

    /// Whether this text filter takes a numeric value (set via [`Self::numeric`],
    /// `InputKind::Number`, or a numeric `inputmode`). Numeric toolbar controls
    /// keep their label visible inline so populated fields stay distinct.
    pub fn is_numeric(&self) -> bool {
        matches!(self.kind, ControlKind::Text)
            && (self.field.kind == InputKind::Number
                || self.field.attrs.extra.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("inputmode")
                        && (value.eq_ignore_ascii_case("decimal")
                            || value.eq_ignore_ascii_case("numeric"))
                }))
    }

    /// Attributes for a numeric toolbar input, dropping the default
    /// label-as-placeholder so the visible inline label is not repeated.
    pub fn numeric_attrs_html(&self) -> Html {
        let label = self.label_text();
        if self
            .field
            .attrs
            .placeholder
            .as_deref()
            .is_some_and(|p| p == self.label || p == label)
        {
            let mut attrs = self.field.attrs.clone();
            attrs.placeholder = None;
            attrs.html()
        } else {
            self.field.attrs.html()
        }
    }
}

/// A set filter as its chip shows it on a narrow screen ("Status: Posted").
#[derive(Clone, Debug)]
pub struct FilterChip {
    /// The control's id; the chip's × resets the control of that id.
    pub id: String,
    pub label: String,
    pub value: String,
}

impl ToolbarControl {
    /// What this filter is set to, or `None` while it shows everything: a
    /// select away from its first choice (the "All" a list offers first), a
    /// combobox away from its unset choice, a date with a day, a multi-select
    /// with a tick, a text with a value. A search is never a chip.
    pub fn chip(&self) -> Option<FilterChip> {
        if let ControlKind::Condition(condition) = &self.kind {
            let mut shown = condition.parts.iter().map(|(_, part)| {
                part.options
                    .iter()
                    .find(|choice| choice.value == part.value)
                    .map_or_else(|| part.value.clone(), |choice| choice.label.clone())
            });
            let label = shown.next()?;
            let value = shown.collect::<Vec<_>>().join(" ");
            return Some(FilterChip {
                id: self.id.clone(),
                label,
                value: value.trim().to_owned(),
            });
        }
        let value = match &self.kind {
            ControlKind::Search | ControlKind::Condition(_) => return None,
            ControlKind::Combobox(control) => {
                if control.picked.value == control.unset {
                    return None;
                }
                control.picked.label.clone()
            }
            ControlKind::Select => {
                let field = &self.field;
                let first = if field.prompt.is_empty() {
                    field.options.first().map(|choice| choice.value.as_str())
                } else {
                    Some("")
                };
                if field.value.is_empty() || first == Some(field.value.as_str()) {
                    return None;
                }
                field
                    .options
                    .iter()
                    .find(|choice| choice.value == field.value)
                    .map(|choice| choice.label.clone())
                    .unwrap_or_else(|| field.value.clone())
            }
            ControlKind::Date => {
                if self.field.value.is_empty() {
                    return None;
                }
                // The chip reads the day as the pages do ("6 Nov 2026").
                self.field
                    .value
                    .parse::<jiff::civil::Date>()
                    .map(|date| date.strftime("%-d %b %Y").to_string())
                    .unwrap_or_else(|_| self.field.value.clone())
            }
            ControlKind::Text => {
                if self.field.value.trim().is_empty() {
                    return None;
                }
                self.field.value.trim().to_owned()
            }
            ControlKind::MultiSelect(control) => {
                let labels: Vec<&str> = control
                    .options
                    .iter()
                    .filter(|choice| control.values.contains(&choice.value))
                    .map(|choice| choice.label.as_str())
                    .collect();
                if labels.is_empty() {
                    return None;
                }
                labels.join(", ")
            }
        };
        Some(FilterChip {
            id: self.id.clone(),
            label: self.label_text(),
            value,
        })
    }
}

/// The filter toolbar framed above a list. The form raises `event` on change
/// and on submit (Enter filters in place), carrying `filters[...]` values.
/// Search comes first, with filters to its right. Below `sm` the filters
/// fold behind a Filters button into a sheet, and each set one shows as a
/// chip under the search, or beside the Filters button when there is no
/// search box (DESIGN.md, Lists).
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::filter_toolbar(toolbar=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct FilterToolbar<'a> {
    pub id: &'a str,
    pub event: &'a str,
    /// Page context only (such as `mt-4` below tabs).
    pub class: &'a str,
    pub target: &'a str,
    pub controls: Vec<ToolbarControl>,
}

impl<'a> FilterToolbar<'a> {
    /// A toolbar needs at least one control; an empty one panics on purpose.
    pub fn new(id: &'a str, mut controls: Vec<ToolbarControl>) -> Self {
        assert!(!controls.is_empty(), "a filter toolbar needs a control");
        controls.sort_by_key(|control| !control.is_search());
        Self {
            id,
            event: "filters",
            class: "",
            target: "",
            controls,
        }
    }

    /// Whether the toolbar has a search box. Below `sm`, active filter chips
    /// wrap onto a full-width row beneath the search box, or sit beside the
    /// Filters button when no search box is present.
    pub fn has_search(&self) -> bool {
        self.controls.iter().any(ToolbarControl::is_search)
    }

    /// Whether any control other than search exists: only then is there a
    /// Filters button and a sheet.
    pub fn has_filters(&self) -> bool {
        self.controls.iter().any(|control| !control.is_search())
    }

    /// The filters that are set, in toolbar order, as chips.
    pub fn active_filters(&self) -> Vec<FilterChip> {
        self.controls
            .iter()
            .filter_map(ToolbarControl::chip)
            .collect()
    }

    /// The search and the filters that are set, as words: what a saved view of
    /// the list is named after ([`FlexTable::filtered`](crate::FlexTable::filtered)).
    pub fn words(&self) -> Vec<String> {
        self.controls
            .iter()
            .filter_map(|control| {
                let search = control.field.value.trim();
                if control.is_search() {
                    (!search.is_empty()).then(|| format!("“{search}”"))
                } else {
                    let chip = control.chip()?;
                    Some(match control.kind {
                        ControlKind::Text | ControlKind::Date | ControlKind::Condition(_) => {
                            format!("{} {}", chip.label, chip.value)
                        }
                        _ => chip.value,
                    })
                }
            })
            .collect()
    }
}

/// A table column; `sort` is the key the heading raises.
#[derive(Clone, Debug, Default)]
pub struct Column<'a> {
    pub label: &'a str,
    pub sort: &'a str,
    pub sort_id: &'a str,
    pub align_right: bool,
}

impl<'a> Column<'a> {
    pub fn new(label: &'a str) -> Self {
        Self {
            label,
            ..Self::default()
        }
    }

    pub fn sort(mut self, key: &'a str) -> Self {
        self.sort = key;
        self
    }

    pub fn sort_id(mut self, id: &'a str) -> Self {
        self.sort_id = id;
        self
    }

    pub fn right(mut self) -> Self {
        self.align_right = true;
        self
    }
}

/// One row: a stable `id` keeps a row's identity across patches.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub cells: Vec<Html>,
    pub actions: Html,
}

/// The empty row's content, shown when the caller decides the table is empty.
#[derive(Clone, Debug)]
pub enum TableEmpty {
    Content(Html),
    State(EmptyState),
}

/// The sort heading's view of the table, shared with the flex table.
#[derive(Clone, Copy, Debug, Default)]
pub struct SortView<'a> {
    pub table_id: &'a str,
    pub sort_by: Option<&'a str>,
    pub sort_dir: Option<SortDir>,
    pub event: &'a str,
    pub target: &'a str,
    /// The `op` a flex table's own event carries for sorting; empty for a
    /// list's `sort` event.
    pub op: &'a str,
}

impl SortView<'_> {
    fn active(&self, sort: &str) -> bool {
        self.sort_by == Some(sort)
    }

    /// `aria-sort` of a heading; `None` for a column that does not sort.
    pub fn aria_sort(&self, sort: &str) -> Option<&'static str> {
        if sort.is_empty() {
            return None;
        }
        Some(match (self.active(sort), self.sort_dir) {
            (true, Some(SortDir::Asc)) => "ascending",
            (true, Some(SortDir::Desc)) => "descending",
            _ => "none",
        })
    }

    pub fn icon(&self, sort: &str) -> &'static str {
        match (self.active(sort), self.sort_dir) {
            (true, Some(SortDir::Asc)) => "sort-asc",
            (true, Some(SortDir::Desc)) => "sort-desc",
            _ => "sort",
        }
    }

    pub fn icon_class(&self, sort: &str) -> &'static str {
        if self.active(sort) {
            "size-3.5 text-action"
        } else {
            "size-3.5 text-ink-faint"
        }
    }

    pub fn button_id(&self, column: &Column) -> String {
        if column.sort_id.is_empty() {
            format!("{}-sort-{}", self.table_id, column.sort)
        } else {
            column.sort_id.into()
        }
    }
}

/// A compact table with a flat outer frame. A row is not clickable: the cell
/// that opens a record holds a real link. `data-table-region` is the scroll box.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::table(t=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct Table<'a> {
    pub id: &'a str,
    pub caption: &'a str,
    pub columns: Vec<Column<'a>>,
    pub rows: Vec<Row>,
    pub sort: SortView<'a>,
    /// When false the table sits in an existing panel without its own frame.
    pub framed: bool,
    /// Renders the trailing actions column, whose cells come from `Row::actions`.
    pub actions: bool,
    pub empty: Option<TableEmpty>,
}

impl<'a> Table<'a> {
    pub fn new(id: &'a str, columns: Vec<Column<'a>>) -> Self {
        Self {
            id,
            caption: "",
            columns,
            rows: Vec::new(),
            sort: SortView {
                table_id: id,
                event: "sort",
                ..SortView::default()
            },
            framed: true,
            actions: false,
            empty: None,
        }
    }

    pub fn sorted(mut self, sort_by: Option<&'a str>, sort_dir: Option<SortDir>) -> Self {
        self.sort.sort_by = sort_by;
        self.sort.sort_dir = sort_dir;
        self
    }

    pub fn empty_colspan(&self) -> usize {
        self.columns.len() + usize::from(self.actions)
    }
}

/// The same compact table, with each row stacked into labelled cells below
/// 640 px instead of scrolling sideways.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::stacked_table(t=self.table) %}{% endcall %}"#,
    ext = "html"
)]
pub struct StackedTable<'a> {
    pub table: &'a Table<'a>,
}

impl<'a> StackedTable<'a> {
    pub fn new(table: &'a Table<'a>) -> Self {
        Self { table }
    }
}

#[derive(Clone, Debug)]
enum EmptyMode {
    Missing { title: String, reason: String },
    Forbidden(String),
}

/// What is missing and why, or that the viewer may not look; the permission
/// wording is owned here so every out-of-reach region says the same thing.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::empty_state(e=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct EmptyState {
    pub id: String,
    pub class: String,
    mode: EmptyMode,
    /// An optional recovery, such as clearing the search.
    pub action: Html,
}

impl EmptyState {
    /// Nothing exists yet, or a search matched nothing: the caller's two
    /// sentences. `reason` may be empty.
    pub fn missing(title: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::with(EmptyMode::Missing {
            title: title.into(),
            reason: reason.into(),
        })
    }

    /// The viewer lacks permission to `action` (such as "view companies").
    pub fn forbidden(action: impl Into<String>) -> Self {
        Self::with(EmptyMode::Forbidden(action.into()))
    }

    fn with(mode: EmptyMode) -> Self {
        Self {
            id: String::new(),
            class: String::new(),
            mode,
            action: Html::EMPTY,
        }
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn action(mut self, action: Html) -> Self {
        self.action = action;
        self
    }

    pub fn heading(&self) -> String {
        match &self.mode {
            EmptyMode::Missing { title, .. } => title.clone(),
            EmptyMode::Forbidden(action) => crate::feedback::forbidden_sentence(action),
        }
    }

    pub fn details(&self) -> Vec<&str> {
        match &self.mode {
            EmptyMode::Missing { reason, .. } if reason.is_empty() => vec![],
            EmptyMode::Missing { reason, .. } => vec![reason],
            EmptyMode::Forbidden(_) => vec![crate::feedback::ASK_ADMINISTRATOR],
        }
    }
}

/// A record opens directly alone and raises `workspace:select` when embedded.
/// The owning workspace validates the destination and decides follow/navigation.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "lists.html" as list %}{% call list::record_link(workspace=workspace, kind=kind, record_id=record_id, href=href, class=class) %}{{ body }}{% endcall %}"#,
    ext = "html"
)]
pub struct RecordLink<'a> {
    pub workspace: bool,
    pub kind: &'a str,
    pub record_id: &'a str,
    pub href: &'a str,
    pub class: &'a str,
    pub body: Html,
}
