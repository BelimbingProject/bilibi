//! Synchronous passage Q&A (`ask`, `ask_customer`).
use crate::{
    citations::Citation, gaps, localizations::valid_code, passages, readers, store, Category,
    Knowledge, AUDIENCES, CUSTOMER_ASK, DEFAULT_FLOOR, DEFAULT_PASSAGES, MAX_FLOOR, MAX_PASSAGES,
    MAX_QUESTION_TEXT, MIN_FLOOR, PER_ARTICLE_PASSAGES, RELEVANCE_FLOOR, VIEW,
};
use bilibi_database::{Db, Error, Result};
use bilibi_settings::Target as SettingTarget;
use bilibi_tenancy::Scope;
use serde::Serialize;
use std::collections::BTreeMap;
use tokio_postgres::GenericClient;

#[derive(Clone, Debug, Serialize)]
pub struct Passage {
    pub article_id: i64,
    pub revision_id: i64,
    pub revision_number: i32,
    pub title: String,
    pub summary: String,
    pub language: String,
    pub audience: String,
    pub for_support: bool,
    pub heading: String,
    pub slug: String,
    pub body: String,
    pub relevance: u8,
    pub verified_at: String,
    pub review_due_on: String,
    pub citation: Citation,
}

#[derive(Clone, Debug)]
pub struct AskQuery {
    pub text: String,
    pub audience: String,
    pub for_support: Option<bool>,
    pub language: Option<String>,
    pub fallback: bool,
    pub category_id: Option<i64>,
    pub limit: usize,
    pub floor: Option<u8>,
}

impl Default for AskQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            audience: "internal".into(),
            for_support: None,
            language: None,
            fallback: false,
            category_id: None,
            limit: DEFAULT_PASSAGES,
            floor: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CustomerAskQuery {
    pub text: String,
    pub language: Option<String>,
    pub fallback: bool,
    pub category_id: Option<i64>,
    pub limit: usize,
    pub floor: Option<u8>,
}

impl Default for CustomerAskQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            language: None,
            fallback: false,
            category_id: None,
            limit: DEFAULT_PASSAGES,
            floor: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unanswered {
    NoTerms,
    NoMatch,
    BelowFloor,
}

impl Unanswered {
    pub fn code(self) -> &'static str {
        match self {
            Self::NoTerms => "no_terms",
            Self::NoMatch => "no_match",
            Self::BelowFloor => "below_floor",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Answer {
    Grounded {
        passages: Vec<Passage>,
        confidence: u8,
        floor: u8,
        fallback: Option<String>,
    },
    NoAnswer {
        reason: Unanswered,
        best: Option<u8>,
        floor: u8,
        gap_topic: String,
    },
}

pub(crate) fn audience_allows(reader_audience: &str, revision_audience: &str) -> bool {
    match reader_audience {
        "internal" => true,
        "partner" => matches!(revision_audience, "partner" | "external"),
        "external" => revision_audience == "external",
        _ => false,
    }
}

fn acceptable(query: &AskQuery) -> bool {
    let text = query.text.trim();
    !text.is_empty()
        && text.chars().count() <= MAX_QUESTION_TEXT
        && !text.contains('\0')
        && AUDIENCES.contains(&query.audience.as_str())
        && query.language.as_deref().is_none_or(valid_code)
        && query.category_id.is_none_or(|id| id > 0)
        && (1..=MAX_PASSAGES).contains(&query.limit)
        && query
            .floor
            .is_none_or(|f| (MIN_FLOOR..=MAX_FLOOR).contains(&f))
}

fn floor_of(value: &serde_json::Value) -> u8 {
    value
        .as_i64()
        .and_then(|v| u8::try_from(v).ok())
        .filter(|v| (MIN_FLOOR..=MAX_FLOOR).contains(v))
        .unwrap_or(DEFAULT_FLOOR)
}

fn relevance(hits: i32, total_words: usize) -> u8 {
    let hits = usize::try_from(hits).unwrap_or(0).min(total_words);
    u8::try_from(hits * 100 / total_words.max(1)).unwrap_or(100)
}

fn category_subtree(categories: &[Category], root_id: i64) -> Option<Vec<i64>> {
    if !categories.iter().any(|c| c.id == root_id) {
        return None;
    }
    let mut ids = vec![root_id];
    let mut idx = 0;
    while idx < ids.len() {
        let parent = ids[idx];
        for c in categories {
            if c.parent_id == Some(parent) && !ids.contains(&c.id) {
                ids.push(c.id);
            }
        }
        idx += 1;
    }
    Some(ids)
}

fn any_lexeme_tsquery(words: &[String]) -> String {
    let mut out = String::new();
    for w in words {
        if !out.is_empty() {
            out.push_str(" | ");
        }
        out.push('\'');
        for ch in w.chars() {
            match ch {
                '\'' => out.push_str("''"),
                '\\' => out.push_str("\\\\"),
                other => out.push(other),
            }
        }
        out.push('\'');
    }
    out
}

struct Candidate {
    passage: Passage,
    hits: i32,
    density: f32,
}

struct PassageFilter<'a> {
    tenant: i64,
    config: &'a str,
    words: &'a [String],
    audience: &'a str,
    for_support: Option<bool>,
    language: Option<&'a str>,
    categories: Option<&'a [i64]>,
    closed: &'a [i64],
}

impl Knowledge {
    /// Answer a staff or staff-AI question in one read with ranked passages and citations.
    pub async fn ask(&self, db: &Db, scope: &Scope, query: &AskQuery) -> Result<Answer> {
        let client = db.get().await?;
        self.ask_on(&**client, scope, query).await
    }

    pub async fn ask_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        query: &AskQuery,
    ) -> Result<Answer> {
        if !acceptable(query) {
            return Err(Error::Invalid);
        }
        let scope = self.fresh(client, scope, VIEW).await?;
        let categories = match query.category_id {
            Some(id) => {
                let all = store::categories(client, &scope, "internal").await?;
                Some(category_subtree(&all, id).ok_or(Error::NotFound)?)
            }
            None => None,
        };
        let fallback_lang = if query.fallback && query.language.is_some() {
            Some(store::base_language(client, scope.tenant()).await?)
        } else {
            None
        };
        self.run_ask(
            client,
            &scope,
            query,
            categories.as_deref(),
            fallback_lang.as_deref(),
        )
        .await
    }

    /// Customer-only passage Q&A door for a Domain bot system principal holding
    /// `core.knowledge.customer.ask`. Staff accounts are refused.
    pub async fn ask_customer(
        &self,
        db: &Db,
        scope: &Scope,
        query: &CustomerAskQuery,
    ) -> Result<Answer> {
        let client = db.get().await?;
        self.ask_customer_on(&**client, scope, query).await
    }

    pub async fn ask_customer_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        query: &CustomerAskQuery,
    ) -> Result<Answer> {
        let full = AskQuery {
            text: query.text.clone(),
            audience: "external".into(),
            for_support: None,
            language: query.language.clone(),
            fallback: query.fallback,
            category_id: query.category_id,
            limit: query.limit,
            floor: query.floor,
        };
        if !acceptable(&full) {
            return Err(Error::Invalid);
        }
        let scope = self.fresh(client, scope, CUSTOMER_ASK).await?;
        if scope.principal().is_none() {
            return Err(Error::Forbidden);
        }
        let categories = match full.category_id {
            Some(id) => {
                let visible = store::categories(client, &scope, "external").await?;
                Some(category_subtree(&visible, id).ok_or(Error::NotFound)?)
            }
            None => None,
        };
        let fallback_lang = if full.fallback && full.language.is_some() {
            Some(store::base_language(client, scope.tenant()).await?)
        } else {
            None
        };
        self.run_ask(
            client,
            &scope,
            &full,
            categories.as_deref(),
            fallback_lang.as_deref(),
        )
        .await
    }

    async fn run_ask(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        query: &AskQuery,
        categories: Option<&[i64]>,
        fallback_lang: Option<&str>,
    ) -> Result<Answer> {
        let saved_floor = self
            .settings
            .get(client, scope, SettingTarget::Tenant, RELEVANCE_FLOOR)
            .await?;
        let floor = floor_of(&saved_floor.value).max(query.floor.unwrap_or(MIN_FLOOR));
        let closed = readers::closed_for(client, scope, &query.audience).await?;
        let first = self
            .ask_in_language(
                client,
                (scope.tenant(), &closed),
                query,
                query.language.as_deref(),
                categories,
                floor,
            )
            .await?;
        let Some(base_lang) = fallback_lang.filter(|base| {
            matches!(first, Answer::NoAnswer { .. }) && query.language.as_deref() != Some(*base)
        }) else {
            return Ok(first);
        };
        match self
            .ask_in_language(
                client,
                (scope.tenant(), &closed),
                query,
                Some(base_lang),
                categories,
                floor,
            )
            .await?
        {
            Answer::Grounded {
                passages,
                confidence,
                floor,
                ..
            } => Ok(Answer::Grounded {
                passages,
                confidence,
                floor,
                fallback: Some(base_lang.to_owned()),
            }),
            Answer::NoAnswer { .. } => Ok(first),
        }
    }

    async fn ask_in_language(
        &self,
        client: &(impl GenericClient + Sync),
        (tenant, closed): (i64, &[i64]),
        query: &AskQuery,
        language: Option<&str>,
        categories: Option<&[i64]>,
        floor: u8,
    ) -> Result<Answer> {
        let text = query.text.trim();
        let configs = match language {
            Some(code) => {
                let mut found = active_configs(client, (tenant, closed), Some(code)).await?;
                if found.is_empty() {
                    found.push(passages::resolved_tsconfig(client, code).await?);
                }
                found
            }
            None => {
                if lexemes(client, "english", text).await?.is_empty() {
                    return Ok(Answer::NoAnswer {
                        reason: Unanswered::NoTerms,
                        best: None,
                        floor,
                        gap_topic: String::new(),
                    });
                }
                let mut found = active_configs(client, (tenant, closed), None).await?;
                if found.is_empty() {
                    found.push("english".into());
                }
                found
            }
        };

        let mut candidates = Vec::new();
        let mut any_terms = false;
        for config in &configs {
            let words = lexemes(client, config, text).await?;
            if words.is_empty() {
                continue;
            }
            any_terms = true;
            let filter = PassageFilter {
                tenant,
                config,
                words: &words,
                audience: &query.audience,
                for_support: query.for_support,
                language,
                categories,
                closed,
            };
            for item in search_passages(client, &filter).await? {
                candidates.push((item, words.len()));
            }
        }
        if !any_terms {
            return Ok(Answer::NoAnswer {
                reason: Unanswered::NoTerms,
                best: None,
                floor,
                gap_topic: String::new(),
            });
        }
        let gap_topic = gaps::normalize_topic(text);
        let mut scored: Vec<(Passage, f32)> = candidates
            .into_iter()
            .map(|(mut c, word_count)| {
                c.passage.relevance = relevance(c.hits, word_count);
                (c.passage, c.density)
            })
            .collect();
        scored.sort_by(|(a, a_d), (b, b_d)| {
            b.relevance
                .cmp(&a.relevance)
                .then(b_d.total_cmp(a_d))
                .then(a.article_id.cmp(&b.article_id))
                .then(a.citation.position.cmp(&b.citation.position))
        });

        let Some(best) = scored.first().map(|(p, _)| p.relevance) else {
            return Ok(Answer::NoAnswer {
                reason: Unanswered::NoMatch,
                best: None,
                floor,
                gap_topic,
            });
        };

        let mut per_article = BTreeMap::<i64, usize>::new();
        let selected: Vec<Passage> = scored
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| p.relevance >= floor)
            .filter(|p| {
                let count = per_article.entry(p.article_id).or_default();
                *count += 1;
                *count <= PER_ARTICLE_PASSAGES
            })
            .take(query.limit)
            .collect();

        match selected.first().map(|p| p.relevance) {
            Some(confidence) => Ok(Answer::Grounded {
                passages: selected,
                confidence,
                floor,
                fallback: None,
            }),
            None => Ok(Answer::NoAnswer {
                reason: Unanswered::BelowFloor,
                best: Some(best),
                floor,
                gap_topic,
            }),
        }
    }
}

async fn lexemes(
    client: &(impl GenericClient + Sync),
    config: &str,
    text: &str,
) -> Result<Vec<String>> {
    Ok(client
        .query_one(
            "SELECT tsvector_to_array(to_tsvector($1::text::regconfig, bilibi_searchable($2)))",
            &[&config, &text],
        )
        .await?
        .get(0))
}

async fn active_configs(
    client: &(impl GenericClient + Sync),
    (tenant, closed): (i64, &[i64]),
    language: Option<&str>,
) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT DISTINCT p.tsconfig \
             FROM core_knowledge_passages p \
             JOIN core_knowledge_articles a ON a.tenant_id=p.tenant_id AND a.id=p.article_id \
             JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.id=p.revision_id \
             WHERE p.tenant_id=$1 AND a.deleted_at IS NULL AND r.deleted_at IS NULL \
               AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now()) \
               AND ($2::text IS NULL OR a.language=$2) \
               AND (r.category_id = ANY($3)) IS NOT TRUE \
             ORDER BY 1",
            &[&tenant, &language, &closed],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

async fn search_passages(
    client: &(impl GenericClient + Sync),
    filter: &PassageFilter<'_>,
) -> Result<Vec<Candidate>> {
    const CANDIDATE_CAP: i64 = 100;
    let any = any_lexeme_tsquery(filter.words);
    let categories = filter.categories.map(<[i64]>::to_vec);
    let rows = client
        .query(
            "SELECT a.id, r.id, r.number, r.title, r.summary, a.language, r.audience, \
                p.position, p.heading, p.slug, p.start_offset, p.end_offset, p.body, \
                COALESCE(to_json(r.verified_at)#>>'{}', COALESCE(to_json(r.published_at)#>>'{}', '')) AS verified_at, \
                COALESCE(to_json(r.review_due_on)#>>'{}', '') AS review_due_on, \
                cardinality(ARRAY(\
                    SELECT unnest($2::text[]) INTERSECT \
                    SELECT unnest(tsvector_to_array(p.search_vector || COALESCE(h.search_vector, ''::tsvector)))\
                )) AS hits, \
                ts_rank_cd(p.search_vector, $3::text::tsquery, 32) AS density, \
                r.for_support \
             FROM core_knowledge_passages p \
             JOIN core_knowledge_articles a ON a.tenant_id=p.tenant_id AND a.id=p.article_id \
             JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.id=p.revision_id \
             LEFT JOIN core_knowledge_passages h ON h.tenant_id=p.tenant_id AND h.revision_id=p.revision_id AND h.position=0 \
             WHERE p.tenant_id=$1 AND a.deleted_at IS NULL AND r.deleted_at IS NULL \
               AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now()) \
               AND ($4='internal' OR r.audience='external' OR ($4='partner' AND r.audience='partner')) \
               AND ($5::text IS NULL OR a.language=$5) \
               AND ($6::bigint[] IS NULL OR r.category_id = ANY($6)) \
               AND (r.category_id = ANY($10)) IS NOT TRUE \
               AND p.tsconfig=$7 AND p.search_vector @@ $3::text::tsquery \
               AND ($9::boolean IS NULL OR (CASE WHEN $9 THEN (r.for_support OR r.audience='external') ELSE NOT r.for_support END)) \
             ORDER BY 16 DESC, 17 DESC, a.id, p.position LIMIT $8",
            &[
                &filter.tenant,
                &filter.words,
                &any,
                &filter.audience,
                &filter.language,
                &categories,
                &filter.config,
                &CANDIDATE_CAP,
                &filter.for_support,
                &filter.closed,
            ],
        )
        .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let article_id: i64 = row.get(0);
            let revision_id: i64 = row.get(1);
            let revision_number: i32 = row.get(2);
            let position: i16 = row.get(7);
            let slug: String = row.get(9);
            let start: i32 = row.get(10);
            let end: i32 = row.get(11);
            Candidate {
                passage: Passage {
                    article_id,
                    revision_id,
                    revision_number,
                    title: row.get(3),
                    summary: row.get(4),
                    language: row.get(5),
                    audience: row.get(6),
                    for_support: row.get(17),
                    heading: row.get(8),
                    slug: slug.clone(),
                    body: row.get(12),
                    relevance: 0,
                    verified_at: row.get(13),
                    review_due_on: row.get(14),
                    citation: Citation {
                        article_id,
                        revision_id,
                        revision_number,
                        position,
                        slug,
                        start,
                        end,
                    },
                },
                hits: row.get(15),
                density: row.get(16),
            }
        })
        .collect())
}
