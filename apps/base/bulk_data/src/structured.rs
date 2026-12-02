//! Structured import payloads (ADR 39): Tabular JSON (`columns` + `rows`) and
//! newline-delimited JSON (`jsonl`). Both normalize to canonical UTF-8 JSONL
//! bytes when stored in Artifacts so the background import worker streams
//! nested objects, arrays, typed scalars and explicit nulls without a column
//! mapping step.
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Stored format of an import run's source file.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Csv,
    Jsonl,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Jsonl => "jsonl",
        }
    }
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "csv" => Some(Self::Csv),
            "jsonl" => Some(Self::Jsonl),
            _ => None,
        }
    }
    pub(crate) fn media_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv",
            Self::Jsonl => "application/x-ndjson",
        }
    }
}

/// Validated structured rows ready to store as canonical JSONL bytes.
#[derive(Clone, Debug)]
pub(crate) struct Parsed {
    pub header: Vec<String>,
    pub rows: Vec<Map<String, Value>>,
    pub bytes: Vec<u8>,
}

/// Converts Tabular JSON (`columns` + `rows`) into canonical JSONL bytes.
/// Each cell is placed under its column name; an `undefined` cell is not
/// representable in JSON, and a JSON `null` is kept only when explicitly
/// passed so optional fields stay omitted when a row wants defaults (Wait:
/// callers omit optional columns or pass `null` only for nullable fields;
/// non-nullable `null` is dropped when `omit_nulls` is true? No: keep exact
/// values, except when a column is absent from `columns`, OR let callers pass
/// explicit `null` for nullable fields and skip `null` only for non-nullable
/// optional fields — handled during row planning against the schema!).
pub(crate) fn from_tabular(
    columns: &[String],
    rows: &[Vec<Value>],
    max_rows: usize,
) -> Result<Parsed, String> {
    if columns.is_empty() {
        return Err("Give at least one column name.".into());
    }
    if columns.len() > 200 {
        return Err("At most 200 columns are allowed.".into());
    }
    let mut seen = BTreeSet::new();
    for column in columns {
        let trimmed = column.trim();
        if trimmed.is_empty() || trimmed.len() > 200 {
            return Err("Every column name must be 1 to 200 characters.".into());
        }
        if !seen.insert(trimmed.to_owned()) {
            return Err(format!("Column '{trimmed}' appears more than once."));
        }
    }
    if rows.is_empty() {
        return Err("Give at least one row to import.".into());
    }
    if rows.len() > max_rows {
        return Err(format!(
            "The payload has more than {max_rows} rows, the most one import accepts."
        ));
    }
    let mut objects = Vec::with_capacity(rows.len());
    let mut bytes = Vec::new();
    for (index, cells) in rows.iter().enumerate() {
        if cells.len() != columns.len() {
            return Err(format!(
                "Row {} has {} values, expected {} (matching columns).",
                index + 1,
                cells.len(),
                columns.len()
            ));
        }
        let mut object = Map::with_capacity(columns.len());
        for (column, value) in columns.iter().zip(cells.iter()) {
            object.insert(column.trim().to_owned(), value.clone());
        }
        serde_json::to_writer(&mut bytes, &object)
            .map_err(|_| "Could not encode row as JSON.".to_owned())?;
        bytes.push(b'\n');
        objects.push(object);
    }
    Ok(Parsed {
        header: columns.iter().map(|c| c.trim().to_owned()).collect(),
        rows: objects,
        bytes,
    })
}

/// Parses UTF-8 newline-delimited JSON objects into canonical JSONL bytes.
pub(crate) fn parse_jsonl(bytes: &[u8], max_rows: usize) -> Result<Parsed, String> {
    parse_jsonl_prefix(bytes, max_rows, false)
}

pub(crate) fn sample_jsonl(bytes: &[u8], limit: usize) -> Result<Parsed, String> {
    parse_jsonl_prefix(bytes, limit, true)
}

fn parse_jsonl_prefix(bytes: &[u8], max_rows: usize, sample: bool) -> Result<Parsed, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "The file is not UTF-8 text.".to_owned())?
        .strip_prefix('\u{feff}')
        .unwrap_or_else(|| std::str::from_utf8(bytes).unwrap_or_default());
    let mut rows = Vec::new();
    let mut header = Vec::new();
    let mut seen = BTreeSet::new();
    let mut canonical = Vec::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if rows.len() >= max_rows {
            return Err(format!(
                "The file has more than {max_rows} rows, the most one import accepts."
            ));
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|_| format!("Line {} is not valid JSON.", index + 1))?;
        let Some(object) = value.as_object() else {
            return Err(format!("Line {} must be a JSON object.", index + 1));
        };
        for key in object.keys() {
            if seen.insert(key.clone()) && header.len() < 200 {
                header.push(key.clone());
            }
        }
        if !sample {
            serde_json::to_writer(&mut canonical, object)
                .map_err(|_| "Could not encode row as JSON.".to_owned())?;
            canonical.push(b'\n');
        }
        rows.push(object.clone());
        if sample && rows.len() >= max_rows {
            break;
        }
    }
    if rows.is_empty() {
        return Err("The file has no JSON rows.".into());
    }
    Ok(Parsed {
        header,
        rows,
        bytes: canonical,
    })
}

/// Writes failed JSONL rows with an `_error` field attached to each row object.
pub(crate) fn write_failed_jsonl<'a>(
    rows: impl Iterator<Item = (&'a Map<String, Value>, String)>,
) -> Vec<u8> {
    let mut out = Vec::new();
    for (row, error) in rows {
        let mut copy = row.clone();
        copy.insert("_error".into(), Value::String(error));
        if serde_json::to_writer(&mut out, &copy).is_ok() {
            out.push(b'\n');
        }
    }
    out
}

/// Drops explicit `null` entries on top-level properties whose schema is not
/// `nullable: true`, so tabular rows can pass `null` for omitted optional
/// columns without tripping strict schema validation.
pub(crate) fn clean_tabular_nulls(object: &mut Map<String, Value>, input_schema: &Value) {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    object.retain(|key, value| {
        if !value.is_null() {
            return true;
        }
        properties
            .get(key)
            .and_then(|schema| schema.get("nullable"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
}
