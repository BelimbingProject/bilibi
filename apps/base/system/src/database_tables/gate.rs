//! The controls in front of every database-tables view: owner proof on each
//! request, behind the routes' Base Step-up operation
//! (`base.system.database_tables.view`, which the host re-admits on every
//! live event), and one Audit action per distinct view. No audit row, no
//! data: a view whose record cannot be written is refused.
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use serde_json::Value;

pub(super) const VIEWED: &str = "system.database_tables.viewed";

#[derive(Clone)]
pub(super) struct Gate;
impl Gate {
    /// The installation owner, proved afresh; anyone else is `Forbidden`.
    pub async fn owner(&self, db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        bilibi_tenancy::prove_owner(&**client, scope).await?;
        Ok(())
    }

    /// Records one view, on the connection the page reads through: what was
    /// opened and how, never a row value.
    pub async fn viewed(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        view: Value,
    ) -> Result<()> {
        record(client, scope, VIEWED, view).await
    }
}

async fn record(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    event: &str,
    payload: Value,
) -> Result<()> {
    record_action(
        client,
        &Attribution::from_scope(scope),
        None,
        event,
        payload,
        true,
    )
    .await
    .map(|_| ())
    .map_err(|_| Error::Internal)
}
