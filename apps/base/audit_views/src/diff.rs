//! The field-level rows of one mutation's old and new values, shared by the
//! record history panel and the Data Mutations page so a diff reads the same
//! on both.
//!
//! A value that denotes an instant is recognised by its shape, never by its
//! field name: capture writes timestamps as ISO 8601 strings, a naive one is
//! UTC by platform convention, and such a value renders through the page's
//! clock like every other time on the page, with seconds so two changes inside
//! one minute read as two values. A calendar date renders as a date and a bare
//! time stays text: neither denotes an instant, so neither has a zone to shift.
//!
//! A field the reader may not see (`withheld` on the entry, set by the screen
//! from the record owner's field policy through
//! `bilibi_authz::fields::withheld_by_record_type`) is still a row, so the
//! reader knows the record changed, but it carries no values and renders the
//! shared restricted marker. That is different from a sensitive key, whose
//! value capture itself redacted: it renders in the muted treatment.
//!
//! A field its owner declares sensitive (`bilibi_audit::SensitiveFields`)
//! arrives already masked: each side that held a value reads `••••`, for every
//! reader. A bank account number, a national ID and a passport number are not
//! declared sensitive, so they arrive in full.
//!
//! Nested objects and lists of objects are flattened (`flat`:
//! `assignment.company_id` -> "Assignment › Company", the row "Revenue" of
//! `sections` -> "Sections › Revenue › Sign") so a diff never dumps raw JSON
//! blobs and a changed list shows only the rows that changed. A row reads
//! in words, as the record's own page does: the field's Grid label when a Grid
//! table holds the kind, otherwise the stored key in words; yes or no for a
//! flag; plain labels for access rules, reach and setting scopes; and the name
//! of any record a stored id (or id list) points at when it may be named to
//! this reader (`references`).
mod flat;
mod references;

pub use references::{user_ids, user_ids_in, References, Wanted};

use crate::{present, subjects};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, Precision};
use bilibi_records::Records;
use bilibi_ui::Html;
use flat::Flat;
use jiff::{civil, tz::TimeZone, Timestamp};
use serde_json::Value;
use std::collections::BTreeSet;

const SENSITIVE_FRAGMENTS: [&str; 5] = ["password", "secret", "token", "key", "hash"];
/// The most field names a collapsed row writes out before counting the rest.
const SUMMARY_NAMES: usize = 4;

/// One side of a field's change.
#[derive(Clone, Debug, PartialEq)]
pub enum DiffValue {
    Absent,
    Instant(Timestamp),
    Date(civil::Date),
    Text(String),
}

/// One changed field.
#[derive(Clone, Debug)]
pub struct DiffRow {
    /// The path of the field (`flat`): stored keys, and a segment for a
    /// list's row.
    pub field: String,
    pub old: DiffValue,
    pub new: DiffValue,
    /// Both sides as recorded, for [`References::apply`].
    stored: (Option<Value>, Option<Value>),
    pub sensitive: bool,
    /// Its owner declares it sensitive; `old` and `new` are already masked.
    pub masked: bool,
    pub withheld: bool,
}

/// The keys `rows` would render, in field-name order, before their values are
/// classified: a create lists every recorded attribute, a delete the reverse,
/// an update only the fields whose stored old and new values differ.
fn data_keys(entry: &MutationEntry, flat: &Flat) -> Vec<String> {
    match entry.event.as_str() {
        "created" => flat.new.keys().cloned().collect(),
        "deleted" => flat.old.keys().cloned().collect(),
        _ => {
            let secret = Value::String(bilibi_audit::REDACTED.into());
            // A save of nothing but a redacted value (a new password) reads
            // the same on both sides, and is still a change.
            let only_secret = !flat.new.is_empty()
                && [&flat.old, &flat.new]
                    .iter()
                    .all(|side| side.values().all(|value| *value == secret));
            flat.old
                .keys()
                .chain(flat.new.keys())
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|key| {
                    let (old, new) = (flat.old.get(key), flat.new.get(key));
                    if old == new {
                        // Two masks read the same over values that differ.
                        return only_secret || entry.masked.contains(&flat::stored(key));
                    }
                    // An empty list of companies means every company.
                    !(flat::is_blank(old) && flat::is_blank(new))
                        || flat::leaf(key) == "company_ids"
                })
                .collect()
        }
    }
}

/// The changed fields of a mutation, sorted by field name, withheld ones
/// among them.
pub fn rows(entry: &MutationEntry) -> Vec<DiffRow> {
    let mut flat = Flat::of(entry);
    let mut rows: Vec<DiffRow> = data_keys(entry, &flat)
        .into_iter()
        .map(|key| {
            let (old, new) = match entry.event.as_str() {
                "created" => (None, flat.new.remove(&key)),
                "deleted" => (flat.old.remove(&key), None),
                _ => (flat.old.remove(&key), flat.new.remove(&key)),
            };
            let stored = flat::stored(&key);
            let masked = entry.masked.contains(&stored);
            let secret = |side: &Option<Value>| {
                side.as_ref().and_then(Value::as_str) == Some(bilibi_audit::REDACTED)
            };
            let sensitive = !masked
                && ((sensitive_key(&stored) && !is_non_secret_key(entry, &key))
                    || (secret(&old) && secret(&new)));
            DiffRow {
                field: key,
                old: value(old.as_ref()),
                new: value(new.as_ref()),
                stored: (old, new),
                sensitive,
                masked,
                withheld: false,
            }
        })
        .collect();
    rows.extend(entry.withheld.iter().map(|field| DiffRow {
        field: field.clone(),
        old: DiffValue::Absent,
        new: DiffValue::Absent,
        stored: (None, None),
        sensitive: false,
        masked: false,
        withheld: true,
    }));
    rows.sort_by(|a, b| a.field.cmp(&b.field));
    rows
}

/// `base/settings`'s own `"key"` field names the setting, and the `key` of a
/// list's row tells the row apart; neither is a secret value.
fn is_non_secret_key(entry: &MutationEntry, field: &str) -> bool {
    (entry.auditable_type == "base/settings" && field == "key")
        || (flat::in_row(field) && flat::leaf(field) == "key")
}

/// The names of the fields `rows` would render, without their values: the
/// collapsed table row paints these without walking every value.
pub fn changed_fields(entry: &MutationEntry) -> Vec<String> {
    let mut fields: Vec<String> = data_keys(entry, &Flat::of(entry))
        .into_iter()
        .chain(entry.withheld.iter().cloned())
        .collect();
    fields.sort();
    fields
}

/// One line naming the changed fields of `entry` by their labels, without
/// their values. At most four names are written out; a longer change says how
/// many more there are.
pub fn summary_from_fields(records: &Records, entry: &MutationEntry, fields: &[String]) -> String {
    match fields {
        [] => "No field changes recorded.".into(),
        [field] => field_label(records, entry, field),
        _ => {
            let shown = fields[..fields.len().min(SUMMARY_NAMES)]
                .iter()
                .map(|field| field_label(records, entry, field))
                .collect::<Vec<_>>()
                .join(", ");
            let rest = fields.len().saturating_sub(SUMMARY_NAMES);
            if rest == 0 {
                format!("{} fields: {shown}", fields.len())
            } else {
                format!("{} fields: {shown}, +{rest}", fields.len())
            }
        }
    }
}

/// One recorded value in words, never as raw JSON. `named` gives the words
/// for a nested field that `text` cannot tell alone, such as an id.
fn text(stored: &Value, named: &dyn Fn(&str, &Value) -> Option<String>) -> Option<String> {
    match stored {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(if *flag { "Yes" } else { "No" }.into()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(|item| text(item, named)).collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        Value::Object(_) if flat::moment(stored).is_some() => {
            flat::moment(stored).map(|at| at.to_string())
        }
        Value::Object(map) => {
            let known = flat::row_name(stored).is_some();
            let parts: Vec<String> = map
                .iter()
                .filter(|(key, _)| !(known && *key == "id"))
                .filter_map(|(key, value)| {
                    let words = words(key.strip_suffix("_id").unwrap_or(key));
                    if sensitive_key(key) && key != "key" {
                        return (!flat::is_blank(Some(value)))
                            .then(|| format!("{words}: redacted"));
                    }
                    let said = named(key, value).or_else(|| text(value, named))?;
                    Some(format!("{words}: {said}"))
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
    }
}

/// Classifies one stored value for rendering.
pub fn value(stored: Option<&Value>) -> DiffValue {
    let Some(stored) = stored else {
        return DiffValue::Absent;
    };
    if let Value::String(text) = stored {
        if let Some(instant) = instant(text) {
            return DiffValue::Instant(instant);
        }
        if let Some(date) = date(text) {
            return DiffValue::Date(date);
        }
    }
    if let Some(instant) = flat::moment(stored) {
        return DiffValue::Instant(instant);
    }
    text(stored, &|_, _| None).map_or(DiffValue::Absent, DiffValue::Text)
}

/// What a reader calls `field` of `entry`: the label of the Grid field a table
/// holding the kind declares, a domain-specific plain label for settings and
/// authz rules, or the key in words, where an id reads as the record it points
/// at (`company_id` is "Company", `assignment.company_id` is "Assignment ›
/// Company") and a list's row by what the row is called.
pub fn field_label(records: &Records, entry: &MutationEntry, field: &str) -> String {
    let kind = entry.auditable_type.as_str();
    if let Some(grid_label) = bilibi_grid::installed().ok().and_then(|installed| {
        installed
            .tables()
            .filter(|table| table.record_kinds().any(|held| held == kind))
            .find_map(|table| {
                let found = table.field(field)?;
                Some(bilibi_ui::FieldLabels::resolve(
                    &format!("{}.{}", table.id(), found.id),
                    table.field_label(found),
                ))
            })
    }) {
        return grid_label;
    }
    match (kind, field) {
        ("base/settings", "key") => return "Setting".into(),
        ("base/settings", "is_encrypted") => return "Encrypted".into(),
        ("base/settings", "scope_id") => {
            return match subjects::entry_str(entry, "scope") {
                Some("user") => "User",
                Some("company") => "Company",
                Some("tenant") => "Tenant",
                Some("global") => "Scope",
                _ => "Scope target",
            }
            .into();
        }
        ("authz.system_principal" | "authz.principal_capability", "allowed") => {
            return "Access rule".into();
        }
        ("authz.system_principal", "company_ids") => return "Companies".into(),
        _ => {}
    }
    let rows = field.split('.').any(flat::is_row).then(|| Flat::of(entry));
    let mut path = String::new();
    let last = flat::leaf(field);
    field
        .split('.')
        .map(|segment| {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(segment);
            if flat::is_row(segment) {
                let row = rows.as_ref().and_then(|flat| flat.row_label(&path));
                return row.unwrap_or(segment).to_owned();
            }
            if segment == last {
                if let Some(label) = references::label(records, entry, segment) {
                    return label;
                }
            }
            words(segment)
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// A stored key or kind segment in words, sentence case: `grant_all` is
/// "Grant all", `scope_id` is "Scope ID", `field_restriction` is "Field
/// restriction", and a nested key `custom_fields.segment` is "Custom fields ›
/// Segment".
pub fn words(key: &str) -> String {
    key.split('.')
        .map(|part| {
            let spaced = part
                .split(['_', '-', ' '])
                .filter(|word| !word.is_empty())
                .map(|word| match word {
                    "id" => "ID",
                    "ui" => "UI",
                    "ai" => "AI",
                    "sso" => "SSO",
                    other => other,
                })
                .collect::<Vec<_>>()
                .join(" ");
            crate::mutations::capitalize(&spaced)
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// Whether a field's values are hidden from the reader by name: the same
/// substring rule both surfaces applied. Which fields capture
/// redacts is `bilibi_audit`'s decision, not this module's.
pub fn sensitive_key(key: &str) -> bool {
    let key = key.to_lowercase();
    SENSITIVE_FRAGMENTS
        .iter()
        .any(|fragment| key.contains(fragment))
}

/// A string with an offset is an instant outright; one without is the
/// platform's stored UTC. A date alone or a time alone is neither.
fn instant(text: &str) -> Option<Timestamp> {
    if date(text).is_some() {
        return None;
    }
    if let Ok(instant) = text.parse::<Timestamp>() {
        return Some(instant);
    }
    let naive: civil::DateTime = text.parse().ok()?;
    TimeZone::UTC.to_timestamp(naive).ok()
}

/// A calendar date as it is stored, `2026-02-01`. It has no zone to shift.
fn date(text: &str) -> Option<civil::Date> {
    (text.len() == 10).then(|| text.parse().ok()).flatten()
}

/// Renders one side of a change: an instant through the page's clock, so it
/// follows the shell's display mode, and anything else as its text.
pub fn render_value(
    display: &DisplayContext,
    id: &str,
    value: &DiffValue,
    class: &str,
) -> Result<Html> {
    Ok(match value {
        DiffValue::Instant(instant) => {
            present::time_at(display, id, *instant, Precision::Second, class)?
        }
        DiffValue::Date(date) => span(id, class, &display.render_date(*date))?,
        DiffValue::Text(text) => span(id, class, text)?,
        DiffValue::Absent => span(id, class, "—")?,
    })
}

#[derive(Template)]
#[template(
    source = r#"<span id="{{ id }}"{% if !class.is_empty() %} class="{{ class }}"{% endif %}>{{ text }}</span>"#,
    ext = "html"
)]
struct Span<'a> {
    id: &'a str,
    class: &'a str,
    text: &'a str,
}
fn span(id: &str, class: &str, text: &str) -> Result<Html> {
    Html::render(&Span { id, class, text }).map_err(|_| Error::Internal)
}
