//! A run's mapping: for each field the column (or fixed value) that fills it,
//! the column holding each row's source key for child imports, and what to do
//! with a row that matches an existing record. Checked against the record
//! type's offered fields and the file's header whenever it is saved or used.
use crate::record::{Field, Kind, Structure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Most field entries one mapping holds.
pub const MAX_FIELDS: usize = 100;
pub(crate) const MAX_FIXED_VALUE_CHARS: usize = 1000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub fields: Vec<FieldMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    #[serde(default)]
    pub duplicates: Policy,
}

/// One field: a `column` of the file or a fixed `value`. A reference field's
/// column is looked up, or with `parent_run` names a row of that earlier
/// import by its source key.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldMap {
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<i64>,
}

/// Skip and Update reject ambiguous matches. Create skips the lookup.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Leave the existing record alone.
    #[default]
    Skip,
    /// Change the existing record to the row's values.
    Update,
    /// Create a new record anyway.
    Create,
}
impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Update => "update",
            Self::Create => "create",
        }
    }
}

pub type FieldErrors = BTreeMap<String, Vec<String>>;

impl Mapping {
    pub(crate) fn redact_fixed_values(&mut self, restricted: impl Fn(&str, &str) -> bool) {
        for entry in &mut self.fields {
            if entry
                .value
                .as_deref()
                .is_some_and(|value| restricted(&entry.field, value))
            {
                entry.value = None;
            }
        }
    }

    /// The columns this mapping reads; it is offered for a file whose
    /// header has them all.
    pub fn columns(&self) -> Vec<String> {
        let mut columns: Vec<String> = self
            .fields
            .iter()
            .filter_map(|field| field.column.clone())
            .chain(self.source_key.clone())
            .collect();
        columns.sort();
        columns.dedup();
        columns
    }
    pub fn fits(&self, header: &[String]) -> bool {
        self.columns()
            .iter()
            .all(|column| header.iter().any(|name| name == column))
    }

    pub(crate) fn check_structured(
        &self,
        header: &[String],
        duplicates_supported: bool,
    ) -> std::result::Result<(), crate::WriteError> {
        if !self.fields.is_empty() {
            return Err(crate::refused(
                "mapping",
                "structured rows use field names directly",
            ));
        }
        if self
            .source_key
            .as_ref()
            .is_some_and(|key| !header.contains(key))
        {
            return Err(crate::refused(
                "source_key",
                "names a field the payload does not have",
            ));
        }
        if self.duplicates == Policy::Update && !duplicates_supported {
            return Err(crate::refused(
                "duplicates",
                "this record type cannot match existing records",
            ));
        }
        Ok(())
    }

    /// Refusals keyed by `fields.<field>`, `source_key` or `duplicates`.
    /// `offered` is what the person may fill; `header` is the file's, when
    /// the mapping is for a run. Parent runs are checked by the caller.
    pub fn check(
        &self,
        offered: &[Field],
        restricted: &[&Field],
        header: Option<&[String]>,
        matches: bool,
    ) -> Result<(), FieldErrors> {
        let mut errors = FieldErrors::new();
        let mut say = |key: String, message: &str| {
            errors.entry(key).or_default().push(message.to_owned());
        };
        if self.fields.len() > MAX_FIELDS {
            say("fields".into(), "has too many entries");
        }
        let known =
            |column: &str| header.is_none_or(|header| header.iter().any(|name| name == column));
        for (index, entry) in self.fields.iter().enumerate() {
            let key = format!("fields.{}", entry.field);
            if self.fields[..index]
                .iter()
                .any(|other| other.field == entry.field)
            {
                say(key, "is mapped twice");
                continue;
            }
            let Some(field) = offered.iter().find(|field| field.name == entry.field) else {
                let message = if restricted.iter().any(|field| field.name == entry.field) {
                    "is restricted for you, so you cannot import it"
                } else {
                    "is not a field of this record type"
                };
                say(key, message);
                continue;
            };
            match (&entry.column, &entry.value) {
                (Some(_), Some(_)) | (None, None) => {
                    say(key, "needs a column or a fixed value, not both");
                    continue;
                }
                (Some(column), None) if !known(column) => {
                    say(key.clone(), "names a column the file does not have")
                }
                (None, Some(value)) if value.chars().count() > MAX_FIXED_VALUE_CHARS => say(
                    key.clone(),
                    &format!("must be at most {MAX_FIXED_VALUE_CHARS} characters"),
                ),
                (None, Some(value)) if value.trim().is_empty() => {
                    say(key.clone(), "needs a fixed value")
                }
                (None, Some(value)) => {
                    if let Err(message) = convert(field, value) {
                        say(key.clone(), &message);
                    }
                }
                _ => {}
            }
            match (entry.parent_run, field.reference) {
                (Some(_), None) => say(key, "is not a reference, so it has no parent import"),
                (Some(_), Some(reference)) if reference.parent.is_none() => {
                    say(key, "cannot name a parent import")
                }
                (Some(_), Some(_)) if entry.column.is_none() => {
                    say(key, "needs the column holding the parent's source key")
                }
                (None, Some(reference)) if entry.column.is_some() && reference.lookup.is_none() => {
                    say(
                        key,
                        "needs a parent import to find the record by its source key",
                    )
                }
                _ => {}
            }
        }
        for field in offered
            .iter()
            .filter(|field| field.required && field.default.is_none())
        {
            if !self.fields.iter().any(|entry| entry.field == field.name) {
                say(
                    format!("fields.{}", field.name),
                    &format!(
                        "{} is required: map a column or give a fixed value",
                        field.label
                    ),
                );
            }
        }
        if let Some(column) = &self.source_key {
            if !known(column) {
                say("source_key".into(), "names a column the file does not have");
            }
        }
        if !matches && self.duplicates == Policy::Update {
            say(
                "duplicates".into(),
                "this record type cannot match existing records",
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Inspect property keys only. The actual value remains private.
pub(crate) fn fixed_contains_restricted<'a>(
    text: &str,
    blocked: impl IntoIterator<Item = &'a String>,
) -> bool {
    let blocked: std::collections::BTreeSet<&str> =
        blocked.into_iter().map(String::as_str).collect();
    !blocked.is_empty()
        && serde_json::from_str(text).map_or(true, |value| {
            contains_restricted(&value, &|name| blocked.contains(name))
        })
}

pub(crate) fn contains_restricted(value: &Value, blocked: &impl Fn(&str) -> bool) -> bool {
    match value {
        Value::Object(properties) => properties
            .iter()
            .any(|(name, value)| blocked(name) || contains_restricted(value, blocked)),
        Value::Array(items) => items.iter().any(|item| contains_restricted(item, blocked)),
        _ => false,
    }
}

/// A cell's text as a field's value: `None` when blank.
/// Built-in choices match without regard to case; numbers and yes/no are parsed.
/// Custom values stay strings for owner validation, with exact decimal checks
/// and yes/no normalization here.
pub fn convert(field: &Field, text: &str) -> Result<Option<Value>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(shape) = field.structure {
        let value: Value =
            serde_json::from_str(text).map_err(|_| "must be valid JSON".to_owned())?;
        match shape {
            Structure::Object if !value.is_object() => {
                return Err("must be a JSON object, such as {}".into())
            }
            Structure::Array if !value.is_array() => {
                return Err("must be a JSON array, such as []".into())
            }
            _ => {}
        }
        if !field.blocked_properties.is_empty()
            && contains_restricted(&value, &|name| field.blocked_properties.contains(name))
        {
            return Err("includes a field you cannot import".into());
        }
        return Ok(Some(value));
    }
    let value = match field.kind {
        Kind::Custom(bilibi_custom_fields::Kind::Boolean) => Value::String(
            match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "y" | "1" => "true",
                "false" | "no" | "n" | "0" => "false",
                _ => return Err("must be yes or no".into()),
            }
            .into(),
        ),
        Kind::Custom(bilibi_custom_fields::Kind::Number) => {
            if !bilibi_custom_fields::valid_number(text) {
                return Err("must be an exact decimal (up to 18 digits, 6 decimals)".into());
            }
            Value::String(text.to_owned())
        }
        // Several codes in one cell, separated by `;` (a pick-list code never
        // holds one): the owner checks each against the list.
        Kind::Custom(bilibi_custom_fields::Kind::Choices) => {
            bilibi_custom_fields::codes_value(text.split(';'))
        }
        Kind::Custom(_) => Value::String(text.to_owned()),
        Kind::Text | Kind::Date if !field.choices.is_empty() => field
            .choices
            .iter()
            .find(|choice| choice.eq_ignore_ascii_case(text))
            .map(|choice| Value::String(choice.clone()))
            .ok_or_else(|| format!("must be one of {}", field.choices.join(", ")))?,
        Kind::Text | Kind::Date => Value::String(text.to_owned()),
        Kind::Integer => text
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| "must be a whole number".to_owned())?,
        Kind::Number => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| "must be a number".to_owned())?,
        Kind::Boolean => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" | "y" | "1" => Value::Bool(true),
            "false" | "no" | "n" | "0" => Value::Bool(false),
            _ => return Err("must be yes or no".into()),
        },
    };
    Ok(Some(value))
}

pub(crate) fn match_labels(fields: &[crate::Field], keys: &[&str]) -> String {
    let labels: Vec<_> = keys
        .iter()
        .filter_map(|key| {
            fields
                .iter()
                .find(|field| field.name == *key)
                .map(|field| field.label.as_str())
        })
        .collect();
    if labels.is_empty() {
        "the matching fields".into()
    } else {
        labels.join(" or ")
    }
}
