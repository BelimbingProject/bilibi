//! Revision status transitions (`core.knowledge.revision`), direct ungoverned
//! publication guarded by `optional_approval_submission_policy_on`, and
//! synchronous publish-time passage indexing and gap resolution.
use crate::{
    approval, gaps, passages, publishing, readers, store, Knowledge, Revision, APPROVE,
    ARTICLE_RECORD, AUTHOR, MANAGE, MODULE, PUBLISH, REVISION_RECORD, VIEW,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{
    contributions::{Seed, SeedAction, SeedMode, SEEDS},
    Contribution as Registration, Provenance,
};
use bilibi_tenancy::Scope;
use bilibi_workflow::{
    Contribution, Edge, Flow, Load, Operation, OwnerFuture, Request, Status, Subject,
    SubjectAdapter, CONTRIBUTIONS,
};
use serde_json::json;
use tokio_postgres::Transaction;

pub const REVISION_SUBJECT: &str = "core.knowledge.revision";

tokio::task_local! {
    static SUPERSEDING: (i64, i64, i64);
    static DIRECT_WITHOUT_POLICY: (i64, i64, String);
    static AUTO_PUBLISH_APPROVED: (i64, i64);
}

pub(crate) fn is_direct_without_policy(tenant: i64, revision_id: i64, to: &str) -> bool {
    DIRECT_WITHOUT_POLICY
        .try_with(|v| v.0 == tenant && v.1 == revision_id && v.2 == to)
        .unwrap_or(false)
}

pub(crate) fn is_auto_publish_approved(tenant: i64, revision_id: i64) -> bool {
    AUTO_PUBLISH_APPROVED
        .try_with(|v| *v == (tenant, revision_id))
        .unwrap_or(false)
}

pub(crate) async fn publish(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision: &Revision,
    scheduled: bool,
) -> Result<()> {
    supersede_prior_published(owner, tx, scope, revision).await?;
    owner
        .workflow
        .transition_in(
            tx,
            scope,
            REVISION_SUBJECT,
            revision.id,
            "published",
            Request {
                expected_version: Some(revision.version),
                input: json!({"scheduled": scheduled}),
                ..Default::default()
            },
        )
        .await?;
    Ok(())
}

pub(crate) async fn auto_publish_on_approve(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision: &Revision,
) -> Result<()> {
    supersede_prior_published(owner, tx, scope, revision).await?;
    AUTO_PUBLISH_APPROVED
        .scope(
            (scope.tenant(), revision.id),
            owner.workflow.transition_in(
                tx,
                scope,
                REVISION_SUBJECT,
                revision.id,
                "published",
                Request {
                    expected_version: Some(revision.version),
                    input: json!({"auto_on_approve": true}),
                    ..Default::default()
                },
            ),
        )
        .await?;
    Ok(())
}

pub(crate) async fn direct_transition_without_policy(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision: &Revision,
    to: &str,
) -> Result<()> {
    bilibi_authz::authorize_key(tx.sql(), scope, PUBLISH).await?;
    if to == "published" {
        supersede_prior_published(owner, tx, scope, revision).await?;
    }
    DIRECT_WITHOUT_POLICY
        .scope(
            (scope.tenant(), revision.id, to.to_owned()),
            owner.workflow.transition_in(
                tx,
                scope,
                REVISION_SUBJECT,
                revision.id,
                to,
                Request {
                    expected_version: Some(revision.version),
                    input: json!({"direct_without_policy": true}),
                    ..Default::default()
                },
            ),
        )
        .await?;
    Ok(())
}

async fn supersede_prior_published(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    incoming: &Revision,
) -> Result<()> {
    let previous: Option<i64> = tx
        .sql()
        .query_one(
            "SELECT published_revision_id FROM core_knowledge_articles \
             WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&scope.tenant(), &incoming.article_id],
        )
        .await?
        .get(0);
    if let Some(prev_id) = previous.filter(|id| *id != incoming.id) {
        let old = store::revision_by_id(tx.sql(), scope.tenant(), prev_id).await?;
        SUPERSEDING
            .scope(
                (scope.tenant(), prev_id, incoming.id),
                owner.workflow.transition_in(
                    tx,
                    scope,
                    REVISION_SUBJECT,
                    prev_id,
                    "expired",
                    Request {
                        expected_version: Some(old.version),
                        comment: Some(format!("Superseded by revision {}", incoming.number)),
                        input: json!({"superseded_by": incoming.id}),
                        ..Default::default()
                    },
                ),
            )
            .await?;
    }
    Ok(())
}

struct RevisionOwner;
static OWNER: RevisionOwner = RevisionOwner;

impl SubjectAdapter for RevisionOwner {
    fn load<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        id: i64,
        mode: Load,
    ) -> OwnerFuture<'a, Subject> {
        Box::pin(async move {
            if matches!(mode, Load::Lock) {
                store::lock(tx, scope).await?;
                readers::require_revision(tx, scope, id).await?;
            }
            let r = store::revision_by_id(tx, scope.tenant(), id).await?;
            Ok(Subject {
                id,
                tenant: scope.tenant(),
                status: r.status.clone(),
                version: r.version,
                facts: json!({
                    "article_id": r.article_id,
                    "author_id": r.author_id,
                    "approver_id": r.approver_id,
                }),
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        op: Operation,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            if matches!(op, Operation::Transition) && scope.principal().is_some() {
                bilibi_authz::authorize_key(tx, scope, PUBLISH).await?;
                return Ok(());
            }
            bilibi_authz::authorize_key(tx, scope, VIEW).await?;
            readers::require_revision(tx, scope, subject.id).await?;
            if matches!(
                op,
                Operation::Read | Operation::Transition | Operation::RecordInitial
            ) {
                return Ok(());
            }
            let r = store::revision_by_id(tx, scope.tenant(), subject.id).await?;
            if matches!(op, Operation::RecordComment)
                && (r.author_id == scope.user()
                    || r.approver_id == Some(scope.user())
                    || bilibi_authz::holds_proof(tx, scope, MANAGE).await?)
            {
                return Ok(());
            }
            Err(Error::Forbidden)
        })
    }

    fn persist<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        to: &'a str,
        request: &'a Request,
    ) -> OwnerFuture<'a, Vec<Change>> {
        Box::pin(async move {
            let tenant = scope.tenant();
            let before = store::revision_by_id(tx, tenant, subject.id).await?;
            if before.version != subject.version {
                return Err(Error::stale(before.version));
            }
            let approver = request.input["approver_id"].as_i64();
            let scheduled = request.input["scheduled"].as_bool() == Some(true);
            let direct = is_direct_without_policy(tenant, subject.id, to);
            let auto_approved = to == "published" && is_auto_publish_approved(tenant, subject.id);
            let via_approval = approval::applying(tenant, subject.id, to);
            let recalling =
                before.author_id == scope.user() && approval::recalling(tenant, subject.id);
            let superseding = to == "expired"
                && SUPERSEDING
                    .try_with(|v| {
                        *v == (
                            tenant,
                            subject.id,
                            request.input["superseded_by"].as_i64().unwrap_or_default(),
                        )
                    })
                    .unwrap_or(false);

            if matches!(to, "in_review" | "approved") && !via_approval && !direct {
                return Err(Error::refused(
                    "Submit or decide this revision through the article review operation.",
                ));
            }
            if before.status == "draft" && to == "published" && !direct {
                return Err(Error::refused(
                    "Publish a draft through article save or transition so company review rules apply.",
                ));
            }
            if before.status == "in_review" && to == "draft" && !via_approval {
                return Err(Error::refused(
                    "Recall or return a pending review through the article review operation.",
                ));
            }

            if superseding {
                let next_id = request.input["superseded_by"]
                    .as_i64()
                    .ok_or(Error::Invalid)?;
                let next = store::revision_by_id(tx, tenant, next_id).await?;
                if next.article_id != before.article_id
                    || !matches!(next.status.as_str(), "draft" | "approved")
                {
                    return Err(Error::Conflict);
                }
            } else if scheduled {
                publishing::authorize_due(tx, scope, &before, to).await?;
            } else if direct {
                bilibi_authz::authorize_key(tx, scope, PUBLISH).await?;
                check_schedule_window(tx, tenant, subject.id, to).await?;
            } else if auto_approved {
                bilibi_authz::authorize_key(tx, scope, APPROVE).await?;
                check_schedule_window(tx, tenant, subject.id, to).await?;
            } else if recalling {
                bilibi_authz::authorize_key(tx, scope, AUTHOR).await?;
            } else if via_approval {
                let needed = if to == "in_review" { AUTHOR } else { APPROVE };
                bilibi_authz::authorize_key(tx, scope, needed).await?;
            } else {
                match (before.status.as_str(), to) {
                    ("approved", "published") => {
                        bilibi_authz::authorize_key(tx, scope, PUBLISH).await?;
                        check_schedule_window(tx, tenant, subject.id, to).await?;
                    }
                    ("expired", "draft") => {
                        return Err(Error::refused(
                            "Reopen the article through Knowledge to start a new draft.",
                        ))
                    }
                    ("approved", "draft") => {
                        if before.author_id == scope.user()
                            || bilibi_authz::holds_proof(tx, scope, MANAGE).await?
                        {
                            bilibi_authz::authorize_key(tx, scope, AUTHOR).await?;
                        } else {
                            bilibi_authz::authorize_key(tx, scope, APPROVE).await?;
                        }
                    }
                    ("published", "expired") | ("approved", "expired") => {
                        if bilibi_authz::holds_proof(tx, scope, APPROVE).await? {
                            bilibi_authz::authorize_key(tx, scope, APPROVE).await?;
                        } else {
                            bilibi_authz::authorize_key(tx, scope, PUBLISH).await?;
                        }
                    }
                    _ => {
                        return Err(Error::refused(format!(
                            "Cannot move a {} revision to {to}.",
                            before.status
                        )));
                    }
                }
            }

            let new_approver = if to == "in_review" {
                approver
            } else {
                before.approver_id
            };

            let mut changes = Vec::new();
            if to == "published" {
                let row = tx
                    .query_one(
                        "SELECT active_revision_id, published_revision_id \
                         FROM core_knowledge_articles WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                        &[&tenant, &before.article_id],
                    )
                    .await?;
                let active: Option<i64> = row.get(0);
                let previous: Option<i64> = row.get(1);
                if previous.is_some_and(|id| id != subject.id) {
                    return Err(Error::Conflict);
                }
                tx.execute(
                    "UPDATE core_knowledge_articles \
                     SET active_revision_id=$3, published_revision_id=$3, \
                         taken_down_revision_id=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &before.article_id, &subject.id],
                )
                .await?;
                changes.push(Change {
                    kind: ARTICLE_RECORD.into(),
                    id: before.article_id,
                    old: json!({"active_revision_id": active, "published_revision_id": previous}),
                    new: json!({"active_revision_id": subject.id, "published_revision_id": subject.id}),
                });
            } else if before.status == "published" {
                passages::clear_revision_passages(tx, tenant, subject.id).await?;
                let row = tx
                    .query_one(
                        "SELECT id, category_id FROM core_knowledge_revisions \
                         WHERE tenant_id=$1 AND article_id=$2 AND deleted_at IS NULL \
                         ORDER BY number DESC LIMIT 1",
                        &[&tenant, &before.article_id],
                    )
                    .await?;
                let (latest_rev, next): (i64, Option<i64>) = (row.get(0), row.get(1));
                // A draft in another category must not change who may open the
                // article by being all that is left of it.
                let limited = readers::limited(tx, tenant).await?;
                let decides = next != before.category_id
                    && [next, before.category_id]
                        .iter()
                        .flatten()
                        .any(|category| limited.contains(category));
                let taken_down = decides.then_some(subject.id);
                tx.execute(
                    "UPDATE core_knowledge_articles \
                     SET published_revision_id=NULL, active_revision_id=$4, \
                         taken_down_revision_id=$5, updated_at=now() \
                     WHERE tenant_id=$1 AND id=$2 AND published_revision_id=$3",
                    &[
                        &tenant,
                        &before.article_id,
                        &subject.id,
                        &latest_rev,
                        &taken_down,
                    ],
                )
                .await?;
                changes.push(Change {
                    kind: ARTICLE_RECORD.into(),
                    id: before.article_id,
                    old: json!({"published_revision_id": subject.id, "active_revision_id": subject.id}),
                    new: json!({"published_revision_id": null, "active_revision_id": latest_rev}),
                });
            }

            let updated = tx
                .execute(
                    "UPDATE core_knowledge_revisions \
                     SET status=$3, approver_id=$4, version=version+1, \
                         published_at=CASE WHEN $3='published' THEN now() ELSE published_at END, \
                         verified_at=CASE WHEN $3='published' THEN COALESCE(verified_at, now()) ELSE verified_at END \
                     WHERE tenant_id=$1 AND id=$2 AND version=$5",
                    &[&tenant, &subject.id, &to, &new_approver, &subject.version],
                )
                .await?;
            if updated == 0 {
                return Err(Error::Conflict);
            }
            changes.push(Change {
                kind: REVISION_RECORD.into(),
                id: subject.id,
                old: json!({
                    "status": subject.status,
                    "approver_id": before.approver_id,
                    "version": subject.version,
                }),
                new: json!({
                    "status": to,
                    "approver_id": new_approver,
                    "version": subject.version + 1,
                }),
            });

            if to == "published" {
                passages::index_revision_passages(
                    tx,
                    tenant,
                    &passages::PassageSource {
                        article_id: before.article_id,
                        revision_id: subject.id,
                        language: &before.language,
                        title: &before.title,
                        summary: &before.summary,
                        questions: &before.questions,
                        body_markdown: &before.body_markdown,
                    },
                )
                .await?;
                let resolved =
                    gaps::resolve_gaps_for_article(tx, tenant, before.article_id).await?;
                changes.extend(resolved);
            }

            Ok(changes)
        })
    }
}

async fn check_schedule_window(
    tx: &Transaction<'_>,
    tenant: i64,
    revision_id: i64,
    to: &str,
) -> Result<()> {
    if to != "published" {
        return Ok(());
    }
    let row = tx
        .query_one(
            "SELECT publish_at IS NOT NULL AND publish_at > now(), \
                    expires_at IS NOT NULL AND expires_at <= now() \
             FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &revision_id],
        )
        .await?;
    let future_publish: bool = row.get(0);
    let already_expired: bool = row.get(1);
    if future_publish {
        return Err(Error::refused(
            "This revision is scheduled for a future publication time.",
        ));
    }
    if already_expired {
        return Err(Error::refused(
            "The expiry time on this revision has already passed.",
        ));
    }
    Ok(())
}

const fn status(code: &'static str, label: &'static str, position: i32) -> Status {
    Status {
        code,
        label,
        position,
        active: true,
        settings: "{}",
    }
}

const fn edge(
    from: &'static str,
    to: &'static str,
    label: &'static str,
    capability: Option<&'static str>,
) -> Edge {
    Edge {
        from,
        to,
        label,
        capability,
        guard: None,
        action: None,
        position: 0,
        active: true,
        sla_seconds: None,
        metadata: "{}",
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
    Registration::new(
        CONTRIBUTIONS,
        REVISION_SUBJECT,
        provenance!(),
        &Contribution::Subject {
            key: REVISION_SUBJECT,
            aliases: &[],
            adapter: &OWNER,
        },
    )
}

inventory::submit! {
    Registration::new(
        CONTRIBUTIONS,
        "core.knowledge.flow",
        provenance!(),
        &Contribution::Flow(Flow {
            code: REVISION_SUBJECT,
            label: "Knowledge revision",
            subject: REVISION_SUBJECT,
            active: true,
            statuses: &[
                status("draft", "Draft", 0),
                status("in_review", "In review", 1),
                status("approved", "Approved", 2),
                status("published", "Published", 3),
                status("expired", "Expired", 4),
            ],
            edges: &[
                edge("draft", "in_review", "Submit for review", Some(AUTHOR)),
                edge("draft", "approved", "Approve scheduled draft", Some(PUBLISH)),
                edge("draft", "published", "Publish directly", Some(PUBLISH)),
                edge("in_review", "approved", "Approve", Some(APPROVE)),
                edge("in_review", "draft", "Return or recall", None),
                edge("approved", "draft", "Return to draft", None),
                edge("approved", "published", "Publish", None),
                edge("published", "expired", "Unpublish or expire", None),
                edge("approved", "expired", "Expire elapsed schedule", None),
            ],
        }),
    )
}

inventory::submit! {
    Registration::new(
        SEEDS,
        "core/knowledge.flow",
        provenance!(),
        &Seed {
            version: "core-knowledge-flow-v1",
            mode: SeedMode::Production,
            action: SeedAction::Service {
                service: bilibi_workflow::FLOW_SEEDS,
                operation: REVISION_SUBJECT,
            },
        },
    )
}
