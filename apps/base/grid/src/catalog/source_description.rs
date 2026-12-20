//! PostgreSQL source shape validation and process-wide caching.

use super::CatalogError;
use crate::Source;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_postgres::{types::Type, GenericClient};

/// Static source descriptions contain selected keys and arity, never scope data.
#[derive(Debug)]
pub(crate) struct SourceDescription {
    pub(super) keys: Vec<String>,
    /// For each key, the database table and column it reads unchanged, or
    /// `None` for a computed value.
    origins: Vec<Option<(String, String)>>,
    pub(super) parameters: usize,
}
impl SourceDescription {
    /// The database table and column one selected key reads unchanged.
    pub(crate) fn origin(&self, key: &str) -> Option<(&str, &str)> {
        let index = self.keys.iter().position(|name| name == key)?;
        self.origins[index]
            .as_ref()
            .map(|(table, column)| (table.as_str(), column.as_str()))
    }
    /// Whether any key reads this database table.
    pub(crate) fn reads(&self, table: &str) -> bool {
        self.origins.iter().flatten().any(|(name, _)| name == table)
    }
}
type Description = Arc<SourceDescription>;
type Descriptions = HashMap<(&'static str, bool, bool), Description>;
fn descriptions() -> &'static Mutex<Descriptions> {
    static CACHE: OnceLock<Mutex<Descriptions>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// A static statement's shape, read from the server's description of it
/// (nothing runs) and kept for the process: static SQL has a fixed shape. Every placeholder must be a bigint the grid can bind.
pub(crate) async fn describe_source(
    client: &impl GenericClient,
    what: &str,
    source: &Source,
) -> Result<Description, CatalogError> {
    let cache_key = (source.sql, source.tenant_scoped, source.company_scoped);
    if let Some(keys) = descriptions()
        .lock()
        .ok()
        .and_then(|c| c.get(&cache_key).cloned())
    {
        return Ok(keys);
    }
    let statement = client.prepare(source.sql).await.map_err(|error| {
        CatalogError::Misdeclared(format!("{what}: the server refused the source: {error}"))
    })?;
    let expected = if source.company_scoped {
        3..=3
    } else if source.tenant_scoped {
        1..=2
    } else {
        0..=0
    };
    if !expected.contains(&statement.params().len())
        || statement.params().iter().any(|ty| *ty != Type::INT8)
    {
        return Err(CatalogError::Misdeclared(format!(
            "{what}: a tenant source takes bigint $1 (tenant) and optionally $2 (user), a company source takes $1 (tenant), $2 (user) and $3 (company), and a global source takes none"
        )));
    }
    let relations: Vec<u32> = statement
        .columns()
        .iter()
        .filter_map(|column| column.table_oid())
        .collect();
    let stored = client
        .query(
            "SELECT c.oid, a.attnum, c.relname::text, a.attname::text FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid WHERE c.oid = ANY($1) AND a.attnum > 0",
            &[&relations],
        )
        .await?;
    let origin = |column: &tokio_postgres::Column| {
        let at = (column.table_oid()?, column.column_id()?);
        stored
            .iter()
            .find(|row| (row.get::<_, u32>(0), row.get::<_, i16>(1)) == at)
            .map(|row| (row.get(2), row.get(3)))
    };
    let keys = Arc::new(SourceDescription {
        origins: statement.columns().iter().map(origin).collect(),
        keys: statement
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect(),
        parameters: statement.params().len(),
    });
    if let Ok(mut cache) = descriptions().lock() {
        cache.insert(cache_key, keys.clone());
    }
    Ok(keys)
}
