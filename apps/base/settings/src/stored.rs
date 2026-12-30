//! How Settings reads rows. A page asks for a dozen settings one after another,
//! and each was a trip to the database. During a page load the first question
//! about a scope reads every value saved at that scope, and the rest of the
//! load answers from it. Anywhere else, and from the start of a write until it
//! ends, each question reads its own rows
//! (`bilibi_database::page_load` holds when an answer may be used again).
use crate::{ScopeKind, Settings, StorageScope};
use bilibi_database::{page_load::answers, Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{AccessQuestion, ProofClient, Scope};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use tokio_postgres::{types::ToSql, Row};

/// One saved value.
#[derive(Clone)]
pub(crate) struct Stored {
    pub(crate) key: String,
    pub(crate) scope: StorageScope,
    /// `None` only in a page load's answers: the value is a secret, which is
    /// never kept, or too long to read for a page that may not ask for it.
    value: Option<Value>,
    pub(crate) encrypted: bool,
    pub(crate) version: i64,
}
impl Stored {
    pub(crate) fn value(&self) -> Result<&Value> {
        self.value.as_ref().ok_or(Error::Internal)
    }
}

/// Every value saved at one scope, by key.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct SavedAt(StorageScope);
/// `None` where a scope holds more than [`MOST_ROWS`].
type Saved = Option<Arc<HashMap<String, Stored>>>;

/// Longer values stay in the database until a page asks for one by name.
const LONGEST: i32 = 8192;
/// More rows than this are not read for a page that may use a dozen of them.
const MOST_ROWS: i64 = 2000;

/// One row of arrays, so that a client able to read a single row will do.
const ROWS: &str = "\
SELECT COALESCE(array_agg(f.key::text),'{}'), \
       COALESCE(array_agg(f.tenant_id),'{}'), \
       COALESCE(array_agg(f.scope_type),'{}'), \
       COALESCE(array_agg(f.scope_id),'{}'), \
       COALESCE(array_agg(f.value),'{}'), \
       COALESCE(array_agg(f.is_encrypted),'{}'), \
       COALESCE(array_agg(f.version),'{}') \
FROM (";
const ASKED: &str = "\
FROM unnest($1::bigint[],$2::text[],$3::bigint[]) AS asked(tenant_id,scope_type,scope_id) \
JOIN base_settings s USING(tenant_id,scope_type,scope_id)";
const COLUMNS: &str =
    "s.key,s.tenant_id,s.scope_type,s.scope_id,s.is_encrypted,s.xmin::text::bigint AS version";

/// The values of `keys` saved at any of `scopes`. `secrets` says that the
/// caller will open an encrypted one.
pub(crate) async fn read(
    client: &dyn ProofClient,
    scopes: &[StorageScope],
    keys: &[&str],
    secrets: bool,
) -> Result<Vec<Stored>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(found) = kept(client, scopes, keys, secrets).await? {
        return Ok(found);
    }
    let sql = format!("{ROWS}SELECT {COLUMNS},s.value {ASKED} WHERE s.key=ANY($4)) f");
    rows(client, &sql, scopes, &keys).await
}

/// The same answer from what the page load already read, reading the scopes it
/// has not. `None` outside a load, or when a value has to be read by name.
async fn kept(
    client: &dyn ProofClient,
    scopes: &[StorageScope],
    keys: &[&str],
    secrets: bool,
) -> Result<Option<Vec<Stored>>> {
    let asked = scopes.iter().copied().map(SavedAt).collect();
    let Some(saved) = answers::remember_each(asked, |missing| saved_at(client, missing)).await?
    else {
        return Ok(None);
    };
    let mut found = Vec::new();
    for at in saved {
        let Some(at) = at else {
            return Ok(None);
        };
        for stored in keys.iter().filter_map(|key| at.get(*key)) {
            if stored.value.is_none() && (secrets || !stored.encrypted) {
                return Ok(None);
            }
            found.push(stored.clone());
        }
    }
    Ok(Some(found))
}

async fn saved_at(client: &dyn ProofClient, asked: Vec<SavedAt>) -> Result<Vec<Saved>> {
    let scopes: Vec<StorageScope> = asked.iter().map(|SavedAt(scope)| *scope).collect();
    let sql = format!(
        "{ROWS}SELECT {COLUMNS},CASE WHEN NOT s.is_encrypted AND pg_column_size(s.value)<=$4 THEN s.value END AS value {ASKED} LIMIT {MOST_ROWS}) f"
    );
    let found = rows(client, &sql, &scopes, &LONGEST).await?;
    if found.len() as i64 >= MOST_ROWS {
        return Ok(vec![None; asked.len()]);
    }
    let mut saved = vec![HashMap::new(); scopes.len()];
    for stored in found {
        let at = scopes.iter().position(|scope| *scope == stored.scope);
        saved[at.ok_or(Error::Internal)?].insert(stored.key.clone(), stored);
    }
    Ok(saved.into_iter().map(|at| Some(Arc::new(at))).collect())
}

async fn rows(
    client: &dyn ProofClient,
    sql: &str,
    scopes: &[StorageScope],
    last: &(dyn ToSql + Sync),
) -> Result<Vec<Stored>> {
    let tenants: Vec<i64> = scopes.iter().map(|scope| scope.tenant).collect();
    let kinds: Vec<&str> = scopes.iter().map(|scope| scope.kind.as_str()).collect();
    let ids: Vec<i64> = scopes.iter().map(|scope| scope.id).collect();
    let row = client
        .query_opt(sql, &[&tenants, &kinds, &ids, last])
        .await?
        .ok_or(Error::Internal)?;
    unpack(&row)
}
fn unpack(row: &Row) -> Result<Vec<Stored>> {
    let (keys, tenants, kinds, ids): (Vec<String>, Vec<i64>, Vec<String>, Vec<i64>) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    let (values, encrypted, versions): (Vec<Option<Value>>, Vec<bool>, Vec<i64>) =
        (row.get(4), row.get(5), row.get(6));
    keys.into_iter()
        .zip(tenants)
        .zip(kinds)
        .zip(ids)
        .zip(values)
        .zip(encrypted)
        .zip(versions)
        .map(
            |((((((key, tenant), kind), id), value), encrypted), version)| {
                Ok(Stored {
                    key,
                    scope: StorageScope {
                        kind: ScopeKind::parse(&kind).ok_or(Error::Internal)?,
                        tenant,
                        id,
                    },
                    value,
                    encrypted,
                    version,
                })
            },
        )
        .collect()
}

/// Whether the company is one of the actor's tenant, archived or not.
#[derive(Eq, Hash, PartialEq)]
struct NamedCompany {
    company: i64,
}
impl AccessQuestion for NamedCompany {
    type Answer = bool;
}
impl Settings {
    /// Proves that a read may use `id`'s values: `NotFound` for a company that
    /// is not the actor's tenant's. An archived one still answers.
    pub(crate) async fn prove_named(
        &self,
        client: &dyn ProofClient,
        actor: &Scope,
        id: OrganisationId,
    ) -> Result<()> {
        let named = async {
            let found = self.parties.organisation_name(client, actor, id);
            Ok(found.await?.is_some())
        };
        let question = NamedCompany { company: id.get() };
        actor
            .remembered(question, named)
            .await?
            .then_some(())
            .ok_or(Error::NotFound)
    }
}
