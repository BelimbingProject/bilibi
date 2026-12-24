//! Offering a table's columns and loading the ones a person added.
use crate::{
    cells,
    declaration::TableColumns,
    relations::{self, Access, LinkedCells, LinkedRead, Reference, Relations},
    schema::{self, Schema, Stored, TENANT},
    sensitive::{Mask, SensitiveColumns},
};
use bilibi_database::{Db, Result};
use bilibi_datetime::DisplayContext;
use bilibi_module_registry::server_log;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::{Cell, ColumnType, FlexColumn},
    list_columns::{flex_column, BuiltinColumn},
    ListColumns,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::OnceLock,
};

/// Name segments of keys only the program compares.
const INTERNAL: [&str; 3] = ["digest", "fingerprint", "idempotency"];

/// Where one database column stands, for the repository's own check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Offered under this label, unless the page already draws it.
    Offered(String),
    /// Always drawn by this built-in of the page.
    Shown(&'static str),
    Excluded(String),
}

/// The columns one reader may add to one list right now.
pub struct Offers {
    table: &'static TableColumns,
    schema: Option<Schema>,
    own: Vec<Own>,
    references: Vec<Reference>,
    linked: Vec<relations::Linked>,
    named: Vec<String>,
}
struct Own {
    name: String,
    ty: ColumnType,
    mask: Option<&'static str>,
    flex: FlexColumn,
}

fn sensitive() -> &'static SensitiveColumns {
    static RULES: OnceLock<SensitiveColumns> = OnceLock::new();
    RULES.get_or_init(SensitiveColumns::from_inventory)
}

/// Boxed, so a page's own borrowed records never reach the future.
pub type Loading<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

impl TableColumns {
    /// Offer the table's other columns on a `ListColumns` list and load the
    /// ones it shows, for the rows with these keys. Call it on every render,
    /// also with no rows, once the page knows its records; then
    /// `ListColumns::apply_to` puts columns, offers and cells on the table:
    ///
    /// ```ignore
    /// FEEDBACK.load(db, scope, &mut self.columns, entries.iter().map(|entry| entry.id)).await?;
    /// let mut table = FlexTable::new("feedback-table", self.columns.flex_columns(), rows);
    /// self.columns.apply_to(&mut table);
    /// ```
    pub fn load<'a, K: ToString>(
        &'static self,
        db: &'a mut Db,
        scope: &'a Scope,
        columns: &'a mut ListColumns,
        keys: impl IntoIterator<Item = K>,
    ) -> Loading<'a> {
        let pairs = keys
            .into_iter()
            .map(|key| (key.to_string(), key.to_string()))
            .collect();
        Box::pin(self.read_into(db, scope, columns, pairs))
    }

    /// [`TableColumns::load`] for rows whose `FlexRow` key is not the table's:
    /// pairs of the row's key and the table's.
    pub fn load_keyed<'a>(
        &'static self,
        db: &'a mut Db,
        scope: &'a Scope,
        columns: &'a mut ListColumns,
        keys: impl IntoIterator<Item = (String, String)>,
    ) -> Loading<'a> {
        Box::pin(self.read_into(db, scope, columns, keys.into_iter().collect()))
    }

    async fn read_into(
        &'static self,
        db: &mut Db,
        scope: &Scope,
        columns: &mut ListColumns,
        pairs: Vec<(String, String)>,
    ) -> Result<()> {
        let drawn: Vec<String> = columns.builtins().iter().map(|b| b.id.clone()).collect();
        let offers = self.offers(db.get().await?, scope, &drawn).await?;
        columns.set_offers(offers.columns());
        let wanted: Vec<String> = columns
            .visible_ids()
            .into_iter()
            .map(str::to_owned)
            .collect();
        if !offers.any(&wanted) {
            return Ok(());
        }
        let mut keys: Vec<String> = pairs.iter().map(|(_, key)| key.clone()).collect();
        keys.sort_unstable();
        keys.dedup();
        let display = crate::display::context(db.get().await?, scope).await?;
        let cells = offers.load(db, scope, &wanted, &keys, &display).await?;
        columns.set_cells(
            pairs
                .into_iter()
                .filter_map(|(row, key)| Some((row, cells.get(&key)?.clone())))
                .collect(),
        );
        Ok(())
    }

    /// What the list may offer this reader beside the built-ins it draws
    /// (`drawn`, by id). A table the database does not have, or one without a
    /// tenant column that does not say why, offers nothing and is logged: a
    /// wrong declaration must not stop a page.
    pub async fn offers(
        &'static self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        drawn: &[String],
    ) -> Result<Offers> {
        self.offers_by(relations::provider(), client, scope, drawn)
            .await
    }

    /// [`Self::offers`] for a caller that already holds what `relations`
    /// would read again: Base Grid passes the catalog of the page it draws.
    pub async fn offers_by(
        &'static self,
        relations: Option<&dyn Relations>,
        client: &tokio_postgres::Client,
        scope: &Scope,
        drawn: &[String],
    ) -> Result<Offers> {
        let mut offers = Offers {
            table: self,
            schema: None,
            own: Vec::new(),
            references: Vec::new(),
            linked: Vec::new(),
            named: Vec::new(),
        };
        let schema = schema::read(client, self.table).await?;
        let Some(schema) = schema.filter(|schema| {
            self.key.iter().all(|key| schema.column(key).is_some())
                && self
                    .shared_when
                    .is_none_or(|column| schema.column(column).is_some())
                && (self.unscoped.is_some() || schema.column(TENANT).is_some())
        }) else {
            server_log!(
                Warning,
                "table columns: {} offers nothing: no such table, key or tenant column",
                self.table
            );
            return Ok(offers);
        };
        let Some(provider) = relations else {
            server_log!(
                Warning,
                "table columns: nothing answers for field restrictions"
            );
            return Ok(offers);
        };
        let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        let open: Vec<(&Stored, ColumnType)> = schema
            .columns
            .iter()
            .filter_map(|column| match self.exclusion(column, &names) {
                None => Some((column, column.ty()?)),
                Some(_) => None,
            })
            .collect();
        let labels = self.headings(&open);
        offers.references = open
            .iter()
            .filter_map(|(column, _)| {
                let (table, key) = self.target(column)?;
                Some(Reference {
                    column: column.name.clone(),
                    table,
                    key,
                    label: labels[&column.name].clone(),
                })
            })
            .collect();
        let described = provider
            .describe(
                client,
                scope,
                self.table,
                self.viewed_by,
                &offers.references,
            )
            .await?;
        if described.closed || described.unknown {
            offers.references.clear();
            return Ok(offers);
        }
        offers
            .references
            .retain(|reference| !described.restricted.contains_key(&reference.column));
        offers.linked = described
            .linked
            .into_iter()
            .filter(|linked| !described.restricted.contains_key(&linked.column))
            .collect();
        offers.named = described.named;
        for (column, ty) in open {
            let mask = match described.restricted.get(&column.name) {
                Some(Access::Withheld) => continue,
                Some(Access::Masked(kind)) => Some(*kind),
                None => None,
            };
            let by = self.shown_by(&column.name).unwrap_or(&column.name);
            if drawn.iter().any(|id| id == by) {
                continue;
            }
            let refers = offers.references.iter().any(|r| r.column == column.name);
            let ty = if refers { ColumnType::String } else { ty };
            let mut builtin = BuiltinColumn::new(&column.name, &labels[&column.name])
                .grid_field(format!("{}.{}", self.table, column.name));
            builtin.kind = ty;
            builtin.align_right = matches!(
                ty,
                ColumnType::Integer | ColumnType::Decimal | ColumnType::Float
            ) && !self.key.contains(&column.name.as_str());
            offers.own.push(Own {
                name: column.name.clone(),
                ty,
                mask,
                flex: flex_column(&builtin).kind(bilibi_ui::flex_table::ColumnKind::Field),
            });
        }
        offers.schema = Some(schema);
        Ok(offers)
    }

    /// The names of the records these columns refer to, by row key and then
    /// column, for a page that draws the column itself. A column of no
    /// reference, or one restricted for this reader, has none.
    pub async fn names(
        &'static self,
        db: &mut Db,
        scope: &Scope,
        columns: &[&str],
        keys: &[String],
    ) -> Result<HashMap<String, BTreeMap<String, String>>> {
        let offers = self.offers(db.get().await?, scope, &[]).await?;
        let wanted: Vec<String> = offers
            .references
            .iter()
            .map(|reference| reference.column.clone())
            .filter(|column| columns.contains(&column.as_str()))
            .collect();
        let display = crate::display::context(db.get().await?, scope).await?;
        let cells = offers.load(db, scope, &wanted, keys, &display).await?;
        Ok(cells
            .into_iter()
            .map(|(row, cells)| {
                let named = cells.into_iter().map(|(column, cell)| (column, cell.text));
                (row, named.filter(|(_, name)| !name.is_empty()).collect())
            })
            .collect())
    }

    /// Where every column of the table stands, and any name in the
    /// declaration the table does not have. For the repository's own check.
    pub async fn coverage(
        &self,
        client: &impl tokio_postgres::GenericClient,
    ) -> Result<std::result::Result<BTreeMap<String, Coverage>, String>> {
        let Some(schema) = schema::read(client, self.table).await? else {
            return Ok(Err(format!("{}: no such table", self.table)));
        };
        let (labels, excluded) = relations::owned(self.table)
            .map_or((&[][..], &[][..]), |owned| (owned.labels, owned.excluded));
        let named = [
            self.labels,
            self.shown,
            self.excluded,
            self.references,
            labels,
            excluded,
        ]
        .into_iter()
        .flatten()
        .map(|(column, _)| *column)
        .chain(self.key.iter().copied())
        .chain(self.shared_when);
        for column in named {
            if schema.column(column).is_none() {
                return Ok(Err(format!("{}: no column {column}", self.table)));
            }
        }
        if self.unscoped.is_none() && schema.column(TENANT).is_none() {
            return Ok(Err(format!(
                "{}: no tenant column; say why reading by key is safe with unscoped()",
                self.table
            )));
        }
        let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        let open: Vec<(&Stored, ColumnType)> = schema
            .columns
            .iter()
            .filter(|column| self.exclusion(column, &names).is_none())
            .filter_map(|column| Some((column, column.ty()?)))
            .collect();
        let labels = self.headings(&open);
        Ok(Ok(schema
            .columns
            .iter()
            .map(|column| {
                let coverage = match self.exclusion(column, &names) {
                    Some(reason) => Coverage::Excluded(reason.to_owned()),
                    None => self.shown_by(&column.name).map_or_else(
                        || Coverage::Offered(labels[&column.name].clone()),
                        Coverage::Shown,
                    ),
                };
                (column.name.clone(), coverage)
            })
            .collect()))
    }

    fn shown_by(&self, column: &str) -> Option<&'static str> {
        lookup(self.shown, column)
    }

    /// Why a column is never offered, for any reader.
    fn exclusion(&self, column: &Stored, names: &[&str]) -> Option<&'static str> {
        let owned = relations::owned(self.table).map_or(&[][..], |owned| owned.excluded);
        if let Some(reason) =
            lookup(self.excluded, &column.name).or_else(|| lookup(owned, &column.name))
        {
            return Some(reason);
        }
        if column.name == TENANT && self.unscoped.is_none() {
            return Some("Every row is the reader's own tenant's");
        }
        let boolean = column.ty() == Some(ColumnType::Boolean);
        if sensitive().mask(self.table, &column.name, boolean, names) != Mask::Clear {
            return Some("Holds a secret");
        }
        if column.name.ends_with("session_id") {
            return Some("Names a live sign-in");
        }
        if column.name.split('_').any(|word| INTERNAL.contains(&word)) {
            return Some("An internal key of the program");
        }
        if column.name == "job_id" {
            return Some("The background queue's own number");
        }
        if column.ty().is_none() {
            return Some("Structured or binary value; the record's own page reads it");
        }
        None
    }

    fn target(&self, column: &Stored) -> Option<(String, String)> {
        lookup(self.references, &column.name)
            .map(|table| (table.to_owned(), "id".to_owned()))
            .or_else(|| column.target.clone())
    }

    /// A heading per column; two that would read alike keep their whole names.
    fn headings(&self, columns: &[(&Stored, ColumnType)]) -> HashMap<String, String> {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let owned = relations::owned(self.table).map_or(&[][..], |owned| owned.labels);
        let worded = |name: &str| lookup(self.labels, name).or_else(|| lookup(owned, name));
        let short = |name: &str| worded(name).map_or_else(|| cells::heading(name), str::to_owned);
        for (column, _) in columns {
            *seen.entry(short(&column.name)).or_default() += 1;
        }
        columns
            .iter()
            .map(|(column, _)| {
                let label = short(&column.name);
                let own = worded(&column.name).is_some();
                let label = if seen[&label] > 1 && !own {
                    cells::long_heading(&column.name)
                } else {
                    label
                };
                (column.name.clone(), label)
            })
            .collect()
    }
}

fn lookup(pairs: &'static [(&'static str, &'static str)], name: &str) -> Option<&'static str> {
    pairs
        .iter()
        .find(|(column, _)| *column == name)
        .map(|(_, value)| *value)
}

impl Offers {
    /// The offers as `FlexTable` takes them: the table's own columns first,
    /// then the linked records'.
    pub fn columns(&self) -> Vec<FlexColumn> {
        self.own
            .iter()
            .map(|own| own.flex.clone())
            .chain(self.linked.iter().map(|linked| linked.flex.clone()))
            .collect()
    }

    /// Leaves out the records these columns refer to, for a list that offers
    /// them another way. The columns themselves stay.
    pub fn without_links(mut self, columns: &[String]) -> Self {
        self.linked
            .retain(|linked| !columns.contains(&linked.column));
        self
    }

    /// Whether the list shows any column offered here.
    fn any(&self, wanted: &[String]) -> bool {
        let specs = self.own.iter().map(|own| &own.flex.spec);
        specs
            .chain(self.linked.iter().map(|linked| &linked.flex.spec))
            .any(|spec| wanted.contains(spec))
    }

    /// The added columns' cells for the page's rows, by row key and column
    /// id. `wanted` is the specs the list shows; a spec not offered to this
    /// reader reads nothing.
    pub async fn load(
        &self,
        db: &mut Db,
        scope: &Scope,
        wanted: &[String],
        keys: &[String],
        display: &DisplayContext,
    ) -> Result<HashMap<String, BTreeMap<String, Cell>>> {
        let mut out: HashMap<String, BTreeMap<String, Cell>> = HashMap::new();
        let shown = |spec: &str| wanted.iter().any(|wanted| wanted == spec);
        let own: Vec<&Own> = self
            .own
            .iter()
            .filter(|own| shown(&own.flex.spec))
            .collect();
        let linked: Vec<&relations::Linked> =
            self.linked.iter().filter(|l| shown(&l.flex.spec)).collect();
        let (Some(schema), Some(provider)) = (&self.schema, relations::provider()) else {
            return Ok(out);
        };
        let key: Vec<&Stored> = self
            .table
            .key
            .iter()
            .filter_map(|key| schema.column(key))
            .collect();
        if keys.is_empty() || (own.is_empty() && linked.is_empty()) {
            return Ok(out);
        }
        // The table's own values, and the keys its wanted references hold.
        let followed: Vec<&Reference> = self
            .references
            .iter()
            .filter(|reference| {
                own.iter().any(|own| own.name == reference.column)
                    || linked.iter().any(|l| l.column == reference.column)
            })
            .collect();
        let names: BTreeSet<&str> = own
            .iter()
            .map(|own| own.name.as_str())
            .chain(followed.iter().map(|reference| reference.column.as_str()))
            .collect();
        let read: Vec<&Stored> = names
            .iter()
            .filter_map(|name| schema.column(name))
            .collect();
        let tenant = self.table.unscoped.is_none().then(|| scope.tenant());
        let stored = schema
            .rows(
                &**db.get().await?,
                tenant,
                self.table.shared_when,
                &key,
                &read,
                keys,
            )
            .await?;
        let at = |name: &str| read.iter().position(|column| column.name == name);

        let mut records: HashMap<&str, LinkedCells> = HashMap::new();
        for reference in &followed {
            let Some(index) = at(&reference.column) else {
                continue;
            };
            let held: BTreeSet<String> = stored
                .iter()
                .filter_map(|(_, values)| cells::key_text(&values[index]))
                .collect();
            if held.is_empty() {
                continue;
            }
            let wants_name = own.iter().any(|own| own.name == reference.column);
            let by_grid = self.named.contains(&reference.column);
            let request = LinkedRead {
                reference,
                keys: held.into_iter().collect(),
                paths: linked
                    .iter()
                    .filter(|l| l.column == reference.column)
                    .map(|l| l.path.clone())
                    .collect(),
                name: wants_name && by_grid,
            };
            let mut found = if request.name || !request.paths.is_empty() {
                provider.read(db, scope, &request, display).await?
            } else {
                LinkedCells::new()
            };
            if wants_name {
                let unnamed: Vec<String> = request
                    .keys
                    .iter()
                    .filter(|key| !found.get(*key).is_some_and(|cells| cells.contains_key("")))
                    .cloned()
                    .collect();
                if !unnamed.is_empty() {
                    for (key, name) in relations::read_names(db, scope, reference, &unnamed).await?
                    {
                        found
                            .entry(key)
                            .or_default()
                            .insert(String::new(), Cell::text(name));
                    }
                }
            }
            records.insert(&reference.column, found);
        }

        for (row, values) in &stored {
            let cells = out.entry(row.clone()).or_default();
            let record = |column: &str| {
                let held = cells::key_text(&values[at(column)?])?;
                records.get(column)?.get(&held)
            };
            for own in &own {
                let Some(index) = at(&own.name) else { continue };
                let cell = record(&own.name)
                    .and_then(|found| found.get(""))
                    .cloned()
                    .unwrap_or_else(|| match own.mask {
                        None => cells::cell(&values[index], own.ty, display),
                        Some(kind) => Cell::text(
                            cells::key_text(&values[index])
                                .map(|text| provider.partial(kind, &text))
                                .unwrap_or_default(),
                        ),
                    });
                cells::put(cells, &own.flex.id, cell);
            }
            for linked in &linked {
                if let Some(cell) = record(&linked.column).and_then(|f| f.get(&linked.path)) {
                    cells::put(cells, &linked.flex.id, cell.clone());
                }
            }
        }
        Ok(out)
    }
}
