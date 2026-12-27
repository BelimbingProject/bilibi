//! Citation keys, live verification (`check_citations`), and staff trace.
use crate::{
    ask::audience_allows, passages, store, Knowledge, Revision, AUDIENCES, MAX_CITED, VIEW,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio_postgres::GenericClient;

/// Citation pointing to an exact section or character span of a published revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    pub article_id: i64,
    pub revision_id: i64,
    pub revision_number: i32,
    pub position: i16,
    pub slug: String,
    pub start: i32,
    pub end: i32,
}

impl Citation {
    /// Encode a citation for inclusion in an AI answer.
    pub fn key(&self) -> String {
        let fragment = if self.slug == passages::INTRO_SLUG && self.start < self.end {
            // A bare numeric span can also be a real heading slug.
            format!("introduction:{}-{}", self.start, self.end)
        } else if !self.slug.is_empty() {
            self.slug.clone()
        } else {
            format!("{}-{}", self.start, self.end)
        };
        format!(
            "knowledge:{}@{}#{}",
            self.article_id, self.revision_id, fragment
        )
    }

    /// Exact staff citation trace URL.
    pub fn url(&self) -> String {
        bilibi_ui::params::address(&self.path(), &self.query())
    }

    pub(crate) fn query(&self) -> HashMap<String, String> {
        if self.slug.is_empty() {
            HashMap::new()
        } else {
            HashMap::from([("slug".to_owned(), self.slug.clone())])
        }
    }

    /// Exact staff citation trace path.
    pub fn path(&self) -> String {
        format!(
            "/knowledge/citations/{}/{}/{}/{}",
            self.article_id, self.revision_id, self.start, self.end
        )
    }

    /// Parse current citation keys and accept legacy numeric fragments for resolution.
    pub fn from_key(key: &str) -> Option<Self> {
        let rest = key.trim().strip_prefix("knowledge:")?;
        let (article_str, rest) = rest.split_once('@')?;
        let (revision_str, fragment) = rest.split_once('#')?;
        let parse_pos = |s: &str| -> Option<i64> {
            (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| s.parse::<i64>().ok())
                .flatten()
                .filter(|n| *n > 0)
        };
        let article_id = parse_pos(article_str)?;
        let revision_id = parse_pos(revision_str)?;
        if fragment.is_empty() || fragment.chars().count() > 200 {
            return None;
        }
        if let Some(span) = fragment.strip_prefix("introduction:") {
            let (start, end) = digit_span(span)?;
            return (start < end).then(|| Self {
                article_id,
                revision_id,
                revision_number: 0,
                position: 0,
                slug: passages::INTRO_SLUG.into(),
                start,
                end,
            });
        }
        let valid_slug = fragment
            .chars()
            .all(|ch| (ch.is_alphanumeric() && !ch.is_uppercase()) || ch == '-' || ch == '_');
        if !valid_slug {
            return None;
        }
        let (start, end) = digit_span(fragment).unwrap_or((0, 0));
        Some(Self {
            article_id,
            revision_id,
            revision_number: 0,
            position: 0,
            slug: fragment.to_owned(),
            start,
            end,
        })
    }

    pub fn well_formed(&self) -> bool {
        self.article_id > 0
            && self.revision_id > 0
            && self.start >= 0
            && (!self.slug.is_empty()
                || self.start < self.end
                || (self.start == 0 && self.end == 0))
    }
}

fn digit_span(fragment: &str) -> Option<(i32, i32)> {
    let (start_text, end_text) = fragment.split_once('-')?;
    if start_text.is_empty()
        || end_text.is_empty()
        || !start_text.bytes().all(|b| b.is_ascii_digit())
        || !end_text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let start = start_text.parse::<i32>().ok()?;
    let end = end_text.parse::<i32>().ok()?;
    (start >= 0 && (start < end || (start == 0 && end == 0))).then_some((start, end))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CitedStatus {
    Current,
    Superseded { number: i32 },
    Restricted,
    Withdrawn,
}

impl CitedStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Superseded { .. } => "superseded",
            Self::Restricted => "restricted",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Cited {
    pub citation: Citation,
    pub status: CitedStatus,
    pub text: Option<String>,
    pub verified_at: String,
}

#[derive(Clone, Debug)]
pub struct Traced {
    pub citation: Citation,
    pub title: String,
    pub language: String,
    pub audience: String,
    pub text: String,
    pub verified_at: String,
    pub status: CitedStatus,
}

impl Knowledge {
    /// Current publications for staff citation reads. Match results by article ID.
    pub async fn articles_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_ids: &[i64],
        audience: &str,
    ) -> Result<Vec<Revision>> {
        if article_ids.len() > MAX_CITED || !AUDIENCES.contains(&audience) {
            return Err(Error::Invalid);
        }
        let scope = self.fresh(client, scope, VIEW).await?;
        store::published_by_ids(client, &scope, audience, article_ids).await
    }

    /// Verify up to 20 stored slug or span citations against live publications.
    pub async fn check_citations(
        &self,
        db: &Db,
        scope: &Scope,
        citations: &[Citation],
        audience: &str,
    ) -> Result<Vec<Cited>> {
        let client = db.get().await?;
        self.check_citations_on(&**client, scope, citations, audience)
            .await
    }

    pub async fn check_citations_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        citations: &[Citation],
        audience: &str,
    ) -> Result<Vec<Cited>> {
        if citations.len() > MAX_CITED
            || !AUDIENCES.contains(&audience)
            || citations.iter().any(|c| !c.well_formed())
        {
            return Err(Error::Invalid);
        }
        let scope = self.fresh(client, scope, VIEW).await?;
        let article_ids: Vec<i64> = citations
            .iter()
            .map(|c| c.article_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let served = live_by_article(client, &scope, &article_ids, audience).await?;
        let internal = if audience == "internal" {
            served.clone()
        } else {
            live_by_article(client, &scope, &article_ids, "internal").await?
        };

        let mut historical = BTreeMap::<i64, Option<Revision>>::new();
        for c in citations {
            let is_live = served
                .get(&c.article_id)
                .is_some_and(|r| r.id == c.revision_id);
            if !is_live && !historical.contains_key(&c.revision_id) {
                let loaded = match store::revision(client, &scope, c.revision_id).await {
                    Ok(rev) if !rev.published_at.trim().is_empty() => Some(rev),
                    Ok(_) | Err(Error::NotFound) => None,
                    Err(err) => return Err(err),
                };
                historical.insert(c.revision_id, loaded);
            }
        }

        Ok(citations
            .iter()
            .map(|c| {
                let live = served.get(&c.article_id);
                let rev = match live.filter(|r| r.id == c.revision_id) {
                    Some(r) => Some(r),
                    None => historical.get(&c.revision_id).and_then(Option::as_ref),
                }
                .filter(|r| r.article_id == c.article_id);
                judge_citation(c, rev, live, internal.contains_key(&c.article_id), audience)
            })
            .collect())
    }

    /// Staff citation trace for `/knowledge/citations/{article}/{revision}/{start}/{end}`.
    pub async fn trace_citation(
        &self,
        db: &Db,
        scope: &Scope,
        citation: &Citation,
    ) -> Result<Traced> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        if !citation.well_formed() {
            return Err(Error::NotFound);
        }
        let rev = store::revision(&**client, &scope, citation.revision_id).await?;
        if rev.article_id != citation.article_id || rev.published_at.trim().is_empty() {
            return Err(Error::NotFound);
        }
        let text = passages::resolve_cited_text(
            &rev.draft.title,
            &rev.draft.summary,
            &rev.draft.body_markdown,
            (!citation.slug.is_empty()).then_some(citation.slug.as_str()),
            citation.start,
            citation.end,
        )
        .ok_or(Error::NotFound)?;

        let mut live_map =
            live_by_article(&**client, &scope, &[citation.article_id], "internal").await?;
        let status = match live_map.remove(&citation.article_id) {
            Some(live) if live.id == rev.id => CitedStatus::Current,
            Some(live) => CitedStatus::Superseded {
                number: live.number,
            },
            None => CitedStatus::Withdrawn,
        };
        Ok(Traced {
            citation: Citation {
                revision_number: rev.number,
                ..citation.clone()
            },
            title: rev.draft.title,
            language: rev.language,
            audience: rev.draft.audience,
            text,
            verified_at: rev.draft.verified_at,
            status,
        })
    }
}

fn judge_citation(
    citation: &Citation,
    revision: Option<&Revision>,
    live: Option<&Revision>,
    internal_live: bool,
    audience: &str,
) -> Cited {
    let mut resolved = citation.clone();
    let text = revision.and_then(|r| {
        passages::resolve_cited_text(
            &r.draft.title,
            &r.draft.summary,
            &r.draft.body_markdown,
            (!resolved.slug.is_empty()).then_some(resolved.slug.as_str()),
            resolved.start,
            resolved.end,
        )
    });
    let (status, text, verified_at) = match (revision, text) {
        (Some(rev), Some(text)) => {
            resolved.revision_number = rev.number;
            if resolved.slug.is_empty() && resolved.start == 0 && resolved.end == 0 {
                resolved.slug = passages::SUMMARY_SLUG.into();
            } else if !resolved.slug.is_empty() {
                let span_alias = resolved.slug == format!("{}-{}", resolved.start, resolved.end);
                if (resolved.start == 0 && resolved.end == 0) || span_alias {
                    if let Some(sec) = passages::outline(&rev.draft.body_markdown)
                        .into_iter()
                        .find(|s| s.slug == resolved.slug)
                    {
                        resolved.start = sec.start;
                        resolved.end = sec.end;
                    } else if span_alias && resolved.start < resolved.end {
                        resolved.slug.clear();
                    }
                }
            }
            match live {
                Some(cur) if cur.id == rev.id => (
                    CitedStatus::Current,
                    Some(text),
                    rev.draft.verified_at.clone(),
                ),
                Some(cur) if audience_allows(audience, &rev.draft.audience) => (
                    CitedStatus::Superseded { number: cur.number },
                    Some(text),
                    rev.draft.verified_at.clone(),
                ),
                Some(_) => (CitedStatus::Restricted, None, String::new()),
                None if internal_live => (CitedStatus::Restricted, None, String::new()),
                None => (CitedStatus::Withdrawn, None, String::new()),
            }
        }
        _ => (CitedStatus::Withdrawn, None, String::new()),
    };
    Cited {
        citation: resolved,
        status,
        text,
        verified_at,
    }
}

async fn live_by_article(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    articles: &[i64],
    audience: &str,
) -> Result<BTreeMap<i64, Revision>> {
    let mut out = BTreeMap::new();
    for batch in articles.chunks(20) {
        for rev in store::published_by_ids(client, scope, audience, batch).await? {
            out.insert(rev.article_id, rev);
        }
    }
    Ok(out)
}
