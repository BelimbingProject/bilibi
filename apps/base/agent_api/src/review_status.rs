//! A review reports progress from the write transaction. Only Records can
//! turn a saved reference into a destination for the current reader.
use crate::{
    plan_work_company::{Workplace, WorkplaceSource},
    plans::{PlanAuthority, Plans},
    Error, Result, Reviews,
};
use bilibi_database::{Db, Error as Database};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};
use tokio_postgres::{IsolationLevel, Transaction};

type Door<'a> = (&'a Plans, &'a dyn PlanAuthority);

impl Reviews {
    /// Status only. A caller without a fresh credential proof gets no links.
    pub async fn status(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        wait_seconds: u64,
    ) -> Result<Value> {
        self.status_with(db, scope, id, wait_seconds, None).await
    }

    pub(crate) async fn status_with(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        wait_seconds: u64,
        door: Option<Door<'_>>,
    ) -> Result<Value> {
        let mut receiver = self.changed.subscribe();
        let first = read(db, scope, id, door).await?;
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
        read(db, scope, id, door).await
    }
}

async fn read(db: &mut Db, scope: &Scope, id: &str, door: Option<Door<'_>>) -> Result<Value> {
    let client = db.get_mut_to_read().await.map_err(Database::from)?;
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(Database::from)?;
    let identity;
    let live = if let Some((plans, authority)) = door {
        identity = plans.verified(&tx, scope, authority).await?;
        &identity.scope
    } else {
        scope
    };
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
    let mut saved: std::collections::BTreeSet<usize> =
        serde_json::from_value(row.get(4)).map_err(|_| Error::Forbidden)?;
    saved.extend(
        refs.as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| usize::try_from(r["step"].as_u64()?).ok()),
    );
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
    if let Some((plans, _)) = door {
        let links = record_links(&tx, plans, live, &refs).await;
        if matches!(status.as_str(), "saved" | "edited_and_saved") {
            answer["next"] = json!(crate::result_page::next_instruction(&links));
        }
        if !links.is_empty() {
            answer["links"] = json!(links);
        }
    }
    Ok(answer)
}

async fn record_links(
    tx: &Transaction<'_>,
    plans: &Plans,
    live: &Scope,
    refs: &Value,
) -> Vec<Value> {
    let mut groups = BTreeMap::new();
    for (index, workplace, reference) in refs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::receipt::review_record)
    {
        if workplace.tenant == live.tenant() {
            groups
                .entry(workplace.company)
                .or_insert_with(Vec::new)
                .push((index, reference));
        }
    }
    let mut links = Vec::new();
    for (company, group) in groups {
        let source = WorkplaceSource::Plan(Workplace {
            tenant: live.tenant(),
            company,
        });
        let Ok(scope) = plans
            .workplace_proof(tx, plans.plan_scope(tx, live, live, &[], source))
            .await
        else {
            continue;
        };
        if scope.current_company() != company {
            continue;
        }
        if let Ok((records, _)) = plans.resolve_receipt(tx, &scope, &group, None).await {
            for record in records.into_iter().filter(|r| r["url"].is_string()) {
                links.push(
                    json!({"row":record["index"], "path":record["path"],"url":record["url"]}),
                );
            }
        }
    }
    links.sort_by_key(|link| link["row"].as_u64());
    links
}
