use bilibi_database::{Error, Result};
use bilibi_tenancy::{PartyProofs, ProofClient, Scope};
use std::{
    borrow::Cow,
    sync::{Arc, OnceLock},
};
use tokio_postgres::types::ToSql;

static PARTIES: OnceLock<Arc<PartyProofs>> = OnceLock::new();
const INPUT: &str = "ARRAY[]::bigint[] /* grid workplaces */";

pub(crate) fn bind(
    services: &bilibi_module_registry::Services,
) -> bilibi_module_registry::Result<()> {
    let _ = PARTIES.set(services.get("base/tenancy.parties")?);
    Ok(())
}

/// Whether static source SQL filters its rows by the reader's workplaces.
pub(crate) fn uses_workplaces(sql: &str) -> bool {
    sql.contains(INPUT)
}

/// The company IDs [`bind_workplaces`] binds for `scope`, sorted.
pub(crate) async fn read(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let companies = PARTIES
        .get()
        .ok_or(Error::Internal)?
        .workplaces(client, scope)
        .await?;
    let mut ids: Vec<i64> = companies.iter().map(|company| company.id.get()).collect();
    ids.sort_unstable();
    Ok(ids)
}

pub async fn bind_workplaces<'a>(
    client: &dyn ProofClient,
    scope: &Scope,
    sql: &'a str,
    params: &mut Vec<&'a (dyn ToSql + Sync)>,
    workplaces: &'a mut Vec<i64>,
) -> Result<Cow<'a, str>> {
    if !uses_workplaces(sql) {
        return Ok(Cow::Borrowed(sql));
    }
    *workplaces = read(client, scope).await?;
    params.push(workplaces);
    let parameter = format!("${}::bigint[]", params.len());
    Ok(Cow::Owned(sql.replace(INPUT, &parameter)))
}
