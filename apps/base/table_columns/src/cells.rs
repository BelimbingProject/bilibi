//! Values and names as a list shows them.
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_ui::flex_table::{Cell, ColumnType, Instant};
use jiff::{civil, Timestamp};
use serde_json::Value;
use std::collections::BTreeMap;

/// A calendar date cell from `YYYY-MM-DD`; other text stays as it is.
pub fn date_cell(raw: &str, display: &DisplayContext) -> Cell {
    match raw.parse::<civil::Date>() {
        Ok(date) => Cell::date(raw, &display.render_date(date)),
        Err(_) => Cell::text(raw),
    }
}

/// An instant cell from PostgreSQL's JSON text of a timestamp. A `timestamptz`
/// carries an offset; a `timestamp` has none and is UTC by contract.
pub fn instant_cell(raw: &str, display: &DisplayContext) -> Cell {
    let at = raw.parse::<Timestamp>().ok().or_else(|| {
        raw.parse::<civil::DateTime>()
            .ok()
            .and_then(|at| jiff::tz::TimeZone::UTC.to_timestamp(at).ok())
    });
    let Some(at) = at else {
        return Cell::text(raw);
    };
    let rendered = display.render(at, Format::DateTime, Precision::Minute);
    Cell::instant(Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    ))
}

pub(crate) fn cell(value: &Value, ty: ColumnType, display: &DisplayContext) -> Cell {
    match (value, ty) {
        (Value::Null, _) => Cell::text(""),
        (Value::Bool(true), _) => Cell::text("Yes"),
        (Value::Bool(false), _) => Cell::text("No"),
        (Value::String(raw), ColumnType::Date) => date_cell(raw, display),
        (Value::String(raw), ColumnType::Datetime) => instant_cell(raw, display),
        (Value::String(raw), ColumnType::Enum) => Cell::text(code_words(raw)),
        (Value::String(raw), _) => Cell::text(raw.clone()),
        (other, _) => Cell::text(other.to_string()),
    }
}

/// Add one stored row's cell. A list whose row sums up several stored rows
/// shows each different value once.
pub(crate) fn put(cells: &mut BTreeMap<String, Cell>, id: &str, cell: Cell) {
    match cells.get_mut(id) {
        None => {
            cells.insert(id.to_owned(), cell);
        }
        Some(held) if cell.text.is_empty() || held.text.split(", ").any(|t| t == cell.text) => {}
        Some(held) if held.text.is_empty() => *held = cell,
        Some(held) => *held = Cell::text(format!("{}, {}", held.text, cell.text)),
    }
}

/// The key a cell of a reference column holds.
pub(crate) fn key_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// A stored code as words: `in_progress` reads "In progress".
fn code_words(code: &str) -> String {
    let plain = code
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte));
    if plain {
        sentence(code)
    } else {
        code.to_owned()
    }
}

/// A column's own name as a heading: `created_at` reads "Created",
/// `approved_by_id` "Approved by" and `is_active` "Active".
pub(crate) fn heading(column: &str) -> String {
    let name = column.strip_prefix("is_").unwrap_or(column);
    let name = ["_at", "_id"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name);
    sentence(name)
}

/// The whole column name as words, when the shorter heading is taken.
pub(crate) fn long_heading(column: &str) -> String {
    sentence(column)
}

fn sentence(code: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in code.split(['_', '-']).filter(|word| !word.is_empty()) {
        words.push(match word {
            "id" | "ip" | "url" | "ai" | "api" | "iso" | "sms" | "pdf" | "sso" | "mfa" | "csv"
            | "http" | "json" | "utc" => word.to_uppercase(),
            "ms" => "(ms)".into(),
            _ => word.to_owned(),
        });
    }
    let mut text = words.join(" ");
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}
