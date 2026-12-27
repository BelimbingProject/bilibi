//! Article usefulness votes (`core_knowledge_votes`), daily deduplicated views
//! (`core_knowledge_views`), and staff usefulness summaries.
use crate::{store, Knowledge, Revision, PORTAL_VIEW, RATING_RECORD, VIEW};
use bilibi_authz::authorize_portal;
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::{PortalScope, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingSummary {
    pub article_id: i64,
    pub revision_id: i64,
    pub useful_count: i32,
    pub not_useful_count: i32,
    pub view_count: i32,
    pub own_vote: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsefulnessSummary {
    pub published_articles: i64,
    pub total_views: i64,
    pub useful_votes: i64,
    pub not_useful_votes: i64,
}

async fn refresh_vote_counts(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    revision_id: i64,
) -> Result<(i32, i32, i32)> {
    let row = sql
        .query_one(
            "WITH totals AS (\
                SELECT \
                    COALESCE(COUNT(*) FILTER (WHERE useful), 0)::integer AS u, \
                    COALESCE(COUNT(*) FILTER (WHERE NOT useful), 0)::integer AS nu \
                FROM core_knowledge_votes \
                WHERE tenant_id=$1 AND revision_id=$2\
             ) \
             UPDATE core_knowledge_revisions r \
             SET useful_count = totals.u, not_useful_count = totals.nu \
             FROM totals \
             WHERE r.tenant_id=$1 AND r.id=$2 \
             RETURNING r.useful_count, r.not_useful_count, r.view_count",
            &[&tenant, &revision_id],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

fn check_vote_revision(expected: Option<i64>, current: i64) -> Result<()> {
    if expected.is_some_and(|id| id != current) {
        return Err(Error::refused("Open the updated article to vote."));
    }
    Ok(())
}

// Call only with a revision from the same authorized portal read.
pub(crate) async fn customer_vote(
    client: &(impl tokio_postgres::GenericClient + Sync),
    portal: &PortalScope,
    revision_id: i64,
) -> Result<Option<bool>> {
    Ok(client.query_opt(
        "SELECT useful FROM core_knowledge_votes WHERE tenant_id=$1 AND revision_id=$2 AND voter_kind='customer' AND voter_id=$3",
        &[&portal.scope().tenant(), &revision_id, &portal.person().get()],
    ).await?.map(|r| r.get(0)))
}

impl Knowledge {
    pub async fn rating(
        &self,
        db: &mut Db,
        scope: &Scope,
        article_id: i64,
    ) -> Result<RatingSummary> {
        let client = db.get().await?;
        self.rating_on(&**client, scope, article_id).await
    }

    pub async fn rating_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
    ) -> Result<RatingSummary> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let rev = self.revision_on(client, &scope, article_id, None).await?;
        let target_rev_id = rev.published_revision_id.unwrap_or(rev.id);
        let counts = client
            .query_one(
                "SELECT useful_count, not_useful_count, view_count \
                 FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &target_rev_id],
            )
            .await?;
        let own_vote = client
            .query_opt(
                "SELECT useful FROM core_knowledge_votes \
                 WHERE tenant_id=$1 AND revision_id=$2 AND voter_kind='user' AND voter_id=$3",
                &[&scope.tenant(), &target_rev_id, &scope.user()],
            )
            .await?
            .map(|r| r.get(0));
        Ok(RatingSummary {
            article_id: rev.article_id,
            revision_id: target_rev_id,
            useful_count: counts.get(0),
            not_useful_count: counts.get(1),
            view_count: counts.get(2),
            own_vote,
        })
    }

    pub async fn preview_rate(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        revision_id: Option<i64>,
        useful: Option<bool>,
    ) -> Result<Value> {
        let current = self.rating_on(client, scope, article_id).await?;
        check_vote_revision(revision_id, current.revision_id)?;
        Ok(json!({
            "article_id": current.article_id,
            "revision_id": current.revision_id,
            "previous_vote": current.own_vote,
            "useful": useful,
        }))
    }

    pub async fn rate(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        revision_id: Option<i64>,
        useful: Option<bool>,
    ) -> Result<RatingSummary> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, VIEW).await?;
        store::lock(tx.sql(), &scope).await?;
        let current = self.rating_on(tx.sql(), &scope, article_id).await?;
        check_vote_revision(revision_id, current.revision_id)?;
        let (tenant, voter) = (scope.tenant(), scope.user());
        let rev_id = current.revision_id;
        let art_id = current.article_id;
        let prev = current.own_vote;
        if prev == useful {
            return Ok(current);
        }
        let (u, nu, views) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    match useful {
                        Some(val) => {
                            sql.execute(
                                "INSERT INTO core_knowledge_votes(\
                                    tenant_id, article_id, revision_id, voter_kind, voter_id, useful, voted_at\
                                 ) VALUES ($1, $2, $3, 'user', $4, $5, now()) \
                                 ON CONFLICT (tenant_id, revision_id, voter_kind, voter_id) \
                                 DO UPDATE SET useful=EXCLUDED.useful, voted_at=now()",
                                &[&tenant, &art_id, &rev_id, &voter, &val],
                            )
                            .await?;
                        }
                        None => {
                            sql.execute(
                                "DELETE FROM core_knowledge_votes \
                                 WHERE tenant_id=$1 AND revision_id=$2 AND voter_kind='user' AND voter_id=$3",
                                &[&tenant, &rev_id, &voter],
                            )
                            .await?;
                        }
                    }
                    let counts = refresh_vote_counts(sql, tenant, rev_id).await?;
                    Ok((
                        counts,
                        vec![Change {
                            kind: RATING_RECORD.into(),
                            id: rev_id,
                            old: json!({"voter_kind": "user", "voter_id": voter, "useful": prev}),
                            new: json!({"voter_kind": "user", "voter_id": voter, "useful": useful}),
                        }],
                    ))
                })
            })
            .await?;
        Ok(RatingSummary {
            article_id: art_id,
            revision_id: rev_id,
            useful_count: u,
            not_useful_count: nu,
            view_count: views,
            own_vote: useful,
        })
    }

    pub async fn record_view(&self, db: &mut Db, scope: &Scope, article_id: i64) -> Result<()> {
        let client = db.get_mut().await?;
        let fresh = self.fresh(&**client, scope, VIEW).await?;
        let rev = self
            .revision_on(&**client, &fresh, article_id, None)
            .await?;
        let Some(pub_rev_id) = rev.published_revision_id else {
            return Ok(());
        };
        let mut tx = self
            .boundary
            .begin(
                client,
                fresh.mutation_context("core.knowledge.article.viewed"),
            )
            .await?;
        let (tenant, viewer) = (fresh.tenant(), fresh.user());
        let art_id = rev.article_id;
        let company = self.parties.primary_organisation(tx.sql(), &fresh).await?;
        let today = bilibi_datetime::company_today(tx.sql(), &fresh, company)
            .await?
            .to_string();
        let already = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM core_knowledge_views \
                 WHERE tenant_id=$1 AND revision_id=$2 AND viewer_kind='user' AND viewer_id=$3 AND day=$4::text::date",
                &[&tenant, &pub_rev_id, &viewer, &today],
            )
            .await?
            .is_some();
        if already {
            tx.rollback().await?;
            return Ok(());
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let inserted = sql
                    .execute(
                        "INSERT INTO core_knowledge_views(\
                            tenant_id, article_id, revision_id, viewer_kind, viewer_id, day\
                         ) VALUES ($1, $2, $3, 'user', $4, $5::text::date) \
                         ON CONFLICT DO NOTHING",
                        &[&tenant, &art_id, &pub_rev_id, &viewer, &today],
                    )
                    .await?;
                if inserted > 0 {
                    sql.execute(
                        "UPDATE core_knowledge_revisions SET view_count = view_count + 1 \
                         WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &pub_rev_id],
                    )
                    .await?;
                }
                Ok((
                    (),
                    vec![Change {
                        kind: RATING_RECORD.into(),
                        id: pub_rev_id,
                        old: json!({}),
                        new: json!({"viewed": true, "viewer_kind": "user", "viewer_id": viewer, "counted": inserted > 0}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await
    }

    pub async fn portal_rating(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        article_id: i64,
    ) -> Result<Option<bool>> {
        let client = db.get().await?;
        let fresh = PortalScope::seal(
            self.authentication
                .reprove(&**client, portal.scope())
                .await?,
        )?;
        authorize_portal(&**client, &fresh, PORTAL_VIEW).await?;
        let rev_id = self
            .portal_revision_id(&**client, &fresh, article_id)
            .await?;
        customer_vote(&**client, &fresh, rev_id).await
    }

    pub async fn portal_rate(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        article_id: i64,
        revision_id: Option<i64>,
        useful: Option<bool>,
    ) -> Result<Option<bool>> {
        let client = db.get_mut().await?;
        let fresh = PortalScope::seal(
            self.authentication
                .reprove(&**client, portal.scope())
                .await?,
        )?;
        authorize_portal(&**client, &fresh, PORTAL_VIEW).await?;
        let mut tx = self
            .boundary
            .begin(client, fresh.mutation_context("portal.knowledge.rated"))
            .await?;
        store::lock(tx.sql(), fresh.scope()).await?;
        let rev_id = self
            .portal_revision_id(tx.sql(), &fresh, article_id)
            .await?;
        check_vote_revision(revision_id, rev_id)?;
        let tenant = fresh.scope().tenant();
        let voter = fresh.person().get();
        let prev = tx
            .sql()
            .query_opt(
                "SELECT useful FROM core_knowledge_votes \
                 WHERE tenant_id=$1 AND revision_id=$2 AND voter_kind='customer' AND voter_id=$3",
                &[&tenant, &rev_id, &voter],
            )
            .await?
            .map(|r| r.get::<_, bool>(0));
        if prev == useful {
            tx.rollback().await?;
            return Ok(useful);
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                match useful {
                    Some(val) => {
                        sql.execute(
                            "INSERT INTO core_knowledge_votes(\
                                tenant_id, article_id, revision_id, voter_kind, voter_id, useful, voted_at\
                             ) VALUES ($1, $2, $3, 'customer', $4, $5, now()) \
                             ON CONFLICT (tenant_id, revision_id, voter_kind, voter_id) \
                             DO UPDATE SET useful=EXCLUDED.useful, voted_at=now()",
                            &[&tenant, &article_id, &rev_id, &voter, &val],
                        )
                        .await?;
                    }
                    None => {
                        sql.execute(
                            "DELETE FROM core_knowledge_votes \
                             WHERE tenant_id=$1 AND revision_id=$2 AND voter_kind='customer' AND voter_id=$3",
                            &[&tenant, &rev_id, &voter],
                        )
                        .await?;
                    }
                }
                let _ = refresh_vote_counts(sql, tenant, rev_id).await?;
                Ok((
                    (),
                    vec![Change {
                        kind: RATING_RECORD.into(),
                        id: rev_id,
                        old: json!({"voter_kind": "customer", "voter_id": voter, "useful": prev}),
                        new: json!({"voter_kind": "customer", "voter_id": voter, "useful": useful}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(useful)
    }

    pub async fn portal_record_view(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        article_id: i64,
        revision_id: i64,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        let fresh = PortalScope::seal(
            self.authentication
                .reprove(&**client, portal.scope())
                .await?,
        )?;
        authorize_portal(&**client, &fresh, PORTAL_VIEW).await?;
        let rev_id = self
            .portal_revision_id(&**client, &fresh, article_id)
            .await?;
        if rev_id != revision_id {
            return Ok(());
        }
        // A repeat visit can matter to a contributor even when today's view was counted.
        for hook in &self.portal_help_hooks {
            if let crate::PortalHelpHook::ArticleView(view) = hook {
                let _ = view(db, &fresh, article_id, revision_id).await;
            }
        }
        let mut tx = self
            .boundary
            .begin(
                db.get_mut().await?,
                fresh.mutation_context("portal.knowledge.viewed"),
            )
            .await?;
        let tenant = fresh.scope().tenant();
        let viewer = fresh.person().get();
        let today = bilibi_datetime::company_today(tx.sql(), fresh.scope(), None)
            .await?
            .to_string();
        let already = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM core_knowledge_views \
                 WHERE tenant_id=$1 AND revision_id=$2 AND viewer_kind='customer' AND viewer_id=$3 AND day=$4::text::date",
                &[&tenant, &rev_id, &viewer, &today],
            )
            .await?
            .is_some();
        if already {
            tx.rollback().await?;
            return Ok(());
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let inserted = sql
                    .execute(
                        "INSERT INTO core_knowledge_views(\
                            tenant_id, article_id, revision_id, viewer_kind, viewer_id, day\
                         ) VALUES ($1, $2, $3, 'customer', $4, $5::text::date) \
                         ON CONFLICT DO NOTHING",
                        &[&tenant, &article_id, &rev_id, &viewer, &today],
                    )
                    .await?;
                if inserted > 0 {
                    sql.execute(
                        "UPDATE core_knowledge_revisions SET view_count = view_count + 1 \
                         WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &rev_id],
                    )
                    .await?;
                }
                Ok((
                    (),
                    vec![Change {
                        kind: RATING_RECORD.into(),
                        id: rev_id,
                        old: json!({}),
                        new: json!({"viewed": true, "viewer_kind": "customer", "viewer_id": viewer, "counted": inserted > 0}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await
    }

    pub async fn most_useful(
        &self,
        db: &mut Db,
        scope: &Scope,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        let cap = i64::try_from(limit.clamp(1, 50)).unwrap_or(10);
        store::query_revisions(
            &**client,
            &format!(
                "{} WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                 AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                 AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now()) \
                 ORDER BY r.useful_count DESC, r.view_count DESC, a.id DESC LIMIT $2",
                store::SELECT_REVISION
            ),
            &[&scope.tenant(), &cap],
        )
        .await
    }

    pub async fn usefulness(&self, db: &mut Db, scope: &Scope) -> Result<UsefulnessSummary> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        let row = client
            .query_one(
                "SELECT \
                    COUNT(*)::bigint, \
                    COALESCE(SUM(r.view_count), 0)::bigint, \
                    COALESCE(SUM(r.useful_count), 0)::bigint, \
                    COALESCE(SUM(r.not_useful_count), 0)::bigint \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                   AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now())",
                &[&scope.tenant()],
            )
            .await?;
        Ok(UsefulnessSummary {
            published_articles: row.get(0),
            total_views: row.get(1),
            useful_votes: row.get(2),
            not_useful_votes: row.get(3),
        })
    }
}
