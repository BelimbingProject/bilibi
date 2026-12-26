//! Deterministic Markdown heading slugger, section outline & section patcher,
//! ~1,500-character passage chunker keeping fenced code blocks intact, and
//! synchronous publish-time passage indexing into `core_knowledge_passages`.
use bilibi_database::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tokio_postgres::{GenericClient, Transaction};

/// Target character length before packing splits a section at paragraph breaks.
pub(crate) const TARGET_CHARS: usize = 1_500;
/// Hard ceiling for any single passage; fenced blocks up to this size stay whole.
pub(crate) const MAX_CHARS: usize = 2_000;
const MAX_HEADING: usize = 1_000;
const MAX_SLUG: usize = 180;
pub(crate) const SUMMARY_SLUG: &str = "summary";
pub(crate) const INTRO_SLUG: &str = "introduction";

/// One heading in a revision's Markdown outline, with its deterministic slug
/// and character span covering the entire section (including nested subheadings
/// up to the next heading of the same or outer level).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionOutline {
    pub level: u8,
    pub title: String,
    pub heading_path: String,
    pub slug: String,
    /// Character offset of the heading line's start in `body_markdown`.
    pub start: i32,
    /// Character offset of the section's end in `body_markdown`.
    pub end: i32,
    pub chars: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexedPassage {
    pub position: i16,
    pub heading: String,
    pub slug: String,
    pub start: i32,
    pub end: i32,
    pub body: String,
}

#[derive(Clone)]
struct Block {
    start: usize,
    end: usize,
}

struct ParsedSection {
    level: u8,
    title: String,
    heading_path: String,
    slug: String,
    byte_start: usize,
    blocks: Vec<Block>,
}

/// Deterministic heading slug (`"Reset 2FA"` -> `"reset-2fa"`).
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                if out.len() + lower.len_utf8() <= MAX_SLUG {
                    out.push(lower);
                }
            }
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "section".into()
    } else {
        out
    }
}

fn unique_slug(base: &str, seen: &mut HashSet<String>) -> String {
    let mut n = 2usize;
    let mut candidate = base.to_owned();
    while !seen.insert(candidate.clone()) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    candidate
}

/// Extract the full heading outline of `markdown`, with each section's subtree
/// character span (from its heading line to the next heading of `<= level`).
pub fn outline(markdown: &str) -> Vec<SectionOutline> {
    let raw = parse_raw_headings(markdown);
    let total_bytes = markdown.trim_end_matches(['\n', '\r']).len();
    let mut result = Vec::with_capacity(raw.len());
    for (idx, item) in raw.iter().enumerate() {
        let next_byte = raw[idx + 1..]
            .iter()
            .find(|later| later.level <= item.level)
            .map_or(total_bytes, |later| {
                markdown[..later.byte_start]
                    .trim_end_matches(['\n', '\r'])
                    .len()
                    .max(item.byte_start)
            });
        let start = char_offset(markdown, item.byte_start);
        let end = char_offset(markdown, next_byte).max(start);
        result.push(SectionOutline {
            level: item.level,
            title: item.title.clone(),
            heading_path: item.heading_path.clone(),
            slug: item.slug.clone(),
            start,
            end,
            chars: end - start,
        });
    }
    result
}

/// Extract exact Markdown slices for the requested `slugs` (preserving the
/// caller's requested order and omitting unknown slugs).
pub fn extract_sections(markdown: &str, slugs: &[String]) -> Vec<(SectionOutline, String)> {
    let items = outline(markdown);
    let mut out = Vec::new();
    for wanted in slugs {
        let key = wanted.trim().trim_start_matches('#');
        if let Some(found) = items.iter().find(|s| s.slug == key) {
            if let Some(text) = slice_chars(markdown, found.start, found.end) {
                out.push((found.clone(), text));
            }
        }
    }
    out
}

/// Replace (or remove when `replacement` is blank) the Markdown section with
/// heading `slug` (covering its heading and body up to the next heading of the
/// same or outer level). Refuses unknown slugs with the available list.
pub fn replace_section(markdown: &str, slug: &str, replacement: &str) -> Result<String> {
    let target = slug.trim().trim_start_matches('#');
    if target.is_empty() {
        return Err(Error::refused("Name the section slug to replace."));
    }
    let raw = parse_raw_headings(markdown);
    let Some(idx) = raw.iter().position(|h| h.slug == target) else {
        let available: Vec<&str> = raw.iter().map(|h| h.slug.as_str()).collect();
        let hint = if available.is_empty() {
            "This article has no Markdown headings yet.".to_owned()
        } else {
            format!("Available sections: {}.", available.join(", "))
        };
        return Err(Error::refused(format!(
            "Section '{target}' was not found. {hint}"
        )));
    };
    let start_byte = raw[idx].byte_start;
    let end_byte = raw[idx + 1..]
        .iter()
        .find(|later| later.level <= raw[idx].level)
        .map_or(markdown.len(), |later| later.byte_start);

    let before = markdown[..start_byte].trim_end_matches(['\n', '\r']);
    let after = markdown[end_byte..].trim_start_matches(['\n', '\r']);
    let middle = replacement.trim_matches(['\n', '\r']);

    let mut parts: Vec<&str> = Vec::new();
    if !before.is_empty() {
        parts.push(before);
    }
    if !middle.is_empty() {
        parts.push(middle);
    }
    if !after.is_empty() {
        parts.push(after);
    }
    let mut joined = parts.join("\n\n");
    if markdown.ends_with('\n') && !joined.is_empty() {
        joined.push('\n');
    }
    Ok(joined)
}

/// Split a revision into deterministic passages for synchronous indexing.
pub(crate) fn build_passages(title: &str, summary: &str, markdown: &str) -> Vec<IndexedPassage> {
    let mut out = Vec::new();
    let head = head_text(title, summary);
    if !head.is_empty() {
        out.push(IndexedPassage {
            position: 0,
            heading: String::new(),
            slug: SUMMARY_SLUG.into(),
            start: 0,
            end: 0,
            body: head,
        });
    }
    for section in parse_sections(markdown) {
        for (start, end) in pack_blocks(markdown, &section.blocks) {
            let body = &markdown[start..end];
            if body.trim().is_empty() {
                continue;
            }
            out.push(IndexedPassage {
                position: i16::try_from(out.len()).unwrap_or(i16::MAX),
                heading: section.heading_path.clone(),
                slug: section.slug.clone(),
                start: char_offset(markdown, start),
                end: char_offset(markdown, end),
                body: body.to_owned(),
            });
        }
    }
    out
}

/// Resolve the text of a cited passage by either `slug` or `(start, end)` span.
pub(crate) fn resolve_cited_text(
    title: &str,
    summary: &str,
    markdown: &str,
    slug: Option<&str>,
    start: i32,
    end: i32,
) -> Option<String> {
    if let Some(slug) = slug.map(str::trim).filter(|s| !s.is_empty()) {
        let span_alias = slug == format!("{start}-{end}");
        if slug == SUMMARY_SLUG && start == 0 && end == 0 {
            let head = head_text(title, summary);
            return (!head.is_empty()).then_some(head);
        }
        if span_alias || (start == 0 && end == 0) {
            if !span_alias && slug == INTRO_SLUG {
                let first_heading = parse_raw_headings(markdown)
                    .first()
                    .map_or(markdown.len(), |h| h.byte_start);
                let intro = markdown[..first_heading].trim();
                return (!intro.is_empty()).then(|| cut_chars(intro, MAX_CHARS).to_owned());
            }
            if let Some((_, text)) = extract_sections(markdown, &[slug.to_owned()]).pop() {
                return Some(text);
            }
            if span_alias && start < end {
                return slice_chars(markdown, start, end);
            }
        }
    }
    if start == 0 && end == 0 {
        let head = head_text(title, summary);
        return (!head.is_empty()).then_some(head);
    }
    slice_chars(markdown, start, end)
}

pub(crate) fn head_text(title: &str, summary: &str) -> String {
    let joined = [title.trim(), summary.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    cut_chars(&joined, MAX_CHARS).to_owned()
}

/// Map a BCP-47 language tag (`en`, `ms`, `de`, `zh-CN`) to a PostgreSQL
/// `pg_ts_config` stemmer name, falling back to `simple` when unavailable.
pub(crate) fn config_of(language: &str) -> &'static str {
    let primary = language
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match primary.as_str() {
        "ar" => "arabic",
        "hy" => "armenian",
        "eu" => "basque",
        "ca" => "catalan",
        "da" => "danish",
        "nl" => "dutch",
        "en" => "english",
        "et" => "estonian",
        "fi" => "finnish",
        "fr" => "french",
        "de" => "german",
        "el" => "greek",
        "hi" => "hindi",
        "hu" => "hungarian",
        "id" => "indonesian",
        "ga" => "irish",
        "it" => "italian",
        "lt" => "lithuanian",
        "ne" => "nepali",
        "no" | "nb" | "nn" => "norwegian",
        "pt" => "portuguese",
        "ro" => "romanian",
        "ru" => "russian",
        "sr" => "serbian",
        "es" => "spanish",
        "sv" => "swedish",
        "ta" => "tamil",
        "tr" => "turkish",
        "yi" => "yiddish",
        _ => "simple",
    }
}

pub(crate) async fn resolved_tsconfig(
    client: &(impl GenericClient + Sync),
    language: &str,
) -> Result<String> {
    let candidate = config_of(language);
    Ok(client
        .query_opt(
            "SELECT cfgname::text FROM pg_ts_config WHERE cfgname::text=$1 AND pg_ts_config_is_visible(oid)",
            &[&candidate],
        )
        .await?
        .map_or_else(|| "simple".into(), |row| row.get(0)))
}

pub(crate) struct PassageSource<'a> {
    pub article_id: i64,
    pub revision_id: i64,
    pub language: &'a str,
    pub title: &'a str,
    pub summary: &'a str,
    pub questions: &'a [String],
    pub body_markdown: &'a str,
}

/// Synchronously replace `core_knowledge_passages` for a newly published
/// revision inside the caller's database transaction.
pub(crate) async fn index_revision_passages(
    sql: &Transaction<'_>,
    tenant_id: i64,
    source: &PassageSource<'_>,
) -> Result<usize> {
    sql.execute(
        "DELETE FROM core_knowledge_passages WHERE tenant_id=$1 AND article_id=$2",
        &[&tenant_id, &source.article_id],
    )
    .await?;
    let tsconfig = resolved_tsconfig(sql, source.language).await?;
    let passages = build_passages(source.title, source.summary, source.body_markdown);
    let questions_joined = source.questions.join(" ");
    for p in &passages {
        let extra_a = if p.position == 0 {
            questions_joined.as_str()
        } else {
            ""
        };
        sql.execute(
            "INSERT INTO core_knowledge_passages(\
                tenant_id, article_id, revision_id, position, heading, slug, start_offset, end_offset, body, tsconfig, search_vector\
             ) VALUES (\
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10,\
                setweight(to_tsvector($10::text::regconfig, bilibi_searchable($5)), 'A') ||\
                setweight(to_tsvector($10::text::regconfig, bilibi_searchable($11)), 'A') ||\
                setweight(to_tsvector($10::text::regconfig, bilibi_searchable($9)), 'B')\
             )",
            &[
                &tenant_id,
                &source.article_id,
                &source.revision_id,
                &p.position,
                &p.heading,
                &p.slug,
                &p.start,
                &p.end,
                &p.body,
                &tsconfig,
                &extra_a,
            ],
        )
        .await?;
    }
    Ok(passages.len())
}

/// Remove all indexed passages for a revision leaving `published`.
pub(crate) async fn clear_revision_passages(
    sql: &Transaction<'_>,
    tenant_id: i64,
    revision_id: i64,
) -> Result<()> {
    sql.execute(
        "DELETE FROM core_knowledge_passages WHERE tenant_id=$1 AND revision_id=$2",
        &[&tenant_id, &revision_id],
    )
    .await?;
    Ok(())
}

fn char_offset(text: &str, byte_at: usize) -> i32 {
    i32::try_from(text[..byte_at].chars().count()).unwrap_or(i32::MAX)
}

fn slice_chars(text: &str, start: i32, end: i32) -> Option<String> {
    let (start, end) = (usize::try_from(start).ok()?, usize::try_from(end).ok()?);
    if start >= end {
        return None;
    }
    let slice: String = text.chars().skip(start).take(end - start).collect();
    (slice.chars().count() == end - start).then_some(slice)
}

fn cut_chars(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

fn fence_marker(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let ch = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    (count >= 3).then_some((ch, count))
}

fn heading_line(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    let rest = &trimmed[level..];
    if !(1..=6).contains(&level) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim_end();
    Some((level as u8, title.to_owned()))
}

fn parse_raw_headings(markdown: &str) -> Vec<ParsedSection> {
    parse_sections(markdown)
        .into_iter()
        .filter(|s| s.level > 0)
        .collect()
}

fn parse_sections(markdown: &str) -> Vec<ParsedSection> {
    let mut seen_slugs = HashSet::from([SUMMARY_SLUG.to_owned(), INTRO_SLUG.to_owned()]);
    let mut sections = vec![ParsedSection {
        level: 0,
        title: String::new(),
        heading_path: String::new(),
        slug: INTRO_SLUG.into(),
        byte_start: 0,
        blocks: Vec::new(),
    }];
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;
    let mut open_block: Option<usize> = None;
    let mut at = 0;

    for line in markdown.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let text = line.trim_end_matches(['\n', '\r']);
        let end = start + text.len();

        if let Some((marker, len)) = open_fence {
            if fence_marker(text).is_some_and(|(m, l)| m == marker && l >= len)
                && text.trim().chars().all(|c| c == marker)
            {
                open_fence = None;
                if let Some(from) = open_block.take() {
                    push_block(&mut sections, from, end);
                }
            }
            continue;
        }
        if text.trim().is_empty() {
            if let Some(from) = open_block.take() {
                push_block(&mut sections, from, trim_end_offset(markdown, from, start));
            }
            continue;
        }
        if let Some((level, title)) = heading_line(text) {
            if let Some(from) = open_block.take() {
                push_block(&mut sections, from, trim_end_offset(markdown, from, start));
            }
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            let slug = unique_slug(&slugify(&title), &mut seen_slugs);
            stack.push((level, title.clone()));
            let joined = stack
                .iter()
                .map(|(_, t)| t.as_str())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" › ");
            sections.push(ParsedSection {
                level,
                title,
                heading_path: cut_chars(&joined, MAX_HEADING).to_owned(),
                slug,
                byte_start: start,
                blocks: vec![Block { start, end }],
            });
            continue;
        }
        if let Some(found) = fence_marker(text) {
            if let Some(from) = open_block.take() {
                push_block(&mut sections, from, trim_end_offset(markdown, from, start));
            }
            open_fence = Some(found);
            open_block = Some(start);
            continue;
        }
        open_block.get_or_insert(start);
    }
    if let Some(from) = open_block.take() {
        let end = markdown.trim_end_matches(['\n', '\r']).len().max(from);
        push_block(&mut sections, from, end);
    }
    sections.retain(|s| !s.blocks.is_empty());
    sections
}

fn trim_end_offset(markdown: &str, from: usize, next: usize) -> usize {
    from + markdown[from..next].trim_end_matches(['\n', '\r']).len()
}

fn push_block(sections: &mut [ParsedSection], start: usize, end: usize) {
    if let Some(last) = sections.last_mut() {
        last.blocks.push(Block { start, end });
    }
}

fn pack_blocks(markdown: &str, blocks: &[Block]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for block in blocks {
        if markdown[block.start..block.end].chars().count() > MAX_CHARS {
            if let Some(span) = current.take() {
                spans.push(span);
            }
            spans.extend(split_oversized(markdown, block.start, block.end));
            continue;
        }
        current = match current {
            Some((start, end)) if markdown[start..block.end].chars().count() > TARGET_CHARS => {
                spans.push((start, end));
                Some((block.start, block.end))
            }
            Some((start, _)) => Some((start, block.end)),
            None => Some((block.start, block.end)),
        };
    }
    spans.extend(current);
    spans
}

fn split_oversized(markdown: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut from = start;
    let mut last = start;
    let mut at = start;
    for line in markdown[start..end].split_inclusive('\n') {
        let line_end = at + line.trim_end_matches(['\n', '\r']).len();
        if markdown[from..line_end].chars().count() > MAX_CHARS && last > from {
            spans.push((from, last));
            from = at;
        }
        while markdown[from..line_end].chars().count() > MAX_CHARS {
            let cut_at = from + cut_chars(&markdown[from..line_end], MAX_CHARS).len();
            spans.push((from, cut_at));
            from = cut_at;
        }
        last = line_end;
        at += line.len();
    }
    if last > from {
        spans.push((from, last));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::{outline, replace_section, resolve_cited_text};

    #[test]
    fn issued_heading_slugs_stay_unique() {
        let markdown = "## Reset\n\nFirst.\n\n## Reset 2\n\nSecond.\n\n## Reset\n\nThird.\n";
        let slugs: Vec<_> = outline(markdown).into_iter().map(|s| s.slug).collect();
        assert_eq!(slugs, ["reset", "reset-2", "reset-3"]);
        let patched = replace_section(markdown, "reset-3", "## Reset\n\nReplaced.").unwrap();
        assert!(patched.contains("First."));
        assert!(patched.contains("Second."));
        assert!(patched.contains("Replaced."));
        assert!(!patched.contains("Third."));
    }

    #[test]
    fn digit_heading_is_quoted_ahead_of_the_same_span() {
        let body = "## 2024-2025\n\nFiscal year.\n";
        let text =
            resolve_cited_text("Notes", "", body, Some("2024-2025"), 2024, 2025).expect("heading");
        assert!(text.contains("Fiscal year"));
    }

    #[test]
    fn unmatched_digit_span_still_quotes_characters() {
        let text =
            resolve_cited_text("Notes", "", "abcdefghijMORE", Some("0-10"), 0, 10).expect("span");
        assert_eq!(text, "abcdefghij");
    }
}
