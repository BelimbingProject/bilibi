//! Linked records for lists that keep their own rows (`base/table_columns`).
//!
//! A list names its database table; the catalog already knows which Grid table
//! holds each referenced record, every link onward from it and who may read
//! what. So "the sender's contact" on the Feedback list is the Users table's
//! own `person` link, walked from the list's `user_id`.
use crate::{catalog::describe_source, lens, query, Catalog, Installed, Lens, QueryError, Table};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_table_columns::{
    Access, Described, Linked, LinkedCells, LinkedRead, Reference, Relations, RelationsProvider,
};
use bilibi_tenancy::Scope;
use bilibi_ui::flex_table::Cell;
use serde_json::Value;
use std::{collections::HashMap, future::Future, pin::Pin};
use tokio_postgres::GenericClient;

/// Links followed past the referenced record. The reference is the first step,
/// so a path is as long as one the catalog walks from a list of its own.
const ONWARD: usize = 2;

/// `catalog` is the one the page being drawn already built, without custom
/// references; without it each call builds its own.
pub(crate) struct GridRelations<'c> {
    pub catalog: Option<&'c Catalog>,
}

type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

impl Relations for GridRelations<'_> {
    fn describe<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
        scope: &'a Scope,
        table: &'a str,
        viewed_by: &'a [&'static str],
        references: &'a [Reference],
    ) -> Answer<'a, Described> {
        Box::pin(async move {
            let installed = crate::installed().map_err(|_| Error::Internal)?;
            let built;
            let catalog = match self.catalog {
                Some(catalog) => catalog,
                None => {
                    built = Catalog::for_scope(client, scope)
                        .await?
                        .without_custom_references();
                    &built
                }
            };
            let mut described = Described::default();
            if !viewable(client, installed, catalog, table, viewed_by).await? {
                described.closed = true;
                return Ok(described);
            }
            restrict(client, installed, catalog, table, &mut described).await?;
            for reference in references {
                let Some(target) = keyed_by(client, catalog, reference).await? else {
                    continue;
                };
                let name = target
                    .label_field()
                    .filter(|field| target.field(field).is_some());
                if name.is_some() {
                    described.named.push(reference.column.clone());
                }
                for column in catalog.candidates(target, &[]) {
                    // The reference column itself already shows the name.
                    if column.depth > ONWARD || Some(column.spec.as_str()) == name {
                        continue;
                    }
                    let path = column.spec.clone();
                    let mut flex =
                        lens::flex_column(&column, Lens::Value).lenses(Lens::Value, &[Lens::Value]);
                    flex.id = format!("{}-{}", reference.column, flex.id);
                    flex.spec = format!("{}.{path}", reference.column);
                    flex.label = format!("{} › {}", reference.label, flex.label);
                    described.linked.push(Linked {
                        column: reference.column.clone(),
                        path,
                        flex,
                    });
                }
            }
            Ok(described)
        })
    }

    fn read<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        read: &'a LinkedRead<'a>,
        display: &'a DisplayContext,
    ) -> Answer<'a, LinkedCells> {
        Box::pin(async move {
            let (root, name) = {
                let client = db.get().await?;
                let catalog = Catalog::for_scope(&**client, scope).await?;
                match keyed_by(&**client, &catalog, read.reference).await? {
                    Some(target) => (
                        target.id(),
                        target
                            .label_field()
                            .filter(|field| read.name && target.field(field).is_some()),
                    ),
                    None => return Ok(LinkedCells::new()),
                }
            };
            let mut specs: Vec<&str> = read.paths.iter().map(String::as_str).collect();
            specs.extend(name.filter(|name| !read.paths.iter().any(|path| path == name)));
            let keys: Vec<Value> = read.keys.iter().cloned().map(Value::String).collect();
            let mut found = LinkedCells::new();
            for page in keys.chunks(query::MAX_ROWS) {
                let projection = match query::project(db, scope, root, page, &specs).await {
                    Ok(projection) => projection,
                    // Access changed since the columns were offered.
                    Err(QueryError::ForbiddenRoot | QueryError::Column(_, _)) => continue,
                    Err(error) => return Err(error.into()),
                };
                for row in projection.rows {
                    let cells: &mut HashMap<String, Cell> = found
                        .entry(crate::page_columns::key_text(&row.key))
                        .or_default();
                    for column in &projection.columns {
                        let value = row.cells.get(&column.id).unwrap_or(&Value::Null);
                        let cell = lens::cell(
                            value,
                            column,
                            None,
                            Lens::Value,
                            lens::Extras::default(),
                            display,
                        );
                        if Some(column.spec.as_str()) == name && !cell.text.is_empty() {
                            cells.insert(String::new(), cell.clone());
                        }
                        cells.insert(column.spec.clone(), cell);
                    }
                }
            }
            Ok(found)
        })
    }

    fn partial(&self, kind: &str, value: &str) -> String {
        bilibi_authz::fields::partial(kind, value)
    }
}

/// Whether this reader may view the records a list's stored table holds: under
/// the permissions its declaration names, or else the ones the catalog reads
/// that table under. A table outside the catalog has only its page's own gate.
async fn viewable(
    client: &impl GenericClient,
    installed: &Installed,
    catalog: &Catalog,
    table: &str,
    viewed_by: &[&str],
) -> Result<bool> {
    if !viewed_by.is_empty() {
        return Ok(catalog.holds_any(viewed_by));
    }
    let mut listed = false;
    for (id, grid) in installed.map() {
        let Some(key) = grid.field(grid.key()) else {
            continue;
        };
        let source = describe_source(client, id, &grid.source()).await?;
        if source
            .origin(key.source_key())
            .is_some_and(|(from, _)| from == table)
        {
            if grid
                .required_capabilities()
                .all(|key| catalog.holds_any(&[key]))
            {
                return Ok(true);
            }
            listed = true;
        }
    }
    Ok(!listed)
}

/// The readable Grid table whose rows are the referenced table's, by its key.
async fn keyed_by<'a>(
    client: &impl GenericClient,
    catalog: &'a Catalog,
    reference: &Reference,
) -> Result<Option<&'a Table>> {
    for table in catalog.tables() {
        let Some(key) = table.field(table.key()) else {
            continue;
        };
        let source = describe_source(client, table.id(), &table.source()).await?;
        if source.origin(key.source_key()) == Some((&reference.table, &reference.key)) {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// What the Grid table of a list's rows already offers of its stored table.
pub(crate) struct Covered {
    /// The columns behind its visible fields.
    pub fields: Vec<String>,
    /// The columns its own links start from.
    pub links: Vec<String>,
}
pub(crate) async fn covered(
    client: &impl GenericClient,
    grid: &Table,
    table: &str,
) -> Result<Covered> {
    let source = describe_source(client, grid.id(), &grid.source()).await?;
    let stored = |keep: &dyn Fn(&crate::Field) -> bool| {
        grid.fields()
            .iter()
            .filter(|field| keep(field))
            .filter_map(|field| source.origin(field.source_key()))
            .filter(|(from, _)| *from == table)
            .map(|(_, column)| column.to_owned())
            .collect()
    };
    Ok(Covered {
        fields: stored(&|field| !field.hidden),
        links: stored(&|field| grid.links().iter().any(|link| link.starts_at(field.id))),
    })
}

/// Field restrictions name Grid fields; a list reads stored columns. Follow
/// each restricted field to the column its source reads. One computed from a
/// column of another name cannot be followed, so the table then offers
/// nothing rather than a value an operator withheld.
async fn restrict(
    client: &impl GenericClient,
    installed: &Installed,
    catalog: &Catalog,
    table: &str,
    described: &mut Described,
) -> Result<()> {
    for (id, restrictions) in catalog.restrictions() {
        let Some(grid) = installed.table(id) else {
            continue;
        };
        let source = describe_source(client, id, &grid.source()).await?;
        if !source.reads(table) {
            continue;
        }
        let withheld = restrictions
            .withheld
            .iter()
            .map(|field| (*field, Access::Withheld));
        let masked = restrictions
            .masked
            .iter()
            .map(|(field, kind)| (field.as_str(), Access::Masked(kind)));
        // Withheld last: it wins where two tables read one column.
        for (field, access) in masked.chain(withheld) {
            let Some(field) = grid.field(field) else {
                continue;
            };
            match source.origin(field.source_key()) {
                Some((from, column)) if from == table => {
                    let entry = described
                        .restricted
                        .entry(column.to_owned())
                        .or_insert(access);
                    if access == Access::Withheld {
                        *entry = access;
                    }
                }
                Some(_) => {}
                None => described.unknown = true,
            }
        }
    }
    Ok(())
}

inventory::submit! { bilibi_module_registry::Contribution::new(
    bilibi_table_columns::RELATIONS, "base/grid",
    bilibi_module_registry::Provenance { module: "base/grid", source: file!(), line: line!() },
    &RelationsProvider(&GridRelations { catalog: None }),
) }
