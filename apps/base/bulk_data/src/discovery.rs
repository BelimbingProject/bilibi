//! A CSV target can use the operation and record declarations already mounted.
use crate::record::{field, properties, required, Import, RecordType, Registered};
use bilibi_agent_api::{job::JobContracts, Handler};
use bilibi_authz::{Audience, Vocabulary};
use bilibi_module_registry::Catalog;
use bilibi_records::{RecordKind, KINDS};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn register(
    catalog: &Catalog,
    jobs: &JobContracts,
    vocabulary: &Vocabulary,
    types: &mut BTreeMap<&'static str, Registered>,
) -> bilibi_module_registry::Result<()> {
    let grid = bilibi_grid::installed()?;
    let kinds = catalog.entries::<RecordKind>(KINDS)?;
    let explicit: BTreeSet<_> = types
        .values()
        .filter_map(|record| record.definition.import.as_ref().map(|spec| spec.create))
        .collect();
    for operation in jobs.writes() {
        let contract = operation.definition;
        let Handler::SafeWrite(handler) = contract.handler else {
            continue;
        };
        let Some(created) = handler.creates() else {
            continue;
        };
        if explicit.contains(contract.key)
            || types.contains_key(contract.key)
            || handler.prepares()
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
        let mut fields: Vec<_> = properties
            .iter()
            .filter_map(|(name, schema)| field(name, schema, mandatory.contains(&name.as_str())))
            .collect();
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
                    label: table.label(),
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
                create_capability: Some(contract.capability),
                created_id: Some(created.id_pointer),
                fields,
                custom: None,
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
