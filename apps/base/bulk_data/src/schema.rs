//! Live materialized schemas and CSV templates for Bulk Data (ADR 39).
//!
//! `base.bulk_data.schema` gives AI Connect and humans the exact live schema
//! for any importable target: restricted fields removed, tenant pick-list
//! codes and labels resolved for `x-bilibi-picklist` properties, active tenant
//! custom fields materialized, and live byte/row limits included.
use crate::{record::Registered, BulkData, Field};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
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

/// Remove names and required entries before reading any tenant choices.
fn redact_schema(schema: &mut Value, restricted: &HashSet<String>) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties
            .retain(|name, property| !restricted.contains(name) && property["writeOnly"] != true);
        for property in properties.values_mut() {
            redact_schema(property, restricted);
        }
    }
    if let Some(items) = schema.get_mut("items") {
        redact_schema(items, restricted);
    }
    let names: HashSet<String> = schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(|properties| properties.keys().cloned())
        .collect();
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|value| value.as_str().is_some_and(|name| names.contains(name)));
    }
}

fn materialize_picklists(schema: &mut Value, picklists: &BTreeMap<String, Value>) {
    if let Some(object) = schema.as_object_mut() {
        for value in object.values_mut() {
            materialize_picklists(value, picklists);
        }
        if let Some(values) = object
            .get("x-bilibi-picklist")
            .and_then(Value::as_str)
            .and_then(|key| picklists.get(key))
        {
            object.insert("x-bilibi-picklist-values".into(), values.clone());
        }
    } else if let Some(items) = schema.as_array_mut() {
        for value in items {
            materialize_picklists(value, picklists);
        }
    }
}

impl BulkData {
    /// Returns the live materialized schema for one importable target.
    pub async fn schema(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<Value> {
        self.authorize_view(client, scope).await?;
        let registered = self.types.get(key).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        let at = self
            .require_any_import_scope(client, scope, registered)
            .await?;
        let (mut offered_fields, restricted_fields) = self.offered(client, &at, registered).await?;
        if restricted_fields.iter().any(|field| field.required) {
            return Err(Error::Forbidden);
        }
        let mut restricted = registered.restrictions_for(client, &at).await?;
        restricted.extend(registered.withheld_fields.iter().cloned());
        let mut input_schema = registered.input_schema.clone();
        redact_schema(&mut input_schema, &restricted);
        let mut custom_fields_json = Vec::new();
        if let Some(binding) = registered.custom {
            for def in self
                .custom_fields
                .active(client, &at, binding.record_type)
                .await?
            {
                let field = format!("cf_{}", def.key);
                if !offered_fields.iter().any(|offered| offered.name == field) {
                    continue;
                }
                let mut property = match def.kind {
                    bilibi_custom_fields::Kind::Choices => {
                        json!({"type":"array","items":{"type":"string"}})
                    }
                    _ => json!({"type":"string","nullable":true}),
                };
                property["title"] = json!(def.label);
                if let Some(target) = def.target.as_deref() {
                    property["x-bilibi-reference"] = json!(target);
                }
                if let Some(picklist) = def.picklist.as_deref() {
                    property["x-bilibi-picklist"] = json!(picklist);
                }
                input_schema["properties"][&field] = property;
                custom_fields_json.push(json!({
                    "key": def.key, "csv_field": field, "label": def.label,
                    "kind": def.kind.as_str(), "help":def.help, "picklist": def.picklist, "parent_field": def.parent_field,
                }));
            }
        }
        let mut picklist_keys = HashSet::new();
        collect_picklists(&input_schema, &mut picklist_keys);
        let mut resolved_picklists = BTreeMap::new();
        let mut choice_codes: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for list_key in picklist_keys {
            let list = match self.picklists.resolve(client, &at, &list_key).await {
                Ok(list) => list,
                Err(Error::NotFound) => continue,
                Err(error) => return Err(error),
            };
            let values = self
                .picklists
                .active_choices(client, &at, &list_key)
                .await?;
            let choices: Vec<Value> = values
                .iter()
                .map(|choice| {
                    let mut value = json!({"code": choice.code, "label": choice.label});
                    if list.parent.is_some() {
                        value["parents"] = json!(choice.parents);
                    }
                    value
                })
                .collect();
            let resolved = match list.parent {
                Some(parent) => json!({"parent_list":parent,"choices":choices}),
                None => json!(choices),
            };
            resolved_picklists.insert(list_key.clone(), resolved);
            choice_codes.insert(
                list_key,
                values
                    .into_iter()
                    .map(|choice| (choice.code, choice.label))
                    .collect(),
            );
        }
        assign_listed_choices(&mut offered_fields, &input_schema, &choice_codes);
        materialize_picklists(&mut input_schema, &resolved_picklists);
        for field in &mut custom_fields_json {
            if let Some(choices) = field["picklist"]
                .as_str()
                .and_then(|key| resolved_picklists.get(key))
            {
                field["choices"] = choices.clone();
            }
        }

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
            "matches": import.duplicates.iter().flat_map(|d| d.fields).filter(|field| !restricted.contains(**field)).collect::<Vec<_>>(),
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
        self.authorize_view(client, scope).await?;
        let registered = self.types.get(key).ok_or(Error::NotFound)?;
        let at = self
            .require_any_import_scope(client, scope, registered)
            .await?;
        if !registered.supports_csv {
            return Err(Error::NotFound);
        }
        let (offered, _) = self.offered(client, &at, registered).await?;
        let mut seen = HashSet::new();
        let headers: Vec<&str> = offered
            .iter()
            .map(|field| {
                if seen.insert(field.label.as_str()) {
                    field.label.as_str()
                } else {
                    field.name.as_str()
                }
            })
            .collect();
        let bytes = crate::csv::write(headers, std::iter::empty::<Vec<String>>());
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

impl BulkData {
    /// Human-readable display label for a stored choice value on a bulk-update
    /// field, or the raw value when the field is not a closed choice.
    pub fn choice_label(&self, key: &str, field: &str, value: &str) -> String {
        self.types
            .get(key)
            .and_then(|registered| {
                registered
                    .bulk_fields
                    .iter()
                    .find(|offered| offered.name == field)
            })
            .filter(|offered| offered.choices.iter().any(|choice| choice == value))
            .map_or_else(|| value.to_owned(), |offered| offered.choice_label(value))
    }

    /// Current active codes and labels for each annotated field, read on this call.
    /// `codes` holds the lists already read by the same call, by key.
    pub(crate) async fn fill_live_choices(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        definitions: &[bilibi_custom_fields::Definition],
        codes: &mut BTreeMap<String, Vec<(String, String)>>,
        fields: &mut [Field],
    ) -> Result<()> {
        let mut keys = HashSet::new();
        collect_picklists(&registered.input_schema, &mut keys);
        let custom_lists: BTreeMap<String, &str> = definitions
            .iter()
            .filter_map(|definition| {
                definition
                    .picklist
                    .as_deref()
                    .map(|list| (format!("cf_{}", definition.key), list))
            })
            .collect();
        keys.extend(custom_lists.values().map(|list| (*list).to_owned()));
        for key in keys {
            if codes.contains_key(&key) {
                continue;
            }
            let active = match self.picklists.active_choices(client, scope, &key).await {
                Ok(values) => values,
                Err(Error::NotFound) => continue,
                Err(error) => return Err(error),
            }
            .into_iter()
            .map(|choice| (choice.code, choice.label))
            .collect();
            codes.insert(key, active);
        }
        assign_listed_choices(fields, &registered.input_schema, codes);
        for field in fields {
            if let Some(choices) = custom_lists
                .get(&field.name)
                .and_then(|list| codes.get(*list))
            {
                apply_choice_pairs(field, choices);
            }
        }
        Ok(())
    }
}

fn apply_choice_pairs(field: &mut Field, pairs: &[(String, String)]) {
    field.choices = pairs.iter().map(|(code, _)| code.clone()).collect();
    field.choice_labels = pairs.iter().cloned().collect();
}

fn property_schema<'a>(schema: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = schema;
    for segment in path.split('.') {
        current = current.get("properties")?.as_object()?.get(segment)?;
    }
    Some(current)
}

fn assign_listed_choices(
    fields: &mut [Field],
    schema: &Value,
    codes: &BTreeMap<String, Vec<(String, String)>>,
) {
    for field in fields {
        let Some(key) = property_schema(schema, &field.name)
            .and_then(|property| property.get("x-bilibi-picklist"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if let Some(choices) = codes.get(key) {
            apply_choice_pairs(field, choices);
        }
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
        "type": field.input_type(),
        "required": field.required,
        "choices": field.choices,
        "parent": field.reference.and_then(|r| r.parent),
        "lookup": field.reference.and_then(|r| r.lookup.as_ref()).map(|lookup| json!({"by": lookup.by, "noun": lookup.noun})),
    })
}
