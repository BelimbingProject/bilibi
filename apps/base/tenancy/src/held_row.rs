//! Row locks for the checks that run both on a page read and inside a write.
use crate::{ProofClient, ReadClient, Result};
use std::future::Future;
use tokio_postgres::{types::ToSql, Row, Transaction};

/// Suspends `held_row` row locks for the rest of the current transaction until
/// [`resume_row_locks`] runs, returning whether they were already suspended.
///
/// Use this before pre-lock identity, workplace, and preview checks in a write
/// transaction so they never lock `users`, `user_desks`, or `companies` before
/// canonical credential locking (`delegated credentials -> sessions ->
/// accounts`). Call [`resume_row_locks`] immediately before locking
/// credentials so post-lock proofs and owner writes acquire durable row locks.
pub async fn suspend_row_locks(tx: &Transaction<'_>) -> Result<bool> {
    let row = tx
        .query_one(
            "WITH prior AS MATERIALIZED (SELECT current_setting('bilibi.unheld', true) AS value) \
             SELECT value, set_config('bilibi.unheld', 'on', true) FROM prior",
            &[],
        )
        .await?;
    let prior: Option<String> = row.get(0);
    Ok(prior.as_deref() == Some("on"))
}

/// Re-enables `held_row` row locks after [`suspend_row_locks`].
pub async fn resume_row_locks(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute("SET LOCAL bilibi.unheld = 'off'").await?;
    Ok(())
}

/// Runs `future` with `held_row` reading without row locks even inside a
/// writable transaction, so pre-lock identity checks never invert the
/// `delegated credentials -> sessions -> accounts` lock order.
///
/// Re-entrant: if row locks were already suspended on `tx`, they stay suspended
/// when `future` finishes.
pub async fn without_row_locks<T, E>(
    tx: &Transaction<'_>,
    future: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, E>
where
    E: From<bilibi_database::Error>,
{
    let already_suspended = suspend_row_locks(tx).await?;
    let outcome = future.await;
    if outcome.is_ok() && !already_suspended {
        resume_row_locks(tx).await?;
    }
    outcome
}

/// A setting that lasts exactly as long as one transaction. Outside a
/// transaction block it is gone before the next statement, so reading it back
/// says whether this connection is inside one. The connection itself cannot
/// say: Tokio Postgres hands out the same client either way.
const MARK: &str =
    "SELECT current_setting('transaction_read_only'), set_config('bilibi.transaction', 'on', true), current_setting('bilibi.unheld', true)";

/// The row `select` finds, locked with `lock` (`FOR SHARE`, `FOR KEY SHARE`)
/// for as long as the caller's writable transaction runs.
///
/// Outside a transaction a row lock ends with its own statement and protects
/// nothing, yet PostgreSQL still writes it to disk and waits for that, and a
/// page load asks these checks many times. There, and in a read-only
/// transaction, which may not lock, the row is only read. `select` and `lock`
/// are the caller's own constants, never request input. A page load outside a
/// transaction already knows that it is, and asks only for the row.
pub async fn held_row(
    client: &dyn ProofClient,
    select: &'static str,
    lock: &'static str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Row>> {
    if bilibi_database::page_load::answers::outside_transaction() {
        return client.query_opt(select, params).await;
    }
    let mode = client
        .query_opt(MARK, &[])
        .await?
        .ok_or(bilibi_database::Error::Internal)?;
    if mode.get::<_, &str>(0) == "on" || mode.get::<_, Option<&str>>(2) == Some("on") {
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

/// [`held_row`] for a query that returns several rows. `select` and `lock` are
/// the caller's own constants, never request input.
pub async fn held_rows(
    client: &dyn ReadClient,
    select: &'static str,
    lock: &'static str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>> {
    if bilibi_database::page_load::answers::outside_transaction() {
        return client.query(select, params).await;
    }
    let mode = client
        .query_opt(MARK, &[])
        .await?
        .ok_or(bilibi_database::Error::Internal)?;
    if mode.get::<_, &str>(0) == "on" || mode.get::<_, Option<&str>>(2) == Some("on") {
        return client.query(select, params).await;
    }
    client
        .query(
            &format!(
                "SELECT held.* FROM ({select} {lock}) held WHERE current_setting('bilibi.transaction', true)='on' \
                 UNION ALL SELECT seen.* FROM ({select}) seen WHERE current_setting('bilibi.transaction', true) IS DISTINCT FROM 'on'"
            ),
            params,
        )
        .await
}
