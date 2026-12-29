//! Optional company approval (`core.knowledge.approval` on `base/workflow`).
//! When a company publishes no rule, authors holding `core.knowledge.publish`
//! publish in one write; when a rule is active, submissions route to policy
//! seats and auto-publish on approval when `publish_on_approve` is `true`.
use crate::{
    publishing, store, workflow, Knowledge, Revision, APPROVE, AUTHOR, MANAGE, MODULE, VIEW,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution as Registration, Provenance};
use bilibi_tenancy::Scope;
use bilibi_workflow::{
    ApprovalAccess, ApprovalAdapter, ApprovalCase, ApprovalDecisionAction, ApprovalIdentities,
    ApprovalMode, ApprovalOutcome, ApprovalPolicy, ApprovalSeat, ApprovalSelector, ApprovalStage,
    ApprovalSubject, ApprovalSummary, Contribution, Load, Operation, OwnerFuture, Request, Subject,
    SubjectAdapter, CONTRIBUTIONS,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::{Row, Transaction};

pub const REVIEW_SUBJECT_KEY: &str = "core.knowledge.review";
pub const CASE_KEY: &str = "core.knowledge.approval";
const DECIDE_KEY: &str = "core.knowledge.review.decide";

const DECLARATION: ApprovalCase = ApprovalCase {
    key: CASE_KEY,
    label: "Knowledge article",
    subject: REVIEW_SUBJECT_KEY,
    process: CASE_KEY,
    decisions: &[ApprovalDecisionAction {
        key: DECIDE_KEY,
        label: "Review article",
        capability: APPROVE,
        contract: "core.knowledge.review.decide",
    }],
    default_policy,
    recall_capability: AUTHOR,
    delegation_capability: APPROVE,
    policy_capability: MANAGE,
    review_capability: MANAGE,
    policy_contract: "core.knowledge.review.rules",
    recall_contract: "core.knowledge.review.recall",
    delegation_contract: "core.knowledge.review.delegate",
    revoke_contract: "core.knowledge.review.revoke",
    review_contract: "core.knowledge.review.exception_review",
    facts: &[],
    relationships: &[],
    required_capabilities: &[APPROVE],
    distinct_stages: false,
    approval_reason: false,
    reason_characters: 1_000,
    reason_bytes: 4_000,
    allow_preparer: true,
    delegation: false,
    forbid_impersonation: false,
    step_up: None,
};

bilibi_workflow::declare_approval_case!(
    contracts,
    "core/knowledge",
    DECLARATION,
    policy: "core.knowledge.review.rules",
    recall: "core.knowledge.review.recall",
    delegation: "core.knowledge.review.delegate",
    revoke: "core.knowledge.review.revoke",
    review: "core.knowledge.review.exception_review",
    step_up: &[],
    decision_input: || json!({"type": "object", "properties": {}}),
    decisions: [(
        DECISION,
        "core.knowledge.review.decide",
        "core.knowledge.review.decide",
        "core.knowledge.approve"
    )]
);

fn default_policy(case: &ApprovalCase) -> ApprovalPolicy {
    ApprovalPolicy {
        stages: vec![ApprovalStage {
            key: "review".into(),
            label: "Article review".into(),
            mode: ApprovalMode::Any,
            seats: vec![ApprovalSeat {
                key: "reviewer".into(),
                label: "Article reviewer".into(),
                capability: APPROVE.into(),
                selector: ApprovalSelector::Capability,
                delegation: false,
                reminder_hours: None,
                escalation_hours: None,
                escalation: None,
            }],
        }],
        rules: vec![],
        distinct_stages: case.distinct_stages,
        approval_reason: case.approval_reason,
        allow_preparer: true,
    }
}

pub(crate) fn bind(owner: Arc<Knowledge>) -> bilibi_module_registry::Result<()> {
    let engine = owner.workflow.clone();
    engine.bind_approval_case(MODULE, CASE_KEY, Arc::new(Reviews(owner)))?;
    contracts::bind(engine)
}

tokio::task_local! {
    static APPLYING: (i64, i64, String, bool);
}

pub(crate) fn applying(tenant: i64, revision: i64, to: &str) -> bool {
    APPLYING
        .try_with(|v| v.0 == tenant && v.1 == revision && v.2 == to)
        .unwrap_or(false)
}

pub(crate) fn recalling(tenant: i64, revision: i64) -> bool {
    APPLYING
        .try_with(|v| v.0 == tenant && v.1 == revision && v.2 == "draft" && v.3)
        .unwrap_or(false)
}

pub(crate) struct MoveStep<'a> {
    pub before: &'a Revision,
    pub to: &'a str,
    pub reviewer: Option<i64>,
    pub comment: Option<&'a str>,
    pub recall: bool,
}

pub(crate) async fn move_revision(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    step: MoveStep<'_>,
) -> Result<()> {
    Box::pin(APPLYING.scope(
        (
            scope.tenant(),
            step.before.id,
            step.to.to_owned(),
            step.recall,
        ),
        owner.workflow.transition_in(
            tx,
            scope,
            workflow::REVISION_SUBJECT,
            step.before.id,
            step.to,
            Request {
                expected_version: Some(step.before.version),
                comment: step.comment.map(str::to_owned),
                input: json!({"approver_id": step.reviewer}),
                ..Default::default()
            },
        ),
    ))
    .await?;
    Ok(())
}

#[derive(Clone)]
struct ReviewRound {
    id: i64,
    revision: i64,
    revision_version: i64,
    company: i64,
    author: i64,
    reviewer: Option<i64>,
    publish_on_approve: bool,
    title: String,
    status: String,
    version: i64,
}

fn decode_round(row: Row) -> ReviewRound {
    ReviewRound {
        id: row.get("id"),
        revision: row.get("revision_id"),
        revision_version: row.get("revision_version"),
        company: row.get("company_id"),
        author: row.get("author_id"),
        reviewer: row.get("approver_id"),
        publish_on_approve: row.get("publish_on_approve"),
        title: row.get("title"),
        status: row.get("status"),
        version: row.get("version"),
    }
}

async fn load_round(sql: &Transaction<'_>, tenant: i64, id: i64) -> Result<ReviewRound> {
    sql.query_opt(
        "SELECT * FROM core_knowledge_reviews WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &id],
    )
    .await?
    .map(decode_round)
    .ok_or(Error::NotFound)
}

pub(crate) async fn pending_request_id(
    sql: &Transaction<'_>,
    tenant: i64,
    revision_id: i64,
) -> Result<Option<i64>> {
    Ok(sql
        .query_opt(
            "SELECT request_id FROM core_knowledge_reviews \
             WHERE tenant_id=$1 AND revision_id=$2 AND status='awaiting'",
            &[&tenant, &revision_id],
        )
        .await?
        .and_then(|r| r.get(0)))
}

pub(crate) async fn primary_company_on(
    owner: &Knowledge,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Option<i64>> {
    Ok(owner
        .parties
        .primary_organisation(client, scope)
        .await?
        .map(|id| id.get()))
}

async fn require_current_company(
    owner: &Knowledge,
    sql: &Transaction<'_>,
    scope: &Scope,
    company: i64,
) -> Result<()> {
    let current = primary_company_on(owner, sql, scope).await?;
    if current != Some(company) {
        return Err(Error::refused(
            "The primary company changed since this review started. Recall and resubmit it.",
        ));
    }
    Ok(())
}

/// Inspect active optional approval policy on the current transaction. Returns
/// `Ok(None)` when the tenant has no primary company yet or when the primary
/// company has no published `core.knowledge.approval` rule.
pub(crate) async fn active_submission_policy_in(
    owner: &Knowledge,
    sql: &Transaction<'_>,
    scope: &Scope,
) -> Result<Option<(i64, ApprovalPolicy)>> {
    let Some(company) = primary_company_on(owner, sql, scope).await? else {
        return Ok(None);
    };
    Ok(owner
        .workflow
        .optional_approval_submission_policy_on(sql, scope, CASE_KEY, company)
        .await?
        .map(|(_, policy)| (company, policy)))
}

fn routed_subject(round: &ReviewRound, article_id: i64) -> ApprovalSubject {
    let mut preparers = ApprovalIdentities::default();
    preparers.accounts.insert(round.author);
    ApprovalSubject {
        company: round.company,
        revision: format!("{}:{}", round.revision, round.revision_version),
        facts: Default::default(),
        preparers,
        beneficiaries: Default::default(),
        label: round.title.clone(),
        url: crate::web::revision_path(article_id, round.revision),
        summary: vec![ApprovalSummary {
            label: "Article".into(),
            value: round.title.clone(),
        }],
    }
}

struct ReviewSubject;
static REVIEW_SUBJECT: ReviewSubject = ReviewSubject;

impl SubjectAdapter for ReviewSubject {
    fn load<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        id: i64,
        mode: Load,
    ) -> OwnerFuture<'a, Subject> {
        Box::pin(async move {
            if matches!(mode, Load::Lock) {
                store::lock(sql, scope).await?;
            }
            let r = load_round(sql, scope.tenant(), id).await?;
            Ok(Subject {
                id,
                tenant: scope.tenant(),
                status: r.status,
                version: r.version,
                facts: json!({"revision_id": r.revision}),
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        _: &'a Subject,
        op: Operation,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            if !matches!(
                op,
                Operation::Read
                    | Operation::ExecuteAction
                    | Operation::StartRun
                    | Operation::ReadRun
                    | Operation::ReconcileRun
            ) {
                return Err(Error::Forbidden);
            }
            bilibi_authz::authorize_key(sql, scope, VIEW).await
        })
    }

    fn persist<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        _: &'a Subject,
        _: &'a str,
        _: &'a Request,
    ) -> OwnerFuture<'a, Vec<Change>> {
        Box::pin(async { Err(Error::Forbidden) })
    }
}

inventory::submit! {
    Registration::new(
        CONTRIBUTIONS,
        REVIEW_SUBJECT_KEY,
        Provenance { module: MODULE, source: file!(), line: line!() },
        &Contribution::Subject { key: REVIEW_SUBJECT_KEY, aliases: &[], adapter: &REVIEW_SUBJECT },
    )
}

struct Reviews(Arc<Knowledge>);

impl Reviews {
    async fn is_eligible_candidate(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        round: &ReviewRound,
        account: i64,
    ) -> Result<bool> {
        if let Some(chosen) = round.reviewer {
            if account != chosen {
                return Ok(false);
            }
        }
        if primary_company_on(&self.0, sql, scope).await? != Some(round.company) {
            return Ok(false);
        }
        let candidate = match self
            .0
            .authentication
            .authenticate(sql, scope.tenant(), account, String::new())
            .await
        {
            Ok(s) => s,
            Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(bilibi_authz::decide(sql, &candidate, VIEW).await?.allowed
            && bilibi_authz::decide(sql, &candidate, APPROVE)
                .await?
                .allowed)
    }

    async fn open_round(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        round: &ReviewRound,
    ) -> Result<Revision> {
        let rev = store::revision_by_id(sql, tenant, round.revision).await?;
        if round.status != "awaiting"
            || rev.status != "in_review"
            || rev.version != round.revision_version
            || rev.approver_id != round.reviewer
        {
            return Err(Error::Conflict);
        }
        Ok(rev)
    }
}

impl ApprovalAdapter for Reviews {
    fn already_notifies_requester(&self, subject: &ApprovalSubject, requester: i64) -> bool {
        // tell_author also says whether the article went live. A manager who
        // submitted for the author still needs their own decision notice.
        subject.preparers.accounts.contains(&requester)
    }

    fn optional_approval(&self, case: &str) -> bool {
        case == CASE_KEY
    }

    fn authorize_company<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        company: i64,
        access: ApprovalAccess,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            let cap = match access {
                ApprovalAccess::Policy | ApprovalAccess::Review => MANAGE,
                ApprovalAccess::Submit | ApprovalAccess::Recall => AUTHOR,
                ApprovalAccess::Decide | ApprovalAccess::Delegate => APPROVE,
                ApprovalAccess::Read => VIEW,
            };
            bilibi_authz::authorize_key(sql, scope, cap).await?;
            let id = company.try_into().map_err(|_| Error::Invalid)?;
            if matches!(
                access,
                ApprovalAccess::Read | ApprovalAccess::Recall | ApprovalAccess::Review
            ) {
                self.0
                    .parties
                    .organisation_name(sql, scope, id)
                    .await?
                    .ok_or(Error::NotFound)?;
            } else {
                self.0.parties.organisation(sql, scope, id).await?;
            }
            if matches!(access, ApprovalAccess::Policy) {
                require_current_company(&self.0, sql, scope, company).await?;
                self.0
                    .parties
                    .organisation_target(sql, scope, id, cap)
                    .await?;
            }
            Ok(())
        })
    }

    fn inspect<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        access: ApprovalAccess,
    ) -> OwnerFuture<'a, ApprovalSubject> {
        Box::pin(async move {
            let round = load_round(sql, scope.tenant(), subject.id).await?;
            self.authorize_company(sql, scope, round.company, access)
                .await?;
            let revision = store::revision_by_id(sql, scope.tenant(), round.revision).await?;
            match access {
                ApprovalAccess::Submit | ApprovalAccess::Decide => {
                    self.open_round(sql, scope.tenant(), &round).await?;
                    require_current_company(&self.0, sql, scope, round.company).await?;
                    if matches!(access, ApprovalAccess::Submit)
                        && scope.user() != round.author
                        && !bilibi_authz::holds_proof(sql, scope, MANAGE).await?
                    {
                        return Err(Error::Forbidden);
                    }
                    if matches!(access, ApprovalAccess::Decide) {
                        if let Some(chosen) = round.reviewer {
                            if scope.user() != chosen {
                                return Err(Error::refused(
                                    "Only the requested reviewer may decide this article review.",
                                ));
                            }
                        }
                    }
                }
                ApprovalAccess::Recall => {
                    self.open_round(sql, scope.tenant(), &round).await?;
                    if scope.user() != round.author
                        && !bilibi_authz::holds_proof(sql, scope, MANAGE).await?
                    {
                        return Err(Error::Forbidden);
                    }
                }
                _ => {}
            }
            Ok(routed_subject(&round, revision.article_id))
        })
    }

    fn cover_candidate<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        _: i64,
        _: i64,
        _: &'a bilibi_tenancy::AccountIdentity,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn candidate<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        company: i64,
        account: i64,
        _: &'a bilibi_tenancy::AccountIdentity,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async move {
            let round = load_round(sql, scope.tenant(), subject.id).await?;
            if company != round.company {
                return Ok(false);
            }
            self.is_eligible_candidate(sql, scope, &round, account)
                .await
        })
    }

    fn maintenance<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a bilibi_authz::SystemScope,
        subject: &'a Subject,
    ) -> OwnerFuture<'a, ApprovalSubject> {
        Box::pin(async move {
            let row = sql
                .query_opt(
                    "SELECT * FROM core_knowledge_reviews \
                     WHERE tenant_id=$1 AND id=$2 AND status='awaiting'",
                    &[&scope.tenant(), &subject.id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let round = decode_round(row);
            let rev = sql
                .query_opt(
                    "SELECT r.article_id FROM core_knowledge_revisions r \
                     JOIN core_knowledge_articles a \
                       ON a.tenant_id=r.tenant_id AND a.id=r.article_id \
                     WHERE r.tenant_id=$1 AND r.id=$2 AND r.version=$3 \
                       AND r.status='in_review' AND r.deleted_at IS NULL AND a.deleted_at IS NULL",
                    &[&scope.tenant(), &round.revision, &round.revision_version],
                )
                .await?
                .ok_or(Error::Conflict)?;
            Ok(routed_subject(&round, rev.get(0)))
        })
    }

    fn relationship<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        _: &'a Subject,
        _: &'a str,
        _: i64,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async { Err(Error::Invalid) })
    }
    fn authorize_control<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        _: &'a Subject,
        _: &'a str,
        _: &'a str,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async { Err(Error::Forbidden) })
    }

    fn validate_saved<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        ids: &'a ApprovalIdentities,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            let round = load_round(sql, scope.tenant(), subject.id).await?;
            self.open_round(sql, scope.tenant(), &round).await?;
            require_current_company(&self.0, sql, scope, round.company).await?;
            if let Some(chosen) = round.reviewer {
                if !ids.accounts.contains(&chosen) {
                    return Err(Error::Forbidden);
                }
            } else if ids.accounts.is_empty() {
                return Err(Error::Forbidden);
            }
            Ok(())
        })
    }

    fn apply_in<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        outcome: ApprovalOutcome,
        reason: &'a str,
        _: &'a Value,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            let round = load_round(tx.sql(), scope.tenant(), subject.id).await?;
            let before = self.open_round(tx.sql(), scope.tenant(), &round).await?;
            let (status, to) = match outcome {
                ApprovalOutcome::Approved => ("approved", "approved"),
                ApprovalOutcome::Rejected => ("rejected", "draft"),
                ApprovalOutcome::Recalled => ("recalled", "draft"),
            };
            if outcome != ApprovalOutcome::Recalled {
                require_current_company(&self.0, tx.sql(), scope, round.company).await?;
            }
            move_revision(
                &self.0,
                tx,
                scope,
                MoveStep {
                    before: &before,
                    to,
                    reviewer: round.reviewer,
                    comment: Some(reason),
                    recall: outcome == ApprovalOutcome::Recalled,
                },
            )
            .await?;

            let tenant = scope.tenant();
            let round_id = round.id;
            let round_ver = round.version;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_knowledge_reviews \
                         SET status=$3, version=version+1 \
                         WHERE tenant_id=$1 AND id=$2 AND version=$4",
                        &[&tenant, &round_id, &status, &round_ver],
                    )
                    .await?;
                    Ok((
                        (),
                        vec![Change {
                            kind: REVIEW_SUBJECT_KEY.into(),
                            id: round_id,
                            old: json!({"status": "awaiting", "version": round_ver}),
                            new: json!({"status": status, "version": round_ver + 1}),
                        }],
                    ))
                })
            })
            .await?;

            let mut auto_published = false;
            if outcome == ApprovalOutcome::Approved && round.publish_on_approve {
                let due_now: bool = tx
                    .sql()
                    .query_one(
                        "SELECT (publish_at IS NULL OR publish_at <= now()) \
                                AND (expires_at IS NULL OR expires_at > now()) \
                         FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &before.id],
                    )
                    .await?
                    .get(0);
                if due_now {
                    let approved_rev = store::revision_by_id(tx.sql(), tenant, before.id).await?;
                    workflow::auto_publish_on_approve(&self.0, tx, scope, &approved_rev).await?;
                    auto_published = true;
                }
            }

            if outcome != ApprovalOutcome::Recalled {
                let notice = if auto_published {
                    "Knowledge article approved and published"
                } else if to == "approved" {
                    "Knowledge article approved"
                } else {
                    "Knowledge article returned for changes"
                };
                publishing::tell_author(&self.0, tx, scope, &before, notice).await?;
            }
            Ok(())
        })
    }
}
