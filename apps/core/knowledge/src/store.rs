//! Article & revision read models, tenant advisory lock, listing, search,
//! faceted discovery, and service-context suggestions (`suggest_for_text`).
use crate::{
    categories::{self, Category},
    files::{self, ArticleFile},
    links::{self, RelatedLink},
    localizations::{self, valid_code},
    passages::{self, SectionOutline},
    portal, readers, Knowledge, Reference, AUDIENCES, MAX_BODY_CHARS, MAX_QUESTIONS,
    MAX_SUMMARY_CHARS, MAX_TAGS, MAX_TAG_CHARS, VIEW,
};
use bilibi_database::{Db, Error, Result};
use bilibi_settings::Settings;
use bilibi_tenancy::{ProofClient, Scope};
use serde::{Deserialize, Serialize};
use std::ops::Deref;
use tokio_postgres::{types::ToSql, GenericClient, Row};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub title: String,
    pub summary: String,
    pub questions: Vec<String>,
    pub body_markdown: String,
    pub audience: String,
    pub for_support: bool,
    pub category_id: Option<i64>,
    pub tags: Vec<String>,
    pub publish_on_approve: bool,
    pub verified_at: String,
    pub review_due_on: String,
    pub publish_at: String,
    pub expires_at: String,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            title: String::new(),
            summary: String::new(),
            questions: Vec::new(),
            body_markdown: String::new(),
            audience: "internal".into(),
            for_support: false,
            category_id: None,
            tags: Vec::new(),
            publish_on_approve: true,
            verified_at: String::new(),
            review_due_on: String::new(),
            publish_at: String::new(),
            expires_at: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub id: i64,
    pub article_id: i64,
    pub author_id: i64,
    pub language: String,
    pub parent_article_id: Option<i64>,
    pub parent_number: Option<i32>,
    pub certified_source_number: Option<i32>,
    pub source: Option<Reference>,
    pub active_revision_id: Option<i64>,
    pub published_revision_id: Option<i64>,
    pub number: i32,
    #[serde(flatten)]
    pub draft: Draft,
    pub status: String,
    pub approver_id: Option<i64>,
    pub published_at: String,
    pub useful_count: i32,
    pub not_useful_count: i32,
    pub view_count: i32,
    pub created_at: String,
    pub updated_at: String,
    pub version: i64,
}

impl Deref for Revision {
    type Target = Draft;
    fn deref(&self) -> &Self::Target {
        &self.draft
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SelectedSection {
    pub outline: SectionOutline,
    pub markdown: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArticleView {
    pub revision: Revision,
    pub outline: Vec<SectionOutline>,
    pub sections: Vec<SelectedSection>,
    pub files: Vec<ArticleFile>,
    pub links: Vec<RelatedLink>,
}

#[derive(Clone, Debug)]
pub struct Search {
    pub text: String,
    pub audience: Option<String>,
    pub exact_audience: Option<String>,
    pub for_support: Option<bool>,
    pub status: Option<String>,
    pub category_id: Option<i64>,
    pub language: Option<String>,
    pub tag: Option<String>,
    pub published_only: bool,
    pub page: i64,
    pub page_size: i64,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            text: String::new(),
            audience: None,
            exact_audience: None,
            for_support: None,
            status: None,
            category_id: None,
            language: None,
            tag: None,
            published_only: false,
            page: 1,
            page_size: 25,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TagFacet {
    pub tag: String,
    pub count: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Facets {
    pub categories: Vec<Category>,
    pub tags: Vec<TagFacet>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Discovery {
    pub rows: Vec<Revision>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub facets: Facets,
}

#[derive(Clone, Debug, Serialize)]
pub struct Publication {
    pub rows: Vec<Revision>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}

pub(crate) const SELECT_REVISION: &str = "SELECT \
    r.id, a.id AS article_id, a.author_id, a.language, \
    a.parent_article_id, a.parent_number, r.certified_source_number, a.source_kind, a.source_id, \
    a.active_revision_id, a.published_revision_id, \
    r.number, r.title, r.summary, r.questions, r.body_markdown, r.audience, r.for_support, \
    r.category_id, r.tags, r.status, r.approver_id, r.publish_on_approve, \
    COALESCE(to_json(r.verified_at)#>>'{}', '') AS verified_at, \
    COALESCE(to_json(r.review_due_on)#>>'{}', '') AS review_due_on, \
    COALESCE(to_json(r.publish_at)#>>'{}', '') AS publish_at, \
    COALESCE(to_json(r.expires_at)#>>'{}', '') AS expires_at, \
    COALESCE(to_json(r.published_at)#>>'{}', '') AS published_at, \
    r.useful_count, r.not_useful_count, r.view_count, \
    to_json(r.created_at)#>>'{}' AS created_at, \
    to_json(a.updated_at)#>>'{}' AS updated_at, \
    r.version \
    FROM core_knowledge_revisions r \
    JOIN core_knowledge_articles a ON a.tenant_id=r.tenant_id AND a.id=r.article_id";

pub(crate) fn decode_revision(row: Row) -> Revision {
    let source = row
        .get::<_, Option<String>>("source_kind")
        .map(|kind| Reference {
            kind,
            id: row.get("source_id"),
        });
    Revision {
        id: row.get("id"),
        article_id: row.get("article_id"),
        author_id: row.get("author_id"),
        language: row.get("language"),
        parent_article_id: row.get("parent_article_id"),
        parent_number: row.get("parent_number"),
        certified_source_number: row.get("certified_source_number"),
        source,
        active_revision_id: row.get("active_revision_id"),
        published_revision_id: row.get("published_revision_id"),
        number: row.get("number"),
        draft: Draft {
            title: row.get("title"),
            summary: row.get("summary"),
            questions: row.get("questions"),
            body_markdown: row.get("body_markdown"),
            audience: row.get("audience"),
            for_support: row.get("for_support"),
            category_id: row.get("category_id"),
            tags: row.get("tags"),
            publish_on_approve: row.get("publish_on_approve"),
            verified_at: row.get("verified_at"),
            review_due_on: row.get("review_due_on"),
            publish_at: row.get("publish_at"),
            expires_at: row.get("expires_at"),
        },
        status: row.get("status"),
        approver_id: row.get("approver_id"),
        published_at: row.get("published_at"),
        useful_count: row.get("useful_count"),
        not_useful_count: row.get("not_useful_count"),
        view_count: row.get("view_count"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        version: row.get("version"),
    }
}

pub(crate) async fn query_revisions(
    client: &(impl GenericClient + Sync),
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Revision>> {
    Ok(client
        .query(sql, params)
        .await?
        .into_iter()
        .map(decode_revision)
        .collect())
}

pub(crate) const MAX_SAMPLE_QUESTION_CHARS: usize = 200;

pub(crate) fn check_revision(revision: &Revision, id: i64, version: i64) -> Result<()> {
    if revision.version != version || id != revision.id {
        return Err(Error::stale(revision.version));
    }
    Ok(())
}

/// Per-tenant transactional advisory lock serialising knowledge mutations in
/// one tenant without blocking any other tenant.
pub(crate) async fn lock(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<()> {
    let key: i64 = 0x4b4e_4f57_0000_0000_i64 ^ scope.tenant();
    client
        .execute("SELECT pg_advisory_xact_lock($1)", &[&key])
        .await?;
    Ok(())
}

pub(crate) fn validate_audience(audience: &str) -> Result<()> {
    if AUDIENCES.contains(&audience) {
        Ok(())
    } else {
        Err(Error::refused(
            "Choose an audience: internal, partner or external.",
        ))
    }
}

pub(crate) fn clean_draft(raw: &Draft) -> Result<Draft> {
    let title = raw.title.trim().to_owned();
    if title.is_empty() || title.chars().count() > 255 || title.contains('\0') {
        return Err(Error::refused(
            "Give the article a title up to 255 characters.",
        ));
    }
    let summary = raw.summary.trim().to_owned();
    if summary.chars().count() > MAX_SUMMARY_CHARS || summary.contains('\0') {
        return Err(Error::refused("Keep the summary within 500 characters."));
    }
    if raw.questions.len() > MAX_QUESTIONS {
        return Err(Error::refused("List at most 10 sample questions."));
    }
    let mut questions = Vec::new();
    for q in &raw.questions {
        let trimmed = q.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_SAMPLE_QUESTION_CHARS || trimmed.contains('\0') {
            return Err(Error::refused(
                "Keep each sample question within 200 characters.",
            ));
        }
        if !questions
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            questions.push(trimmed.to_owned());
        }
    }
    let body_markdown = raw.body_markdown.replace("\r\n", "\n");
    if body_markdown.chars().count() > MAX_BODY_CHARS || body_markdown.contains('\0') {
        return Err(Error::refused(
            "Keep the article Markdown within 32,000 characters.",
        ));
    }
    let audience = if raw.audience.trim().is_empty() {
        "internal".to_owned()
    } else {
        raw.audience.trim().to_owned()
    };
    validate_audience(&audience)?;

    if raw.tags.len() > MAX_TAGS {
        return Err(Error::refused("Add at most 20 tags to an article."));
    }
    let mut tags = Vec::new();
    for t in &raw.tags {
        let cleaned = t.trim().to_lowercase();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.chars().count() > MAX_TAG_CHARS || cleaned.contains('\0') {
            return Err(Error::refused("Keep each tag within 50 characters."));
        }
        if !tags.contains(&cleaned) {
            tags.push(cleaned);
        }
    }

    let review_due_on = raw.review_due_on.trim().to_owned();
    if !review_due_on.is_empty() && review_due_on.parse::<jiff::civil::Date>().is_err() {
        return Err(Error::refused("Enter the review due date as YYYY-MM-DD."));
    }
    let verified_ts = crate::publishing::parse_instant(&raw.verified_at)?;
    let pub_ts = crate::publishing::parse_instant(&raw.publish_at)?;
    let exp_ts = crate::publishing::parse_instant(&raw.expires_at)?;
    if let (Some(p), Some(e)) = (pub_ts, exp_ts) {
        if e <= p {
            return Err(Error::refused(
                "Choose an expiry time later than the publication time.",
            ));
        }
    }

    Ok(Draft {
        title,
        summary,
        questions,
        body_markdown,
        audience,
        for_support: raw.for_support,
        category_id: raw.category_id,
        tags,
        publish_on_approve: raw.publish_on_approve,
        verified_at: verified_ts.map_or_else(String::new, |t| t.to_string()),
        review_due_on,
        publish_at: pub_ts.map_or_else(String::new, |t| t.to_string()),
        expires_at: exp_ts.map_or_else(String::new, |t| t.to_string()),
    })
}

pub(crate) async fn base_language(
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<String> {
    localizations::base_language_on(client, tenant).await
}

pub(crate) async fn categories(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    audience: &str,
) -> Result<Vec<Category>> {
    categories::categories_on(client, scope, audience).await
}

pub(crate) async fn portal_is_enabled(
    settings: &Settings,
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<bool> {
    portal::portal_is_enabled(settings, client, tenant).await
}

pub(crate) async fn portal_enabled_proof(client: &dyn ProofClient, tenant: i64) -> Result<bool> {
    portal::portal_enabled_proof(client, tenant).await
}

/// One revision for work that is not a reader's: the publishing job, a
/// transition, a write that has already found it. A reader's id goes through
/// [`revision`].
pub(crate) async fn revision_by_id(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    revision_id: i64,
) -> Result<Revision> {
    if revision_id <= 0 {
        return Err(Error::NotFound);
    }
    client
        .query_opt(
            &format!(
                "{SELECT_REVISION} WHERE r.tenant_id=$1 AND r.id=$2 \
                 AND r.deleted_at IS NULL AND a.deleted_at IS NULL"
            ),
            &[&tenant, &revision_id],
        )
        .await?
        .map(decode_revision)
        .ok_or(Error::NotFound)
}

/// One revision `scope` may read, else not found.
pub(crate) async fn revision(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    revision_id: i64,
) -> Result<Revision> {
    if revision_id <= 0 {
        return Err(Error::NotFound);
    }
    let closed = readers::closed(client, scope).await?;
    client
        .query_opt(
            &format!(
                "{SELECT_REVISION} WHERE r.tenant_id=$1 AND r.id=$2 \
                 AND r.deleted_at IS NULL AND a.deleted_at IS NULL AND {}",
                readers::readable(3)
            ),
            &[&scope.tenant(), &revision_id, &closed],
        )
        .await?
        .map(decode_revision)
        .ok_or(Error::NotFound)
}

pub(crate) async fn published_by_ids(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    audience: &str,
    article_ids: &[i64],
) -> Result<Vec<Revision>> {
    if article_ids.is_empty() {
        return Ok(Vec::new());
    }
    validate_audience(audience)?;
    let closed = readers::closed_for(client, scope, audience).await?;
    query_revisions(
        client,
        &format!(
            "{SELECT_REVISION} WHERE a.tenant_id=$1 AND a.id=ANY($2) AND a.deleted_at IS NULL \
             AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
             AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now()) \
             AND ($3='internal' OR r.audience='external' OR ($3='partner' AND r.audience='partner')) \
             AND {}",
            readers::readable(4)
        ),
        &[&scope.tenant(), &article_ids, &audience, &closed],
    )
    .await
}

impl Knowledge {
    pub async fn revision(
        &self,
        db: &mut Db,
        scope: &Scope,
        article_id: i64,
        number: Option<i32>,
    ) -> Result<Revision> {
        let client = db.get().await?;
        self.revision_on(&**client, scope, article_id, number).await
    }

    pub async fn revision_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        number: Option<i32>,
    ) -> Result<Revision> {
        let scope = self.fresh(client, scope, VIEW).await?;
        if article_id <= 0 {
            return Err(Error::NotFound);
        }
        let closed = readers::closed(client, &scope).await?;
        let row = match number {
            Some(num) => {
                if num <= 0 {
                    return Err(Error::NotFound);
                }
                client
                    .query_opt(
                        &format!(
                            "{SELECT_REVISION} WHERE a.tenant_id=$1 AND a.id=$2 AND r.number=$3 \
                             AND a.deleted_at IS NULL AND r.deleted_at IS NULL AND {}",
                            readers::readable(4)
                        ),
                        &[&scope.tenant(), &article_id, &num, &closed],
                    )
                    .await?
            }
            None => {
                client
                    .query_opt(
                        &format!(
                            "{SELECT_REVISION} WHERE a.tenant_id=$1 AND a.id=$2 \
                             AND r.id=({}) \
                             AND a.deleted_at IS NULL AND r.deleted_at IS NULL AND {}",
                            readers::current(3),
                            readers::readable(3)
                        ),
                        &[&scope.tenant(), &article_id, &closed],
                    )
                    .await?
            }
        };
        row.map(decode_revision).ok_or(Error::NotFound)
    }

    pub async fn article_view_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        number: Option<i32>,
        outline_only: bool,
        section_slugs: &[String],
    ) -> Result<ArticleView> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let rev = self.revision_on(client, &scope, article_id, number).await?;
        self.article_view_for_revision_on(client, &scope, rev, outline_only, section_slugs)
            .await
    }

    pub(crate) async fn article_view_for_revision_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        mut rev: Revision,
        outline_only: bool,
        section_slugs: &[String],
    ) -> Result<ArticleView> {
        let full_outline = passages::outline(&rev.draft.body_markdown);
        let selected = if section_slugs.is_empty() {
            Vec::new()
        } else {
            passages::extract_sections(&rev.draft.body_markdown, section_slugs)
                .into_iter()
                .map(|(outline, markdown)| SelectedSection { outline, markdown })
                .collect()
        };
        if outline_only || !section_slugs.is_empty() {
            rev.draft.body_markdown.clear();
        }
        let attached = files::list_for_revision(client, scope, rev.id).await?;
        let related = self
            .links_for_article_on(client, scope, rev.article_id)
            .await?;
        Ok(ArticleView {
            revision: rev,
            outline: full_outline,
            sections: selected,
            files: attached,
            links: related,
        })
    }

    pub async fn revisions(
        &self,
        db: &mut Db,
        scope: &Scope,
        article_id: i64,
    ) -> Result<Vec<Revision>> {
        let client = db.get().await?;
        self.revisions_on(&**client, scope, article_id).await
    }

    pub async fn revisions_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
    ) -> Result<Vec<Revision>> {
        let scope = self.fresh(client, scope, VIEW).await?;
        links::article_exists(client, &scope, article_id).await?;
        let closed = readers::closed(client, &scope).await?;
        query_revisions(
            client,
            &format!(
                "{SELECT_REVISION} WHERE a.tenant_id=$1 AND a.id=$2 \
                 AND a.deleted_at IS NULL AND r.deleted_at IS NULL AND {} \
                 ORDER BY r.number DESC LIMIT 100",
                readers::readable(3)
            ),
            &[&scope.tenant(), &article_id, &closed],
        )
        .await
    }

    pub async fn discover(&self, db: &mut Db, scope: &Scope, query: &Search) -> Result<Discovery> {
        let client = db.get().await?;
        self.discover_on(&**client, scope, query).await
    }

    pub async fn discover_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        query: &Search,
    ) -> Result<Discovery> {
        let scope = self.fresh(client, scope, VIEW).await?;
        if let Some(aud) = query.audience.as_deref() {
            validate_audience(aud)?;
        }
        if let Some(aud) = query.exact_audience.as_deref() {
            validate_audience(aud)?;
        }
        if let Some(lang) = query.language.as_deref() {
            if !valid_code(lang) {
                return Err(Error::refused(
                    "Use a valid language code such as en, ms, de or zh-CN.",
                ));
            }
        }
        let text = query.text.trim();
        let page = query.page.max(1);
        let page_size = if query.page_size <= 0 {
            25
        } else {
            query.page_size.min(100)
        };
        let offset = (page - 1) * page_size;
        let tag = query
            .tag
            .as_deref()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty());
        let status = query
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let closed = readers::closed_for(
            client,
            &scope,
            query.audience.as_deref().unwrap_or("internal"),
        )
        .await?;

        let sql = format!(
            "WITH matched AS (\
                {SELECT_REVISION} \
                WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND r.deleted_at IS NULL \
                  AND (CASE WHEN $2 THEN r.id=a.published_revision_id AND r.status='published' \
                            AND (r.expires_at IS NULL OR r.expires_at > now()) \
                            ELSE r.id=({current}) END) \
                  AND {readable} \
                  AND ($3::text IS NULL OR ($3='internal' OR r.audience='external' OR ($3='partner' AND r.audience='partner'))) \
                  AND ($4::text IS NULL OR r.status=$4) \
                  AND ($5::bigint IS NULL OR r.category_id=$5) \
                  AND ($6::text IS NULL OR a.language=$6) \
                  AND ($7::text IS NULL OR $7 = ANY(r.tags)) \
                  AND ($8='' OR r.search_vector @@ websearch_to_tsquery('english', $8) \
                       OR r.simple_search_vector @@ websearch_to_tsquery('simple', bilibi_searchable($8))) \
                  AND ($11::boolean IS NULL OR r.for_support=$11) \
                  AND ($12::text IS NULL OR r.audience=$12)\
             ) \
             SELECT *, COUNT(*) OVER ()::bigint AS total_rows \
             FROM matched \
             ORDER BY updated_at DESC, article_id DESC \
             LIMIT $9 OFFSET $10",
            current = readers::current(13),
            readable = readers::readable(13),
        );
        let rows = client
            .query(
                &sql,
                &[
                    &scope.tenant(),
                    &query.published_only,
                    &query.audience,
                    &status,
                    &query.category_id,
                    &query.language,
                    &tag,
                    &text,
                    &page_size,
                    &offset,
                    &query.for_support,
                    &query.exact_audience,
                    &closed,
                ],
            )
            .await?;
        let total = rows.first().map_or(0, |r| r.get("total_rows"));
        let items: Vec<Revision> = rows.into_iter().map(decode_revision).collect();

        let cats = categories::categories_on(
            client,
            &scope,
            query.audience.as_deref().unwrap_or("internal"),
        )
        .await?;
        let tag_rows = client
            .query(
                &format!(
                    "SELECT t, COUNT(*)::bigint \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id \
                  AND r.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
                  AND r.deleted_at IS NULL, \
                 LATERAL unnest(r.tags) AS t \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND {} \
                 GROUP BY t ORDER BY 2 DESC, 1 ASC LIMIT 30",
                    readers::readable(2)
                ),
                &[&scope.tenant(), &closed],
            )
            .await?;
        let tags = tag_rows
            .into_iter()
            .map(|r| TagFacet {
                tag: r.get(0),
                count: r.get(1),
            })
            .collect();

        Ok(Discovery {
            rows: items,
            total,
            page,
            page_size,
            facets: Facets {
                categories: cats,
                tags,
            },
        })
    }

    pub async fn published_page(
        &self,
        db: &mut Db,
        scope: &Scope,
        audience: &str,
        page: i64,
        page_size: i64,
    ) -> Result<Publication> {
        let found = self
            .discover(
                db,
                scope,
                &Search {
                    audience: Some(audience.to_owned()),
                    published_only: true,
                    page,
                    page_size,
                    ..Search::default()
                },
            )
            .await?;
        Ok(Publication {
            rows: found.rows,
            total: found.total,
            page: found.page,
            page_size: found.page_size,
        })
    }

    /// Suggest relevant published support playbooks (`for_support = true`) and
    /// `external` help articles for free-form text (such as a support ticket),
    /// leaving out non-support internal HR or company policies.
    pub async fn suggest_for_text(
        &self,
        db: &mut Db,
        scope: &Scope,
        text: &str,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let cap = i64::try_from(limit.clamp(1, 20)).unwrap_or(5);
        let closed = readers::closed(&**client, &scope).await?;
        query_revisions(
            &**client,
            &format!(
                "{SELECT_REVISION} \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                   AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                   AND r.status='published' AND (r.for_support OR r.audience='external') \
                   AND (r.expires_at IS NULL OR r.expires_at > now()) \
                   AND (r.search_vector @@ websearch_to_tsquery('english', $2) \
                        OR r.simple_search_vector @@ websearch_to_tsquery('simple', bilibi_searchable($2))) \
                   AND {} \
                 ORDER BY ts_rank_cd(r.search_vector, websearch_to_tsquery('english', $2)) DESC, \
                          r.useful_count DESC, a.id DESC \
                 LIMIT $3",
                readers::readable(4)
            ),
            &[&scope.tenant(), &trimmed, &cap, &closed],
        )
        .await
    }

    pub(crate) async fn has_active_approval_rule(
        &self,
        db: &mut Db,
        scope: &Scope,
    ) -> Result<bool> {
        let fresh = {
            let client = db.get().await?;
            if !bilibi_authz::holds_proof(&**client, scope, crate::AUTHOR).await? {
                return Ok(false);
            }
            self.authentication.reprove(&**client, scope).await?
        };
        let client = db.get_mut_to_read().await?;
        let tx = client.transaction().await?;
        let active = crate::approval::active_submission_policy_in(self, &tx, &fresh)
            .await?
            .is_some();
        tx.commit().await?;
        Ok(active)
    }
}
