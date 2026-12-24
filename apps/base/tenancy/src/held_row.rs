//! Row locks for the checks that run both on a page read and inside a write.
use crate::{ProofClient, Result};
use tokio_postgres::{types::ToSql, Row};

/// A setting that lasts exactly as long as one transaction. Outside a
/// transaction block it is gone before the next statement, so reading it back
/// says whether this connection is inside one. The connection itself cannot
/// say: Tokio Postgres hands out the same client either way.
const MARK: &str =
    "SELECT current_setting('transaction_read_only'), set_config('bilibi.transaction', 'on', true)";

/// The row `select` finds, locked with `lock` (`FOR SHARE`, `FOR KEY SHARE`)
/// for as long as the caller's writable transaction runs.
///
/// Outside a transaction a row lock ends with its own statement and protects
/// nothing, yet PostgreSQL still writes it to disk and waits for that, and a
/// page load asks these checks many times. There, and in a read-only
/// transaction, which may not lock, the row is only read. `select` and `lock`
/// are the caller's own constants, never request input.
pub async fn held_row(
    client: &dyn ProofClient,
    select: &'static str,
    lock: &'static str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Row>> {
    let mode = client
        .query_opt(MARK, &[])
        .await?
        .ok_or(bilibi_database::Error::Internal)?;
    if mode.get::<_, &str>(0) == "on" {
        return client.query_opt(select, params).await;
    }
    // PostgreSQL runs only the half whose condition holds.
    client
        .query_opt(
            &format!(
                "SELECT held.* FROM ({select} {lock}) held WHERE current_setting('bilibi.transaction', true)='on' \
                 UNION ALL SELECT seen.* FROM ({select}) seen WHERE current_setting('bilibi.transaction', true) IS DISTINCT FROM 'on'"
            ),
            params,
        )
        .await
}
