//! Shared spreadsheet-style worksheet for document lines (quotations,
//! orders, invoices, bills, journals, claims). The Askama template is
//! `templates/worksheet.html` and the browser half is
//! `assets/worksheet.js`.
//!
//! Number cells follow `bilibi_locale::money`: comma thousands groups and a
//! period decimal point, never the browser locale. A comma is grouping only
//! in groups of three (`1,234.50`); `12,50` is left as typed. Formatting an
//! editable cell never changes its number: `0.0125` stays `0.0125`.
//! `examples/worksheet-locale-walkthrough.py` loads that script in Chromium
//! with a comma-decimal locale and checks a price is unchanged after another
//! cell is edited and saved.
//!
//! Per-row metadata (`WorksheetRow::meta`) renders onto each data `<tr data-grid-row>`
//! as `data-row-meta` JSON and round-trips in the saved `rows` payload under the
//! reserved `"_meta"` object key (omitted when empty). Metadata stays with the
//! row through cell edits, row duplication, and undo/redo; newly created rows
//! (from the ghost row or paste overflow) have none. Servers must
//! validate every metadata value like any other untrusted browser input.
use askama::Template;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Input behaviour of one column in a [`Worksheet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorksheetCellKind {
    Text,
    Number,
    Computed,
}

impl WorksheetCellKind {
    pub fn is_computed(self) -> bool {
        matches!(self, Self::Computed)
    }

    pub fn is_number(self) -> bool {
        matches!(self, Self::Number)
    }
}

/// Column definition for a [`Worksheet`].
#[derive(Clone, Debug, Serialize)]
pub struct WorksheetColumn {
    pub key: String,
    pub label: String,
    pub kind: WorksheetCellKind,
    pub align_right: bool,
    pub width_class: String,
    pub placeholder: String,
    pub default_value: String,
    /// Optional safe arithmetic formula using column keys (e.g.
    /// `"quantity * unit_price * tax_rate / 100"`). Evaluated in the browser
    /// on every keystroke for `Computed` columns, in column order, and rounded
    /// half away from zero to `decimals` before a later formula uses it. A
    /// read-only worksheet calculates only a cell with no stored value.
    pub formula: String,
    /// Decimal places of a computed cell (default: the worksheet currency's;
    /// declare them for a figure that is not money), or of an in-cell sum such
    /// as `=12.5/1000` in a `Number` cell. A `Number` cell with none declared
    /// (the default) never rounds and shows and saves a value as entered,
    /// zeros included, adding only thousands commas for display; an in-cell
    /// sum's result has no zeros to keep. Give a money column the currency's
    /// places and a unit price 4: it then pads to the declared places, no
    /// further than the currency's, and drops zeros past them. Every other
    /// typed digit stays; the server refuses what it cannot hold.
    pub decimals: Option<u8>,
    /// When true, renders an auto-growing `<textarea>` instead of `<input>`
    /// so long descriptions wrap cleanly and support `Shift+Enter` / `Alt+Enter`
    /// line breaks.
    pub multiline: bool,
}

impl WorksheetColumn {
    pub fn text(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind: WorksheetCellKind::Text,
            align_right: false,
            width_class: String::new(),
            placeholder: String::new(),
            default_value: String::new(),
            formula: String::new(),
            decimals: None,
            multiline: false,
        }
    }

    pub fn number(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind: WorksheetCellKind::Number,
            align_right: true,
            width_class: "w-28".into(),
            placeholder: "0".into(),
            default_value: "0".into(),
            formula: String::new(),
            decimals: None,
            multiline: false,
        }
    }

    pub fn computed(
        key: impl Into<String>,
        label: impl Into<String>,
        formula: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind: WorksheetCellKind::Computed,
            align_right: true,
            width_class: "w-28".into(),
            placeholder: String::new(),
            default_value: String::new(),
            formula: formula.into(),
            decimals: None,
            multiline: false,
        }
    }

    pub fn width(mut self, class: impl Into<String>) -> Self {
        self.width_class = class.into();
        self
    }

    pub fn placeholder(mut self, text: impl Into<String>) -> Self {
        self.placeholder = text.into();
        self
    }

    pub fn default_value(mut self, value: impl Into<String>) -> Self {
        self.default_value = value.into();
        self
    }

    pub fn decimals(mut self, decimals: u8) -> Self {
        self.decimals = Some(decimals);
        self
    }

    pub fn multiline(mut self) -> Self {
        self.multiline = true;
        self
    }
}

/// One row of values in a [`Worksheet`].
///
/// Optional `meta` entries carry opaque per-row string fields (such as a
/// catalog `product_id`) through edits, row duplication, and undo/redo without
/// rendering a visible column. Rows with non-empty metadata serialize those
/// entries under `"_meta"` on the saved row JSON object; newly created or
/// pasted rows have no `"_meta"`. Callers must validate metadata values on the
/// server like any other untrusted browser input.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WorksheetRow {
    pub cells: HashMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
}

impl WorksheetRow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cell(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.cells.insert(key.into(), value.into());
        self
    }

    pub fn meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.meta.insert(key.into(), value.into());
        self
    }

    pub fn value(&self, key: &str) -> &str {
        self.cells.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn meta_json(&self) -> String {
        if self.meta.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&self.meta).unwrap_or_default()
        }
    }
}

/// One total row rendered right-aligned underneath the worksheet (e.g.
/// Subtotal, Tax, Total).
#[derive(Clone, Debug, Serialize)]
pub struct WorksheetSummaryRow {
    pub id: String,
    pub label: String,
    /// The stored total, or empty for none. A read-only worksheet shows this
    /// figure and never works it out again, and calculates an empty one from
    /// `row_formula`; an editable one recalculates it while typing.
    pub value: String,
    /// Formula summed across all non-empty rows, e.g. `"quantity * unit_price"`.
    /// Each row is rounded to `decimals` before it is added, so the total is
    /// the sum of the lines shown.
    pub row_formula: String,
    /// Places of a total that is not money, such as a quantity or a weight.
    /// `None` is money, at the worksheet currency's places.
    pub decimals: Option<u8>,
    pub emphasize: bool,
}

impl WorksheetSummaryRow {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
        row_formula: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value: value.into(),
            row_formula: row_formula.into(),
            decimals: None,
            emphasize: false,
        }
    }

    pub fn decimals(mut self, decimals: u8) -> Self {
        self.decimals = Some(decimals);
        self
    }

    pub fn emphasize(mut self) -> Self {
        self.emphasize = true;
        self
    }
}

/// Spreadsheet-style editable line worksheet with in-cell typing, keyboard
/// navigation, Excel TSV paste, inline math, an always-ready blank bottom row,
/// and live bottom-right totals.
#[derive(Template, Clone, Debug)]
#[template(path = "worksheet.html")]
pub struct Worksheet {
    pub id: String,
    pub event: String,
    /// Version of the stored rows, echoed on save even after a reconnect.
    pub revision: String,
    pub columns: Vec<WorksheetColumn>,
    pub rows: Vec<WorksheetRow>,
    pub summary: Vec<WorksheetSummaryRow>,
    pub currency: String,
    /// Decimal places of that currency, for computed cells and totals.
    pub places: u32,
    pub readonly: bool,
    pub min_rows: usize,
    pub max_rows: usize,
}

impl Worksheet {
    pub fn new(
        id: impl Into<String>,
        event: impl Into<String>,
        columns: Vec<WorksheetColumn>,
        rows: Vec<WorksheetRow>,
    ) -> Self {
        Self {
            id: id.into(),
            event: event.into(),
            revision: String::new(),
            columns,
            rows,
            summary: Vec::new(),
            currency: String::new(),
            places: 2,
            readonly: false,
            min_rows: 0,
            max_rows: 100,
        }
    }

    /// Check the submitted revision before writing. Return
    /// ("worksheet-save", {"id": sheet_id, "saved": bool}) in LiveBody.events
    /// for that request only. Only a committed write may report true.
    pub fn revision(mut self, revision: impl ToString) -> Self {
        self.revision = revision.to_string();
        self
    }

    pub fn summary(mut self, summary: Vec<WorksheetSummaryRow>) -> Self {
        self.summary = summary;
        self
    }

    /// The currency code and its decimal places (`Currency::minor_units`):
    /// yen has none and dinar three, so there is no default to rely on.
    pub fn currency(mut self, currency: impl Into<String>, places: u32) -> Self {
        self.currency = currency.into();
        self.places = places;
        self
    }

    pub fn readonly(mut self, readonly: bool) -> Self {
        self.readonly = readonly;
        self
    }

    pub fn min_rows(mut self, min_rows: usize) -> Self {
        self.min_rows = min_rows;
        self
    }

    pub fn columns_json(&self) -> String {
        serde_json::to_string(&self.columns).unwrap_or_else(|_| "[]".into())
    }

    pub fn summary_json(&self) -> String {
        serde_json::to_string(&self.summary).unwrap_or_else(|_| "[]".into())
    }
}
