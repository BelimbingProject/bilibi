//! Article status transitions (`transition_article`), draft/expired revision
//! deletion (`delete_revision`, including manager recovery of stranded drafts),
//! and service-context draft creation (`draft_from`).
use crate::{
    approval::{self, MoveStep, CASE_KEY, REVIEW_SUBJECT_KEY},
    authoring::{
        check_can_publish_or_submit_on, preview_publish_status, publish_or_submit_draft_in,
        CreateArticleInput,
    },
    readers, store, workflow, Draft, Knowledge, Reference, Revision, APPROVE, ARTICLE_RECORD,
    AUTHOR, MANAGE, PUBLISH, REVISION_RECORD, VIEW,
};
use bilibi_authz::holds_proof;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use bilibi_workflow::ApprovalPolicy;
use serde_json::{json, Value};
use tokio_postgres::{GenericClient, Transaction};

#[derive(Clone, Debug)]
pub struct TransitionInput {
    pub article_id: i64,
    pub revision_id: i64,
    pub version: i64,
    pub to: String,
    pub approver_id: Option<i64>,
    pub comment: Option<String>,
    pub recall: bool,
}

impl Knowledge {
    // Unpublish acts on the live text, even when another revision is scheduled.
    async fn transition_target(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &TransitionInput,
    ) -> Result<Revision> {
        let mut rev = self
            .revision_on(client, scope, input.article_id, None)
            .await?;
        if input.to.trim() == "unpublish" {
            let live = rev.published_revision_id.ok_or(Error::Conflict)?;
            if input.revision_id != live {
                return Err(Error::Conflict);
            }
            if rev.id != live {
                rev = store::revision(client, scope, live).await?;
            }
            if rev.status != "published" {
                return Err(Error::Conflict);
            }
        }
        store::check_revision(&rev, input.revision_id, input.version)?;
        Ok(rev)
    }

    pub async fn preview_transition_article(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &TransitionInput,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let rev = self.transition_target(client, &scope, input).await?;
        let target = match input.to.trim() {
            "publish" | "published" => {
                if rev.status == "draft" {
                    let candidate =
                        check_can_publish_or_submit_on(self, client, &scope, false).await?;
                    preview_publish_status(candidate, &rev.draft.publish_at)?
                } else if rev.status == "approved" {
                    bilibi_authz::authorize_key(client, &scope, PUBLISH).await?;
                    "published"
                } else {
                    return Err(Error::refused(format!(
                        "Cannot publish a revision that is {}.",
                        rev.status
                    )));
                }
            }
            "in_review" => {
                bilibi_authz::authorize_key(client, &scope, AUTHOR).await?;
                if rev.status != "draft" {
                    return Err(Error::refused(
                        "Only a draft revision can be sent for review.",
                    ));
                }
                check_can_publish_or_submit_on(self, client, &scope, true).await?
            }
            "draft" => {
                bilibi_authz::authorize_key(client, &scope, AUTHOR).await?;
                "draft"
            }
            "unpublish" | "expired" => {
                if !holds_proof(client, &scope, APPROVE).await? {
                    bilibi_authz::authorize_key(client, &scope, PUBLISH).await?;
                }
                ensure_can_expire(&rev.status)?;
                "expired"
            }
            _ => {
                return Err(Error::refused(
                    "Choose a target status: published, in_review, draft or expired.",
                ))
            }
        };
        Ok(json!({
            "article_id": rev.article_id,
            "revision_id": rev.id,
            "from": rev.status,
            "to": target,
        }))
    }

    pub async fn transition_article(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &TransitionInput,
    ) -> Result<Revision> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, VIEW).await?;
        store::lock(tx.sql(), &scope).await?;
        let rev = self.transition_target(tx.sql(), &scope, input).await?;

        match input.to.trim() {
            "publish" | "published" => {
                if rev.status == "draft" {
                    bilibi_authz::authorize_key(tx.sql(), &scope, AUTHOR).await?;
                    publish_or_submit_draft_in(
                        self,
                        tx,
                        &scope,
                        rev.id,
                        input.approver_id,
                        input.comment.as_deref(),
                        false,
                    )
                    .await?;
                } else if rev.status == "approved" {
                    bilibi_authz::authorize_key(tx.sql(), &scope, PUBLISH).await?;
                    workflow::publish(self, tx, &scope, &rev, false).await?;
                } else {
                    return Err(Error::refused(format!(
                        "Cannot publish a revision that is {}.",
                        rev.status
                    )));
                }
            }
            "in_review" => {
                bilibi_authz::authorize_key(tx.sql(), &scope, AUTHOR).await?;
                let Some((company, policy)) =
                    approval::active_submission_policy_in(self, tx.sql(), &scope).await?
                else {
                    return Err(Error::refused(
                        "No company approval rule is active. Publish the article directly instead.",
                    ));
                };
                submit_to_policy_in(
                    self,
                    tx,
                    &scope,
                    SubmitReview {
                        before: &rev,
                        company,
                        policy: &policy,
                        chosen_reviewer: input.approver_id,
                        comment: input.comment.as_deref(),
                    },
                )
                .await?;
            }
            "draft" => {
                if rev.status == "expired" {
                    return self
                        .save_article(
                            tx,
                            &scope,
                            &crate::SaveArticleInput {
                                article_id: rev.article_id,
                                revision_id: rev.id,
                                version: rev.version,
                                ..Default::default()
                            },
                            None,
                        )
                        .await;
                }
                if rev.status == "in_review" || input.recall {
                    let req_id = approval::pending_request_id(tx.sql(), scope.tenant(), rev.id)
                        .await?
                        .ok_or_else(|| Error::refused("No pending review was found to recall."))?;
                    let req_ver = self
                        .workflow
                        .approval_history_on(tx.sql(), &scope, req_id, 0, 1)
                        .await?
                        .request
                        .version;
                    let reason = input
                        .comment
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Returned to draft by author");
                    self.workflow
                        .recall_approval_in(tx, &scope, req_id, req_ver, reason)
                        .await?;
                } else {
                    self.workflow
                        .transition_in(
                            tx,
                            &scope,
                            workflow::REVISION_SUBJECT,
                            rev.id,
                            "draft",
                            bilibi_workflow::Request {
                                expected_version: Some(rev.version),
                                comment: input.comment.clone(),
                                ..Default::default()
                            },
                        )
                        .await?;
                }
            }
            "unpublish" | "expired" => {
                let target = &rev;
                ensure_can_expire(&target.status)?;
                self.workflow
                    .transition_in(
                        tx,
                        &scope,
                        workflow::REVISION_SUBJECT,
                        target.id,
                        "expired",
                        bilibi_workflow::Request {
                            expected_version: Some(target.version),
                            comment: input.comment.clone(),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            _ => {
                return Err(Error::refused(
                    "Choose a target status: published, in_review, draft or expired.",
                ))
            }
        }

        self.revision_on(tx.sql(), &scope, rev.article_id, None)
            .await
    }

    /// For a knowledge manager, the draft of an article that they may not read
    /// but may delete.
    pub(crate) async fn clearable_draft(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
    ) -> Result<Option<(i64, i64)>> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let shown = self.revision_on(client, &scope, article_id, None).await?;
        if shown.active_revision_id == Some(shown.id)
            || !holds_proof(client, &scope, MANAGE).await?
            || !holds_proof(client, &scope, AUTHOR).await?
        {
            return Ok(None);
        }
        // A draft in review waits for its reviewers.
        Ok(readers::hidden_draft(client, &shown, scope.tenant())
            .await?
            .filter(|draft| draft.status != "in_review")
            .map(|draft| (draft.id, draft.version)))
    }

    /// The revision to delete, and whether it is a draft the scope may not
    /// read. A knowledge manager may clear such a draft unseen, so that it
    /// cannot hold up an article others work on.
    async fn deletion_target(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        revision_id: i64,
        version: i64,
    ) -> Result<(Revision, bool)> {
        let shown = self.revision_on(client, scope, article_id, None).await?;
        let manager = holds_proof(client, scope, MANAGE).await?;
        let hidden = if manager {
            readers::hidden_draft(client, &shown, scope.tenant())
                .await?
                .filter(|draft| draft.id == revision_id)
        } else {
            None
        };
        let (rev, hidden) = match hidden {
            Some(draft) => (draft, true),
            None => (shown, false),
        };
        store::check_revision(&rev, revision_id, version)?;
        if rev.author_id != scope.user() && !manager {
            return Err(Error::Forbidden);
        }
        if matches!(rev.status.as_str(), "published" | "in_review") {
            return Err(Error::refused(
                "Unpublish or recall this revision before deleting it.",
            ));
        }
        Ok((rev, hidden))
    }

    pub async fn preview_delete_revision(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        revision_id: i64,
        version: i64,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        let (rev, hidden) = self
            .deletion_target(client, &scope, article_id, revision_id, version)
            .await?;
        Ok(json!({
            "article_id": rev.article_id,
            "revision_id": rev.id,
            "number": rev.number,
            "title": (!hidden).then_some(&rev.title),
        }))
    }

    pub async fn delete_revision(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        revision_id: i64,
        version: i64,
    ) -> Result<Value> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, AUTHOR).await?;
        store::lock(tx.sql(), &scope).await?;
        let (rev, _) = self
            .deletion_target(tx.sql(), &scope, article_id, revision_id, version)
            .await?;

        let tenant = scope.tenant();
        let rev_id = rev.id;
        let art_id = rev.article_id;
        let old_title = rev.title.clone();
        let old_ver = rev.version;
        let category = rev.category_id;
        let taken_down: Option<i64> = tx
            .sql()
            .query_one(
                "SELECT taken_down_revision_id FROM core_knowledge_articles \
                 WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &art_id],
            )
            .await?
            .get(0);
        let taken_down = taken_down.filter(|id| *id != rev_id);
        // No open text is left to decide who may read the article.
        let keeps_limit = rev.published_revision_id.is_none()
            && taken_down.is_none()
            && match category {
                Some(id) => readers::limited(tx.sql(), tenant).await?.contains(&id),
                None => false,
            };
        let article_deleted = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_knowledge_revisions \
                         SET deleted_at=now(), version=version+1 \
                         WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &rev_id],
                    )
                    .await?;
                    let remaining = sql
                        .query_opt(
                            "SELECT id FROM core_knowledge_revisions \
                             WHERE tenant_id=$1 AND article_id=$2 AND deleted_at IS NULL \
                             ORDER BY number DESC LIMIT 1",
                            &[&tenant, &art_id],
                        )
                        .await?
                        .map(|r| r.get::<_, i64>(0));
                    let remaining = taken_down.or(remaining);
                    let mut changes = vec![Change {
                        kind: REVISION_RECORD.into(),
                        id: rev_id,
                        old: json!({"title": old_title, "deleted": false, "version": old_ver}),
                        new: json!({"deleted": true, "version": old_ver + 1}),
                    }];
                    if let Some(next_active) = remaining {
                        sql.execute(
                            "UPDATE core_knowledge_articles \
                             SET active_revision_id=$3, taken_down_revision_id=NULL, \
                                 updated_at=now() \
                             WHERE tenant_id=$1 AND id=$2",
                            &[&tenant, &art_id, &next_active],
                        )
                        .await?;
                        if keeps_limit {
                            changes.extend(
                                readers::keep_limit(sql, tenant, next_active, category).await?,
                            );
                        }
                        Ok((false, changes))
                    } else {
                        sql.execute(
                            "UPDATE core_knowledge_articles \
                             SET active_revision_id=NULL, published_revision_id=NULL, taken_down_revision_id=NULL, deleted_at=now(), updated_at=now() \
                             WHERE tenant_id=$1 AND id=$2",
                            &[&tenant, &art_id],
                        )
                        .await?;
                        changes.push(Change {
                            kind: ARTICLE_RECORD.into(),
                            id: art_id,
                            old: json!({"deleted": false}),
                            new: json!({"deleted": true}),
                        });
                        Ok((true, changes))
                    }
                })
            })
            .await?;

        Ok(json!({
            "article_id": art_id,
            "deleted_revision_id": rev_id,
            "article_deleted": article_deleted,
        }))
    }

    /// Create an `internal` support-playbook draft (`for_support = true`)
    /// pre-linked to an originating record (`source_kind`, `source_id`).
    pub async fn draft_from(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        source: Reference,
        title: &str,
        body_markdown: &str,
    ) -> Result<Revision> {
        self.create_article(
            tx,
            scope,
            &CreateArticleInput {
                draft: Draft {
                    title: title.to_owned(),
                    body_markdown: body_markdown.to_owned(),
                    audience: "internal".into(),
                    for_support: true,
                    ..Draft::default()
                },
                source: Some(source),
                ..CreateArticleInput::default()
            },
            None,
        )
        .await
    }
}

fn ensure_can_expire(status: &str) -> Result<()> {
    if matches!(status, "published" | "approved") {
        Ok(())
    } else {
        Err(Error::refused(format!(
            "Cannot move a {status} revision to expired."
        )))
    }
}

pub(crate) struct SubmitReview<'a> {
    pub before: &'a Revision,
    pub company: i64,
    pub policy: &'a ApprovalPolicy,
    pub chosen_reviewer: Option<i64>,
    pub comment: Option<&'a str>,
}

/// Submit a locked `draft` revision into an active company approval rule.
pub(crate) async fn submit_to_policy_in(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    req: SubmitReview<'_>,
) -> Result<i64> {
    if let Some(chosen) = req.chosen_reviewer {
        check_chosen_reviewer(
            owner,
            tx.sql(),
            scope,
            req.before,
            chosen,
            req.policy.allow_preparer,
        )
        .await?;
    }
    approval::move_revision(
        owner,
        tx,
        scope,
        MoveStep {
            before: req.before,
            to: "in_review",
            reviewer: req.chosen_reviewer,
            comment: req.comment,
            recall: false,
        },
    )
    .await?;
    let updated = store::revision_by_id(tx.sql(), scope.tenant(), req.before.id).await?;
    let (tenant, author, company) = (scope.tenant(), req.before.author_id, req.company);
    let (rev_id, rev_ver, pub_on_app) = (updated.id, updated.version, updated.publish_on_approve);
    let (chosen_reviewer, title) = (req.chosen_reviewer, updated.title.clone());
    let round_id = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO core_knowledge_reviews(\
                            tenant_id, revision_id, revision_version, company_id, author_id, \
                            approver_id, publish_on_approve, title\
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
                        &[
                            &tenant,
                            &rev_id,
                            &rev_ver,
                            &company,
                            &author,
                            &chosen_reviewer,
                            &pub_on_app,
                            &title,
                        ],
                    )
                    .await?;
                let id: i64 = row.get(0);
                Ok((
                    id,
                    vec![Change {
                        kind: REVIEW_SUBJECT_KEY.into(),
                        id,
                        old: json!({}),
                        new: json!({"revision_id": rev_id, "company_id": company, "approver_id": chosen_reviewer, "publish_on_approve": pub_on_app, "status": "awaiting"}),
                    }],
                ))
            })
        })
        .await?;
    let idempotency = format!("core.knowledge.review:{round_id}");
    let request_id = owner
        .workflow
        .submit_approval_in(tx, scope, CASE_KEY, round_id, &idempotency, None)
        .await?;
    let change = Change {
        kind: REVIEW_SUBJECT_KEY.into(),
        id: round_id,
        old: json!({"request_id": null}),
        new: json!({"request_id": request_id}),
    };
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE core_knowledge_reviews SET request_id=$3 WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &round_id, &request_id],
            )
            .await?;
            Ok(((), vec![change]))
        })
    })
    .await?;
    Ok(request_id)
}

async fn check_chosen_reviewer(
    owner: &Knowledge,
    sql: &Transaction<'_>,
    scope: &Scope,
    revision: &Revision,
    reviewer: i64,
    allow_preparer: bool,
) -> Result<()> {
    if reviewer <= 0 {
        return Err(Error::refused("Choose a valid reviewer account."));
    }
    let author = revision.author_id;
    if !allow_preparer {
        const SAME_PERSON: &str =
            "Company review rules require a different person to approve your article.";
        if author == reviewer || scope.impersonator().is_some_and(|v| v.user() == reviewer) {
            return Err(Error::refused(SAME_PERSON));
        }
        let a = owner
            .authentication
            .account_identity(sql, scope, author)
            .await?;
        let r = owner
            .authentication
            .account_identity(sql, scope, reviewer)
            .await?;
        if a.person.is_some() && a.person == r.person {
            return Err(Error::refused(SAME_PERSON));
        }
    }
    let candidate = owner
        .authentication
        .authenticate(sql, scope.tenant(), reviewer, String::new())
        .await
        .map_err(|_| Error::refused("The chosen reviewer cannot sign in to this workspace."))?;
    if !bilibi_authz::decide(sql, &candidate, APPROVE)
        .await?
        .allowed
    {
        return Err(Error::refused(
            "The chosen reviewer does not hold article approval access.",
        ));
    }
    if !readers::opens(sql, &candidate, revision.id).await? {
        return Err(Error::refused(
            "The chosen reviewer may not read articles in this category.",
        ));
    }
    Ok(())
}
