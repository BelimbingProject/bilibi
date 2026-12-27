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

impl Reviews {
    pub(crate) async fn status(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        wait_seconds: u64,
        plans: &Plans,
        authority: &dyn PlanAuthority,
    ) -> Result<Value> {
        let mut receiver = self.changed.subscribe();
        let first = read(db, scope, id, plans, authority).await?;
        if !matches!(first["status"].as_str(), Some("open" | "refused")) || wait_seconds == 0 {
            return Ok(first);
        }
        db.release();
        let wait = Duration::from_secs(wait_seconds.min(25));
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
    let agent = live.agent().ok_or(Error::Forbidden)?;
    let session = agent
        .browser_session_fingerprint()
        .ok_or(Error::Forbidden)?;
    let row = tx
        .query_opt(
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
        .ok_or(Error::NotFound)?;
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
    let (records, links) = plans.resolve_review_receipt(tx, live, records).await?;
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
