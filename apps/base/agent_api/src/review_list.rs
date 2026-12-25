//! Scoped reads of pending (`open` and `refused`) reviews for the signed-in
//! account, backing the To do bell source, `/ai/reviews` and the paged agent read.
use crate::{Result, Reviews};
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::time::SystemTime;
use tokio_postgres::GenericClient;

#[derive(Clone)]
pub struct PendingReview {
    pub id: String,
    pub connection_id: i64,
    pub status: String,
    pub created_at: SystemTime,
    pub title: String,
    pub linked: bool,
    pub original_operations: Value,
}

impl Reviews {
    /// Total pending (`open` or `refused`) reviews for `scope` in this tenant.
    /// Empty while impersonating, matching [`Reviews::browser`].
    pub async fn count_pending(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<u64> {
        if scope.impersonator().is_some() {
            return Ok(0);
        }
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND status IN ('open','refused')",
                &[&scope.tenant(), &scope.user()],
            )
            .await
            .map_err(bilibi_database::Error::from)?
            .get(0);
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Pending (`open` or `refused`) reviews for `scope`, newest first with a
    /// tie-free `(created_at DESC, seq DESC)` order.
    pub async fn list_pending(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<PendingReview>> {
        if scope.impersonator().is_some() || limit <= 0 {
            return Ok(Vec::new());
        }
        let rows = client
            .query(
                "SELECT id,connection_id,status,created_at,COALESCE(NULLIF(btrim(card#>>'{operation,title}'),''),'AI changes'),COALESCE((card->>'linked')::boolean,false),original_operations FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND status IN ('open','refused') ORDER BY created_at DESC, seq DESC LIMIT $3 OFFSET $4",
                &[&scope.tenant(), &scope.user(), &limit, &offset.max(0)],
            )
            .await
            .map_err(bilibi_database::Error::from)?;
        Ok(rows
            .into_iter()
            .map(|row| PendingReview {
                id: row.get(0),
                connection_id: row.get(1),
                status: row.get(2),
                created_at: row.get(3),
                title: row.get(4),
                linked: row.get(5),
                original_operations: row.get(6),
            })
            .collect())
    }
}
