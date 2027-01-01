//! Article authoring mutations: 1-step `create_article` (with template
//! fallback, inline file binding, related-record links, gap binding and direct
//! or approval-routed publication) and `save_article` (in-place draft update or
//! automatic revision fork with `replace_section`).
use crate::{
    approval,
    files::{self, StagedBatch},
    gaps, links,
    localizations::valid_code,
    passages, readers, store, templates,
    transitions::{self, SubmitReview},
    workflow, Draft, Knowledge, Reference, Revision, ARTICLE_RECORD, AUTHOR, MANAGE, PUBLISH,
    REVISION_RECORD,
};
use bilibi_authz::holds_proof;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::{GenericClient, Transaction};

#[derive(Clone, Debug)]
pub struct SectionPatch {
    pub slug: String,
    pub markdown: String,
}

#[derive(Clone, Debug, Default)]
pub struct CreateArticleInput {
    pub draft: Draft,
    pub language: Option<String>,
    pub template_id: Option<i64>,
    pub source: Option<Reference>,
    pub links: Vec<Reference>,
    pub closes_gap_id: Option<i64>,
    pub publish: bool,
    pub submit_for_review: bool,
    pub approver_id: Option<i64>,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SaveArticleInput {
    pub article_id: i64,
    pub revision_id: i64,
    pub version: i64,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub questions: Option<Vec<String>>,
    pub body_markdown: Option<String>,
    pub replace_section: Option<SectionPatch>,
    pub audience: Option<String>,
    pub for_support: Option<bool>,
    pub category_id: Option<Option<i64>>,
    pub tags: Option<Vec<String>>,
    pub publish_on_approve: Option<bool>,
    pub verified_at: Option<String>,
    pub review_due_on: Option<String>,
    pub publish_at: Option<String>,
    pub expires_at: Option<String>,
    pub remove_files: Vec<String>,
    pub closes_gap_id: Option<i64>,
    pub publish: bool,
    pub submit_for_review: bool,
    pub approver_id: Option<i64>,
    pub comment: Option<String>,
}

/// An author files an article only where they may read it afterwards.
async fn check_category_exists(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    category_id: Option<i64>,
) -> Result<()> {
    let Some(cid) = category_id else {
        return Ok(());
    };
    if cid <= 0 {
        return Err(Error::refused("Choose an existing category."));
    }
    let closed = readers::closed(client, scope).await?;
    let found = client
        .query_opt(
            "SELECT 1 FROM core_knowledge_categories \
             WHERE tenant_id=$1 AND id=$2 AND NOT (id = ANY($3))",
            &[&scope.tenant(), &cid, &closed],
        )
        .await?
        .is_some();
    if !found {
        return Err(Error::refused("Category could not be found."));
    }
    Ok(())
}

async fn check_references(
    owner: &Knowledge,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    source: Option<&Reference>,
    links_in: &[Reference],
) -> Result<(Option<Reference>, Vec<Reference>)> {
    let checked_source = match source {
        Some(record) => Some(owner.check_link_target(client, scope, record).await?),
        None => None,
    };
    if links_in.len() > 25 {
        return Err(Error::refused("Link at most 25 related records at once."));
    }
    let mut checked_links = Vec::with_capacity(links_in.len());
    for item in links_in {
        let checked = owner.check_link_target(client, scope, item).await?;
        if !checked_links.contains(&checked) {
            checked_links.push(checked);
        }
    }
    Ok((checked_source, checked_links))
}

pub(crate) async fn publish_or_submit_draft_in(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision_id: i64,
    approver_id: Option<i64>,
    comment: Option<&str>,
    review_only: bool,
) -> Result<()> {
    let rev = store::revision_by_id(tx.sql(), scope.tenant(), revision_id).await?;
    if let Some((company, policy)) =
        approval::active_submission_policy_in(owner, tx.sql(), scope).await?
    {
        transitions::submit_to_policy_in(
            owner,
            tx,
            scope,
            SubmitReview {
                before: &rev,
                company,
                policy: &policy,
                chosen_reviewer: approver_id,
                comment,
            },
        )
        .await?;
        return Ok(());
    }
    if review_only {
        return Err(review_rule_changed());
    }
    let future_publish: bool = tx
        .sql()
        .query_one(
            "SELECT publish_at IS NOT NULL AND publish_at > now() \
             FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &revision_id],
        )
        .await?
        .get(0);
    let target = if future_publish {
        "approved"
    } else {
        "published"
    };
    workflow::direct_transition_without_policy(owner, tx, scope, &rev, target).await
}

fn review_rule_changed() -> Error {
    Error::refused("The approval rule changed. Save a draft or choose Publish.")
}

pub(crate) async fn check_can_publish_or_submit_on(
    owner: &Knowledge,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    review_only: bool,
) -> Result<&'static str> {
    if let Some(company) = approval::primary_company_on(owner, client, scope).await? {
        let setting_key = format!("workflow.approval.policy.{}", approval::CASE_KEY);
        let has_rule = client
            .query_opt(
                "SELECT value FROM base_settings \
                 WHERE key=$1 AND tenant_id=$2 AND scope_type='company' AND scope_id=$3",
                &[&setting_key, &scope.tenant(), &company],
            )
            .await?
            .is_some_and(|r| !r.get::<_, Value>(0).is_null());
        if has_rule {
            return Ok("in_review");
        }
    }
    if review_only {
        return Err(review_rule_changed());
    }
    bilibi_authz::authorize_key(client, scope, PUBLISH).await?;
    Ok("published")
}

pub(crate) fn preview_publish_status(
    candidate: &'static str,
    publish_at: &str,
) -> Result<&'static str> {
    if candidate != "published" {
        return Ok(candidate);
    }
    let later = crate::publishing::parse_instant(publish_at)?
        .is_some_and(|instant| instant > jiff::Timestamp::now());
    Ok(if later { "approved" } else { candidate })
}

fn merge_draft_for_save(existing: &Draft, input: &SaveArticleInput) -> Result<Draft> {
    let mut body = match &input.body_markdown {
        Some(raw) => raw.clone(),
        None => existing.body_markdown.clone(),
    };
    if let Some(patch) = &input.replace_section {
        if input.body_markdown.is_some() {
            return Err(Error::refused(
                "Supply either body_markdown or replace_section, not both.",
            ));
        }
        body = passages::replace_section(&body, &patch.slug, &patch.markdown)?;
    }
    store::clean_draft(&Draft {
        title: input
            .title
            .clone()
            .unwrap_or_else(|| existing.title.clone()),
        summary: input
            .summary
            .clone()
            .unwrap_or_else(|| existing.summary.clone()),
        questions: input
            .questions
            .clone()
            .unwrap_or_else(|| existing.questions.clone()),
        body_markdown: body,
        audience: input
            .audience
            .clone()
            .unwrap_or_else(|| existing.audience.clone()),
        for_support: input.for_support.unwrap_or(existing.for_support),
        category_id: input.category_id.unwrap_or(existing.category_id),
        tags: input.tags.clone().unwrap_or_else(|| existing.tags.clone()),
        publish_on_approve: input
            .publish_on_approve
            .unwrap_or(existing.publish_on_approve),
        verified_at: input
            .verified_at
            .clone()
            .unwrap_or_else(|| existing.verified_at.clone()),
        review_due_on: input
            .review_due_on
            .clone()
            .unwrap_or_else(|| existing.review_due_on.clone()),
        publish_at: input
            .publish_at
            .clone()
            .unwrap_or_else(|| existing.publish_at.clone()),
        expires_at: input
            .expires_at
            .clone()
            .unwrap_or_else(|| existing.expires_at.clone()),
    })
}

struct ParsedSchedule {
    verified: Option<String>,
    due: Option<String>,
    publish: Option<String>,
    expires: Option<String>,
}

fn parse_draft_dates(draft: &Draft) -> Result<ParsedSchedule> {
    let verified = crate::publishing::parse_instant(&draft.verified_at)?.map(|t| t.to_string());
    let publish = crate::publishing::parse_instant(&draft.publish_at)?.map(|t| t.to_string());
    let expires = crate::publishing::parse_instant(&draft.expires_at)?.map(|t| t.to_string());
    let due = if draft.review_due_on.is_empty() {
        None
    } else {
        Some(
            draft
                .review_due_on
                .parse::<jiff::civil::Date>()
                .map(|d| d.to_string())
                .map_err(|_| Error::refused("Enter the review due date as YYYY-MM-DD."))?,
        )
    };
    Ok(ParsedSchedule {
        verified,
        due,
        publish,
        expires,
    })
}

async fn insert_revision_sql(
    sql: &Transaction<'_>,
    tenant: i64,
    article_id: i64,
    number: i32,
    draft: &Draft,
) -> Result<i64> {
    let dates = parse_draft_dates(draft)?;
    let row = sql
        .query_one(
            "INSERT INTO core_knowledge_revisions(\
                tenant_id, article_id, number, title, summary, questions, body_markdown, \
                audience, for_support, category_id, tags, status, publish_on_approve, \
                verified_at, review_due_on, publish_at, expires_at\
             ) VALUES (\
                $1, $2, $3, $4, $5, $6, $7, \
                $8, $9, $10, $11, 'draft', $12, \
                $13::text::timestamptz, $14::text::date, $15::text::timestamptz, $16::text::timestamptz\
             ) RETURNING id",
            &[
                &tenant,
                &article_id,
                &number,
                &draft.title,
                &draft.summary,
                &draft.questions,
                &draft.body_markdown,
                &draft.audience,
                &draft.for_support,
                &draft.category_id,
                &draft.tags,
                &draft.publish_on_approve,
                &dates.verified,
                &dates.due,
                &dates.publish,
                &dates.expires,
            ],
        )
        .await?;
    Ok(row.get(0))
}

async fn update_revision_sql(
    sql: &Transaction<'_>,
    tenant: i64,
    revision_id: i64,
    draft: &Draft,
) -> Result<()> {
    let dates = parse_draft_dates(draft)?;
    sql.execute(
        "UPDATE core_knowledge_revisions SET \
            title=$3, summary=$4, questions=$5, body_markdown=$6, audience=$7, for_support=$8, \
            category_id=$9, tags=$10, publish_on_approve=$11, \
            verified_at=$12::text::timestamptz, review_due_on=$13::text::date, \
            publish_at=$14::text::timestamptz, expires_at=$15::text::timestamptz, \
            certified_source_number=NULL, version=version+1 \
         WHERE tenant_id=$1 AND id=$2",
        &[
            &tenant,
            &revision_id,
            &draft.title,
            &draft.summary,
            &draft.questions,
            &draft.body_markdown,
            &draft.audience,
            &draft.for_support,
            &draft.category_id,
            &draft.tags,
            &draft.publish_on_approve,
            &dates.verified,
            &dates.due,
            &dates.publish,
            &dates.expires,
        ],
    )
    .await?;
    Ok(())
}

impl Knowledge {
    pub async fn preview_create_article(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &CreateArticleInput,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        let mut draft_in = input.draft.clone();
        if draft_in.body_markdown.trim().is_empty() {
            if let Some(tid) = input.template_id {
                draft_in.body_markdown =
                    templates::template_body_on(client, scope.tenant(), tid).await?;
            }
        }
        let cleaned = store::clean_draft(&draft_in)?;
        let language = match input
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(code) if valid_code(code) => code.to_owned(),
            Some(_) => {
                return Err(Error::refused(
                    "Use a valid language code such as en, ms, de or zh-CN.",
                ))
            }
            None => store::base_language(client, scope.tenant()).await?,
        };
        check_category_exists(client, &scope, cleaned.category_id).await?;
        let (checked_source, checked_links) =
            check_references(self, client, &scope, input.source.as_ref(), &input.links).await?;
        if let Some(gap_id) = input.closes_gap_id {
            gaps::check_closes_gap(client, &scope, gap_id).await?;
        }
        let target_status = if input.publish || input.submit_for_review {
            let candidate =
                check_can_publish_or_submit_on(self, client, &scope, input.submit_for_review)
                    .await?;
            preview_publish_status(candidate, &cleaned.publish_at)?
        } else {
            "draft"
        };
        Ok(json!({
            "title": cleaned.title,
            "audience": cleaned.audience,
            "language": language,
            "target_status": target_status,
            "source": checked_source,
            "links": checked_links,
            "closes_gap_id": input.closes_gap_id,
        }))
    }

    pub(crate) async fn create_article(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &CreateArticleInput,
        staged: Option<&StagedBatch>,
    ) -> Result<Revision> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, AUTHOR).await?;
        store::lock(tx.sql(), &scope).await?;
        let mut draft_in = input.draft.clone();
        if draft_in.body_markdown.trim().is_empty() {
            if let Some(tid) = input.template_id {
                draft_in.body_markdown =
                    templates::template_body_on(tx.sql(), scope.tenant(), tid).await?;
            }
        }
        let cleaned = store::clean_draft(&draft_in)?;
        let language = match input
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(code) if valid_code(code) => code.to_owned(),
            Some(_) => {
                return Err(Error::refused(
                    "Use a valid language code such as en, ms, de or zh-CN.",
                ))
            }
            None => store::base_language(tx.sql(), scope.tenant()).await?,
        };
        check_category_exists(tx.sql(), &scope, cleaned.category_id).await?;
        let (checked_source, checked_links) =
            check_references(self, tx.sql(), &scope, input.source.as_ref(), &input.links).await?;
        if let Some(gap_id) = input.closes_gap_id {
            gaps::check_closes_gap(tx.sql(), &scope, gap_id).await?;
        }

        let (tenant, user) = (scope.tenant(), scope.user());
        let gap_to_bind = input.closes_gap_id;
        let (article_id, revision_id) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let src_kind = checked_source.as_ref().map(|r| r.kind.as_str());
                    let src_id = checked_source.as_ref().map(|r| r.id.as_str());
                    let art_row = sql
                        .query_one(
                            "INSERT INTO core_knowledge_articles(tenant_id, author_id, source_kind, source_id, language) \
                             VALUES ($1, $2, $3, $4, $5) RETURNING id",
                            &[&tenant, &user, &src_kind, &src_id, &language],
                        )
                        .await?;
                    let article_id: i64 = art_row.get(0);
                    let revision_id = insert_revision_sql(sql, tenant, article_id, 1, &cleaned).await?;
                    sql.execute(
                        "UPDATE core_knowledge_articles SET active_revision_id=$3 WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &article_id, &revision_id],
                    )
                    .await?;
                    let mut changes = vec![
                        Change {
                            kind: ARTICLE_RECORD.into(),
                            id: article_id,
                            old: json!({}),
                            new: json!({
                                "author_id": user,
                                "language": language,
                                "source": checked_source,
                                "active_revision_id": revision_id,
                            }),
                        },
                        Change {
                            kind: REVISION_RECORD.into(),
                            id: revision_id,
                            old: json!({}),
                            new: json!({"article_id": article_id, "number": 1, "title": cleaned.title, "audience": cleaned.audience, "status": "draft", "version": 1}),
                        },
                    ];
                    if !checked_links.is_empty() {
                        let link_changes =
                            links::insert_links_in(sql, tenant, user, article_id, &checked_links).await?;
                        changes.extend(link_changes);
                    }
                    if let Some(gid) = gap_to_bind {
                        if let Some(ch) = gaps::bind_gap_to_article(sql, tenant, gid, article_id).await? {
                            changes.push(ch);
                        }
                    }
                    Ok(((article_id, revision_id), changes))
                })
            })
            .await?;

        if staged.is_some() {
            files::bind_staged_files_in(self, tx, &scope, revision_id, staged, &[]).await?;
        }

        if input.publish || input.submit_for_review {
            publish_or_submit_draft_in(
                self,
                tx,
                &scope,
                revision_id,
                input.approver_id,
                input.comment.as_deref(),
                input.submit_for_review,
            )
            .await?;
        }
        self.revision_on(tx.sql(), &scope, article_id, None).await
    }

    pub async fn preview_save_article(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &SaveArticleInput,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        let active = self
            .revision_on(client, &scope, input.article_id, None)
            .await?;
        store::check_revision(&active, input.revision_id, input.version)?;
        readers::check_no_hidden_draft(&active)?;
        if active.status == "in_review" {
            return Err(Error::refused(
                "This revision is awaiting review. Recall or decide the review before editing.",
            ));
        }
        let will_fork = matches!(active.status.as_str(), "published" | "expired")
            || !active.published_at.is_empty();
        if !will_fork
            && active.author_id != scope.user()
            && !holds_proof(client, &scope, MANAGE).await?
        {
            return Err(Error::Forbidden);
        }
        let merged = merge_draft_for_save(&active.draft, input)?;
        check_category_exists(client, &scope, merged.category_id).await?;
        if let Some(gap_id) = input.closes_gap_id {
            gaps::check_closes_gap(client, &scope, gap_id).await?;
        }
        let target_status = if input.publish || input.submit_for_review {
            let candidate =
                check_can_publish_or_submit_on(self, client, &scope, input.submit_for_review)
                    .await?;
            preview_publish_status(candidate, &merged.publish_at)?
        } else {
            "draft"
        };
        Ok(json!({
            "article_id": active.article_id,
            "forks_new_revision": will_fork,
            "title": merged.title,
            "audience": merged.audience,
            "target_status": target_status,
        }))
    }

    pub(crate) async fn save_article(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &SaveArticleInput,
        staged: Option<&StagedBatch>,
    ) -> Result<Revision> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, AUTHOR).await?;
        store::lock(tx.sql(), &scope).await?;
        let active = self
            .revision_on(tx.sql(), &scope, input.article_id, None)
            .await?;
        store::check_revision(&active, input.revision_id, input.version)?;
        readers::check_no_hidden_draft(&active)?;
        if active.status == "in_review" {
            return Err(Error::refused(
                "This revision is awaiting review. Recall or decide the review before editing.",
            ));
        }
        let will_fork = matches!(active.status.as_str(), "published" | "expired")
            || !active.published_at.is_empty();
        if !will_fork
            && active.author_id != scope.user()
            && !holds_proof(tx.sql(), &scope, MANAGE).await?
        {
            return Err(Error::Forbidden);
        }
        let merged = merge_draft_for_save(&active.draft, input)?;
        check_category_exists(tx.sql(), &scope, merged.category_id).await?;
        if let Some(gap_id) = input.closes_gap_id {
            gaps::check_closes_gap(tx.sql(), &scope, gap_id).await?;
        }

        let tenant = scope.tenant();
        let article_id = active.article_id;
        let gap_to_bind = input.closes_gap_id;

        let target_revision_id = if will_fork {
            let old_rev_id = active.id;
            tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let next_num: i32 = sql
                            .query_one(
                                "SELECT COALESCE(MAX(number), 0) + 1 \
                                 FROM core_knowledge_revisions WHERE tenant_id=$1 AND article_id=$2",
                                &[&tenant, &article_id],
                            )
                            .await?
                            .get(0);
                        let new_id = insert_revision_sql(sql, tenant, article_id, next_num, &merged).await?;
                        sql.execute(
                            "INSERT INTO core_knowledge_files(tenant_id, revision_id, public_id, name, position, staff_only) \
                             SELECT tenant_id, $3, public_id, name, position, staff_only \
                             FROM core_knowledge_files WHERE tenant_id=$1 AND revision_id=$2",
                            &[&tenant, &old_rev_id, &new_id],
                        )
                        .await?;
                        sql.execute(
                            "UPDATE core_knowledge_articles SET active_revision_id=$3, updated_at=now() \
                             WHERE tenant_id=$1 AND id=$2",
                            &[&tenant, &article_id, &new_id],
                        )
                        .await?;
                        let mut changes = vec![
                            Change {
                                kind: REVISION_RECORD.into(),
                                id: new_id,
                                old: json!({}),
                                new: json!({"article_id": article_id, "number": next_num, "title": merged.title, "audience": merged.audience, "status": "draft", "version": 1}),
                            },
                            Change {
                                kind: ARTICLE_RECORD.into(),
                                id: article_id,
                                old: json!({"active_revision_id": old_rev_id}),
                                new: json!({"active_revision_id": new_id}),
                            },
                        ];
                        if let Some(gid) = gap_to_bind {
                            if let Some(ch) = gaps::bind_gap_to_article(sql, tenant, gid, article_id).await? {
                                changes.push(ch);
                            }
                        }
                        Ok((new_id, changes))
                    })
                })
                .await?
        } else {
            if active.status == "approved" {
                self.workflow
                    .transition_in(
                        tx,
                        &scope,
                        workflow::REVISION_SUBJECT,
                        active.id,
                        "draft",
                        bilibi_workflow::Request {
                            expected_version: Some(active.version),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            let current = store::revision_by_id(tx.sql(), tenant, active.id).await?;
            let rev_id = current.id;
            let old_title = current.title.clone();
            let old_ver = current.version;
            let certified = current.certified_source_number;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    update_revision_sql(sql, tenant, rev_id, &merged).await?;
                    sql.execute(
                        "UPDATE core_knowledge_articles SET updated_at=now() WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &article_id],
                    )
                    .await?;
                    let mut changes = vec![Change {
                        kind: REVISION_RECORD.into(),
                        id: rev_id,
                        old: json!({"title": old_title, "version": old_ver, "certified_source_number":certified}),
                        new: json!({"title": merged.title, "version": old_ver + 1, "certified_source_number":null}),
                    }];
                    if let Some(gid) = gap_to_bind {
                        if let Some(ch) = gaps::bind_gap_to_article(sql, tenant, gid, article_id).await? {
                            changes.push(ch);
                        }
                    }
                    Ok(((), changes))
                })
            })
            .await?;
            rev_id
        };

        if staged.is_some() || !input.remove_files.is_empty() {
            files::bind_staged_files_in(
                self,
                tx,
                &scope,
                target_revision_id,
                staged,
                &input.remove_files,
            )
            .await?;
        }

        if input.publish || input.submit_for_review {
            publish_or_submit_draft_in(
                self,
                tx,
                &scope,
                target_revision_id,
                input.approver_id,
                input.comment.as_deref(),
                input.submit_for_review,
            )
            .await?;
        }

        self.revision_on(tx.sql(), &scope, article_id, None).await
    }
}
