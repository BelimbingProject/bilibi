//! Unanswered AI questions (`core_knowledge_gaps`): PII-scrubbed sample
//! phrasing, normalized topic deduplication, automatic resolution when a linked
//! article publishes, and 90-day retention respecting legal holds.
use crate::{
    links, localizations::valid_code, readers, store, Knowledge, Reference, CUSTOMER_ASK,
    GAP_RECORD, MANAGE, VIEW,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_personal_data::RecordHolds;
use bilibi_tenancy::Scope;
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use tokio_postgres::{GenericClient, Row, Transaction};

const MAX_QUESTION_CHARS: usize = 500;
const MAX_TOPIC_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub id: i64,
    pub audience: String,
    pub language: String,
    pub topic: String,
    pub sample_question: String,
    pub ask_count: i32,
    pub source: Option<Reference>,
    pub status: String,
    pub article_id: Option<i64>,
    pub first_asked_at: String,
    pub last_asked_at: String,
    pub resolved_at: String,
    pub expires_at: String,
    pub version: i64,
}

#[derive(Clone, Debug, Default)]
pub struct GapInput {
    pub question: String,
    pub topic: Option<String>,
    pub audience: String,
    pub language: Option<String>,
    pub source: Option<Reference>,
}

#[derive(Clone, Debug)]
pub struct GapQuery {
    pub status: Option<String>,
    pub audience: Option<String>,
    pub language: Option<String>,
    pub text: String,
    pub page: i64,
    pub page_size: i64,
}

impl Default for GapQuery {
    fn default() -> Self {
        Self {
            status: Some("open".into()),
            audience: None,
            language: None,
            text: String::new(),
            page: 1,
            page_size: 25,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GapPage {
    pub rows: Vec<Gap>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}

fn email_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,24}\b")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn phone_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\+\d{1,3}[\s.\-]?)?(?:\(\d{1,4}\)[\s.\-]?)?\d[\d\s.\-]{6,18}\d")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn long_digits_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{6,}\b").unwrap_or_else(|_| unreachable!()))
}

/// Strip emails, phone numbers (7+ digits with separators) and 6+ digit numeric
/// identifiers from a raw question before storing or deriving a gap topic.
pub fn scrub_pii(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let no_emails = email_regex().replace_all(trimmed, "[email]");
    let no_phones = phone_regex().replace_all(&no_emails, |caps: &regex_lite::Captures<'_>| {
        let matched = &caps[0];
        let digits = matched.chars().filter(char::is_ascii_digit).count();
        if digits >= 7 && matched.chars().any(|c| !c.is_ascii_digit()) {
            "[phone]".to_owned()
        } else {
            matched.to_owned()
        }
    });
    let no_ids = long_digits_regex().replace_all(&no_phones, "[id]");
    let collapsed = no_ids.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&collapsed, MAX_QUESTION_CHARS)
}

/// Normalize a scrubbed question or explicit topic into a canonical redacted
/// topic string (lowercase meaningful words, stop words and placeholders
/// omitted) so equivalent phrasings deduplicate cleanly.
pub fn normalize_topic(raw: &str) -> String {
    const STOP: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "by", "can", "could", "do", "does", "for",
        "from", "get", "how", "i", "if", "in", "is", "it", "me", "my", "of", "on", "or", "our",
        "please", "should", "tell", "that", "the", "their", "this", "to", "us", "we", "what",
        "when", "where", "which", "who", "why", "will", "with", "would", "you", "your", "email",
        "phone", "id",
    ];
    let scrubbed = scrub_pii(raw);
    let mut words: Vec<String> = scrubbed
        .split(|ch: char| !ch.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| !w.is_empty() && !STOP.contains(&w.as_str()))
        .collect();
    if words.is_empty() {
        words = scrubbed
            .split(|ch: char| !ch.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|w| !w.is_empty() && !matches!(w.as_str(), "email" | "phone" | "id"))
            .collect();
    }
    words.sort();
    words.dedup();
    let joined = words.join(" ");
    if joined.is_empty() {
        "general-question".into()
    } else {
        cut(&joined, MAX_TOPIC_CHARS)
    }
}

pub(crate) fn hash_topic(topic: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(topic.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => text[..at].trim_end().to_owned(),
        None => text.to_owned(),
    }
}

const SELECT_GAP: &str = "SELECT id, audience, language, topic, sample_question, ask_count, \
    source_kind, source_id, status, article_id, \
    to_json(first_asked_at)#>>'{}' AS first_asked_at, \
    to_json(last_asked_at)#>>'{}' AS last_asked_at, \
    COALESCE(to_json(resolved_at)#>>'{}', '') AS resolved_at, \
    to_json(expires_at)#>>'{}' AS expires_at, \
    version FROM core_knowledge_gaps";

/// SQL: the article written for this question, if any, is open to the reader,
/// with the closed categories in parameter `closed`.
fn open_gap(closed: usize) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM core_knowledge_articles a \
            JOIN core_knowledge_revisions shown ON shown.tenant_id=a.tenant_id \
             AND shown.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
            WHERE a.tenant_id=core_knowledge_gaps.tenant_id AND a.id=core_knowledge_gaps.article_id \
              AND shown.category_id = ANY(${closed}::bigint[]))"
    )
}

/// Whether `scope` may read the article written for a question.
async fn answer_open(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    article: i64,
) -> Result<bool> {
    match links::article_exists(client, scope, article).await {
        Ok(()) => Ok(true),
        Err(Error::NotFound) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn decode_gap(row: &Row) -> Gap {
    let source = row
        .get::<_, Option<String>>("source_kind")
        .map(|kind| Reference {
            kind,
            id: row.get("source_id"),
        });
    Gap {
        id: row.get("id"),
        audience: row.get("audience"),
        language: row.get("language"),
        topic: row.get("topic"),
        sample_question: row.get("sample_question"),
        ask_count: row.get("ask_count"),
        source,
        status: row.get("status"),
        article_id: row.get("article_id"),
        first_asked_at: row.get("first_asked_at"),
        last_asked_at: row.get("last_asked_at"),
        resolved_at: row.get("resolved_at"),
        expires_at: row.get("expires_at"),
        version: row.get("version"),
    }
}

struct PreparedGap {
    audience: String,
    language: String,
    topic: String,
    topic_hash: String,
    sample_question: String,
    source: Option<Reference>,
}

impl Knowledge {
    async fn check_gap_input(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &GapInput,
    ) -> Result<(Scope, PreparedGap)> {
        let scope = self.authentication.reprove(client, scope).await?;
        let holds_view = bilibi_authz::holds_proof(client, &scope, VIEW).await?;
        let audience = if holds_view {
            bilibi_authz::authorize_key(client, &scope, VIEW).await?;
            let asked = if input.audience.trim().is_empty() {
                "internal"
            } else {
                input.audience.trim()
            };
            store::validate_audience(asked)?;
            asked.to_owned()
        } else {
            if scope.principal().is_none() {
                bilibi_authz::authorize_key(client, &scope, VIEW).await?;
                return Err(Error::Forbidden);
            }
            bilibi_authz::authorize_key(client, &scope, CUSTOMER_ASK).await?;
            if !input.audience.trim().is_empty() && input.audience.trim() != "external" {
                return Err(Error::Forbidden);
            }
            "external".to_owned()
        };

        let raw_question = input.question.trim();
        if raw_question.is_empty()
            || raw_question.chars().count() > MAX_QUESTION_CHARS
            || raw_question.contains('\0')
        {
            return Err(Error::refused("Question must contain 1 to 500 characters."));
        }
        let sample_question = scrub_pii(raw_question);
        if sample_question.is_empty() {
            return Err(Error::refused("Question must not be empty."));
        }
        let topic_seed = input
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_question);
        let topic = normalize_topic(topic_seed);
        let topic_hash = hash_topic(&topic);

        let language = match input
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(code) => {
                if !valid_code(code) {
                    return Err(Error::refused(
                        "Language must be a code such as en, ms or zh-CN.",
                    ));
                }
                code.to_owned()
            }
            None => store::base_language(client, scope.tenant()).await?,
        };

        let source = match &input.source {
            Some(src) if holds_view => Some(
                self.records
                    .check(client, &scope, &src.kind, &src.id)
                    .await?
                    .map_err(|e| Error::refused(e.message()))?,
            ),
            Some(_) => {
                return Err(Error::refused(
                    "Customer bots cannot attach staff source records.",
                ))
            }
            None => None,
        };

        Ok((
            scope,
            PreparedGap {
                audience,
                language,
                topic,
                topic_hash,
                sample_question,
                source,
            },
        ))
    }

    pub async fn preview_record_gap(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &GapInput,
    ) -> Result<Value> {
        let (scope, prepared) = self.check_gap_input(client, scope, input).await?;
        let existing = client
            .query_opt(
                "SELECT id, ask_count, article_id FROM core_knowledge_gaps \
                 WHERE tenant_id=$1 AND audience=$2 AND language=$3 AND topic_hash=$4 AND status='open'",
                &[
                    &scope.tenant(),
                    &prepared.audience,
                    &prepared.language,
                    &prepared.topic_hash,
                ],
            )
            .await?;
        let mut existing: Option<(i64, i32, Option<i64>)> =
            existing.map(|r| (r.get(0), r.get(1), r.get(2)));
        if let Some((_, _, Some(article))) = existing {
            if !answer_open(client, &scope, article).await? {
                existing = None;
            }
        }
        Ok(json!({
            "existing_gap_id": existing.map(|(id, _, _)| id),
            "ask_count": existing.map_or(1, |(_, n, _)| n + 1),
            "audience": prepared.audience,
            "language": prepared.language,
            "topic": prepared.topic,
            "sample_question": prepared.sample_question,
            "source": prepared.source,
        }))
    }

    /// Record an unanswered question inside an audited transaction, scrubbing
    /// PII and deduplicating open misses on `(tenant, audience, language, topic_hash)`.
    pub async fn record_gap_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &GapInput,
    ) -> Result<Gap> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let (scope, prepared) = self.check_gap_input(tx.sql(), scope, input).await?;
        let tenant = scope.tenant();
        let lock_key = format!(
            "core_knowledge_gap:{tenant}:{}:{}:{}",
            prepared.audience, prepared.language, prepared.topic_hash
        );
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&lock_key],
            )
            .await?;

        let (topic, sample_question, source) = (
            prepared.topic.clone(),
            prepared.sample_question.clone(),
            prepared.source.clone(),
        );

        let gap = tx.mutate(move |sql| {
            Box::pin(async move {
                let existing = sql
                    .query_opt(
                        &format!(
                            "{SELECT_GAP} WHERE tenant_id=$1 AND audience=$2 AND language=$3 \
                             AND topic_hash=$4 AND status='open' FOR UPDATE"
                        ),
                        &[
                            &tenant,
                            &prepared.audience,
                            &prepared.language,
                            &prepared.topic_hash,
                        ],
                    )
                    .await?
                    .map(|r| decode_gap(&r));

                let (src_kind, src_id) = prepared
                    .source
                    .as_ref()
                    .map_or((None, None), |s| (Some(s.kind.as_str()), Some(s.id.as_str())));

                let (saved, old) = match existing {
                    Some(before) => {
                        let row = sql
                            .query_one(
                                "UPDATE core_knowledge_gaps \
                                 SET ask_count = ask_count + 1, \
                                     last_asked_at = now(), \
                                     expires_at = now() + interval '90 days', \
                                     source_kind = COALESCE(source_kind, $3), \
                                     source_id = COALESCE(source_id, $4), \
                                     version = version + 1 \
                                 WHERE tenant_id=$1 AND id=$2 \
                                 RETURNING id, audience, language, topic, sample_question, ask_count, \
                                     source_kind, source_id, status, article_id, \
                                     to_json(first_asked_at)#>>'{}' AS first_asked_at, \
                                     to_json(last_asked_at)#>>'{}' AS last_asked_at, \
                                     COALESCE(to_json(resolved_at)#>>'{}', '') AS resolved_at, \
                                     to_json(expires_at)#>>'{}' AS expires_at, \
                                     version",
                                &[&tenant, &before.id, &src_kind, &src_id],
                            )
                            .await?;
                        (
                            decode_gap(&row),
                            json!({
                                "topic": before.topic,
                                "sample_question": before.sample_question,
                                "ask_count": before.ask_count,
                                "status": before.status,
                                "version": before.version,
                            }),
                        )
                    }
                    None => {
                        let row = sql
                            .query_one(
                                "INSERT INTO core_knowledge_gaps(\
                                    tenant_id, audience, language, topic, topic_hash, sample_question, source_kind, source_id\
                                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                                 RETURNING id, audience, language, topic, sample_question, ask_count, \
                                    source_kind, source_id, status, article_id, \
                                    to_json(first_asked_at)#>>'{}' AS first_asked_at, \
                                    to_json(last_asked_at)#>>'{}' AS last_asked_at, \
                                    COALESCE(to_json(resolved_at)#>>'{}', '') AS resolved_at, \
                                    to_json(expires_at)#>>'{}' AS expires_at, \
                                    version",
                                &[
                                    &tenant,
                                    &prepared.audience,
                                    &prepared.language,
                                    &prepared.topic,
                                    &prepared.topic_hash,
                                    &prepared.sample_question,
                                    &src_kind,
                                    &src_id,
                                ],
                            )
                            .await?;
                        (decode_gap(&row), json!({}))
                    }
                };
                let new_val = json!({
                    "audience": saved.audience,
                    "language": saved.language,
                    "topic": saved.topic,
                    "sample_question": saved.sample_question,
                    "ask_count": saved.ask_count,
                    "status": saved.status,
                    "source": saved.source,
                    "version": saved.version,
                });
                Ok((
                    saved.clone(),
                    vec![Change {
                        kind: GAP_RECORD.into(),
                        id: saved.id,
                        old,
                        new: new_val,
                    }],
                ))
            })
        })
        .await?;
        match gap.article_id {
            // Somebody is answering it where this asker may not read, so they
            // get back only what they asked.
            Some(article) if !answer_open(tx.sql(), &scope, article).await? => Ok(Gap {
                topic,
                sample_question,
                source,
                ask_count: 1,
                article_id: None,
                first_asked_at: gap.last_asked_at.clone(),
                version: 1,
                ..gap
            }),
            _ => Ok(gap),
        }
    }

    pub async fn gaps(&self, db: &Db, scope: &Scope, query: &GapQuery) -> Result<GapPage> {
        let client = db.get().await?;
        self.gaps_on(&**client, scope, query).await
    }

    pub(crate) async fn gaps_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        query: &GapQuery,
    ) -> Result<GapPage> {
        let scope = self.fresh(client, scope, VIEW).await?;
        if !(1..=1_000_000).contains(&query.page)
            || !(1..=100).contains(&query.page_size)
            || query.text.chars().count() > 200
        {
            return Err(Error::Invalid);
        }
        if let Some(status) = query.status.as_deref().filter(|s| !s.is_empty()) {
            if !matches!(status, "open" | "resolved" | "dismissed") {
                return Err(Error::Invalid);
            }
        }
        if let Some(audience) = query.audience.as_deref().filter(|s| !s.is_empty()) {
            store::validate_audience(audience)?;
        }
        if let Some(lang) = query.language.as_deref().filter(|s| !s.is_empty()) {
            if !valid_code(lang) {
                return Err(Error::Invalid);
            }
        }
        let status = query.status.as_deref().filter(|s| !s.is_empty());
        let audience = query.audience.as_deref().filter(|s| !s.is_empty());
        let language = query.language.as_deref().filter(|s| !s.is_empty());
        let text = query.text.trim();

        let closed = readers::closed(client, &scope).await?;
        let predicate = format!(
            "tenant_id=$1 \
            AND ($2::text IS NULL OR status=$2) \
            AND ($3::text IS NULL OR audience=$3) \
            AND ($4::text IS NULL OR language=$4) \
            AND ($5='' OR strpos(lower(topic), lower($5)) > 0 OR strpos(lower(sample_question), lower($5)) > 0) \
            AND {}",
            open_gap(6)
        );

        let total: i64 = client
            .query_one(
                &format!("SELECT count(*) FROM core_knowledge_gaps WHERE {predicate}"),
                &[
                    &scope.tenant(),
                    &status,
                    &audience,
                    &language,
                    &text,
                    &closed,
                ],
            )
            .await?
            .get(0);
        let offset = (query.page - 1) * query.page_size;
        let rows = client
            .query(
                &format!(
                    "{SELECT_GAP} WHERE {predicate} \
                     ORDER BY ask_count DESC, last_asked_at DESC, id DESC LIMIT $7 OFFSET $8"
                ),
                &[
                    &scope.tenant(),
                    &status,
                    &audience,
                    &language,
                    &text,
                    &closed,
                    &query.page_size,
                    &offset,
                ],
            )
            .await?
            .iter()
            .map(decode_gap)
            .collect();
        Ok(GapPage {
            rows,
            total,
            page: query.page,
            page_size: query.page_size,
        })
    }

    pub async fn preview_dismiss_gap(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<Gap> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let closed = readers::closed(client, &scope).await?;
        let row = client
            .query_opt(
                &format!(
                    "{SELECT_GAP} WHERE tenant_id=$1 AND id=$2 AND {}",
                    open_gap(3)
                ),
                &[&scope.tenant(), &id, &closed],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let gap = decode_gap(&row);
        if gap.version != version {
            return Err(Error::Conflict);
        }
        Ok(gap)
    }

    pub async fn dismiss_gap(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<Gap> {
        let before = self
            .preview_dismiss_gap(tx.sql(), scope, id, version)
            .await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_opt(
                        "UPDATE core_knowledge_gaps \
                         SET status='dismissed', resolved_at=now(), version=version+1 \
                         WHERE tenant_id=$1 AND id=$2 AND version=$3 \
                         RETURNING id, audience, language, topic, sample_question, ask_count, \
                            source_kind, source_id, status, article_id, \
                            to_json(first_asked_at)#>>'{}' AS first_asked_at, \
                            to_json(last_asked_at)#>>'{}' AS last_asked_at, \
                            COALESCE(to_json(resolved_at)#>>'{}', '') AS resolved_at, \
                            to_json(expires_at)#>>'{}' AS expires_at, \
                            version",
                        &[&tenant, &id, &version],
                    )
                    .await?
                    .ok_or(Error::Conflict)?;
                let after = decode_gap(&row);
                Ok((
                    after.clone(),
                    vec![Change {
                        kind: GAP_RECORD.into(),
                        id,
                        old: json!({"status": before.status, "sample_question": before.sample_question, "version": before.version}),
                        new: json!({"status": after.status, "sample_question": after.sample_question, "version": after.version}),
                    }],
                ))
            })
        })
        .await
    }
}

pub(crate) async fn check_closes_gap(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    gap_id: i64,
) -> Result<Gap> {
    let closed = readers::closed(client, scope).await?;
    let row = client
        .query_opt(
            &format!(
                "{SELECT_GAP} WHERE tenant_id=$1 AND id=$2 AND {}",
                open_gap(3)
            ),
            &[&scope.tenant(), &gap_id, &closed],
        )
        .await?
        .ok_or_else(|| Error::refused("Unanswered question could not be found."))?;
    let gap = decode_gap(&row);
    if gap.status != "open" {
        return Err(Error::refused(
            "That unanswered question is already closed.",
        ));
    }
    Ok(gap)
}

/// Bind an article draft to an open gap (`closes_gap_id`); publishing the
/// article later resolves every open gap bound to `article_id`.
pub(crate) async fn bind_gap_to_article(
    sql: &Transaction<'_>,
    tenant: i64,
    gap_id: i64,
    article_id: i64,
) -> Result<Option<Change>> {
    let row = sql
        .query_opt(
            "SELECT article_id, sample_question, version FROM core_knowledge_gaps \
             WHERE tenant_id=$1 AND id=$2 AND status='open' FOR UPDATE",
            &[&tenant, &gap_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let old_article: Option<i64> = row.get(0);
    let sample_question: String = row.get(1);
    let version: i64 = row.get(2);
    if old_article == Some(article_id) {
        return Ok(None);
    }
    sql.execute(
        "UPDATE core_knowledge_gaps SET article_id=$3, version=version+1 WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &gap_id, &article_id],
    )
    .await?;
    Ok(Some(Change {
        kind: GAP_RECORD.into(),
        id: gap_id,
        old: json!({"article_id": old_article, "sample_question": sample_question, "version": version}),
        new: json!({"article_id": article_id, "sample_question": sample_question, "version": version + 1}),
    }))
}

/// Resolve any open gaps linked to `article_id` when that article publishes.
pub(crate) async fn resolve_gaps_for_article(
    sql: &Transaction<'_>,
    tenant: i64,
    article_id: i64,
) -> Result<Vec<Change>> {
    let rows = sql
        .query(
            "UPDATE core_knowledge_gaps \
             SET status='resolved', resolved_at=now(), version=version+1 \
             WHERE tenant_id=$1 AND article_id=$2 AND status='open' \
             RETURNING id, sample_question, version",
            &[&tenant, &article_id],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: i64 = r.get(0);
            let sample: String = r.get(1);
            let ver: i64 = r.get(2);
            Change {
                kind: GAP_RECORD.into(),
                id,
                old: json!({"status": "open", "sample_question": sample, "version": ver - 1}),
                new: json!({"status": "resolved", "article_id": article_id, "sample_question": sample, "version": ver}),
            }
        })
        .collect())
}

/// Purge expired 90-day `core_knowledge_gaps` rows in `tenant` that are not
/// protected by a legal hold.
pub(crate) async fn sweep_expired_gaps(
    db: &mut Db,
    execution: &bilibi_queue::Execution,
    tenant: i64,
) -> Result<usize> {
    let (holds, mut guard) = RecordHolds::acquire_db(db, tenant).await?;
    let result = async {
        let client = guard.client().await?;
        let candidate_ids: Vec<i64> = client
            .query(
                "SELECT id FROM core_knowledge_gaps WHERE tenant_id=$1 AND expires_at <= now() ORDER BY id LIMIT 200",
                &[&tenant],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if candidate_ids.is_empty() {
            return Ok(0);
        }
        let held = holds
            .records(&*client, GAP_RECORD, &candidate_ids)
            .await?;
        let deletable: Vec<i64> = candidate_ids
            .into_iter()
            .filter(|id| !held.contains_key(id))
            .collect();
        if deletable.is_empty() {
            return Ok(0);
        }
        let mut tx = execution
            .begin(client, "core.knowledge.gaps.retention_sweep")
            .await?;
        let ids = deletable.clone();
        let removed = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "DELETE FROM core_knowledge_gaps \
                             WHERE tenant_id=$1 AND id = ANY($2) AND expires_at <= now() \
                             RETURNING id, topic, sample_question, status, version",
                            &[&tenant, &ids],
                        )
                        .await?;
                    let count = rows.len();
                    let changes = rows
                        .into_iter()
                        .map(|r| Change {
                            kind: GAP_RECORD.into(),
                            id: r.get(0),
                            old: json!({
                                "topic": r.get::<_, String>(1),
                                "sample_question": r.get::<_, String>(2),
                                "status": r.get::<_, String>(3),
                                "version": r.get::<_, i64>(4),
                            }),
                            new: json!({}),
                        })
                        .collect();
                    Ok((count, changes))
                })
            })
            .await?;
        tx.commit().await?;
        Ok(removed)
    }
    .await;
    let _ = guard.release().await;
    result
}
