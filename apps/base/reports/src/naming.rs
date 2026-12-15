//! How report cells show names, not stored keys: records by their label
//! through Base Records, pick-list codes by their label through Base Picklists.
use crate::{cell, Outcome, ReferenceName, Reports};
use bilibi_database::{Db, Error};
use bilibi_grid::Column;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

/// The pick-list whose codes a column shows: a field marked with one, as
/// itself or as a rollup that draws its codes (a list, least, most or latest).
fn picklist(column: &Column) -> Option<&'static str> {
    use bilibi_grid::Agg;
    let list = column.field?.picklist?;
    matches!(
        column.agg,
        None | Some(Agg::List | Agg::Min | Agg::Max | Agg::Latest)
    )
    .then_some(list)
}

/// Whether a column draws codes of a closed enum field (not backed by a
/// pick-list), as itself or as a rollup that draws its codes.
fn closed_enum(column: &Column) -> bool {
    use bilibi_grid::{Agg, FieldType};
    let Some(field) = column.field else {
        return false;
    };
    field.ty == FieldType::Enum
        && field.picklist.is_none()
        && matches!(
            column.agg,
            None | Some(Agg::List | Agg::Min | Agg::Max | Agg::Latest)
        )
}

/// A closed enum code in sentence case, as record pages show it (`"active"` ->
/// `"Active"`, `"in_progress"` -> `"In progress"`).
pub(crate) fn enum_label(code: &str) -> String {
    let spaced = code.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The pick-list service, once every Grid field's list is one a module
/// declares: a misspelt key would otherwise only show when a report runs.
pub(crate) fn picklists(
    picklists: Arc<bilibi_picklists::PickLists>,
) -> Result<Arc<bilibi_picklists::PickLists>, bilibi_module_registry::RegistryError> {
    let installed = bilibi_grid::installed()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    for table in installed.tables() {
        for field in table.fields() {
            if let Some(list) = field.picklist.filter(|list| picklists.list(list).is_err()) {
                return Err(bilibi_module_registry::RegistryError::Contribution(
                    format!(
                        "Grid field {}.{} names pick-list {list}, which no module declares",
                        table.id(),
                        field.id
                    ),
                ));
            }
        }
    }
    Ok(picklists)
}

impl Reports {
    pub(crate) async fn name_references<'a>(
        &self,
        db: &mut Db,
        scope: &Scope,
        columns: &[Column],
        rows: impl Iterator<Item = &'a mut Vec<Value>>,
        group_keys: bool,
    ) -> Outcome<Vec<ReferenceName>> {
        let mut rows: Vec<_> = rows.collect();
        self.name_codes(db, scope, columns, &mut rows, group_keys)
            .await?;
        let mut names = Vec::new();
        let mut cells: std::collections::BTreeMap<&str, Vec<&mut Value>> = Default::default();
        for row in rows {
            for (column, value) in columns.iter().zip(row) {
                if let Some(kind) = column.reference.filter(|_| !value.is_null()) {
                    cells.entry(kind).or_default().push(value);
                }
            }
        }
        for (kind, values) in cells {
            let ids: std::collections::BTreeSet<String> = values.iter().map(|v| cell(v)).collect();
            let references: Vec<_> = ids
                .into_iter()
                .map(|id| bilibi_records::Reference::new(kind, id))
                .collect();
            let mut labels = std::collections::BTreeMap::new();
            for chunk in references.chunks(100) {
                for resolved in self.records.resolve(db, scope, chunk).await? {
                    names.push(ReferenceName {
                        kind: kind.to_owned(),
                        id: resolved.reference.id.clone(),
                        label: resolved.label.clone(),
                    });
                    labels.insert(
                        resolved.reference.id,
                        resolved.label.unwrap_or_else(|| "Restricted".into()),
                    );
                }
            }
            for value in values {
                let id = cell(value);
                let label = labels.get(&id).map(String::as_str).unwrap_or("Restricted");
                *value = if group_keys {
                    serde_json::json!({"stored_id": id, "label": label})
                } else {
                    Value::String(label.to_owned())
                };
            }
        }
        Ok(names)
    }

    /// Each cell of a column that holds pick-list or closed-enum codes shows
    /// their labels: one code, or several joined by `, `, as a list rollup
    /// draws them. A group key keeps its stored code for drilling in.
    pub(crate) async fn name_codes(
        &self,
        db: &mut Db,
        scope: &Scope,
        columns: &[Column],
        rows: &mut [&mut Vec<Value>],
        group_keys: bool,
    ) -> Outcome<()> {
        let mut lists: BTreeMap<&str, std::collections::HashMap<String, String>> = BTreeMap::new();
        for (i, column) in columns.iter().enumerate() {
            if let Some(list) = picklist(column) {
                if !lists.contains_key(list) {
                    let client = db.get().await.map_err(Error::from)?;
                    let labels = self.picklists.labels(&**client, scope, list).await?;
                    lists.insert(list, labels);
                }
                let labels = &lists[list];
                for row in rows.iter_mut() {
                    let Some(value) = row.get_mut(i) else {
                        continue;
                    };
                    let Value::String(codes) = &*value else {
                        continue;
                    };
                    let label = codes
                        .split(", ")
                        .map(|code| labels.get(code).map_or(code, String::as_str))
                        .collect::<Vec<_>>()
                        .join(", ");
                    *value = if group_keys {
                        json!({"stored_id": codes, "label": label})
                    } else {
                        Value::String(label)
                    };
                }
            } else if closed_enum(column) {
                for row in rows.iter_mut() {
                    let Some(value) = row.get_mut(i) else {
                        continue;
                    };
                    let Value::String(codes) = &*value else {
                        continue;
                    };
                    let label = codes
                        .split(", ")
                        .map(enum_label)
                        .collect::<Vec<_>>()
                        .join(", ");
                    *value = if group_keys {
                        json!({"stored_id": codes, "label": label})
                    } else {
                        Value::String(label)
                    };
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn reference_names_current(
        &self,
        db: &mut Db,
        scope: &Scope,
        names: &[ReferenceName],
    ) -> Outcome<bool> {
        let mut kinds: BTreeMap<&str, Vec<&ReferenceName>> = BTreeMap::new();
        for name in names {
            kinds.entry(&name.kind).or_default().push(name);
        }
        for (kind, names) in kinds {
            for chunk in names.chunks(100) {
                let references: Vec<_> = chunk
                    .iter()
                    .map(|name| bilibi_records::Reference::new(kind, &name.id))
                    .collect();
                let current = self.records.resolve(db, scope, &references).await?;
                if current.len() != chunk.len()
                    || current
                        .iter()
                        .zip(chunk)
                        .any(|(now, before)| now.label != before.label)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}
