//! Scheduled due publication, scheduled expiry, and 90-day unanswered-question
//! retention sweep (`core/knowledge.publishing`, every 5 minutes per tenant).
use crate::{
    gaps, readers, store, workflow, Knowledge, Revision, MODULE, PUBLISH, PUBLISHING_PRINCIPAL,
    PUBLISHING_SERVICE,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome};
use bilibi_schedule::{Definition, ExecutionPrincipal, Misfire, Overlap, Reach, Schedule};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::Transaction;

const WORKER: &str = "core/knowledge-publishing";
const PAGE: i64 = 100;

pub(crate) struct Publishing {
    pub owner: Arc<Knowledge>,
    pub schedule: Arc<Schedule>,
}

pub(crate) fn parse_instant(value: &str) -> Result<Option<jiff::Timestamp>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 40 {
        return Err(Error::Invalid);
    }
    trimmed.parse().map(Some).map_err(|_| {
        Error::refused(
            "Enter an ISO 8601 timestamp with its UTC offset, such as 2026-12-01T09:00:00Z.",
        )
    })
}

pub(crate) async fn authorize_due(
    tx: &Transaction<'_>,
    scope: &Scope,
    revision: &Revision,
    to: &str,
) -> Result<()> {
    bilibi_authz::authorize_key(tx, scope, PUBLISH).await?;
    let due: bool = tx
        .query_one(
            "SELECT COALESCE(\
                CASE \
                    WHEN $3='published' THEN status='approved' AND publish_at<=now() \
                         AND (expires_at IS NULL OR expires_at>now()) \
                    WHEN $3='expired' THEN status IN ('approved', 'published') AND expires_at<=now() \
                    ELSE false \
                END, false) \
             FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &revision.id, &to],
        )
        .await?
        .get(0);
    if !due {
        return Err(Error::refused(
            "This revision is not due for scheduled publication or expiry.",
        ));
    }
    Ok(())
}

macro_rules! due_query {
    ($which:literal) => {
        concat!(
            "SELECT r.id, CASE WHEN r.expires_at<=now() THEN 'expired' ELSE 'published' END \
             FROM core_knowledge_revisions r \
             JOIN core_knowledge_articles a \
               ON a.tenant_id=r.tenant_id AND a.id=r.article_id \
             WHERE r.tenant_id=$1 AND r.deleted_at IS NULL AND a.deleted_at IS NULL \
               AND ((r.status='approved' AND r.publish_at<=now() \
                     AND (r.expires_at IS NULL OR r.expires_at>now())) \
                    OR (r.status IN ('approved', 'published') AND r.expires_at<=now())) \
               AND ",
            $which
        )
    };
}

pub(crate) async fn tell_author(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision: &Revision,
    title: &str,
) -> Result<()> {
    let author = owner
        .notifications
        .eligible(tx, &[revision.author_id])
        .await?;
    // An author who may no longer read the article hears nothing more of it.
    if author.is_empty()
        || !readers::account_opens(owner, tx.sql(), scope, revision.author_id, revision.id).await?
    {
        return Ok(());
    }
    owner
        .notifications
        .notify(
            tx,
            scope,
            &author,
            &bilibi_notifications::Notice::new(title)
                .url(crate::web::revision_path(revision.article_id, revision.id)),
        )
        .await
}

impl Publishing {
    async fn run_tenant(&self, db: &mut Db, execution: &Execution) -> Result<()> {
        let captured = execution.scope().ok_or(Error::Unauthorized)?;
        let fresh_scope = {
            let client = db.get_mut().await?;
            let reproved = self
                .owner
                .authentication
                .reprove(&**client, captured)
                .await?;
            bilibi_authz::authorize_key(&**client, &reproved, PUBLISH).await?;
            reproved
        };

        let mut after = 0_i64;
        let mut failed: Option<Error> = None;
        loop {
            let ids: Vec<i64> = {
                let client = db.get().await?;
                client
                    .query(
                        due_query!("r.id>$2 ORDER BY r.id LIMIT $3"),
                        &[&fresh_scope.tenant(), &after, &PAGE],
                    )
                    .await?
                    .iter()
                    .map(|r| r.get(0))
                    .collect()
            };
            for &id in &ids {
                let client = db.get_mut().await?;
                let mut tx = execution
                    .begin(client, "core.knowledge.publishing.completed")
                    .await?;
                let (owner, scope_clone) = (self.owner.clone(), fresh_scope.clone());
                let moved = tx
                    .coordinate(move |tx| {
                        Box::pin(async move { move_one(&owner, tx, &scope_clone, id).await })
                    })
                    .await;
                match moved {
                    Ok(true) => tx.commit().await?,
                    Ok(false) => tx.rollback().await?,
                    Err(error @ (Error::Forbidden | Error::Unauthorized)) => return Err(error),
                    Err(error) => {
                        tx.rollback().await?;
                        failed.get_or_insert(error);
                    }
                }
            }
            match ids.last() {
                Some(&last) if i64::try_from(ids.len()).unwrap_or(0) == PAGE => after = last,
                _ => break,
            }
        }

        if let Err(err) = gaps::sweep_expired_gaps(db, execution, fresh_scope.tenant()).await {
            failed.get_or_insert(err);
        }

        failed.map_or(Ok(()), Err)
    }
}

async fn move_one(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
) -> Result<bool> {
    let scope = owner.authentication.reprove(tx.sql(), scope).await?;
    bilibi_authz::authorize_key(tx.sql(), &scope, PUBLISH).await?;
    store::lock(tx.sql(), &scope).await?;
    let Some(row) = tx
        .sql()
        .query_opt(due_query!("r.id=$2"), &[&scope.tenant(), &id])
        .await?
    else {
        return Ok(false);
    };
    let to: &str = row.get(1);
    let revision = store::revision_by_id(tx.sql(), scope.tenant(), id).await?;
    if to == "published" {
        workflow::publish(owner, tx, &scope, &revision, true).await?;
        tell_author(
            owner,
            tx,
            &scope,
            &revision,
            "Scheduled knowledge article published",
        )
        .await?;
        return Ok(true);
    }
    owner
        .workflow
        .transition_in(
            tx,
            &scope,
            workflow::REVISION_SUBJECT,
            revision.id,
            to,
            bilibi_workflow::Request {
                expected_version: Some(revision.version),
                input: json!({"scheduled": true}),
                ..Default::default()
            },
        )
        .await?;
    tell_author(
        owner,
        tx,
        &scope,
        &revision,
        "Knowledge article expired and needs review",
    )
    .await?;
    Ok(true)
}

impl Handler for Publishing {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.schedule
                .run(db, execution, args, async move |db, _| {
                    match self.run_tenant(db, execution).await {
                        Ok(()) => Outcome::Completed,
                        Err(Error::Forbidden | Error::Unauthorized) => {
                            Outcome::Cancel("knowledge_publishing_refused")
                        }
                        Err(_) => Outcome::Retry("knowledge_publishing_failed"),
                    }
                })
                .await
        })
    }
}

fn arguments(value: Value) -> Result<Value> {
    if value.as_object().is_some_and(|v| v.is_empty()) {
        Ok(value)
    } else {
        Err(Error::Invalid)
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Contribution::new(
        bilibi_queue::WORKERS,
        WORKER,
        provenance!(),
        &bilibi_queue::Worker {
            max_attempts: 3,
            validate: |value| bilibi_schedule::worker::validate(value, arguments),
        },
    )
}

inventory::submit! {
    Contribution::new(
        bilibi_queue::HANDLERS,
        WORKER,
        provenance!(),
        &bilibi_queue::HandlerBinding {
            service: PUBLISHING_SERVICE,
            capability: bilibi_schedule::EXECUTE,
        },
    )
}

inventory::submit! {
    Contribution::new(
        bilibi_queue::CAPABILITY_POLICIES,
        WORKER,
        provenance!(),
        &bilibi_schedule::TENANT_POLICY,
    )
}

inventory::submit! {
    Contribution::new(
        bilibi_schedule::DEFINITIONS,
        WORKER,
        provenance!(),
        &Definition {
            name: "Knowledge publication and expiry",
            expression: "*/5 * * * *",
            timezone: "Etc/UTC",
            task_name: "Publish due revisions, expire elapsed ones and sweep old unanswered questions",
            worker: WORKER,
            args: || json!({}),
            overlap: Overlap::Forbid,
            misfire: Misfire::Coalesce,
            reach: Reach::EachTenant,
            owner_route: None,
        },
    )
}

inventory::submit! {
    Contribution::new(
        bilibi_schedule::EXECUTION_PRINCIPALS,
        WORKER,
        provenance!(),
        &ExecutionPrincipal {
            principal: PUBLISHING_PRINCIPAL,
        },
    )
}
