//! The seams this module reads other owners through: Base Grid for linked
//! records and field restrictions, and each table's owner for its records'
//! names. Neither is imported, so every Base list can use this module.
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_module_registry::{Contribution, Entry, RegistryError};
use bilibi_tenancy::{ProofFuture, ReadClient, Scope};
use bilibi_ui::flex_table::{Cell, FlexColumn};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::OnceLock,
};

pub const RELATIONS: &str = "base/table_columns.relations";
pub const OWNED: &str = "base/table_columns.owned";

pub type RelationsFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// A column holding another table's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub column: String,
    pub table: String,
    /// The column of `table` it names.
    pub key: String,
    /// What the list calls it ("Sent by"): the first step of a linked path.
    pub label: String,
}

/// What a role's field restriction does to a column of the list's own table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Withheld,
    /// Shown as a partial value of this personal kind.
    Masked(&'static str),
}

/// What one reader may see around a table.
#[derive(Debug, Default)]
pub struct Described {
    /// Restricted columns of the table itself. Absent means unrestricted.
    pub restricted: BTreeMap<String, Access>,
    /// A restriction whose stored column cannot be told: offer nothing.
    pub unknown: bool,
    /// The reader may not view this table's records: offer nothing.
    pub closed: bool,
    /// Columns of linked records, by path: `user_id.person.email`.
    pub linked: Vec<Linked>,
    /// The reference columns whose records Grid can name for this reader.
    pub named: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Linked {
    /// The list's own column the path starts at.
    pub column: String,
    /// The path from the linked record.
    pub path: String,
    /// `spec` is `<column>.<path>`.
    pub flex: FlexColumn,
}

/// Linked records to read: the keys in one reference column, and their paths.
/// `name` asks for each record's own name too, returned under the empty path.
pub struct LinkedRead<'a> {
    pub reference: &'a Reference,
    pub keys: Vec<String>,
    pub paths: Vec<String>,
    pub name: bool,
}
/// Cells by record key, then by path.
pub type LinkedCells = HashMap<String, HashMap<String, Cell>>;

/// Base Grid's half: its catalog holds every link between records, the
/// capability each record is read under and every field restriction.
pub trait Relations: Send + Sync {
    /// `viewed_by` names the permissions of which one opens the table's
    /// records; empty leaves it to the capability the catalog reads them under.
    fn describe<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
        scope: &'a Scope,
        table: &'a str,
        viewed_by: &'a [&'static str],
        references: &'a [Reference],
    ) -> RelationsFuture<'a, Described>;
    /// Reads under the reader's grants, reach, restrictions and tenant. A
    /// record the reader may not read is simply absent.
    fn read<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        read: &'a LinkedRead<'a>,
        display: &'a DisplayContext,
    ) -> RelationsFuture<'a, LinkedCells>;
    /// The partial value of one personal kind.
    fn partial(&self, kind: &str, value: &str) -> String;
}

/// The payload Base Grid contributes to [`RELATIONS`].
pub struct RelationsProvider(pub &'static dyn Relations);

/// What a table's owner says once, for every list of its records and every
/// list that refers to them. Contribute it with [`crate::owned_table!`].
pub struct OwnedTable {
    pub(crate) table: &'static str,
    pub(crate) name: Option<NameSource>,
    pub(crate) labels: &'static [(&'static str, &'static str)],
    pub(crate) excluded: &'static [(&'static str, &'static str)],
}
impl OwnedTable {
    pub const fn new(table: &'static str) -> Self {
        Self {
            table,
            name: None,
            labels: &[],
            excluded: &[],
        }
    }
    /// How a record is named where another list refers to it, for a table
    /// outside the Grid catalog or a reader who may not list it.
    pub const fn named(mut self, source: NameSource) -> Self {
        self.name = Some(source);
        self
    }
    /// `(column, label)` where the column's own name does not read well.
    pub const fn labels(mut self, labels: &'static [(&'static str, &'static str)]) -> Self {
        self.labels = labels;
        self
    }
    /// `(column, reason)` for a column no list offers.
    pub const fn exclude(mut self, excluded: &'static [(&'static str, &'static str)]) -> Self {
        self.excluded = excluded;
        self
    }
}
#[derive(Clone, Copy)]
pub enum NameSource {
    /// A column of the table, read with the tenant predicate when the table
    /// has one. Use it only for names any reader of a referring list may see.
    Column(&'static str),
    /// The owner's own read, for a rule a column cannot state.
    Read(NamesRead),
}
pub type NamesRead = for<'a> fn(
    &'a dyn ReadClient,
    &'a Scope,
    &'a [String],
) -> ProofFuture<'a, HashMap<String, String>>;

fn contributions(consumer: &'static str) -> impl Iterator<Item = &'static Contribution> {
    inventory::iter::<Contribution>
        .into_iter()
        .filter(move |entry| entry.consumer == consumer)
}
pub(crate) fn provider() -> Option<&'static dyn Relations> {
    contributions(RELATIONS)
        .find_map(|entry| entry.get::<RelationsProvider>().ok())
        .map(|provider| provider.0)
}
pub(crate) fn owned(table: &str) -> Option<&'static OwnedTable> {
    static TABLES: OnceLock<HashMap<&'static str, &'static OwnedTable>> = OnceLock::new();
    TABLES
        .get_or_init(|| {
            contributions(OWNED)
                .filter_map(|entry| entry.get::<OwnedTable>().ok())
                .map(|owned| (owned.table, owned))
                .collect()
        })
        .get(table)
        .copied()
}

pub(crate) fn validate_provider(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    if entries.len() > 1 {
        return Err(RegistryError::Contribution(
            "one module answers for linked records".into(),
        ));
    }
    for entry in entries {
        entry.get::<RelationsProvider>()?;
    }
    Ok(())
}
pub(crate) fn validate_owned(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let owned = entry.get::<OwnedTable>()?;
        if !seen.insert(owned.table) {
            return Err(RegistryError::Contribution(format!(
                "{}: another module already speaks for the table {}",
                entry.id, owned.table
            )));
        }
        if owned
            .excluded
            .iter()
            .any(|(_, reason)| reason.trim().is_empty())
        {
            return Err(RegistryError::Contribution(format!(
                "{}: an excluded column needs its reason",
                entry.id
            )));
        }
    }
    Ok(())
}

/// Read names through the owner's contribution.
pub(crate) async fn read_names(
    db: &Db,
    scope: &Scope,
    reference: &Reference,
    keys: &[String],
) -> Result<HashMap<String, String>> {
    let Some((owned, source)) = owned(&reference.table).and_then(|o| Some((o, o.name?))) else {
        return Ok(HashMap::new());
    };
    let client: &tokio_postgres::Client = db.get().await?;
    match source {
        NameSource::Read(read) => Ok(read(client, scope, keys).await?),
        NameSource::Column(column) => {
            let Some(schema) = crate::schema::read(client, owned.table).await? else {
                return Err(Error::Internal);
            };
            schema
                .names(client, scope, &reference.key, column, keys)
                .await
        }
    }
}

/// The names of `table`'s records this reader may know, by `id`, for a page
/// that holds their ids and no list: a change in History. The Grid catalog
/// answers first, under the reader's own permissions; the table's owner names
/// the rest ([`OwnedTable::named`]). A record neither names is absent.
pub async fn record_names(
    db: &mut Db,
    scope: &Scope,
    table: &str,
    ids: &[String],
) -> Result<HashMap<String, String>> {
    let reference = Reference {
        column: "id".into(),
        table: table.to_owned(),
        key: "id".into(),
        label: String::new(),
    };
    let mut names = HashMap::new();
    if let Some(provider) = provider() {
        let display = crate::display::context(db.get().await?, scope).await?;
        let read = LinkedRead {
            reference: &reference,
            keys: ids.to_vec(),
            paths: Vec::new(),
            name: true,
        };
        for (id, cells) in provider.read(db, scope, &read, &display).await? {
            if let Some(cell) = cells.get("").filter(|cell| !cell.text.is_empty()) {
                names.insert(id, cell.text.clone());
            }
        }
    }
    let rest: Vec<String> = ids
        .iter()
        .filter(|id| !names.contains_key(*id))
        .cloned()
        .collect();
    if !rest.is_empty() {
        names.extend(read_names(db, scope, &reference, &rest).await?);
    }
    Ok(names)
}

/// Speak for a table the module owns:
///
/// ```ignore
/// bilibi_table_columns::owned_table! { "base/watchers",
///     OwnedTable::new("base_watchers").named(NameSource::Column("name"))
/// }
/// ```
#[macro_export]
macro_rules! owned_table {
    ($owner:literal, $owned:expr) => {
        $crate::inventory::submit! { $crate::Contribution::new(
            $crate::OWNED, concat!(module_path!(), ":", line!()),
            $crate::Provenance { module: $owner, source: file!(), line: line!() },
            &$owned
        ) }
    };
}
