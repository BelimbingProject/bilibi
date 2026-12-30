//! Fields an owner declares sensitive, such as a tax number: capture stores the
//! value, since it is evidence, and every read of a mutation in this crate
//! replaces it with [`MASKED`] before the caller has the row.
//!
//! A bank account number, a national ID and a passport number are not sensitive.
//! Anyone who may open the record sees them in full, on the screen, in History,
//! in an export, in search and in an AI read. Do not declare those fields here,
//! and do not declare them as a [`crate::Redaction`]. A value that must never be
//! stored at all, such as a password, token or key, is a [`crate::Redaction`].
use bilibi_module_registry::{Consumer, Contribution, Entry, RegistryError};
use bilibi_personal_data::ERASED;
use serde_json::Value;
use std::{collections::BTreeMap, sync::OnceLock};

/// What every reader sees in place of a sensitive value. It keeps no character
/// of the value; an empty value stays empty, so setting and clearing a field
/// still read as such, and an erased one still reads as erased.
pub const MASKED: &str = "••••";

/// Contributed by the module that records `kind`, or that adds fields to it.
/// A field is a top-level key of the recorded values. Declaring an object or a
/// list masks all of it.
#[derive(Clone, Copy, Debug)]
pub struct SensitiveFields {
    pub kind: &'static str,
    pub fields: &'static [&'static str],
}
pub const SENSITIVE_FIELDS: &str = "base/audit.sensitive_fields";

/// Data Mutations searches these values and the audit screens name records by
/// them, so a sensitive value needs another key.
const NAMING: [&str; 7] = [
    "name",
    "title",
    "label",
    "role_name",
    "principal",
    "capability",
    "key",
];

fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let declared = entry.get::<SensitiveFields>()?;
        let refuse = |why: &str| {
            Err(RegistryError::Contribution(format!(
                "sensitive fields {} at {}:{}: {why}",
                entry.id, entry.provenance.source, entry.provenance.line
            )))
        };
        if declared.kind.is_empty() || declared.kind.len() > 255 {
            return refuse("the record kind must be 1 to 255 characters");
        }
        if declared.fields.is_empty()
            || declared
                .fields
                .iter()
                .any(|field| field.is_empty() || field.len() > 255)
        {
            return refuse("name at least one field, each a key of 1 to 255 characters");
        }
        if let Some(field) = declared.fields.iter().find(|field| field.contains('.')) {
            return refuse(&format!(
                "{field:?} has a dot; declare the top-level key, which masks everything under it"
            ));
        }
        if let Some(field) = declared.fields.iter().find(|field| NAMING.contains(field)) {
            return refuse(&format!(
                "{field:?} names or finds records in the audit screens; record the sensitive value under another key"
            ));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<SensitiveFields>(SENSITIVE_FIELDS, "base/audit", validate) }

/// The declared fields of `kind`. The registry validated every entry at boot.
fn declared(kind: &str) -> &'static [&'static str] {
    static DECLARED: OnceLock<BTreeMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    DECLARED
        .get_or_init(|| {
            let mut kinds: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
            for contribution in inventory::iter::<Contribution> {
                if contribution.consumer != SENSITIVE_FIELDS {
                    continue;
                }
                if let Ok(declared) = contribution.get::<SensitiveFields>() {
                    let fields = kinds.entry(declared.kind).or_default();
                    fields.extend(declared.fields);
                    fields.sort_unstable();
                    fields.dedup();
                }
            }
            kinds
        })
        .get(kind)
        .map_or(&[], Vec::as_slice)
}

/// Masks the declared fields of one recorded change on both sides and returns
/// the ones whose stored values differ, which the two equal masks no longer tell.
pub(crate) fn mask(kind: &str, old: &mut Value, new: &mut Value) -> Vec<String> {
    let mut changed = Vec::new();
    for field in declared(kind) {
        let (before, after) = (cover(old, field), cover(new, field));
        if before != after {
            changed.push((*field).to_owned());
        }
    }
    changed
}

/// Replaces the value of `field` with [`MASKED`], in each row of a list, and
/// returns what it held. Nothing is there to hide in a missing, empty or
/// erased value, which stays.
fn cover(values: &mut Value, field: &str) -> Vec<Value> {
    if let Value::Array(rows) = values {
        return rows.iter_mut().flat_map(|row| cover(row, field)).collect();
    }
    let Some(value) = values.as_object_mut().and_then(|row| row.get_mut(field)) else {
        return Vec::new();
    };
    let empty = match &*value {
        Value::Null => true,
        Value::String(text) => text.is_empty() || text == ERASED,
        Value::Array(items) => items.is_empty(),
        Value::Object(inner) => inner.is_empty(),
        _ => false,
    };
    if empty {
        return Vec::new();
    }
    vec![std::mem::replace(value, Value::String(MASKED.into()))]
}
