//! A CSV target can use the operation and record declarations already mounted.
use crate::record::{
    field, field_with_kind, properties, required, Field, ImportSpec, Kind, Registered, Structure,
};
use bilibi_agent_api::{job::JobContracts, Handler};
use bilibi_authz::{Audience, Vocabulary};
use bilibi_grid::Installed;
use bilibi_records::Records;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn register(
    jobs: &JobContracts,
    records: &Records,
    grid: &Installed,
    vocabulary: &Vocabulary,
    results: &[bilibi_module_registry::Entry],
    types: &mut BTreeMap<&'static str, Registered>,
) {
    let mut explicit: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for record in types.values() {
        if let Some(import) = &record.import {
            explicit.entry(import.create).or_default().push(record.key);
        }
    }
    for operation in jobs.writes() {
        let contract = operation.definition;
        let Handler::SafeWrite(handler) = contract.handler else {
            continue;
        };
        let Some(capability) = vocabulary.capabilities.get(contract.capability) else {
            continue;
        };
        if handler.prepares()
            || contract.key.len() > 200
            || capability.definition.audience != Audience::Tenant
            || types.contains_key(contract.key)
        {
            continue;
        }
        let created = handler
            .creates()
            .filter(|_| handler.creates_import_target());
        let kind = match created {
            Some(created) => records.kind(created.kind),
            None => records.kind_of_operation(contract.key),
        };
        let legacy_create = kind.is_some()
            && contract.key.rsplit('.').next().is_some_and(|verb| {
                verb == "create" || verb.starts_with("create_") || verb.ends_with("_create")
            });
        let reports_results = results.iter().any(|entry| {
            entry.id == contract.key && entry.provenance.module == operation.provenance.module
        });
        if created.is_none() && !legacy_create && !reports_results {
            continue;
        }
        let table = kind.and_then(|kind| grid.table(kind.table)).or_else(|| {
            let created = created?;
            let mut matching = grid.tables().filter(|table| {
                table.owner == operation.provenance.module
                    && table.decl.record_types.contains(&created.kind)
            });
            let table = matching.next()?;
            matching.next().is_none().then_some(table)
        });
        let Some(properties) = properties(&operation.input) else {
            continue;
        };
        let mandatory = required(&operation.input);
        let enrichment = explicit.remove(contract.key).unwrap_or_default();
        let mut withheld_fields = BTreeSet::new();
        let mut fields = Vec::new();
        let mut nested_fields = BTreeMap::new();
        let mut field_tables = BTreeMap::new();
        let mut eligible_top = Vec::new();
        for (name, schema) in properties {
            collect_field_tables(name, schema, grid, table, &mut field_tables);
            let mut nested = BTreeSet::new();
            if schema["x-bilibi-import-exclude"] == true || !closed_input(schema, &mut nested) {
                withheld_fields.insert(name.clone());
                continue;
            }
            if !nested.is_empty() {
                nested_fields.insert(name.clone(), nested);
            }
            eligible_top.push((name, schema));
        }
        let sole_object = eligible_top.len() == 1
            && eligible_top[0].1["type"].as_str() == Some("object")
            && crate::record::properties(eligible_top[0].1)
                .is_some_and(|children| !children.is_empty());
        for (name, schema) in eligible_top {
            let prefix = if !sole_object
                && schema["type"].as_str() == Some("object")
                && crate::record::properties(schema).is_some_and(|children| !children.is_empty())
            {
                Some(
                    schema
                        .get("title")
                        .and_then(Value::as_str)
                        .map_or_else(|| crate::record::label(name), str::to_owned),
                )
            } else {
                None
            };
            collect_csv_fields(
                name,
                schema,
                mandatory.contains(&name.as_str()),
                prefix.as_deref(),
                &mut fields,
            );
        }
        if fields.is_empty() || mandatory.iter().any(|key| withheld_fields.contains(*key)) {
            continue;
        }
        let supports_csv = mandatory.iter().all(|key| {
            let prefix = format!("{key}.");
            fields
                .iter()
                .any(|field| field.name == *key || field.name.starts_with(&prefix))
        });
        fields.sort_by(|a, b| b.required.cmp(&a.required).then(a.name.cmp(&b.name)));
        types.insert(
            contract.key,
            Registered {
                key: contract.key,
                owner_module: operation.provenance.module,
                label: pluralize(
                    &handler
                        .record_name()
                        .map_or_else(|| record_name(contract.title), str::to_owned),
                ),
                table: table.map(|table| table.id()),
                record_kind: created
                    .map(|created| created.kind)
                    .or_else(|| kind.map(|kind| kind.key)),
                path: kind.and_then(|kind| kind.path),
                id_pointer: created
                    .map_or("/id", |created| created.id_pointer)
                    .to_owned(),
                company_scoped: table.map_or(capability.definition.company_scoped, |table| {
                    table.source().company_scoped
                }),
                definition: None,
                import: Some(ImportSpec {
                    capability: contract.capability,
                    create: contract.key,
                    duplicates: None,
                    references: &[],
                }),
                create_capability: None,
                input_schema: operation.input.clone(),
                supports_csv,
                in_picker: handler.in_import_picker(),
                enrichment,
                fields,
                nested_fields,
                field_tables,
                withheld_fields,
                custom: None,
                results: None,
                row_keys: None,
                duplicate_conflict: None,
                undo: None,
                update_fields: Vec::new(),
                update_beside: Vec::new(),
                bulk_fields: Vec::new(),
                bulk_update_fields: Vec::new(),
                limited: BTreeMap::new(),
            },
        );
    }
}

/// A record's name from an operation title: "Create a relationship role…"
/// reads "Relationship role".
fn record_name(title: &str) -> String {
    let title = title.trim().trim_end_matches('…').trim();
    let name = title
        .strip_prefix("Create a ")
        .or_else(|| title.strip_prefix("Create an "))
        .unwrap_or(title);
    let mut chars = name.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Pluralizes a singular record name for the Records picker ("Address" ->
/// "Addresses", "Company" -> "Companies", "Product" -> "Products"), leaving
/// already-plural names ("Accounts") unchanged.
fn pluralize(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("ss")
        || lower.ends_with("ch")
        || lower.ends_with("sh")
        || lower.ends_with('x')
        || lower.ends_with('z')
        || lower.ends_with("us")
        || lower.ends_with("is")
    {
        format!("{trimmed}es")
    } else if lower.ends_with('s') {
        trimmed.to_owned()
    } else if lower.ends_with('y') {
        let prev = lower[..lower.len() - 1].chars().next_back();
        if prev.is_some_and(|c| !matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')) {
            format!("{}ies", &trimmed[..trimmed.len() - 1])
        } else {
            format!("{trimmed}s")
        }
    } else {
        format!("{trimmed}s")
    }
}

fn collect_field_tables(
    name: &str,
    schema: &Value,
    grid: &Installed,
    table: Option<&bilibi_grid::Table>,
    field_tables: &mut BTreeMap<&'static str, &'static str>,
) {
    if let Some(vocabulary) = schema["x-bilibi-field"].as_str() {
        let mut owners = grid.tables().filter_map(|candidate| {
            let field = candidate.field(name)?;
            (field.vocabulary?.vocabulary == vocabulary).then_some((field.id, candidate.id()))
        });
        if let Some((field, owner)) = owners.next() {
            if owners.next().is_none() && table.is_none_or(|table| table.id() != owner) {
                field_tables.insert(field, owner);
            }
        }
    }
    if let Some(children) = properties(schema) {
        for (child_name, child_schema) in children {
            collect_field_tables(child_name, child_schema, grid, table, field_tables);
        }
    }
}

/// Flattens closed nested object properties into dot-path CSV fields so people
/// fill plain columns (e.g. Label, Address line 1, Postal code) instead of JSON.
fn collect_csv_fields(
    name: &str,
    schema: &Value,
    required: bool,
    label_prefix: Option<&str>,
    fields: &mut Vec<Field>,
) {
    if schema["type"].as_str() == Some("object") {
        if let Some(children) = properties(schema) {
            if !children.is_empty() {
                let child_required = crate::record::required(schema);
                for (child_name, child_schema) in children {
                    if child_schema["writeOnly"] == true
                        || child_schema["x-bilibi-import-exclude"] == true
                    {
                        continue;
                    }
                    let full_name = format!("{name}.{child_name}");
                    let child_req = required && child_required.contains(&child_name.as_str());
                    collect_csv_fields(&full_name, child_schema, child_req, label_prefix, fields);
                }
                return;
            }
        }
    }
    if let Some(mut f) = csv_field(name, schema, required) {
        if let Some(prefix) = label_prefix {
            let leaf_label = schema.get("title").and_then(Value::as_str).map_or_else(
                || crate::record::label(name.rsplit('.').next().unwrap_or(name)),
                str::to_owned,
            );
            f.label = format!("{prefix} · {leaf_label}");
        } else if name.contains('.') {
            f.label = schema.get("title").and_then(Value::as_str).map_or_else(
                || crate::record::label(name.rsplit('.').next().unwrap_or(name)),
                str::to_owned,
            );
        }
        fields.push(f);
    }
}

fn csv_field(name: &str, schema: &Value, required: bool) -> Option<Field> {
    let structure = match schema["type"].as_str() {
        Some("object") => Structure::Object,
        Some("array") => Structure::Array,
        _ => return field(name, schema, required),
    };
    let mut field = field_with_kind(name, schema, required, Kind::Text);
    field.structure = Some(structure);
    Some(field)
}

/// A CSV mapping or source file can outlive its first review. Only admit
/// values whose schema lets us identify every nested field and excludes secrets.
fn closed_input(schema: &Value, names: &mut BTreeSet<String>) -> bool {
    if schema["writeOnly"] == true
        || schema["additionalProperties"] == true
        || crate::custom::patch_schema(schema)
    {
        return false;
    }
    if schema["type"] == "array" {
        return closed_input(&schema["items"], names);
    }
    properties(schema).is_none_or(|properties| {
        properties.iter().all(|(name, child)| {
            names.insert(name.clone());
            closed_input(child, names)
        })
    })
}
