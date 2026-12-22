//! The field-level rows of one mutation's old and new values, shared by the
//! record history panel and the Data Mutations page so a diff reads the same
//! on both.
//!
//! A value that denotes an instant is recognised by its shape, never by its
//! field name: capture writes timestamps as ISO 8601 strings, a naive one is
//! UTC by platform convention, and such a value renders through the page's
//! clock like every other time on the page, with seconds so two changes inside
//! one minute read as two values. A calendar date or a bare time stays text:
//! neither denotes an instant, so neither has a zone to shift.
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
//! Nested objects are flattened into dotted keys (`assignment.company_id` ->
//! "Assignment › Company") so a diff never dumps raw JSON blobs. A row reads
//! in words, as the record's own page does: the field's Grid label when a Grid
//! table holds the kind, otherwise the stored key in words; yes or no for a
//! flag; plain labels for access rules, reach and setting scopes; and the name
//! of any record a stored id (or id list) points at when `base/records` or the
//! principal directory names it for this reader.
use crate::{names::Names, present, subjects};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Precision};
use bilibi_records::{Records, Reference};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use bilibi_ui::Html;
use jiff::{civil, tz::TimeZone, Timestamp};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

const SENSITIVE_FRAGMENTS: [&str; 5] = ["password", "secret", "token", "key", "hash"];
/// The most field names a collapsed row writes out before counting the rest.
const SUMMARY_NAMES: usize = 4;

/// One side of a field's change.
#[derive(Clone, Debug, PartialEq)]
pub enum DiffValue {
    Absent,
    Instant(Timestamp),
    Text(String),
}

/// One changed field.
#[derive(Clone, Debug)]
pub struct DiffRow {
    pub field: String,
    pub old: DiffValue,
    pub new: DiffValue,
    pub sensitive: bool,
    /// Its owner declares it sensitive; `old` and `new` are already masked.
    pub masked: bool,
    pub withheld: bool,
}

fn flatten_object(value: &Value, prefix: &str, out: &mut BTreeMap<String, Value>) {
    let Some(map) = value.as_object() else {
        return;
    };
    for (key, val) in map {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match val {
            Value::Object(inner) => {
                if !inner.is_empty() {
                    flatten_object(val, &path, out);
                }
            }
            other => {
                out.insert(path, other.clone());
            }
        }
    }
}

fn flattened(value: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    flatten_object(value, "", &mut out);
    out
}

fn is_empty_value(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        _ => false,
    }
}

fn has_nested(map: &BTreeMap<String, Value>, prefix: &str) -> bool {
    let dot = format!("{prefix}.");
    map.keys().any(|key| key.starts_with(&dot))
}

/// The keys `rows` would render, in field-name order, before their values are
/// classified: a create lists every recorded attribute, a delete the reverse,
/// an update only the fields whose stored old and new values differ.
fn data_keys(entry: &MutationEntry) -> Vec<String> {
    match entry.event.as_str() {
        "created" => flattened(&entry.new_values).into_keys().collect(),
        "deleted" => flattened(&entry.old_values).into_keys().collect(),
        _ => {
            let old = flattened(&entry.old_values);
            let new = flattened(&entry.new_values);
            old.keys()
                .chain(new.keys())
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|key| {
                    let old_val = old.get(key);
                    let new_val = new.get(key);
                    if old_val == new_val {
                        // Two masks read the same over values that differ.
                        return entry.masked.contains(key);
                    }
                    // When one side had `field: null` and the other expanded
                    // `field.*`, drop the bare null placeholder.
                    if (is_empty_value(old_val) && new_val.is_none() && has_nested(&new, key))
                        || (is_empty_value(new_val) && old_val.is_none() && has_nested(&old, key))
                    {
                        return false;
                    }
                    // On nested subfields (e.g. a newly expanded legacy
                    // assignment object), empty string / null vs absent is not
                    // a real change.
                    if key.contains('.') && is_empty_value(old_val) && is_empty_value(new_val) {
                        return false;
                    }
                    true
                })
                .collect()
        }
    }
}

/// The changed fields of a mutation, sorted by field name, withheld ones
/// among them.
pub fn rows(entry: &MutationEntry) -> Vec<DiffRow> {
    let old_map = flattened(&entry.old_values);
    let new_map = flattened(&entry.new_values);
    let mut rows: Vec<DiffRow> = data_keys(entry)
        .into_iter()
        .map(|key| {
            let (old, new) = match entry.event.as_str() {
                "created" => (DiffValue::Absent, value(new_map.get(&key))),
                "deleted" => (value(old_map.get(&key)), DiffValue::Absent),
                _ => (value(old_map.get(&key)), value(new_map.get(&key))),
            };
            let masked = entry.masked.contains(&key);
            let sensitive = !masked && sensitive_key(&key) && !is_non_secret_key(entry, &key);
            DiffRow {
                field: key,
                old,
                new,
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
        sensitive: false,
        masked: false,
        withheld: true,
    }));
    rows.sort_by(|a, b| a.field.cmp(&b.field));
    rows
}

/// `base/settings`'s own `"key"` field names the setting, never a secret value.
fn is_non_secret_key(entry: &MutationEntry, field: &str) -> bool {
    entry.auditable_type == "base/settings" && field == "key"
}

/// The names of the fields `rows` would render, without their values: the
/// collapsed table row paints these without walking every value.
pub fn changed_fields(entry: &MutationEntry) -> Vec<String> {
    let mut fields: Vec<String> = data_keys(entry)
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

fn plain_scalar(stored: &Value) -> Option<String> {
    match stored {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(if *flag { "Yes" } else { "No" }.into()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(plain_scalar).collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .filter_map(|(k, v)| Some(format!("{}: {}", words(k), plain_scalar(v)?)))
                .collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
    }
}

/// Classifies one stored value for rendering without ever dumping raw JSON.
pub fn value(stored: Option<&Value>) -> DiffValue {
    match stored {
        None | Some(Value::Null) => DiffValue::Absent,
        Some(Value::String(text)) if text.is_empty() => DiffValue::Absent,
        Some(Value::String(text)) => instant(text)
            .map(DiffValue::Instant)
            .unwrap_or_else(|| DiffValue::Text(text.clone())),
        Some(Value::Bool(flag)) => DiffValue::Text(if *flag { "Yes" } else { "No" }.into()),
        Some(Value::Number(number)) => DiffValue::Text(number.to_string()),
        Some(other) => plain_scalar(other)
            .map(DiffValue::Text)
            .unwrap_or(DiffValue::Absent),
    }
}

/// What a reader calls `field` of `entry`: the label of the Grid field a table
/// holding the kind declares, a domain-specific plain label for settings and
/// authz rules, or the key in words where an id pointing at a registered kind
/// of record is named for it (`company_id` is "Company", `assignment.company_id`
/// is "Assignment › Company").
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
    let parts: Vec<&str> = field.split('.').collect();
    if let Some((last, prefix)) = parts.split_last() {
        let leaf = if let Some(stem) = last.strip_suffix("_id") {
            if records.kind(stem).is_some() || stem == "user" {
                Some(words(stem))
            } else {
                None
            }
        } else if let Some(stem) = last.strip_suffix("_ids") {
            records
                .kind(stem)
                .map(|_| crate::mutations::capitalize(&records.kind_nouns(stem).1))
        } else {
            None
        };
        if let Some(leaf) = leaf {
            if prefix.is_empty() {
                return leaf;
            }
            let head = prefix.iter().map(|part| words(part)).collect::<Vec<_>>();
            return format!("{} › {leaf}", head.join(" › "));
        }
    }
    words(field)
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

/// The names of the records the open entries' stored ids point at, as
/// `base/records` and the principal directory give them to this reader.
pub struct References {
    names: HashMap<(String, String), String>,
    users: HashMap<i64, String>,
    settings: Arc<Settings>,
    tenant_id: i64,
    tenant_name: String,
}

impl References {
    fn parse_id(value: &Value) -> Option<String> {
        match value {
            Value::Number(number) => number
                .as_i64()
                .filter(|id| *id > 0)
                .map(|id| id.to_string()),
            Value::String(text)
                if !text.is_empty()
                    && text.bytes().all(|b| b.is_ascii_digit())
                    && text.parse::<i64>().is_ok_and(|id| id > 0) =>
            {
                Some(text.clone())
            }
            _ => None,
        }
    }

    fn leaf(field: &str) -> &str {
        field.rsplit('.').next().unwrap_or(field)
    }

    /// The kind and ids a stored value points at when its key names a
    /// registered kind (`company_id`, `assignment.company_id`, `company_ids`,
    /// or `base/settings` `scope_id`).
    fn references_for(
        records: &Records,
        entry: &MutationEntry,
        field: &str,
        value: Option<&Value>,
    ) -> Vec<Reference> {
        let Some(value) = value else {
            return Vec::new();
        };
        let leaf = Self::leaf(field);
        if entry.auditable_type == "base/settings" && leaf == "scope_id" {
            let kind = match subjects::entry_str(entry, "scope") {
                Some("company") => "company",
                Some("user") => "user",
                _ => return Vec::new(),
            };
            if records.kind(kind).is_some() {
                return Self::parse_id(value)
                    .map(|id| Reference::new(kind, id))
                    .into_iter()
                    .collect();
            }
            return Vec::new();
        }
        if let Some(stem) = leaf.strip_suffix("_id") {
            let Some(kind) = records.kind(stem).map(|k| k.key) else {
                return Vec::new();
            };
            return Self::parse_id(value)
                .map(|id| Reference::new(kind, id))
                .into_iter()
                .collect();
        }
        if let Some(stem) = leaf.strip_suffix("_ids") {
            let Some(kind) = records.kind(stem).map(|k| k.key) else {
                return Vec::new();
            };
            if let Value::Array(items) = value {
                return items
                    .iter()
                    .filter_map(Self::parse_id)
                    .map(|id| Reference::new(kind, id))
                    .collect();
            }
        }
        Vec::new()
    }

    /// Reads the names behind every stored id of `entries` in one batch.
    /// Call it with no connection of the caller's held: it takes its own.
    pub async fn read<'a>(
        records: &Records,
        settings: Arc<Settings>,
        names: &Names,
        db: &mut Db,
        scope: &Scope,
        entries: impl IntoIterator<Item = &'a MutationEntry>,
    ) -> Self {
        let mut wanted = BTreeSet::new();
        let mut user_ids = BTreeSet::new();
        for entry in entries {
            let old = flattened(&entry.old_values);
            let new = flattened(&entry.new_values);
            for field in data_keys(entry) {
                for values in [&old, &new] {
                    let val = values.get(&field);
                    for reference in Self::references_for(records, entry, &field, val) {
                        wanted.insert((reference.kind, reference.id));
                    }
                    let leaf = Self::leaf(&field);
                    let is_user_field = leaf == "user_id"
                        || (entry.auditable_type.starts_with("authz.") && leaf == "user")
                        || (entry.auditable_type == "base/settings"
                            && leaf == "scope_id"
                            && subjects::entry_str(entry, "scope") == Some("user"));
                    if is_user_field {
                        if let Some(id) = val.and_then(Self::parse_id).and_then(|s| s.parse().ok())
                        {
                            user_ids.insert(id);
                        }
                    }
                }
            }
        }
        let mut users = HashMap::new();
        for id in user_ids {
            if let Some(name) = names.get(id) {
                users.insert(id, name.to_owned());
            }
        }
        let resolved_names = if wanted.is_empty() {
            HashMap::new()
        } else {
            let references: Vec<Reference> = wanted
                .iter()
                .map(|(kind, id)| Reference::new(kind, id))
                .collect();
            match records.resolve(db, scope, &references).await {
                Ok(resolved) => references
                    .into_iter()
                    .zip(resolved)
                    .filter_map(|(reference, row)| {
                        Some(((reference.kind, reference.id), row.label?))
                    })
                    .collect(),
                Err(_) => HashMap::new(),
            }
        };
        Self {
            names: resolved_names,
            users,
            settings,
            tenant_id: scope.tenant(),
            tenant_name: scope.tenant_name.clone(),
        }
    }

    fn user_name(&self, id: i64) -> String {
        self.users
            .get(&id)
            .cloned()
            .or_else(|| self.names.get(&("user".into(), id.to_string())).cloned())
            .unwrap_or_else(|| format!("User {id}"))
    }

    fn format_side(
        &self,
        records: &Records,
        entry: &MutationEntry,
        field: &str,
        raw: Option<&Value>,
    ) -> Option<DiffValue> {
        let kind = entry.auditable_type.as_str();
        let leaf = Self::leaf(field);
        match (kind, leaf) {
            ("authz.system_principal" | "authz.principal_capability", "allowed") => {
                let text = match raw {
                    Some(Value::Bool(true)) => "Granted",
                    Some(Value::Bool(false)) => "Denied",
                    _ => "No saved rule",
                };
                return Some(DiffValue::Text(text.into()));
            }
            ("authz.role_capability" | "authz.principal_capability", "reach") => {
                if let Some(Value::String(code)) = raw {
                    if let Some(reach) = bilibi_authz::Reach::parse(code) {
                        return Some(DiffValue::Text(reach.label().into()));
                    }
                }
            }
            (
                "authz.role_capability" | "authz.system_principal" | "authz.principal_capability",
                "capability",
            ) => {
                if let Some(Value::String(key)) = raw {
                    return Some(DiffValue::Text(subjects::capability_words(key)));
                }
            }
            ("authz.system_principal", "principal") => {
                if let Some(Value::String(principal)) = raw {
                    return Some(DiffValue::Text(present::principal_words(principal)));
                }
            }
            ("base/settings", "key") => {
                if let Some(Value::String(key)) = raw {
                    return Some(DiffValue::Text(subjects::setting_label(
                        &self.settings,
                        key,
                    )));
                }
            }
            ("base/settings", "scope") => {
                if let Some(Value::String(scope)) = raw {
                    let label = match scope.as_str() {
                        "global" => "Global",
                        "tenant" => "Tenant",
                        "company" => "Company",
                        "user" => "User",
                        other => return Some(DiffValue::Text(words(other))),
                    };
                    return Some(DiffValue::Text(label.into()));
                }
            }
            ("base/settings", "scope_id") => {
                let raw = raw?;
                let id = match raw {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                }?;
                let label = match subjects::entry_str(entry, "scope") {
                    Some("user") if id > 0 => self.user_name(id),
                    Some("company") if id > 0 => self
                        .names
                        .get(&("company".into(), id.to_string()))
                        .cloned()
                        .unwrap_or_else(|| format!("Company #{id}")),
                    Some("tenant") => {
                        if id == self.tenant_id && !self.tenant_name.is_empty() {
                            self.tenant_name.clone()
                        } else {
                            format!("Tenant #{id}")
                        }
                    }
                    Some("global") => "Installation".into(),
                    _ => return None,
                };
                return Some(DiffValue::Text(label));
            }
            _ => {}
        }
        // User reference by `user_id` or legacy `authz.*` `user`.
        if leaf == "user_id" || (kind.starts_with("authz.") && leaf == "user") {
            if let Some(id) = raw.and_then(Self::parse_id).and_then(|s| s.parse().ok()) {
                return Some(DiffValue::Text(self.user_name(id)));
            }
        }
        // Single registered record reference (`*_id`).
        if let Some(stem) = leaf.strip_suffix("_id") {
            if let Some(rec_kind) = records.kind(stem) {
                if let Some(id) = raw.and_then(Self::parse_id) {
                    if let Some(name) = self.names.get(&(rec_kind.key.into(), id)) {
                        return Some(DiffValue::Text(name.clone()));
                    }
                }
            }
        }
        // List of registered record references (`*_ids`, e.g. `company_ids`).
        if let Some(stem) = leaf.strip_suffix("_ids") {
            if let Some(rec_kind) = records.kind(stem) {
                if let Some(Value::Array(items)) = raw {
                    if items.is_empty() {
                        return if kind == "authz.system_principal" && leaf == "company_ids" {
                            Some(DiffValue::Text("All companies".into()))
                        } else {
                            Some(DiffValue::Absent)
                        };
                    }
                    let labels: Vec<String> = items
                        .iter()
                        .filter_map(|item| {
                            let id = Self::parse_id(item)?;
                            Some(
                                self.names
                                    .get(&(rec_kind.key.into(), id.clone()))
                                    .cloned()
                                    .unwrap_or_else(|| format!("#{id}")),
                            )
                        })
                        .collect();
                    if !labels.is_empty() {
                        return Some(DiffValue::Text(labels.join(", ")));
                    }
                }
            }
        }
        None
    }

    /// `row` with stored ids, rules, reach and setting scopes replaced by
    /// plain human words.
    pub fn apply(&self, records: &Records, entry: &MutationEntry, row: &mut DiffRow) {
        if row.withheld || row.sensitive || row.masked {
            return;
        }
        let old_map = flattened(&entry.old_values);
        let new_map = flattened(&entry.new_values);
        let (old_raw, new_raw) = match entry.event.as_str() {
            "created" => (None, new_map.get(&row.field)),
            "deleted" => (old_map.get(&row.field), None),
            _ => (old_map.get(&row.field), new_map.get(&row.field)),
        };
        if let Some(formatted) = self.format_side(records, entry, &row.field, old_raw) {
            row.old = formatted;
        }
        if let Some(formatted) = self.format_side(records, entry, &row.field, new_raw) {
            row.new = formatted;
        }
    }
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
/// platform's stored UTC. A date alone or a time alone parses as neither.
fn instant(text: &str) -> Option<Timestamp> {
    if let Ok(instant) = text.parse::<Timestamp>() {
        return Some(instant);
    }
    let naive: civil::DateTime = text.parse().ok()?;
    TimeZone::UTC.to_timestamp(naive).ok()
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
