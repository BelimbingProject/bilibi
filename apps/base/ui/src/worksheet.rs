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
//!
//! A worksheet saves in one of two ways. [`Worksheet::new`] saves by itself
//! in the background, through its event. [`Worksheet::in_form`] is part of a
//! form that is not saved yet: its rows wait in a hidden field of that form
//! and travel with the form's own submit (`README.md`, Worksheet in a form).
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

    /// The rows a save carries (the autosave `rows` value, or the field of a
    /// worksheet [in a form](Worksheet::in_form)), or `None` when the text is
    /// not that shape. Every value is still untrusted browser input.
    pub fn parse_rows(rows: &str) -> Option<Vec<Self>> {
        let parsed: Vec<BTreeMap<String, serde_json::Value>> = serde_json::from_str(rows).ok()?;
        parsed
            .into_iter()
            .map(|fields| {
                let mut row = Self::new();
                for (key, value) in fields {
                    if key == "_meta" {
                        row.meta = serde_json::from_value(value).ok()?;
                    } else {
                        row.cells.insert(key, value.as_str()?.to_owned());
                    }
                }
                Some(row)
            })
            .collect()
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
    /// Name of the form field that carries the rows, set by
    /// [`Worksheet::in_form`]; empty for a worksheet that saves by itself.
    pub form_field: String,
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
    /// Most rows the sheet holds, typed or pasted (default 100).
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
            form_field: String::new(),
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

    /// A worksheet inside a form that is saved by the form's own button, only
    /// for a form with no stored version: a record that is not saved yet. An
    /// edit form of a saved record uses [`Worksheet::new`] with its
    /// [`revision`](Worksheet::revision). It
    /// sends nothing and reports nothing as saved: the rows wait in a hidden
    /// field named `field`, in the shape of the autosave `rows` value, and
    /// reach the owner with the form's other values. Read the field with a text
    /// limit that fits `max_rows` full rows, far above
    /// [`FIELD_LIMIT`](crate::params::FIELD_LIMIT), parse it with
    /// [`WorksheetRow::parse_rows`], and render the rows again when the save is
    /// refused. A re-render does not clear or replace the rows on screen, so
    /// after a successful save leave the page or render the sheet under a new
    /// `id`.
    pub fn in_form(
        id: impl Into<String>,
        field: impl Into<String>,
        columns: Vec<WorksheetColumn>,
        rows: Vec<WorksheetRow>,
    ) -> Self {
        let mut sheet = Self::new(id, "", columns, rows);
        sheet.form_field = field.into();
        sheet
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

    pub fn max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows;
        self
    }

    /// The rows as a save carries them, for the form field before the
    /// browser takes it over.
    pub fn rows_json(&self) -> String {
        let rows: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                let mut fields: serde_json::Map<String, serde_json::Value> = self
                    .columns
                    .iter()
                    .filter(|col| !col.kind.is_computed())
                    .map(|col| (col.key.clone(), row.value(&col.key).into()))
                    .collect();
                if !row.meta.is_empty() {
                    fields.insert("_meta".into(), serde_json::json!(row.meta));
                }
                fields.into()
            })
            .collect();
        serde_json::Value::from(rows).to_string()
    }

    pub fn columns_json(&self) -> String {
        serde_json::to_string(&self.columns).unwrap_or_else(|_| "[]".into())
    }

    pub fn summary_json(&self) -> String {
        serde_json::to_string(&self.summary).unwrap_or_else(|_| "[]".into())
    }
}

/// The specimen's worksheet in a form: order lines beside an ordinary field,
/// saved together by the form's button.
pub(crate) fn specimen() -> askama::Result<crate::Html> {
    use crate::{Button, ButtonVariant, Field, Form, Html};
    let line = |item: &str, description: &str, quantity: &str, unit_price: &str| {
        WorksheetRow::new()
            .cell("item", item)
            .cell("description", description)
            .cell("quantity", quantity)
            .cell("unit_price", unit_price)
    };
    let sheet = Worksheet::in_form(
        "specimen-worksheet-lines",
        "lines",
        vec![
            WorksheetColumn::text("item", "Item").width("w-32"),
            WorksheetColumn::text("description", "Description").multiline(),
            WorksheetColumn::number("quantity", "Quantity").default_value("1"),
            WorksheetColumn::number("unit_price", "Unit price").decimals(2),
            WorksheetColumn::computed("amount", "Amount", "quantity * unit_price"),
        ],
        vec![
            line(
                "PAPER-A4",
                "Copier paper, A4, 80 gsm, box of 5 reams",
                "12",
                "18.90",
            ),
            line("TONER-BK", "Toner cartridge, black", "4", "239.00"),
            line("FOLDER-L", "Lever arch folder, 75 mm", "30", "6.50"),
            line("DELIVERY", "Delivery to the main office", "1", "25.00"),
        ],
    )
    .summary(vec![WorksheetSummaryRow::new(
        "total", "Total", "", "amount",
    )
    .emphasize()])
    .currency("MYR", 2)
    .max_rows(200);
    let mut body = Html::render(
        &Field::named("reference")
            .label("Reference")
            .value("Office supplies, November"),
    )?;
    body.push(&Html::render(&sheet)?);
    Html::render(&Form {
        id: "specimen-worksheet-form",
        event: "save_order",
        body,
        actions: Html::render(&Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            body: Html::text("Save"),
            ..Button::default()
        })?,
        ..Form::default()
    })
}
