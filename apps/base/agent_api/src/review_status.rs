//! A review reports progress from the write transaction. Only Records can
//! turn a saved reference into a destination for the current reader.
use crate::{
    plans::{PlanAuthority, Plans},
    Error, Result, Reviews,
};
use bilibi_database::{Db, Error as Database};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_postgres::IsolationLevel;

/// Terminal review metadata for the owning browser account. Destinations are
/// deliberately separate: the decision survives loss of record access.
pub struct ReviewReceipt {
    pub id: String,
    pub connection: i64,
    pub status: String,
    pub saved: usize,
}

impl Reviews {
    /// The specified receipt, or the latest one for Chat. Pending cards have
    /// their own limit and cannot be crowded out by completed reviews.
    pub async fn browser_receipt(
        &self,
        db: &Db,
        scope: &Scope,
        id: Option<&str>,
    ) -> Result<Option<ReviewReceipt>> {
        if scope.impersonator().is_some()
            || scope.browser_session_fingerprint().is_none()
            || scope.agent().is_some()
        {
            return Ok(None);
        }
        let client = db.get().await.map_err(Database::from)?;
        let row = client.query_opt(
            "SELECT id,connection_id,status,jsonb_array_length(record_refs)
             FROM base_agent_api_reviews
             WHERE tenant_id=$1 AND user_id=$2 AND erased_at IS NULL
               AND ($3::text IS NULL OR id=$3)
               AND (status='uncertain' OR (status IN ('saved','edited_and_saved','cancelled') AND record_refs <> '[]'::jsonb))
             ORDER BY ended_at DESC,seq DESC LIMIT 1",
            &[&scope.tenant(), &scope.user(), &id],
        ).await.map_err(Database::from)?;
        Ok(row.map(|row| ReviewReceipt {
            id: row.get(0),
            connection: row.get(1),
            status: row.get(2),
            saved: row.get::<_, i32>(3) as usize,
        }))
    }

    /// Recheck the original holder and the saved workplace in one snapshot.
    /// A matching browser session alone never grants a cross-tenant receipt.
    pub async fn browser_receipt_links(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        plans: &Plans,
        authority: &dyn PlanAuthority,
        limit: usize,
    ) -> Result<Vec<(usize, String, String)>> {
        if scope.impersonator().is_some()
            || scope.browser_session_fingerprint().is_none()
            || scope.agent().is_some()
        {
            return Err(Error::Forbidden);
        }
        let client = db.get_mut_to_read().await.map_err(Database::from)?;
        let tx = (**client)
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await
            .map_err(Database::from)?;
        let result = async {
            let identity = authority.verify_unheld(&tx).await?;
            let live = &identity.scope;
            if (scope.tenant(), scope.user()) != (live.tenant(), live.user()) {
                return Err(Error::Forbidden);
            }
            let row = review_row(&tx, live, id).await?;
            if !matches!(
                row.get::<_, &str>(0),
                "saved" | "edited_and_saved" | "uncertain" | "cancelled"
            ) {
                return Err(Error::Forbidden);
            }
            let refs: Value = row.get(1);
            let records = refs
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(crate::receipt::review_record)
                .take(limit);
            let (records, _) = plans
                .resolve_review_receipt(&tx, live, records, true)
                .await?;
            Ok(records
                .into_iter()
                .filter_map(|r| {
                    Some((
                        usize::try_from(r["index"].as_u64()?).ok()?,
                        r["label"].as_str()?.to_owned(),
                        r["path"].as_str()?.to_owned(),
                    ))
                })
                .collect())
        }
        .await;
        crate::finish_read_transaction(tx, &result).await?;
        result
    }

    /// Read the originating connection's receipt over HTTP or MCP. Reprove
    /// the grant after a wait, without holding a connection while idle.
    pub async fn status(
        &self,
        db: &mut Db,
        scope: &Scope,
        args: &serde_json::Map<String, Value>,
        plans: &Plans,
        authority: &dyn PlanAuthority,
    ) -> Result<Value> {
        if args
            .keys()
            .any(|k| !matches!(k.as_str(), "review_id" | "wait_seconds"))
        {
            return Err(crate::invalid(
                "input",
                "Use only review_id and wait_seconds.",
            ));
        }
        let id = args
            .get("review_id")
            .and_then(Value::as_str)
            .filter(|id| crate::review::valid_review_id(id))
            .ok_or_else(|| {
                crate::invalid("review_id", "Use the ID returned when the review opened.")
            })?;
        let wait_seconds = match args.get("wait_seconds") {
            None => 0,
            Some(value) => value.as_u64().filter(|n| *n <= 25).ok_or_else(|| {
                crate::invalid("wait_seconds", "Use a whole number from 0 to 25.")
            })?,
        };
        let mut receiver = self.changed.subscribe();
        let first = read(db, scope, id, plans, authority).await?;
        if !matches!(first["status"].as_str(), Some("open" | "refused")) || wait_seconds == 0 {
            return Ok(first);
        }
        db.release();
        let wait = Duration::from_secs(wait_seconds);
        let _ = tokio::time::timeout(wait, async {
            while let Ok(changed) = receiver.recv().await {
                if changed == id {
                    break;
                }
            }
        })
        .await;
        read(db, scope, id, plans, authority).await
    }
}

async fn read(
    db: &mut Db,
    scope: &Scope,
    id: &str,
    plans: &Plans,
    authority: &dyn PlanAuthority,
) -> Result<Value> {
    let client = db.get_mut_to_read().await.map_err(Database::from)?;
    let tx = (**client)
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(Database::from)?;
    let result = read_in(&tx, scope, id, plans, authority).await;
    crate::finish_read_transaction(tx, &result).await?;
    result
}

async fn read_in(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    id: &str,
    plans: &Plans,
    authority: &dyn PlanAuthority,
) -> Result<Value> {
    let identity = plans.verified(tx, scope, authority).await?;
    let live = &identity.scope;
    let row = review_row(tx, live, id).await?;
    let status: String = row.get(0);
    let refs: Value = row.get(1);
    // A pending batch from before minimal receipts can have saved rows
    // without record references. Use its positions, never its values.
    let saved = crate::review::saved_positions(row.get(4), &refs)?;
    let mut answer = json!({"review_id":id, "status":status, "saved_rows":saved});
    // Never echo a historical outcome object. Only these lifecycle markers
    // originate on the server and are needed by a card opened in another tab.
    if let Some(next) = row
        .get::<_, Option<String>>(2)
        .filter(|id| crate::review::valid_review_id(id))
    {
        answer["outcome"] = json!({"replaced_by":next});
    }
    if row.get::<_, Option<String>>(3).as_deref() == Some("upgrade") {
        answer["outcome"] = json!({"cancelled_by":"upgrade","reason":"Ask your AI for a new review of the remaining entries."});
    }
    let records = refs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::receipt::review_record);
    let (records, links) = plans
        .resolve_review_receipt(tx, live, records, false)
        .await?;
    if matches!(status.as_str(), "saved" | "edited_and_saved") {
        answer["next"] = json!(crate::result_page::next_instruction(&links));
    }
    let links: Vec<_> = records
        .into_iter()
        .filter(|r| r["url"].is_string())
        .map(|r| json!({"row":r["index"],"path":r["path"],"url":r["url"]}))
        .collect();
    if !links.is_empty() {
        answer["links"] = json!(links);
    }
    Ok(answer)
}

async fn review_row(
    tx: &tokio_postgres::Transaction<'_>,
    live: &Scope,
    id: &str,
) -> Result<tokio_postgres::Row> {
    let agent = live.agent().ok_or(Error::Forbidden)?;
    let session = agent
        .browser_session_fingerprint()
        .ok_or(Error::Forbidden)?;
    tx.query_opt(
        "SELECT status,record_refs,
            CASE WHEN status='replaced' THEN outcome->>'replaced_by' END,
            CASE WHEN status='cancelled' THEN outcome->>'cancelled_by' END,
            jsonb_path_query_array(committed_batches, '$[*].rows[*]')
         FROM base_agent_api_reviews
         WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4
           AND browser_session_hash=$5 AND erased_at IS NULL",
        &[
            &id,
            &live.tenant(),
            &live.user(),
            &agent.connection(),
            &session,
        ],
    )
    .await
    .map_err(Database::from)?
    .ok_or(Error::NotFound)
}
