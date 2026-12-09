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
        let created = handler.creates();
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
        for (name, schema) in properties {
            if let Some(vocabulary) = schema["x-bilibi-field"].as_str() {
                let mut owners = grid.tables().filter_map(|candidate| {
                    let field = candidate.field(name)?;
                    (field.vocabulary?.vocabulary == vocabulary)
                        .then_some((field.id, candidate.id()))
                });
                if let Some((field, owner)) = owners.next() {
                    if owners.next().is_none() && table.is_none_or(|table| table.id() != owner) {
                        field_tables.insert(field, owner);
                    }
                }
            }
            let mut nested = BTreeSet::new();
            if !closed_input(schema, &mut nested) {
                withheld_fields.insert(name.clone());
            }
            if withheld_fields.contains(name) {
                continue;
            }
            if let Some(field) = csv_field(name, schema, mandatory.contains(&name.as_str())) {
                if !nested.is_empty() {
                    nested_fields.insert(name.clone(), nested);
                }
                fields.push(field);
            }
        }
        if fields.is_empty() || mandatory.iter().any(|key| withheld_fields.contains(*key)) {
            continue;
        }
        let supports_csv = mandatory
            .iter()
            .all(|key| fields.iter().any(|field| field.name == *key));
        fields.sort_by(|a, b| b.required.cmp(&a.required).then(a.name.cmp(&b.name)));
        let primary_create = contract.key.ends_with(".create")
            && table.is_some_and(|table| table.owner == operation.provenance.module);
        types.insert(
            contract.key,
            Registered {
                key: contract.key,
                owner_module: operation.provenance.module,
                label: match (handler.record_name(), table) {
                    (Some(name), _) => name.to_owned(),
                    (None, Some(table)) if primary_create => table.label().to_owned(),
                    _ => record_name(contract.title),
                },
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
