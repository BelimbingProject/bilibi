//! Generic cross-module related-record links (`core_knowledge_links`) via
//! `base/records`. Links help staff find articles from related work without
//! widening article access.
use crate::{readers, store, Knowledge, Reference, Revision, AUTHOR, LINK_RECORD, VIEW};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{GenericClient, Transaction};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedLink {
    pub id: i64,
    pub article_id: i64,
    pub record: Reference,
    pub linked_by: i64,
    pub linked_at: String,
}

/// Register under [`crate::LINK_WRITE_GUARDS`] with the record kind as contribution ID.
/// Only an explicit true permits a link change after the normal record access checks.
pub struct LinkWriteGuard {
    pub check: for<'a> fn(&'a dyn ProofClient, &'a Scope, &'a Reference) -> ProofFuture<'a, bool>,
}

pub enum UnlinkTarget {
    LinkId(i64),
    Record(Reference),
}

/// Refuses an article `scope` may not read as it refuses a missing one.
pub(crate) async fn article_exists(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    article_id: i64,
) -> Result<()> {
    if article_id <= 0 {
        return Err(Error::NotFound);
    }
    let closed = readers::closed(client, scope).await?;
    client
        .query_opt(
            &format!(
                "SELECT 1 FROM core_knowledge_articles a \
                 WHERE a.tenant_id=$1 AND a.id=$2 AND a.deleted_at IS NULL AND {}",
                readers::article_open(3)
            ),
            &[&scope.tenant(), &article_id, &closed],
        )
        .await?
        .map(|_| ())
        .ok_or(Error::NotFound)
}

pub(crate) async fn insert_links_in(
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
    article_id: i64,
    references: &[Reference],
) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for reference in references {
        let inserted = sql
            .query_opt(
                "INSERT INTO core_knowledge_links(tenant_id, article_id, record_kind, record_id, linked_by) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (tenant_id, article_id, record_kind, record_id) DO NOTHING \
                 RETURNING id",
                &[&tenant, &article_id, &reference.kind, &reference.id, &user],
            )
            .await?;
        if let Some(row) = inserted {
            let link_id: i64 = row.get(0);
            changes.push(Change {
                kind: LINK_RECORD.into(),
                id: link_id,
                old: json!({}),
                new: json!({
                    "article_id": article_id,
                    "record_kind": reference.kind,
                    "record_id": reference.id,
                }),
            });
        }
    }
    Ok(changes)
}

pub(crate) async fn list_for_article_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    article_id: i64,
) -> Result<Vec<RelatedLink>> {
    article_exists(client, scope, article_id).await?;
    Ok(client
        .query(
            "SELECT id, article_id, record_kind, record_id, linked_by, to_json(linked_at)#>>'{}' \
             FROM core_knowledge_links \
             WHERE tenant_id=$1 AND article_id=$2 \
             ORDER BY id DESC LIMIT 100",
            &[&scope.tenant(), &article_id],
        )
        .await?
        .into_iter()
        .map(|row| RelatedLink {
            id: row.get(0),
            article_id: row.get(1),
            record: Reference {
                kind: row.get(2),
                id: row.get(3),
            },
            linked_by: row.get(4),
            linked_at: row.get(5),
        })
        .collect())
}

impl Knowledge {
    async fn authorize_link_write(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        record: &Reference,
    ) -> Result<()> {
        if let Some(guard) = self.link_write_guards.get(record.kind.as_str()) {
            if !(guard.check)(client, scope, record).await? {
                return Err(Error::Forbidden);
            }
        }
        Ok(())
    }

    pub(crate) async fn check_link_target(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        target: &Reference,
    ) -> Result<Reference> {
        let checked = self
            .records
            .check(client, scope, &target.kind, &target.id)
            .await?
            .map_err(|e| Error::refused(e.message()))?;
        self.authorize_link_write(client, scope, &checked).await?;
        Ok(checked)
    }

    pub async fn preview_link_record(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        target: &Reference,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        article_exists(client, &scope, article_id).await?;
        let checked = self.check_link_target(client, &scope, target).await?;
        let already = client
            .query_opt(
                "SELECT 1 FROM core_knowledge_links \
                 WHERE tenant_id=$1 AND article_id=$2 AND record_kind=$3 AND record_id=$4",
                &[&scope.tenant(), &article_id, &checked.kind, &checked.id],
            )
            .await?
            .is_some();
        Ok(json!({
            "article_id": article_id,
            "record": checked,
            "already_linked": already,
        }))
    }

    pub async fn link_record(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        target: &Reference,
    ) -> Result<RelatedLink> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, AUTHOR).await?;
        store::lock(tx.sql(), &scope).await?;
        article_exists(tx.sql(), &scope, article_id).await?;
        let checked = self.check_link_target(tx.sql(), &scope, target).await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let target_ref = checked.clone();
        if let Some(row) = tx
            .sql()
            .query_opt(
                "SELECT id, article_id, record_kind, record_id, linked_by, to_json(linked_at)#>>'{}' \
                 FROM core_knowledge_links \
                 WHERE tenant_id=$1 AND article_id=$2 AND record_kind=$3 AND record_id=$4",
                &[&tenant, &article_id, &target_ref.kind, &target_ref.id],
            )
            .await?
        {
            return Ok(RelatedLink {
                id: row.get(0),
                article_id: row.get(1),
                record: Reference {
                    kind: row.get(2),
                    id: row.get(3),
                },
                linked_by: row.get(4),
                linked_at: row.get(5),
            });
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let changes =
                    insert_links_in(sql, tenant, user, article_id, std::slice::from_ref(&target_ref)).await?;
                let row = sql
                    .query_one(
                        "SELECT id, article_id, record_kind, record_id, linked_by, to_json(linked_at)#>>'{}' \
                         FROM core_knowledge_links \
                         WHERE tenant_id=$1 AND article_id=$2 AND record_kind=$3 AND record_id=$4",
                        &[&tenant, &article_id, &target_ref.kind, &target_ref.id],
                    )
                    .await?;
                Ok((
                    RelatedLink {
                        id: row.get(0),
                        article_id: row.get(1),
                        record: Reference {
                            kind: row.get(2),
                            id: row.get(3),
                        },
                        linked_by: row.get(4),
                        linked_at: row.get(5),
                    },
                    changes,
                ))
            })
        })
        .await
    }

    pub async fn preview_unlink_record(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        target: &UnlinkTarget,
    ) -> Result<RelatedLink> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        bilibi_authz::authorize_key(client, &scope, VIEW).await?;
        article_exists(client, &scope, article_id).await?;
        let (link_id, kind, record_id) = match target {
            UnlinkTarget::LinkId(id) => (Some(id), None, None),
            UnlinkTarget::Record(record) => {
                (None, Some(record.kind.as_str()), Some(record.id.as_str()))
            }
        };
        let row = client
            .query_opt(
                "SELECT id, article_id, record_kind, record_id, linked_by, to_json(linked_at)#>>'{}' \
                 FROM core_knowledge_links \
                 WHERE tenant_id=$1 AND article_id=$2 AND (id=$3 OR (record_kind=$4 AND record_id=$5))",
                &[&scope.tenant(), &article_id, &link_id, &kind, &record_id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let record = Reference {
            kind: row.get(2),
            id: row.get(3),
        };
        let survivor = self
            .records
            .readable_target(client, &scope, &record.kind, &record.id)
            .await?
            .ok_or(Error::NotFound)?;
        self.authorize_link_write(client, &scope, &survivor).await?;
        Ok(RelatedLink {
            id: row.get(0),
            article_id: row.get(1),
            record,
            linked_by: row.get(4),
            linked_at: row.get(5),
        })
    }

    pub async fn unlink_record(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        target: &UnlinkTarget,
    ) -> Result<Reference> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        store::lock(tx.sql(), scope).await?;
        let found = self
            .preview_unlink_record(tx.sql(), scope, article_id, target)
            .await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "DELETE FROM core_knowledge_links WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &found.id],
                )
                .await?;
                Ok((
                    found.record.clone(),
                    vec![Change {
                        kind: LINK_RECORD.into(),
                        id: found.id,
                        old: json!({
                            "article_id": found.article_id,
                            "record_kind": found.record.kind,
                            "record_id": found.record.id,
                        }),
                        new: json!({}),
                    }],
                ))
            })
        })
        .await
    }

    /// Related records linked to `article_id`, filtered to references the
    /// caller may read (`Records::readable_references`).
    pub async fn links_for_article(
        &self,
        db: &Db,
        scope: &Scope,
        article_id: i64,
    ) -> Result<Vec<RelatedLink>> {
        let client = db.get().await?;
        self.links_for_article_on(&**client, scope, article_id)
            .await
    }

    pub(crate) async fn links_for_article_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
    ) -> Result<Vec<RelatedLink>> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let all = list_for_article_on(client, &scope, article_id).await?;
        if all.is_empty() {
            return Ok(all);
        }
        let refs: Vec<Reference> = all.iter().map(|l| l.record.clone()).collect();
        let readable = self
            .records
            .readable_references(client, &scope, &refs)
            .await?;
        Ok(all
            .into_iter()
            .filter(|l| readable.contains(&l.record))
            .collect())
    }

    /// Articles linked to `target` (either through `core_knowledge_links` or
    /// `core_knowledge_articles.source`), honouring merge redirects via
    /// `Records::matching` inside a `REPEATABLE READ` transaction.
    pub async fn articles_for_record(
        &self,
        db: &mut Db,
        scope: &Scope,
        target: &Reference,
    ) -> Result<Vec<Revision>> {
        Ok(self
            .record_articles(db, scope, target)
            .await?
            .into_iter()
            .map(|article| article.revision)
            .collect())
    }

    pub(crate) async fn record_articles(
        &self,
        db: &mut Db,
        scope: &Scope,
        target: &Reference,
    ) -> Result<Vec<RecordArticle>> {
        let client = db.get_mut_to_read().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let rows = self.articles_for_record_in(&tx, scope, target).await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn articles_for_record_in(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        target: &Reference,
    ) -> Result<Vec<RecordArticle>> {
        tx.batch_execute(bilibi_grid::BOUNDS).await?;
        let scope = self.fresh(tx, scope, VIEW).await?;
        let Some(matched) = self
            .records
            .matching(tx, &scope, &target.kind, &target.id)
            .await?
        else {
            return Err(Error::NotFound);
        };
        let closed = readers::closed(tx, &scope).await?;
        let (tenant, kind, survivor) = matched.parameters();
        let subquery = matched.sql();
        let sql = format!(
            "WITH targets AS ({subquery}),
                  revisions AS ({select_revision} WHERE r.tenant_id=$1
                     AND a.deleted_at IS NULL AND r.deleted_at IS NULL AND r.id=({current}) AND {readable})
             SELECT * FROM (
               SELECT revisions.*,
                 COALESCE(($1, source_kind, source_id) IN (SELECT * FROM targets), false) AS origin,
                 (
                    SELECT l.id FROM core_knowledge_links l
                    WHERE l.tenant_id=$1 AND l.article_id=revisions.article_id
                      AND (l.tenant_id, l.record_kind, l.record_id) IN (SELECT * FROM targets)
                    ORDER BY l.id DESC LIMIT 1
                 ) AS link_id
               FROM revisions
             ) related
             WHERE origin OR link_id IS NOT NULL
             ORDER BY article_id DESC LIMIT 50",
            select_revision = store::SELECT_REVISION,
            current = readers::current(4),
            readable = readers::readable(4),
        );
        let rows = tx
            .query(&sql, &[&tenant, &kind, &survivor, &closed])
            .await?
            .into_iter()
            .map(|row| RecordArticle {
                origin: row.get("origin"),
                link_id: row.get("link_id"),
                revision: store::decode_revision(row),
            })
            .collect();
        Ok(rows)
    }
}

pub(crate) struct RecordArticle {
    pub revision: Revision,
    pub origin: bool,
    pub link_id: Option<i64>,
}
