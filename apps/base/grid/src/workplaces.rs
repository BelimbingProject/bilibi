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

pub async fn bind_workplaces<'a>(
    client: &dyn ProofClient,
    scope: &Scope,
    sql: &'a str,
    params: &mut Vec<&'a (dyn ToSql + Sync)>,
    workplaces: &'a mut Vec<i64>,
) -> Result<Cow<'a, str>> {
    if !sql.contains(INPUT) {
        return Ok(Cow::Borrowed(sql));
    }
    let reachable = PARTIES
        .get()
        .ok_or(Error::Internal)?
        .reachable_organisations(client, scope)
        .await?;
    workplaces.clear();
    for company in reachable {
        if bilibi_tenancy::satisfies_sign_in(client, scope, company.id).await? {
            workplaces.push(company.id.get());
        }
    }
    params.push(workplaces);
    let parameter = format!("${}::bigint[]", params.len());
    Ok(Cow::Owned(sql.replace(INPUT, &parameter)))
}
