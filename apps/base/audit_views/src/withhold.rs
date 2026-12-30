//! Field withholding for every screen that draws stored mutations (Data
//! Mutations and the `record.history` panel): the values of a field the
//! record's owner withholds from this reader leave the entry before it is
//! drawn, and a changed one is named instead.
use bilibi_audit::MutationEntry;
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type Masks = BTreeMap<String, BTreeMap<String, &'static str>>;

/// Reads the reader's withheld fields for the kinds on this page and takes
/// their values out of each entry, the one place a stored mutation becomes a
/// read model for a screen.
pub(crate) async fn withhold(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    mut entries: Vec<&mut MutationEntry>,
) -> Result<Masks> {
    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| entry.auditable_type.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let withheld = bilibi_authz::fields::withheld_by_record_type(client, scope, &kinds).await?;
    if withheld.is_empty() {
        return Ok(Masks::new());
    }
    // A masked field shows its partial old and new values (ADR 05); only the
    // rest of what is restricted is taken out.
    let masked = bilibi_authz::fields::masked_by_record_type(client, scope, &kinds).await?;
    for entry in &mut entries {
        let masks = masked.get(&entry.auditable_type);
        // A masked change whose partial values read the same (two emails at
        // one domain) would vanish from the diff; it shows as withheld instead.
        let mut collapsed = std::collections::HashSet::new();
        if let Some(masks) = masks {
            let before: Vec<(String, Option<Value>, Option<Value>)> = masks
                .keys()
                .map(|field| {
                    (
                        field.clone(),
                        entry.old_values.get(field).cloned(),
                        entry.new_values.get(field).cloned(),
                    )
                })
                .collect();
            bilibi_authz::fields::apply_masks(&mut entry.old_values, masks);
            bilibi_authz::fields::apply_masks(&mut entry.new_values, masks);
            for (field, old, new) in before {
                if old != new && entry.old_values.get(&field) == entry.new_values.get(&field) {
                    collapsed.insert(field);
                }
            }
        }
        if let Some(fields) = withheld.get(&entry.auditable_type) {
            let fields: std::collections::HashSet<String> = fields
                .iter()
                .filter(|field| {
                    collapsed.contains(*field) || !masks.is_some_and(|m| m.contains_key(*field))
                })
                .cloned()
                .collect();
            entry.withhold(&fields);
            withhold_custom(entry, &fields);
        }
    }
    Ok(masked)
}

/// Owners audit a record's tenant custom values as one `custom_fields` object
/// (Custom Fields README), while a restriction names the field `cf_<key>`. A
/// withheld custom field leaves that object too; a change to it still shows as
/// a withheld `custom_fields.<key>` row, and an object left empty goes.
fn withhold_custom(entry: &mut MutationEntry, fields: &std::collections::HashSet<String>) {
    const NESTED: &str = "custom_fields";
    let mut emptied = false;
    for key in fields
        .iter()
        .filter_map(|field| bilibi_grid::custom_key(field))
    {
        let value = |values: &Value| {
            values
                .get(NESTED)
                .and_then(|custom| custom.get(key))
                .cloned()
        };
        let (old, new) = (value(&entry.old_values), value(&entry.new_values));
        if old.is_none() && new.is_none() {
            continue;
        }
        for values in [&mut entry.old_values, &mut entry.new_values] {
            if let Some(Value::Object(custom)) = values.get_mut(NESTED) {
                custom.remove(key);
            }
        }
        emptied = true;
        if entry.event != "updated" || old != new {
            entry.withheld.push(format!("{NESTED}.{key}"));
        }
    }
    if emptied {
        for values in [&mut entry.old_values, &mut entry.new_values] {
            if let Value::Object(object) = values {
                if object
                    .get(NESTED)
                    .and_then(Value::as_object)
                    .is_some_and(serde_json::Map::is_empty)
                {
                    object.remove(NESTED);
                }
            }
        }
        entry.withheld.sort();
    }
}
