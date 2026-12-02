//! Local-name corrections to countries and Admin1 divisions: the one
//! upstream fact a re-import never replaces (`importer`). The write checks
//! `admin.geonames.update` on the sealed scope at the moment of the call.
//! Like the import, it writes the reference table outside mutation capture,
//! as the reference tables are excluded from audit.
use crate::{
    lookup::Geonames,
    model::{Admin1Index, CountryIndex},
    UPDATE,
};
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use tokio_postgres::{GenericClient, Row};

/// Ecto's words for the `name_changeset` refusals.
#[derive(Debug, thiserror::Error)]
pub enum NameWriteError {
    #[error("Not found")]
    NotFound,
    #[error("can't be blank")]
    Blank,
    #[error("must be on one line")]
    Multiline,
    #[error("must not contain a NUL character")]
    Nul,
    #[error("should be at most {0} character(s)")]
    TooLong(usize),
    #[error("Enter a different name.")]
    Unchanged,
    /// Access denied, database and pool failures.
    #[error(transparent)]
    Access(#[from] Error),
}

pub(crate) const MAX_NAME: usize = 255;

pub(crate) fn validated(name: &str, current: Option<&str>) -> Result<String, NameWriteError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NameWriteError::Blank);
    }
    if name.contains(['\r', '\n']) {
        return Err(NameWriteError::Multiline);
    }
    if name.contains('\0') {
        return Err(NameWriteError::Nul);
    }
    if name.chars().count() > MAX_NAME {
        return Err(NameWriteError::TooLong(MAX_NAME));
    }
    if current == Some(name) {
        return Err(NameWriteError::Unchanged);
    }
    Ok(name.to_owned())
}

impl Geonames {
    /// Renames a country by its id; the trimmed name must not be blank. The
    /// updated index row comes back for the screen to show in place.
    pub async fn update_country_name(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
        name: &str,
    ) -> Result<CountryIndex, NameWriteError> {
        let client = db.get().await.map_err(Error::from)?;
        let row = Rename::Country
            .write(&**client, scope, id, None, name)
            .await?;
        Ok(CountryIndex::from_row(&row))
    }

    /// Renames a first-level division by its id, as `update_country_name`.
    pub async fn update_admin1_name(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
        name: &str,
    ) -> Result<Admin1Index, NameWriteError> {
        let client = db.get().await.map_err(Error::from)?;
        let row = Rename::Admin1
            .write(&**client, scope, id, None, name)
            .await?;
        Ok(Admin1Index::from_row(&row))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Rename {
    Country,
    Admin1,
}

impl Rename {
    pub(crate) async fn current(
        self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Option<(String, String)>, NameWriteError> {
        bilibi_authz::authorize_key(sql, scope, UPDATE).await?;
        let query = match self {
            Self::Country => "SELECT iso,country FROM geonames_countries WHERE id=$1",
            Self::Admin1 => "SELECT code,name FROM geonames_admin1 WHERE id=$1",
        };
        Ok(sql
            .query_opt(query, &[&id])
            .await
            .map_err(Error::from)?
            .map(|row| (row.get(0), row.get(1))))
    }

    pub(crate) async fn write(
        self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        previous: Option<&str>,
        name: &str,
    ) -> Result<Row, NameWriteError> {
        bilibi_authz::authorize_key(sql, scope, UPDATE).await?;
        let name = validated(name, None)?;
        let query = match self {
            Self::Country => "UPDATE geonames_countries c SET country=$2, updated_at=now()
                WHERE c.id=$1 AND c.country<>$2 AND ($3::text IS NULL OR c.country=$3)
                RETURNING c.id,c.iso,c.country,c.capital,c.phone,c.currency_code,c.population,c.updated_at",
            Self::Admin1 => "UPDATE geonames_admin1 a SET name=$2, updated_at=now()
                WHERE a.id=$1 AND a.name<>$2 AND ($3::text IS NULL OR a.name=$3)
                RETURNING a.id,a.country_iso,(SELECT c.country FROM geonames_countries c WHERE c.iso=a.country_iso) AS country_name,
                a.code,a.name,a.alt_name,a.updated_at",
        };
        let row = sql
            .query_opt(query, &[&id, &name, &previous])
            .await
            .map_err(Error::from)?;
        if let Some(row) = row {
            return Ok(row);
        }
        let (_, current) = self
            .current(sql, scope, id)
            .await?
            .ok_or(NameWriteError::NotFound)?;
        if previous.is_none_or(|previous| previous == current) && name == current {
            return Err(NameWriteError::Unchanged);
        }
        Err(Error::Conflict.into())
    }
}
