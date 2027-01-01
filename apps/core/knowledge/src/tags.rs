//! The tags in use across the tenant's articles.
use crate::{readers, Knowledge, VIEW};
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;

impl Knowledge {
    /// Up to 50 tags in use on the tenant's articles that contain `text`: an
    /// exact match first, then the most used.
    pub(crate) async fn search_tags(
        &self,
        db: &Db,
        scope: &Scope,
        text: &str,
    ) -> Result<Vec<String>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        let closed = readers::closed(&**client, &scope).await?;
        let rows = client
            .query(
                &format!(
                    "SELECT t \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id \
                  AND r.id IN (a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
                  AND r.deleted_at IS NULL, \
                 LATERAL unnest(r.tags) AS t \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND strpos(t, $2) > 0 AND {} \
                 GROUP BY t ORDER BY t=$2 DESC, COUNT(DISTINCT a.id) DESC, t LIMIT 50",
                    readers::readable(3)
                ),
                &[&scope.tenant(), &text.trim().to_lowercase(), &closed],
            )
            .await?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }
}
