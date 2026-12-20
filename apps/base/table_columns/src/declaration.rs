//! What a list says about its table: which of its columns the page already
//! draws under another name, and which it leaves out, with the reason.
use bilibi_module_registry::{Entry, RegistryError, Result};

pub const TABLES: &str = "base/table_columns.tables";

/// A list's database table. Build it in a `static` with [`crate::table_columns!`].
///
/// Say nothing about an ordinary column: it is offered. Name a column only to
/// word it better, to say a built-in already shows it, or to leave it out.
#[derive(Clone, Copy, Debug)]
pub struct TableColumns {
    pub(crate) table: &'static str,
    pub(crate) key: &'static [&'static str],
    pub(crate) labels: &'static [(&'static str, &'static str)],
    pub(crate) shown: &'static [(&'static str, &'static str)],
    pub(crate) excluded: &'static [(&'static str, &'static str)],
    pub(crate) references: &'static [(&'static str, &'static str)],
    pub(crate) unscoped: Option<&'static str>,
    pub(crate) shared_when: Option<&'static str>,
    pub(crate) viewed_by: &'static [&'static str],
}

impl TableColumns {
    /// `table` is the table each row of the list is one record of. Rows are
    /// matched on its `id` column unless [`TableColumns::key`] names another.
    pub const fn new(table: &'static str) -> Self {
        Self {
            table,
            key: &["id"],
            labels: &[],
            shown: &[],
            excluded: &[],
            references: &[],
            unscoped: None,
            shared_when: None,
            viewed_by: &[],
        }
    }
    /// The unique column the list's keys hold, or the columns that are unique
    /// together beside the tenant; join their values with [`composite`], an
    /// empty one for a column that holds none.
    pub const fn key(self, key: &'static [&'static str]) -> Self {
        Self { key, ..self }
    }
    /// `(column, label)` where the column's own name does not read well.
    pub const fn labels(self, labels: &'static [(&'static str, &'static str)]) -> Self {
        Self { labels, ..self }
    }
    /// `(column, built-in id)` for a column the page draws in a built-in of
    /// another id. One of the same id needs no mention.
    pub const fn shown(self, shown: &'static [(&'static str, &'static str)]) -> Self {
        Self { shown, ..self }
    }
    /// `(column, reason)` for internal keys and secrets. Tenant scoping,
    /// credential names and structured values are already left out for every
    /// table (README, "What is left out").
    pub const fn exclude(self, excluded: &'static [(&'static str, &'static str)]) -> Self {
        Self { excluded, ..self }
    }
    /// `(column, table)` for a column that names another table's record
    /// without a foreign key. Foreign keys are found by themselves.
    pub const fn references(self, references: &'static [(&'static str, &'static str)]) -> Self {
        Self { references, ..self }
    }
    /// Read rows without the reader's tenant predicate, and why that is safe:
    /// an operator's list across tenants, installation-wide reference data, or
    /// a child table without a tenant column whose keys came from the page's
    /// own authorized read. Without this, a table lacking `tenant_id` offers
    /// nothing.
    pub const fn unscoped(self, reason: &'static str) -> Self {
        Self {
            unscoped: Some(reason),
            ..self
        }
    }
    /// The boolean column that says a row belongs to every tenant (a holiday
    /// set the operator keeps for the installation): such a row is read beside
    /// the reader's own.
    pub const fn shared_when(self, column: &'static str) -> Self {
        Self {
            shared_when: Some(column),
            ..self
        }
    }
    /// The permissions to view these records, when the page itself opens under
    /// another one or under any of several: a reader holding none is offered
    /// nothing. Without this, a table in the Grid catalog asks for the
    /// capability the catalog reads it under.
    pub const fn viewed_by(self, capabilities: &'static [&'static str]) -> Self {
        Self {
            viewed_by: capabilities,
            ..self
        }
    }
    pub fn table(&self) -> &'static str {
        self.table
    }
}

/// One key for a table whose rows several columns name together, in the order
/// of [`TableColumns::key`].
pub fn composite(parts: &[&dyn std::fmt::Display]) -> String {
    let parts: Vec<String> = parts.iter().map(ToString::to_string).collect();
    parts.join("\u{1f}")
}

/// A declared table with the name of its static, for the repository's check.
#[derive(Clone, Copy, Debug)]
pub struct Declared {
    pub name: &'static str,
    pub columns: &'static TableColumns,
}

/// Declare a list's table:
///
/// ```ignore
/// bilibi_table_columns::table_columns! { "base/system", static FEEDBACK =
///     TableColumns::new("base_feedback").references(&[("user_id", "users")]);
/// }
/// ```
#[macro_export]
macro_rules! table_columns {
    ($owner:literal, $($vis:vis static $name:ident = $columns:expr;)*) => {$(
        $vis static $name: $crate::TableColumns = $columns;
        $crate::inventory::submit! { $crate::Contribution::new(
            $crate::TABLES, concat!(module_path!(), "::", stringify!($name)),
            $crate::Provenance { module: $owner, source: file!(), line: line!() },
            &$crate::Declared { name: concat!(module_path!(), "::", stringify!($name)), columns: &$name }
        ) }
    )*};
}

/// Every declared table with the module that owns it, in declaration order.
pub fn declared() -> Vec<(&'static str, Declared)> {
    let mut found: Vec<_> = inventory::iter::<bilibi_module_registry::Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == TABLES)
        .filter_map(|entry| Some((entry.provenance.module, *entry.get::<Declared>().ok()?)))
        .collect();
    found.sort_by_key(|(_, declared)| declared.name);
    found
}

/// Shape only. Whether the columns exist is the owning repository's own
/// check (`--example list-columns`), never a reason to refuse the start.
pub(crate) fn validate(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let columns = entry.get::<Declared>()?.columns;
        let reasons = columns.excluded.iter().map(|(_, reason)| *reason);
        if columns.table.is_empty()
            || columns.key.is_empty()
            || reasons
                .chain(columns.unscoped)
                .any(|reason| reason.trim().is_empty())
        {
            return Err(RegistryError::Contribution(format!(
                "{}: a list's table needs a name, a key and a reason for each exclusion",
                entry.id
            )));
        }
    }
    Ok(())
}
