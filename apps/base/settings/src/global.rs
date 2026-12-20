//! Ambient global-scope reads for consumers that have no session.
use super::{Resolved, ScopeKind, Settings, StorageScope};
use crate::Definition;
use bilibi_database::{Error, Result};
use bilibi_tenancy::ReadClient;
use serde_json::Value;
use tokio_postgres::{types::ToSql, Row};

const GLOBAL_SCOPE: &str = "tenant_id=0 AND scope_type='global' AND scope_id=0";

fn global_value(definition: &Definition, value: Option<Value>, encrypted: bool) -> Result<Value> {
    if encrypted {
        return Err(Error::Invalid);
    }
    match value {
        Some(value) if definition.validate(&value).is_ok() => Ok(value),
        Some(_) => Err(Error::Invalid),
        None => Ok((definition.default)()),
    }
}

impl Settings {
    /// Ambient read of one non-secret, global-scope value for consumers that
    /// have no session, such as signed links and workers. Encrypted definitions,
    /// runtime claims and keys that cannot hold a global value refuse: a secret
    /// needs an explicit, authorized `get`.
    pub async fn get_global(&self, client: &dyn ReadClient, key: &str) -> Result<Value> {
        Ok(self.get_global_resolved(client, key).await?.value)
    }

    /// [`Self::get_global`] with the source and override facts retained. Use
    /// this when a consumer supplies its own default unless the operator has
    /// stored an explicit global value.
    pub async fn get_global_resolved(
        &self,
        client: &dyn ReadClient,
        key: &str,
    ) -> Result<Resolved> {
        let definition = self.global_definition(key)?;
        let row = client
            .query_opt(
                &format!(
                    "SELECT value,is_encrypted FROM base_settings WHERE key=$1 AND {GLOBAL_SCOPE}"
                ),
                &[&key],
            )
            .await?;
        let scope = StorageScope {
            kind: ScopeKind::Global,
            tenant: 0,
            id: 0,
        };
        match row {
            Some(row) => Ok(Resolved {
                value: global_value(definition, row.get("value"), row.get("is_encrypted"))?,
                source: Some(scope),
                overridden: true,
                encrypted: false,
            }),
            None => Ok(Resolved {
                value: global_value(definition, None, false)?,
                source: None,
                overridden: false,
                encrypted: false,
            }),
        }
    }

    /// Read a single-row SELECT and a non-secret global setting in one snapshot.
    /// Pass a trusted, caller-owned SELECT and bind input through `params`.
    /// These arguments keep their original positions.
    /// A setting value error is returned separately for rows that do not use it.
    pub async fn get_global_with_row(
        &self,
        client: &dyn ReadClient,
        key: &str,
        select: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<(Row, Result<Value>)>> {
        let definition = self.global_definition(key)?;
        let mut args = params.to_vec();
        args.push(&key);
        let index = args.len();
        let row = client
            .query_opt(
                &format!(
                    "SELECT snapshot.*, setting.setting_value, setting.setting_encrypted
                     FROM ({select}) AS snapshot
                     LEFT JOIN (
                         SELECT CASE WHEN NOT is_encrypted THEN value END AS setting_value,
                                is_encrypted AS setting_encrypted
                         FROM base_settings WHERE key=${index} AND {GLOBAL_SCOPE}
                     ) AS setting ON true"
                ),
                &args,
            )
            .await?;
        Ok(row.map(|row| {
            let value = global_value(
                definition,
                row.get(row.len() - 2),
                row.get::<_, Option<bool>>(row.len() - 1).unwrap_or(false),
            );
            (row, value)
        }))
    }

    fn global_definition(&self, key: &str) -> Result<&Definition> {
        self.definitions
            .lookup(key)?
            .setting
            .definition()
            .filter(|d| !d.encrypted && d.scopes.contains(&ScopeKind::Global))
            .ok_or(Error::Invalid)
    }
    /// Ambient read of several non-secret, global-scope values in one query.
    /// Follows the same validation rules as [`Settings::get_global`].
    pub async fn get_globals(
        &self,
        client: &dyn ReadClient,
        keys: &[&str],
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        Ok(self
            .get_versioned_globals(client, keys)
            .await?
            .into_iter()
            .map(|(key, (value, _))| (key, value))
            .collect())
    }

    /// Ambient global read with row versions for detecting changes after review.
    /// A value supplied by the declared default has no row version.
    pub async fn get_versioned_globals(
        &self,
        client: &dyn ReadClient,
        keys: &[&str],
    ) -> Result<std::collections::BTreeMap<String, (Value, Option<i64>)>> {
        if keys.len() > 512 {
            return Err(Error::Invalid);
        }
        let mut defs = Vec::with_capacity(keys.len());
        for key in keys {
            let definition = self.global_definition(key)?;
            defs.push((*key, definition));
        }
        let rows = if keys.is_empty() {
            Vec::new()
        } else {
            client
                .query(
                    &format!("SELECT key,value,is_encrypted,xmin::text::bigint AS version FROM base_settings WHERE key=ANY($1) AND {GLOBAL_SCOPE}"),
                    &[&keys],
                )
                .await?
        };
        let mut out = std::collections::BTreeMap::new();
        for (key, definition) in defs {
            let found = rows.iter().find(|row| row.get::<_, &str>("key") == key);
            let value = match found {
                Some(row) => global_value(definition, row.get("value"), row.get("is_encrypted")),
                None => global_value(definition, None, false),
            }?;
            let version = found.map(|row| row.get("version"));
            out.insert(key.to_owned(), (value, version));
        }
        Ok(out)
    }
}

/// Whether a person has saved `key` for the installation or, with `tenant`,
/// for that tenant; with no `tenant`, for any tenant. A default is not a saved
/// value. No value is read, so no `Scope` is asked for.
pub async fn saved(
    client: &impl tokio_postgres::GenericClient,
    key: &str,
    tenant: Option<i64>,
) -> bilibi_database::Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_settings WHERE key=$1 AND (scope_type='global' OR (scope_type='tenant' AND ($2::bigint IS NULL OR tenant_id=$2))))",
            &[&key, &tenant],
        )
        .await?
        .get(0))
}
