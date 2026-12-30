//! The one bounded, read-only statement behind every search. Each searched
//! kind is a branch that matches and ranks inside its owner's Grid source, so
//! the tenant predicate, soft delete and company filters apply in the same
//! statement as the match; the branches are merged by rank, then grouped by
//! kind in the order of each kind's best hit. Only catalog
//! identifiers and boot-checked declaration values enter the SQL; what a person
//! typed is bound, as a `tsquery` built from its letters and digits alone.
pub use crate::related::RelatedTarget;
use crate::{
    model::Kind,
    related::{self, MAX_RELATED_TARGETS},
};
use bilibi_grid::{FieldType, Table};

/// The longest query read, in characters; the rest is ignored.
pub const MAX_TEXT: usize = 200;
/// The most words a query matches on; later words are ignored.
pub const MAX_WORDS: usize = 8;
/// The most hits one kind ranks for a results page; its count stops there.
pub const MAX_KIND_HITS: i64 = 500;
/// The most matches of a checked kind put to its owner in one search; past
/// them its count says "or more".
pub const MAX_CHECKED: i64 = 2_000;
/// The fewest digits a query needs before phone-like fields match it:
/// `2024` is a year, `77221900` a phone number.
pub const MIN_DIGITS: usize = 6;

/// Short inputs and phrase or exclusion searches keep their usual matching.
pub(crate) fn title_words(terms: &Terms) -> Vec<String> {
    let words = terms.plain.as_deref().map_or_else(Vec::new, words);
    if words.len() > MAX_WORDS || words.iter().flat_map(|word| word.chars()).take(3).count() < 3 {
        return Vec::new();
    }
    words
}

/// What a person typed, made safe to search with.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Terms {
    /// The text as searched: trimmed, at most [`MAX_TEXT`] characters.
    pub text: String,
    /// The `tsquery` for `to_tsquery('simple', …)`: each plain word as a
    /// prefix, a quoted phrase in order, a `-word` excluded, all required.
    /// Every lexeme is letters and digits only. `None` when no word asks for
    /// a match (nothing typed, or only exclusions).
    pub query: Option<String>,
    /// A `LIKE` pattern for the prefix fields when the text is a plain
    /// lookup (no phrase, no exclusion): the whole text as typed, lower-cased.
    pub prefix: Option<String>,
    /// The digits of a plain phone-like lookup, without leading zeros, for
    /// `digits` fields: `03-7722 1900` and `+60 3 7722 1900` share the
    /// trailing digits. Empty for any other text.
    pub digits: String,
    /// The text for `plainto_tsquery('simple', …)` when it is a plain lookup:
    /// PostgreSQL's parser keeps `amazon.com`, `abc-123` or `acme/west` as
    /// the stored vector does, so the whole name or code typed is found even
    /// where [`Terms::query`]'s letters-and-digits words miss it. Match
    /// `vector @@ (to_tsquery('simple', query) || plainto_tsquery('simple', plain))`.
    pub plain: Option<String>,
    pub candidates: String,
}

/// Read what a person typed into a safe `tsquery` and plain-lookup text.
///
/// Words are runs of letters and digits, lower-cased, so `%`, quotes,
/// `&|!:*` and the like never reach the `tsquery` as syntax: a hostile query
/// matches literally or not at all, and never errors.
/// Shared helper: `let terms = bilibi_search::terms(&query.search);`
pub fn terms(text: &str) -> Terms {
    read(text, false)
}

/// [`terms`] for a vector built with `bilibi_searchable`: the dots and
/// ampersands people type inside names are dropped from the words and the
/// plain text, so `B.B.` reads as `BB`. Pass both through `bilibi_unaccent`.
pub fn normalized_terms(text: &str) -> Terms {
    read(text, true)
}

fn read(text: &str, normalized: bool) -> Terms {
    let searched = |part: &str| match normalized {
        true => part.replace(['.', '&'], ""),
        false => part.to_owned(),
    };
    let text: String = text.trim().chars().take(MAX_TEXT).collect();
    let text = text.trim_end().to_owned();
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut candidates = Vec::new();
    let mut plain = true;
    let mut budget = MAX_WORDS;
    let mut rest = text.as_str();
    while budget > 0 {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let negated = rest.starts_with('-');
        if negated {
            rest = &rest[1..];
        }
        let (part, quoted) = match rest.strip_prefix('"') {
            Some(inner) => {
                let end = inner.find('"').unwrap_or(inner.len());
                rest = inner.get(end + 1..).unwrap_or_default();
                plain = false;
                (&inner[..end], true)
            }
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let part = &rest[..end];
                rest = &rest[end..];
                (part, false)
            }
        };
        let words: Vec<String> = words(&searched(part)).into_iter().take(budget).collect();
        if words.is_empty() {
            continue;
        }
        budget -= words.len();
        plain &= !negated;
        if !negated {
            candidates.extend(words.iter().map(|word| format!("'{word}':*")));
        }
        if negated {
            negative.push(format!("!{}", phrase(&words)));
        } else if quoted {
            positive.push(phrase(&words));
        } else {
            positive.extend(words.iter().map(|word| format!("'{word}':*")));
        }
    }
    let query = (!positive.is_empty()).then(|| {
        positive
            .into_iter()
            .chain(negative)
            .collect::<Vec<_>>()
            .join(" & ")
    });
    let plain = (plain && query.is_some()).then(|| searched(&text));
    let prefix = plain
        .as_ref()
        .map(|_| format!("{}%", bilibi_database::escape_like(&text.to_lowercase())));
    let digits = plain
        .as_ref()
        .filter(|_| {
            text.chars()
                .all(|c| c.is_ascii_digit() || c.is_whitespace() || "+-()./".contains(c))
        })
        .map(|_| phone_digits(&text))
        .filter(|digits| digits.len() >= MIN_DIGITS)
        .unwrap_or_default();
    Terms {
        text,
        query,
        prefix,
        digits,
        plain,
        candidates: candidates.join(" | "),
    }
}

/// A number's digits without the trunk or international zeros, as the stored
/// side of a digits match is reduced too.
fn phone_digits(text: &str) -> String {
    text.replace("(0)", "")
        .chars()
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .collect()
}

fn words(part: &str) -> Vec<String> {
    // `unaccent` turns these into `'` (or `'n` for U+0149), so they split words.
    part.split(|c: char| {
        !c.is_alphanumeric()
            || matches!(c, '\u{149}' | '\u{2b9}' | '\u{2bb}'..='\u{2bd}' | '\u{2c8}')
    })
    .filter(|word| !word.is_empty())
    .map(str::to_lowercase)
    .collect()
}

/// Words that must stand next to each other, in order; one word is exact.
fn phrase(words: &[String]) -> String {
    match words {
        [word] => format!("'{word}'"),
        _ => format!(
            "({})",
            words
                .iter()
                .map(|word| format!("'{word}'"))
                .collect::<Vec<_>>()
                .join(" <-> ")
        ),
    }
}

/// One kind as this reader searches it: its declaration, its Grid table as the
/// reader's catalog keeps it (restricted fields removed), its boost, and the
/// fields the reader sees masked, by the personal kind that masks them.
pub struct Planned<'a> {
    pub kind: &'static Kind,
    pub table: &'a Table,
    pub boost: f64,
    pub masked: Vec<(&'static str, &'static str)>,
    /// For a checked kind, the parameter holding the keys its owner let this
    /// reader read (`text[]`): the branch keeps only those rows.
    pub allowed: Option<usize>,
}
impl Planned<'_> {
    fn masked(&self, field: &str) -> bool {
        self.masked.iter().any(|(id, _)| *id == field)
    }
    /// The field type of subtitle `index`, when present in the reader's catalog.
    pub fn subtitle_type(&self, index: usize) -> Option<FieldType> {
        self.kind
            .decl
            .subtitle
            .get(index)
            .and_then(|id| self.table.field(id))
            .map(|field| field.ty)
    }
    /// The pick-list key of subtitle `index`, when the Grid field names one.
    pub fn subtitle_picklist(&self, index: usize) -> Option<&'static str> {
        self.kind
            .decl
            .subtitle
            .get(index)
            .and_then(|id| self.table.field(id))
            .and_then(|field| field.picklist)
    }
    /// The mask of subtitle `index`, when the reader sees it masked.
    pub fn subtitle_mask(&self, index: usize) -> Option<&'static str> {
        let field = self.kind.decl.subtitle.get(index)?;
        self.masked
            .iter()
            .find(|(id, _)| id == field)
            .map(|(_, kind)| *kind)
    }
}

// Quote catalog identifiers even though declaration checks keep them to
// lowercase ASCII, as Grid's statements do.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
pub(crate) fn column_on(alias: &str, table: &Table, id: &str) -> Option<String> {
    table
        .field(id)
        .map(|field| format!("{alias}.{}", ident(field.source_key())))
}
fn column(table: &Table, id: &str) -> Option<String> {
    column_on("r", table, id)
}
pub(crate) fn text_of_on(alias: &str, table: &Table, id: Option<&str>) -> String {
    id.and_then(|id| column_on(alias, table, id))
        .map_or_else(|| "NULL::text".to_owned(), |c| format!("({c})::text"))
}
fn text_of(table: &Table, id: Option<&str>) -> String {
    text_of_on("r", table, id)
}
fn time_of(table: &Table, id: Option<&str>) -> String {
    id.and_then(|id| column(table, id)).map_or_else(
        || "NULL::timestamptz".to_owned(),
        |c| format!("({c})::timestamptz"),
    )
}
// A time leaves as UTC RFC 3339 and a date as ISO YYYY-MM-DD for the reader's
// display context to format.
fn subtitle_of(planned: &Planned<'_>, index: usize) -> String {
    let value = planned.kind.decl.subtitle.get(index).copied();
    match (
        value.and_then(|id| column(planned.table, id)),
        planned.subtitle_type(index),
    ) {
        (Some(c), Some(FieldType::DateTime)) => {
            format!("to_char(({c}) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')")
        }
        (Some(c), Some(FieldType::Date)) => format!("to_char(({c}), 'YYYY-MM-DD')"),
        _ => text_of(planned.table, value),
    }
}
// Boot-checked declaration values only: lowercase letters, digits, `_`, `-`.
pub(crate) fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
pub(crate) fn folded_expr(normalized: bool, value: &str) -> String {
    match normalized {
        true => format!("bilibi_searchable({value})"),
        false => value.to_owned(),
    }
}
pub(crate) fn tsquery_expr(normalized: bool, words: &str, normalized_words: &str) -> String {
    match normalized {
        true => format!("to_tsquery('simple', bilibi_unaccent({normalized_words}::text))"),
        false => format!("to_tsquery('simple', {words}::text)"),
    }
}

/// Which of the optional matches this text asks for.
#[derive(Clone, Copy)]
pub struct Lookup<'a> {
    pub prefix: bool,
    pub digits: bool,
    pub trigrams: bool,
    pub negated: bool,
    pub multi_word: bool,
    pub title_words: &'a [String],
}

/// Per-word trigram close-spelling predicate: every 3+ char word enters the
/// GIN trigram index directly (`$8[i] <% name`) so multi-word queries like
/// `acme sdn bhd` intersect inside the index rather than scanning every row
/// matching a common suffix.
pub(crate) fn trigram_close(
    name: &str,
    typed: &str,
    normalized: bool,
    title_words: &[String],
) -> String {
    let word = |index: usize| match normalized {
        true => format!("bilibi_unaccent($8[{index}])"),
        false => format!("$8[{index}]"),
    };
    let mut indexed = Vec::new();
    let mut short = Vec::new();
    for (i, w) in title_words.iter().enumerate() {
        let expr = word(i + 1);
        if w.chars().count() >= 3 {
            indexed.push(format!("{expr} <% {name}"));
        } else {
            short.push(format!("(strpos({name}, {expr}) > 0 OR {expr} <% {name})"));
        }
    }
    if indexed.is_empty() {
        let check = match normalized {
            true => "bilibi_unaccent(word)",
            false => "word",
        };
        return format!(
            "({typed} <% {name} AND NOT EXISTS (SELECT 1 FROM unnest($8::text[]) AS term(word) WHERE strpos({name}, {check}) = 0 AND NOT ({check} <% {name})))"
        );
    }
    indexed.extend(short);
    format!("({})", indexed.join(" AND "))
}

/// One kind's branch: its matches inside the owner's source, best first, at
/// most `limit`. A field the reader's catalog left out (restricted) is never
/// selected or matched: a subtitle shows nothing and a prefix field takes no
/// part, so it cannot answer whether a value exists. A masked field is never
/// matched either, and its subtitle is shown only in its partial form.
fn branch(
    planned: &Planned<'_>,
    limit: i64,
    lookup: Lookup<'_>,
    related_targets: &[RelatedTarget<'_>],
    survivors_sql: &str,
) -> String {
    let Lookup {
        prefix,
        digits,
        trigrams,
        negated,
        multi_word,
        title_words,
    } = lookup;
    let Planned {
        kind, table, boost, ..
    } = planned;
    let decl = kind.decl;
    let key = column(table, table.key()).expect("grid keeps the key field");
    let vector = column(table, decl.vector).expect("checked hidden vector field");
    // A normalized kind reads what was typed as its vector was built.
    let normalized = decl.normalized;
    let folded = |value: &str| folded_expr(normalized, value);
    let tsquery =
        |words: &str, normalized_words: &str| tsquery_expr(normalized, words, normalized_words);
    let typed_plain = folded("$6::text");
    // A plain lookup also matches the text as PostgreSQL parses it ($6).
    let query = if prefix {
        format!(
            "({} || plainto_tsquery('simple', {typed_plain}))",
            tsquery("$4", "$9")
        )
    } else {
        tsquery("$4", "$9")
    };
    let (state, inactive) = match decl
        .state
        .and_then(|state| Some((state, column(table, state.field)?)))
    {
        Some((state, c)) => (
            format!("({c})::text"),
            format!(
                "COALESCE(({c})::text IN ({}), false)",
                state
                    .inactive
                    .iter()
                    .map(|value| literal(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        None => ("NULL::text".to_owned(), "false".to_owned()),
    };
    let mut matched = format!("{vector} @@ {query}");
    let mut ranked = vector.clone();
    let texts = table.custom_search_values("r");
    if let Some(custom) = decl
        .custom
        .and_then(|custom| column(table, custom))
        .filter(|_| !texts.is_empty())
    {
        let active = format!(
            "to_tsvector('simple', {})",
            folded(&format!(
                "array_to_string(ARRAY[{}]::text[], ' ')",
                texts.join(", ")
            ))
        );
        let candidate = tsquery("$7", "$10");
        ranked = format!("({vector} || setweight({active}, 'D'))");
        let mut candidates = format!("{vector} @@ {candidate} OR {custom} @@ {candidate}");
        if prefix {
            let plain = format!(
                "replace(plainto_tsquery('simple', {typed_plain})::text, '&', '|')::tsquery"
            );
            candidates.push_str(&format!(" OR {vector} @@ {plain} OR {custom} @@ {plain}"));
        }
        matched = format!("(({candidates}) AND {ranked} @@ {query})");
    }
    if prefix {
        for c in decl
            .prefix
            .iter()
            .filter(|id| !planned.masked(id))
            .filter_map(|id| column(table, id))
        {
            matched.push_str(&match normalized {
                true => format!(
                    " OR lower(bilibi_unaccent(({c})::text)) LIKE lower(bilibi_unaccent($5::text))"
                ),
                false => format!(" OR lower(({c})::text) LIKE $5::text"),
            });
        }
    }
    if digits {
        for c in decl
            .digits
            .iter()
            .filter(|id| !planned.masked(id))
            .filter_map(|id| column(table, id))
        {
            let d = format!(
                "ltrim(regexp_replace(replace(COALESCE(({c})::text, ''), '(0)', ''), '[^0-9]', '', 'g'), '0')"
            );
            matched.push_str(&format!(
                " OR (length({d}) >= {MIN_DIGITS} AND (right({d}, length($11::text)) = $11::text OR right($11::text, length({d})) = {d}))"
            ));
        }
    }
    let title = text_of(table, Some(decl.title));
    let name = format!("lower({})", folded(&title));
    let typed = format!("lower({typed_plain})");
    let mut quality = if prefix {
        format!("CASE WHEN {name} = {typed} THEN 0 ELSE 1 END")
    } else {
        "1".to_owned()
    };
    let mut rank = format!("ts_rank_cd({ranked}, {query})");
    if decl.title_trigrams && trigrams {
        let pattern = match normalized {
            true => "lower(bilibi_searchable($5::text))",
            false => "$5::text",
        };
        let part = format!("{name} LIKE ('%' || {pattern})");
        let close = trigram_close(&name, &typed, normalized, title_words);
        quality = format!(
            "CASE WHEN {name} = {typed} THEN 0 WHEN {matched} THEN 1 WHEN {part} THEN 2 ELSE 3 END"
        );
        rank = format!("CASE WHEN {matched} THEN {rank} ELSE word_similarity({typed}, {name}) END");
        matched = format!("{matched} OR {part} OR {close}");
    }
    let at = time_of(table, table.time_field());
    // A record never updated was last changed when it was made.
    let updated = format!("COALESCE({}, {at})", time_of(table, decl.updated));
    let kind_lit = literal(kind.id);
    let sub0 = subtitle_of(planned, 0);
    let sub1 = subtitle_of(planned, 1);
    let related_kind = text_of(table, decl.related.map(|(kind, _)| kind));
    let related_id = text_of(table, decl.related.map(|(_, id)| id));
    let source = match planned.allowed {
        Some(at) => format!(
            "(SELECT * FROM {} k WHERE ({})::text = ANY(${at}::text[]))",
            table.scoped_source(),
            column_on("k", table, table.key()).expect("grid keeps the key field")
        ),
        None => table.scoped_source(),
    };
    if let Some((rk_field, rid_field)) = decl.related.filter(|_| !related_targets.is_empty()) {
        let rk_col = column(table, rk_field).expect("checked related kind field");
        let rid_col = column(table, rid_field).expect("checked related id field");
        let negation_guard = if negated {
            related::negation_guard(
                related_targets,
                &rk_col,
                &rid_col,
                &ranked,
                &query,
                normalized,
                survivors_sql,
            )
        } else {
            String::new()
        };
        let rel_title = "COALESCE(rr.tname, '')";
        let rel_vec = format!(
            "setweight(to_tsvector('simple', {}), 'B')",
            folded(rel_title)
        );
        let combined = format!("({ranked} || {rel_vec})");
        let rel_fts_matched = format!("{combined} @@ {query}");
        let rel_trigrams = trigrams
            && related_targets
                .iter()
                .any(|target| target.kind.decl.title_trigrams);
        let rel_matched = if rel_trigrams {
            format!("({rel_fts_matched} OR rr.trigram_hit)")
        } else {
            rel_fts_matched.clone()
        };
        let rel_quality = if rel_trigrams {
            format!("CASE WHEN {rel_fts_matched} THEN 2 ELSE 3 END")
        } else {
            "2".to_owned()
        };
        let rel_fts_rank = format!("ts_rank_cd({combined}, {query})");
        let rel_rank = if rel_trigrams {
            let rel_name = format!("lower({})", folded(rel_title));
            format!(
                "CASE WHEN {rel_fts_matched} THEN {rel_fts_rank} ELSE word_similarity({typed}, {rel_name}) END"
            )
        } else {
            rel_fts_rank
        };
        let own_arm = format!(
            "SELECT {kind_lit}::text AS kind, ({key})::text AS id, {title} AS title, {sub0} AS sub0, {sub1} AS sub1, {state} AS state, {inactive} AS inactive, {quality} AS quality, (({rank}) * {boost:.4})::float8 AS rank, {at} AS at, {updated} AS updated, {related_kind} AS related_kind, {related_id} AS related_id, true AS own_matched FROM {source} r WHERE ({matched}){negation_guard}"
        );
        let related_arm = format!(
            "SELECT {kind_lit}::text AS kind, ({key})::text AS id, {title} AS title, {sub0} AS sub0, {sub1} AS sub1, {state} AS state, {inactive} AS inactive, {rel_quality} AS quality, (({rel_rank}) * {boost:.4})::float8 AS rank, {at} AS at, {updated} AS updated, {related_kind} AS related_kind, {related_id} AS related_id, false AS own_matched FROM {source} r JOIN rel_refs rr ON {rk_col} = rr.rk AND {rid_col} = rr.ref_id WHERE {rel_matched}"
        );
        let mut arms = format!("{own_arm} UNION ALL {related_arm}");
        if multi_word {
            // Split matches (part in holder subject, part in related title):
            // start from this reader's own candidate holder rows (GIN-indexed,
            // deterministically capped at the newest MAX_RELATED_TARGETS rows
            // by key DESC) and resolve each single related target by PK rather
            // than scanning every target matching any word.
            let candidate = tsquery("$7", "$10");
            let mut own_cand = format!("{vector} @@ {candidate}");
            if prefix {
                let plain_or = format!(
                    "replace(plainto_tsquery('simple', {typed_plain})::text, '&', '|')::tsquery"
                );
                own_cand.push_str(&format!(" OR {vector} @@ {plain_or}"));
            }
            let pk_lookup = related::pk_lookup(
                related_targets,
                "cand.related_kind",
                "cand.related_id",
                survivors_sql,
            );
            let folded_mt = folded("COALESCE(mt.tname, '')");
            let mixed_vec =
                format!("(cand.vec || setweight(to_tsvector('simple', {folded_mt}), 'B'))");
            let mixed_arm = format!(
                "SELECT cand.kind, cand.id, cand.title, cand.sub0, cand.sub1, cand.state, cand.inactive, 2 AS quality, ((ts_rank_cd({mixed_vec}, {query})) * {boost:.4})::float8 AS rank, cand.at, cand.updated, cand.related_kind, cand.related_id, false AS own_matched FROM (SELECT {kind_lit}::text AS kind, ({key})::text AS id, {title} AS title, {sub0} AS sub0, {sub1} AS sub1, {state} AS state, {inactive} AS inactive, {at} AS at, {updated} AS updated, {related_kind} AS related_kind, {related_id} AS related_id, {ranked} AS vec FROM {source} r WHERE {rk_col} IS NOT NULL AND ({own_cand}) ORDER BY {key} DESC LIMIT {MAX_RELATED_TARGETS}) cand CROSS JOIN LATERAL ({pk_lookup}) mt WHERE {mixed_vec} @@ {query}"
            );
            arms.push_str(&format!(" UNION ALL {mixed_arm}"));
        }
        return format!(
            "(SELECT kind, id, title, sub0, sub1, state, inactive, quality, rank, at, updated, related_kind, related_id, own_matched FROM (SELECT DISTINCT ON (c.id) c.* FROM ({arms}) c ORDER BY c.id, c.own_matched DESC, c.quality, c.rank DESC) deduped {ORDER} LIMIT {limit})"
        );
    }
    format!(
        "(SELECT {kind_lit}::text AS kind, ({key})::text AS id, {title} AS title, {sub0} AS sub0, {sub1} AS sub1, {state} AS state, {inactive} AS inactive, {quality} AS quality, (({rank}) * {boost:.4})::float8 AS rank, {at} AS at, {updated} AS updated, {related_kind} AS related_kind, {related_id} AS related_id, true AS own_matched FROM {source} r WHERE {matched} {ORDER} LIMIT {limit})"
    )
}

// Binds the reader as each owner's source expects ($1 tenant, $2 user, $3
// company), the tsquery ($4), the prefix pattern ($5) and the plain text ($6),
// which every statement references.
fn hits(
    planned: &[Planned<'_>],
    limit: i64,
    lookup: Lookup<'_>,
    related_targets: &[RelatedTarget<'_>],
    survivors_sql: &str,
) -> String {
    let use_related =
        !related_targets.is_empty() && planned.iter().any(|plan| plan.kind.decl.related.is_some());
    let targets = if use_related { related_targets } else { &[] };
    let branches = planned
        .iter()
        .map(|kind| branch(kind, limit, lookup, targets, survivors_sql))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let related = if use_related {
        format!(", {}", related::ctes(targets, lookup, survivors_sql))
    } else {
        String::new()
    };
    format!(
        "WITH input AS (SELECT $1::bigint AS tenant, $2::bigint AS usr, $3::bigint AS company, $4::text AS words, $5::text AS prefix, $6::text AS plain, $7::text AS candidates, $8::text[] AS title_words, $9::text AS normalized_words, $10::text AS normalized_candidates, $11::text AS digits){related}, hits AS ({branches})"
    )
}

// Equal ranks read newest first, then by name, as a person scans them.
const ORDER: &str = "ORDER BY quality, inactive, rank DESC, at DESC NULLS LAST, title, kind, id";
const COLUMNS: &str =
    "kind, id, title, sub0, sub1, state, inactive, updated, related_kind, related_id, own_matched";

/// The hits (those `filter` keeps) as every caller lists them: each kind's
/// together in their ranking, the kinds in the order of their best hit.
/// Select from `grouped` `ORDER BY lead, pos`.
fn grouped(filter: &str) -> String {
    format!(
        "ranked AS (SELECT *, row_number() OVER ({ORDER}) AS pos FROM hits{filter}), grouped AS (SELECT *, min(pos) OVER (PARTITION BY kind) AS lead FROM ranked)"
    )
}

/// One checked kind's matches, keys only, best first: `limit` of them after
/// the first `offset`, for its owner to check before the kind is counted and
/// listed. Binds `$1` to `$11` as [`suggestions`] does.
pub fn candidates(
    planned: &Planned<'_>,
    limit: i64,
    offset: i64,
    lookup: Lookup<'_>,
    related_targets: &[RelatedTarget<'_>],
    survivors_sql: &str,
) -> String {
    format!(
        "{} SELECT id FROM hits {ORDER} OFFSET {offset}",
        hits(
            std::slice::from_ref(planned),
            offset + limit,
            lookup,
            related_targets,
            survivors_sql
        )
    )
}

/// The search box: the best `per_kind` hits of each kind, grouped by kind.
pub fn suggestions(
    planned: &[Planned<'_>],
    per_kind: i64,
    lookup: Lookup<'_>,
    related_targets: &[RelatedTarget<'_>],
    survivors_sql: &str,
) -> String {
    format!(
        "{}, {} SELECT NULL::jsonb AS counts, {COLUMNS} FROM grouped ORDER BY lead, pos",
        hits(planned, per_kind, lookup, related_targets, survivors_sql),
        grouped("")
    )
}

/// A results page: how many records each kind matched (up to
/// [`MAX_KIND_HITS`]) and one page of the hits of the kind `$12` names or of
/// every kind when it is empty, `$13` rows from `$14`, grouped as the search box
/// groups them, so a kind's group continues on the next page. One row carries
/// the counts even when the page is empty.
pub fn page(
    planned: &[Planned<'_>],
    lookup: Lookup<'_>,
    related_targets: &[RelatedTarget<'_>],
    survivors_sql: &str,
) -> String {
    format!(
        "{}, counted AS (SELECT kind, count(*) AS n FROM hits GROUP BY kind), {} SELECT (SELECT COALESCE(jsonb_object_agg(kind, n), '{{}}'::jsonb) FROM counted) AS counts, {} FROM (SELECT 1) one LEFT JOIN LATERAL (SELECT * FROM grouped ORDER BY lead, pos LIMIT $13::bigint OFFSET $14::bigint) page ON true",
        hits(planned, MAX_KIND_HITS, lookup, related_targets, survivors_sql),
        grouped(" WHERE ($12::text = '' OR kind = $12::text)"),
        COLUMNS
            .split(", ")
            .map(|name| format!("page.{name}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Runs `sql` when its planner estimate stays within Grid's cost bound,
/// returning `Ok(None)` if the estimate or statement timeout trips, in planning
/// or in execution. When `savepoint` is true, runs inside a savepoint so a
/// timeout leaves the transaction usable for a direct-only fallback.
pub(crate) async fn execute(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &bilibi_tenancy::Scope,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    savepoint: bool,
) -> bilibi_database::Result<Option<Vec<tokio_postgres::Row>>> {
    let mut params = params.to_vec();
    let mut workplaces = Vec::new();
    let sql = bilibi_grid::bind_workplaces(tx, scope, sql, &mut params, &mut workplaces).await?;
    if savepoint {
        tx.batch_execute("SAVEPOINT search_related").await?;
    }
    let bounded = async {
        let explain: serde_json::Value = tx
            .query_one(&format!("EXPLAIN (FORMAT JSON) {sql}"), &params)
            .await?
            .try_get(0)?;
        let Some(cost) = explain[0]["Plan"]["Total Cost"].as_f64() else {
            return Ok(Err(bilibi_database::Error::Internal));
        };
        if !cost.is_finite() || cost > bilibi_grid::MAX_ESTIMATED_COST {
            return Ok(Ok(None));
        }
        Ok::<_, tokio_postgres::Error>(Ok(Some(tx.query(sql.as_ref(), &params).await?)))
    };
    match bounded.await {
        Ok(outcome) => {
            if savepoint {
                tx.batch_execute("RELEASE SAVEPOINT search_related").await?;
            }
            outcome
        }
        Err(error) if error.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) => {
            if savepoint {
                tx.batch_execute(
                    "ROLLBACK TO SAVEPOINT search_related; RELEASE SAVEPOINT search_related",
                )
                .await?;
            }
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
