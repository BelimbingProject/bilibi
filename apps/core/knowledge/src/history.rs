//! The History of the knowledge pages.
use crate::{
    readers, store, web::SERVICE, ARTICLE_RECORD, AUTHOR, CATEGORY_RECORD, LANGUAGE_RECORD, MANAGE,
    TEMPLATE_RECORD,
};
use bilibi_authz::history::{holds_any, Editors, HistorySet, RecordEditors, Shows};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};

bilibi_authz::page_history!(
    "core/knowledge",
    SERVICE,
    ["article"],
    Shows::Record {
        kinds: &[ARTICLE_RECORD],
        id: "id",
        editors: Editors::Owner(&Authors),
    }
);
bilibi_authz::page_history!(
    "core/knowledge",
    SERVICE,
    ["list"],
    Shows::Sets(&[
        HistorySet::new(CATEGORY_RECORD, "Category", &["name"], &[MANAGE]),
        HistorySet::new(TEMPLATE_RECORD, "Template", &["name"], &[MANAGE]),
        HistorySet::new(LANGUAGE_RECORD, "Language", &["name"], &[MANAGE]),
    ])
);
bilibi_authz::page_history!(
    "core/knowledge",
    SERVICE,
    ["citation"],
    Shows::None("Shows a passage of an article, which is edited on the article's page.")
);

bilibi_authz::history_names!(
    "core/knowledge",
    [ARTICLE_RECORD],
    [
        ("author_id", "users"),
        ("parent_article_id", "core_knowledge_articles"),
        ("category_id", "core_knowledge_categories"),
    ]
);

/// Whoever may change the article: an author whose draft it is, any author
/// once it is published, and a knowledge manager. A review that locks the
/// draft for a while does not take its History away.
struct Authors;
impl RecordEditors for Authors {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(false);
            };
            if !holds_any(db, scope, &[AUTHOR]).await? {
                return Ok(false);
            }
            let manager = holds_any(db, scope, &[MANAGE]).await?;
            let client = db.get().await?;
            let Some(row) = client
                .query_opt(
                    "SELECT active_revision_id FROM core_knowledge_articles \
                     WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                    &[&scope.tenant(), &id],
                )
                .await?
            else {
                return Ok(false);
            };
            let Some(revision) = row.get::<_, Option<i64>>(0) else {
                return Ok(false);
            };
            // History quotes every revision, so one the reader may not open
            // closes all of it.
            let closed = readers::closed(&**client, scope).await?;
            let hidden = client
                .query_opt(
                    "SELECT 1 FROM core_knowledge_revisions \
                     WHERE tenant_id=$1 AND article_id=$2 AND category_id = ANY($3) LIMIT 1",
                    &[&scope.tenant(), &id, &closed],
                )
                .await?;
            if hidden.is_some() {
                return Ok(false);
            }
            let revision = store::revision(&**client, scope, revision).await?;
            Ok(manager
                || revision.author_id == scope.user()
                || matches!(revision.status.as_str(), "published" | "expired"))
        })
    }
}
