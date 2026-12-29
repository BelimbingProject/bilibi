//! The open problems. Every write is audited in the operator tenant.
use crate::Problem;
use bilibi_database::{Change, MutationTransaction, Result};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

const KIND: &str = "base/monitor.problem";

pub(crate) struct Unmailed {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub fixed: bool,
}

/// The titles of the problems that are open now, oldest first.
pub async fn open_problems(client: &impl GenericClient) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT title FROM base_monitor_problems WHERE fixed_at IS NULL ORDER BY opened_at,id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(crate) async fn open_keys(client: &impl GenericClient) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT key FROM base_monitor_problems WHERE fixed_at IS NULL",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Opens `key`, again if it was fixed with its email still unsent. `None`
/// when it is already open.
pub(crate) async fn open(
    tx: &mut MutationTransaction<'_>,
    key: &str,
    problem: &Problem,
) -> Result<Option<i64>> {
    let row = tx
        .sql()
        .query_opt(
            "INSERT INTO base_monitor_problems(key,title,body) VALUES($1,$2,$3) ON CONFLICT (key) DO UPDATE SET title=excluded.title,body=excluded.body,opened_at=now(),fixed_at=NULL,mailed_at=NULL WHERE base_monitor_problems.fixed_at IS NOT NULL RETURNING id",
            &[&key, &problem.title, &problem.body],
        )
        .await?;
    let Some(id) = row.map(|row| row.get::<_, i64>(0)) else {
        return Ok(None);
    };
    tx.record(Change {
        kind: KIND.into(),
        id,
        old: Value::Null,
        new: json!({"key": key, "title": problem.title, "body": problem.body}),
    })
    .await?;
    Ok(Some(id))
}

pub(crate) async fn fix(tx: &mut MutationTransaction<'_>, key: &str) -> Result<()> {
    let row = tx
        .sql()
        .query_opt(
            "UPDATE base_monitor_problems SET fixed_at=now() WHERE key=$1 AND fixed_at IS NULL RETURNING id",
            &[&key],
        )
        .await?;
    if let Some(row) = row {
        tx.record(Change {
            kind: KIND.into(),
            id: row.get(0),
            old: json!({"fixed": false}),
            new: json!({"fixed": true}),
        })
        .await?;
    }
    Ok(())
}

pub(crate) async fn unmailed(client: &impl GenericClient) -> Result<Vec<Unmailed>> {
    Ok(client
        .query(
            "SELECT id,title,body,fixed_at IS NOT NULL FROM base_monitor_problems WHERE mailed_at IS NULL ORDER BY opened_at,id",
            &[],
        )
        .await?
        .iter()
        .map(|row| Unmailed {
            id: row.get(0),
            title: row.get(1),
            body: row.get(2),
            fixed: row.get(3),
        })
        .collect())
}

pub(crate) async fn mailed(tx: &mut MutationTransaction<'_>, id: i64) -> Result<()> {
    let changed = tx
        .sql()
        .execute(
            "UPDATE base_monitor_problems SET mailed_at=now() WHERE id=$1 AND mailed_at IS NULL",
            &[&id],
        )
        .await?;
    if changed == 1 {
        tx.record(Change {
            kind: KIND.into(),
            id,
            old: json!({"mailed": false}),
            new: json!({"mailed": true}),
        })
        .await?;
    }
    Ok(())
}

/// Forgets fixed problems that owe no email. With email off none does.
pub(crate) async fn finished(client: &impl GenericClient, email: bool) -> Result<Vec<i64>> {
    Ok(client
        .query(
            "SELECT id FROM base_monitor_problems WHERE fixed_at IS NOT NULL AND (mailed_at IS NOT NULL OR NOT $1)",
            &[&email],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(crate) async fn forget(tx: &mut MutationTransaction<'_>, id: i64) -> Result<()> {
    let row = tx
        .sql()
        .query_opt(
            "DELETE FROM base_monitor_problems WHERE id=$1 AND fixed_at IS NOT NULL RETURNING key",
            &[&id],
        )
        .await?;
    if let Some(row) = row {
        tx.record(Change {
            kind: KIND.into(),
            id,
            old: json!({"key": row.get::<_, String>(0)}),
            new: Value::Null,
        })
        .await?;
    }
    Ok(())
}
