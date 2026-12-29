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
    pub entry_count: usize,
    pub target_steps: Value,
    pub draft_name: Option<String>,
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
        ids: Option<&[String]>,
    ) -> Result<Vec<PendingReview>> {
        if scope.impersonator().is_some() || limit <= 0 {
            return Ok(Vec::new());
        }
        let browser = scope.channel() == bilibi_tenancy::Channel::Web;
        let rows = client
            .query(
                "SELECT id, connection_id, status, created_at,
                        COALESCE(NULLIF(btrim(card#>>'{operation,title}'),''),'AI changes'),
                        COALESCE((card->>'linked')::boolean,false),
                        jsonb_array_length(original_operations),
                        (SELECT jsonb_agg(DISTINCT jsonb_build_object('key', step->>'key', 'ids',
                            (SELECT jsonb_object_agg(field, value)
                             FROM jsonb_each(CASE WHEN jsonb_typeof(step->'input') = 'object'
                                                  THEN step->'input' ELSE '{}'::jsonb END) AS input(field, value)
                             WHERE field IN ('id', split_part(step->>'key', '.', -2) || '_id')
                               AND jsonb_typeof(value) IN ('number','string')
                               AND length(btrim(value #>> '{}')) BETWEEN 1 AND 64)))
                         FROM jsonb_array_elements(original_operations) AS steps(step)),
                        CASE WHEN $6 AND jsonb_array_length(original_operations) = 1
                                  AND original_operations#>>'{0,key}' IN ('core.company.create', 'core.person.create')
                                  AND jsonb_typeof(original_operations#>'{0,input,name}') = 'string'
                                  AND length(btrim(original_operations#>>'{0,input,name}')) BETWEEN 1 AND 160
                             THEN btrim(original_operations#>>'{0,input,name}') END
                 FROM base_agent_api_reviews
                 WHERE tenant_id=$1 AND user_id=$2 AND status IN ('open','refused')
                   AND ($5::text[] IS NULL OR id=ANY($5))
                 ORDER BY created_at DESC, seq DESC LIMIT $3 OFFSET $4",
                &[&scope.tenant(), &scope.user(), &limit, &offset.max(0), &ids, &browser],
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
                entry_count: row.get::<_, i32>(6).max(1) as usize,
                target_steps: row.get::<_, Option<Value>>(7).unwrap_or(Value::Null),
                draft_name: row.get(8),
            })
            .collect())
    }
}
