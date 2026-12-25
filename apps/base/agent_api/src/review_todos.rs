//! A person's open AI reviews as a To do list.
use crate::Reviews;
use bilibi_database::Db;
use serde_json::json;

impl bilibi_notifications::TodoSource for Reviews {
    fn key(&self) -> &'static str {
        "base.agent_api.reviews"
    }
    fn role(&self) -> bilibi_notifications::TodoRole {
        bilibi_notifications::TodoRole::Decide
    }
    fn label(&self) -> &'static str {
        "AI reviews"
    }

    fn read<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a bilibi_tenancy::Scope,
        query: bilibi_notifications::TodoQuery,
    ) -> bilibi_notifications::TodoFuture<'a> {
        use bilibi_notifications::{TodoBatch, TodoItem, TodoStep};
        Box::pin(async move {
            // A card can span companies, so it belongs to the account.
            if scope.impersonator().is_some() {
                return Err(bilibi_database::Error::Forbidden);
            }
            if query.company_id.is_some() {
                return Ok(TodoBatch::default());
            }
            let since = query.since.map(std::time::SystemTime::from);
            let connection = scope.agent().map(|agent| agent.connection());
            let session = scope
                .agent()
                .and_then(|agent| agent.browser_session_fingerprint());
            let client = db.get().await?;
            let rows = client.query(
                "SELECT id, CASE WHEN NOT $6 THEN COALESCE(card#>>'{operation,title}','AI changes') END, created_at,
                   COALESCE(connection_id=$4 AND browser_session_hash=$5, false)
                 FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND status IN ('open','refused')
                   AND ($3::timestamptz IS NULL OR created_at >= $3)
                 ORDER BY created_at DESC, seq DESC LIMIT 100",
                &[&scope.tenant(), &scope.user(), &since, &connection, &session, &query.counts_only],
            ).await?;
            let mut batch = TodoBatch {
                more: rows.len() > 99,
                count: rows.len().min(99),
                ..Default::default()
            };
            if !query.counts_only {
                for row in rows.iter().take(5) {
                    let id: String = row.get(0);
                    batch.items.push(TodoItem {
                        title: row.get(1),
                        url: format!("/ai/reviews/{id}"),
                        record_kind: "base.agent_api.review".into(),
                        record_id: id.clone(),
                        company_id: None,
                        reason: "Review the proposed changes".into(),
                        since: jiff::Timestamp::try_from(row.get::<_, std::time::SystemTime>(2))
                            .map_err(|_| bilibi_database::Error::Invalid)?,
                        due_at: None,
                        amount: None,
                        next: row.get::<_, bool>(3).then(|| TodoStep {
                            operation: "review_status",
                            input: json!({"review_id":id}),
                        }),
                    });
                }
            }
            Ok(batch)
        })
    }
}
