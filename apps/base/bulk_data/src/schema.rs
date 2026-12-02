//! Live materialized schemas and CSV templates for Bulk Data (ADR 39).
//!
//! `base.bulk_data.schema` gives AI Connect and humans the exact live schema
//! for any importable target: restricted fields removed, tenant pick-list
//! codes and labels resolved for `x-bilibi-picklist` properties, active tenant
//! custom fields materialized, and live byte/row limits included.
use crate::{record::Registered, BulkData, Field};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use tokio_postgres::GenericClient;

/// Recursively collects every `x-bilibi-picklist` key referenced in a schema.
fn collect_picklists(schema: &Value, keys: &mut HashSet<String>) {
    match schema {
        Value::Object(map) => {
            if let Some(list) = map.get("x-bilibi-picklist").and_then(Value::as_str) {
                keys.insert(list.to_owned());
            }
            for value in map.values() {
                collect_picklists(value, keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_picklists(item, keys);
            }
        }
        _ => {}
    }
}

/// Removes restricted top-level properties and attaches resolved pick-list
/// choices onto properties carrying `x-bilibi-picklist`.
fn materialize_schema(
    schema: &Value,
    restricted: &HashSet<String>,
    picklists: &BTreeMap<String, Vec<Value>>,
    root: bool,
) -> Value {
    let Some(map) = schema.as_object() else {
        return schema.clone();
    };
    let mut out = Map::new();
    for (key, value) in map {
        if root && key == "properties" {
            if let Some(props) = value.as_object() {
                let mut filtered = Map::new();
                for (name, prop_schema) in props {
                    if !restricted.contains(name) {
                        filtered.insert(
                            name.clone(),
                            materialize_schema(prop_schema, restricted, picklists, false),
                        );
                    }
                }
                out.insert(key.clone(), Value::Object(filtered));
                continue;
            }
        }
        if root && key == "required" {
            if let Some(items) = value.as_array() {
                let filtered: Vec<Value> = items
                    .iter()
                    .filter(|item| item.as_str().is_none_or(|name| !restricted.contains(name)))
                    .cloned()
                    .collect();
                out.insert(key.clone(), Value::Array(filtered));
                continue;
            }
        }
        out.insert(
            key.clone(),
            materialize_schema(value, restricted, picklists, false),
        );
    }
    if let Some(list_key) = map.get("x-bilibi-picklist").and_then(Value::as_str) {
        if let Some(values) = picklists.get(list_key) {
            out.insert(
                "x-bilibi-picklist-values".into(),
                Value::Array(values.clone()),
            );
        }
    }
    Value::Object(out)
}

impl BulkData {
    /// Returns the live materialized schema for one importable target.
    pub async fn schema(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<Value> {
        bilibi_authz::authorize_key(client, scope, crate::VIEW).await?;
        let registered = self.types.get(key).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        bilibi_authz::authorize_key(client, scope, import.capability).await?;

        let restricted = match registered.table {
            Some(table) => bilibi_authz::restrictions_for(client, scope, table).await?,
            None => HashSet::new(),
        };

        let mut picklist_keys = HashSet::new();
        collect_picklists(&registered.input_schema, &mut picklist_keys);
        let mut resolved_picklists = BTreeMap::new();
        for list_key in picklist_keys {
            if let Ok(choices) = self.picklists.choices(client, scope, &list_key, None).await {
                let values: Vec<Value> = choices
                    .into_iter()
                    .map(|choice| json!({"code": choice.value, "label": choice.label}))
                    .collect();
                resolved_picklists.insert(list_key, values);
            }
        }

        let input_schema = materialize_schema(
            &registered.input_schema,
            &restricted,
            &resolved_picklists,
            true,
        );

        // Include live tenant custom fields when the type has a CustomImport
        // binding or its RecordKind matches a registered custom-fields type.
        let custom_record_type = registered
            .custom
            .map(|binding| binding.record_type)
            .or_else(|| {
                registered
                    .record_kind
                    .filter(|kind| self.custom_fields.record_type(kind).is_ok())
            });
        let mut custom_fields_json = Vec::new();
        if let Some(record_type) = custom_record_type {
            for def in self
                .custom_fields
                .active(client, scope, record_type)
                .await?
            {
                let mut entry = json!({
                    "key": def.key,
                    "csv_field": format!("cf_{}", def.key),
                    "label": def.label,
                    "kind": def.kind.as_str(),
                    "help": def.help,
                });
                if let Some(picklist) = def.picklist.as_deref() {
                    entry["picklist"] = json!(picklist);
                    if let Ok(choices) = self.picklists.choices(client, scope, picklist, None).await
                    {
                        entry["choices"] = json!(choices
                            .into_iter()
                            .map(|c| json!({"code": c.value, "label": c.label}))
                            .collect::<Vec<_>>());
                    }
                }
                custom_fields_json.push(entry);
            }
        }

        let (offered_fields, restricted_fields) = self.offered(client, scope, registered).await?;
        let (max_bytes, max_rows) = self.limits(client).await?;
        let formats = formats_for(registered);
        let template_columns: Vec<&str> = offered_fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();

        Ok(json!({
            "key": registered.key,
            "label": registered.label,
            "operation": import.create,
            "company_scoped": registered.company_scoped,
            "formats": formats,
            "recommended_ai_format": "tabular",
            "input_schema": input_schema,
            "csv_fields": offered_fields.iter().map(field_json).collect::<Vec<_>>(),
            "csv_template_columns": if registered.supports_csv { json!(template_columns) } else { Value::Null },
            "custom_fields": custom_fields_json,
            "restricted": restricted_fields.into_iter().map(|f| f.name).collect::<Vec<_>>(),
            "matches": import.duplicates.map(|d| d.fields).unwrap_or(&[]),
            "undo": registered.undo.is_some(),
            "limits": {
                "max_bytes": max_bytes,
                "max_rows": max_rows,
            }
        }))
    }

    /// Generates a downloadable CSV header template for a flat-compatible
    /// importable record type.
    pub async fn csv_template(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<(String, Vec<u8>)> {
        bilibi_authz::authorize_key(client, scope, crate::VIEW).await?;
        let registered = self.types.get(key).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        bilibi_authz::authorize_key(client, scope, import.capability).await?;
        if !registered.supports_csv {
            return Err(Error::NotFound);
        }
        let (offered, _) = self.offered(client, scope, registered).await?;
        let bytes = crate::csv::write(
            offered.iter().map(|field| field.name.as_str()),
            std::iter::empty::<Vec<String>>(),
        );
        let slug: String = registered
            .key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        Ok((format!("{slug}-template.csv"), bytes))
    }
}

pub(crate) fn formats_for(registered: &Registered) -> Vec<&'static str> {
    let mut formats = vec!["tabular", "jsonl"];
    if registered.supports_csv {
        formats.insert(0, "csv");
    }
    formats
}

pub(crate) fn field_json(field: &Field) -> Value {
    json!({
        "name": field.name,
        "label": field.label,
        "type": field.kind.as_str(),
        "required": field.required,
        "choices": field.choices,
        "parent": field.reference.and_then(|r| r.parent),
        "lookup": field.reference.and_then(|r| r.lookup.as_ref()).map(|lookup| json!({"by": lookup.by, "noun": lookup.noun})),
    })
}
