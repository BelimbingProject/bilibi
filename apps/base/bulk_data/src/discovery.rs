//! A CSV target can use the operation and record declarations already mounted.
use crate::record::{
    field, field_with_kind, properties, required, Field, Import, Kind, RecordType, Registered,
    Structure,
};
use bilibi_agent_api::{job::JobContracts, Handler};
use bilibi_authz::{Audience, Vocabulary};
use bilibi_module_registry::Catalog;
use bilibi_records::{RecordKind, KINDS};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn register(
    catalog: &Catalog,
    jobs: &JobContracts,
    vocabulary: &Vocabulary,
    types: &mut BTreeMap<&'static str, Registered>,
) -> bilibi_module_registry::Result<()> {
    let grid = bilibi_grid::installed()?;
    let kinds = catalog.entries::<RecordKind>(KINDS)?;
    let mut explicit: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for record in types.values() {
        if let Some(import) = &record.definition.import {
            explicit.entry(import.create).or_default().push(record.key);
        }
    }
    for operation in jobs.writes() {
        let contract = operation.definition;
        let Handler::SafeWrite(handler) = contract.handler else {
            continue;
        };
        let Some(created) = handler.creates() else {
            continue;
        };
        if handler.prepares()
            || contract.key.len() > 200
            || !vocabulary
                .capabilities
                .get(contract.capability)
                .is_some_and(|capability| capability.definition.audience == Audience::Tenant)
        {
            continue;
        }
        // The record and contract must belong to the same owner. This gives
        // the importer the right Grid field restrictions and result links.
        let Some(entry) = kinds.iter().find(|entry| {
            entry.provenance.module == operation.provenance.module && entry.id == created.kind
        }) else {
            continue;
        };
        let kind = entry.get::<RecordKind>()?;
        let Some(table) = grid.table(kind.table) else {
            continue;
        };
        let Some(properties) = properties(&operation.input) else {
            continue;
        };
        let mandatory = required(&operation.input);
        let enrichment = explicit.remove(contract.key).unwrap_or_default();
        let mut bindings = enrichment.iter().filter_map(|key| types[key].custom);
        let mut withheld_fields: BTreeSet<String> = bindings
            .clone()
            .map(|binding| binding.create_field.to_owned())
            .collect();
        let custom = bindings.next().filter(|first| {
            bindings.all(|binding| {
                binding.record_type == first.record_type
                    && binding.create_field == first.create_field
            })
        });
        let mut fields = Vec::new();
        let mut nested_fields = BTreeMap::new();
        for (name, schema) in properties {
            let mut nested = BTreeSet::new();
            if !closed_input(schema, &mut nested) {
                withheld_fields.insert(name.clone());
            }
            if withheld_fields.contains(name) {
                continue;
            }
            let mandatory = mandatory.contains(&name.as_str());
            if let Some(field) = csv_field(name, schema, mandatory) {
                if !nested.is_empty() {
                    nested_fields.insert(name.clone(), nested);
                }
                fields.push(field);
            }
        }
        if fields.is_empty()
            || mandatory
                .iter()
                .any(|name| !fields.iter().any(|field| field.name == *name))
        {
            continue;
        }
        fields.sort_by(|a, b| b.required.cmp(&a.required).then(a.name.cmp(&b.name)));
        types.insert(
            contract.key,
            Registered {
                key: contract.key,
                definition: RecordType {
                    label: if created.id_pointer == "/id" {
                        table.label()
                    } else {
                        contract.title
                    },
                    table: kind.table,
                    path: kind.path,
                    id: "id",
                    import: Some(Import {
                        capability: contract.capability,
                        create: contract.key,
                        duplicates: None,
                        references: &[],
                    }),
                    export: None,
                    bulk_update: None,
                },
                create_capability: None,
                created_id: Some(created.id_pointer),
                enrichment,
                fields,
                nested_fields,
                withheld_fields,
                custom,
                results: None,
                undo: None,
                update_fields: Vec::new(),
                bulk_fields: Vec::new(),
                bulk_update_fields: Vec::new(),
                limited: BTreeMap::new(),
            },
        );
    }
    Ok(())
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
