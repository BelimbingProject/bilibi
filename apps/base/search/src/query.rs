//! The one bounded, read-only statement behind every search. Each searched
//! kind is a branch that matches and ranks inside its owner's Grid source, so
//! the tenant predicate, soft delete and company filters apply in the same
//! statement as the match; the branches are merged by rank, then grouped by
//! kind in the order of each kind's best hit. Only catalog
//! identifiers and boot-checked declaration values enter the SQL; what a person
//! typed is bound, as a `tsquery` built from its letters and digits alone.
use crate::model::Kind;
use bilibi_grid::{FieldType, Table};

/// The longest query read, in characters; the rest is ignored.
pub const MAX_TEXT: usize = 200;
/// The most words a query matches on; later words are ignored.
pub const MAX_WORDS: usize = 8;
/// The most hits one kind ranks for a results page; its count stops there.
pub const MAX_KIND_HITS: i64 = 500;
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
        .map(|_| format!("{}%", like(&text.to_lowercase())));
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

/// `text` as a literal `LIKE` prefix: the escape character, `%` and `_`
/// match themselves.
fn like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// One kind as this reader searches it: its declaration, its Grid table as the
/// reader's catalog keeps it (restricted fields removed), its boost, and the
/// fields the reader sees masked, by the personal kind that masks them.
pub struct Planned<'a> {
    pub kind: &'static Kind,
    pub table: &'a Table,
    pub boost: f64,
    pub masked: Vec<(&'static str, &'static str)>,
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
fn column(table: &Table, id: &str) -> Option<String> {
    table
        .field(id)
        .map(|field| format!("r.{}", ident(field.source_key())))
}
fn text_of(table: &Table, id: Option<&str>) -> String {
    id.and_then(|id| column(table, id))
        .map_or_else(|| "NULL::text".to_owned(), |c| format!("({c})::text"))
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
fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Which of the optional matches this text asks for.
#[derive(Clone, Copy)]
pub struct Lookup {
    pub prefix: bool,
    pub digits: bool,
    pub trigrams: bool,
}

/// One kind's branch: its matches inside the owner's source, best first, at
/// most `limit`. A field the reader's catalog left out (restricted) is never
/// selected or matched: a subtitle shows nothing and a prefix field takes no
/// part, so it cannot answer whether a value exists. A masked field is never
/// matched either, and its subtitle is shown only in its partial form.
fn branch(planned: &Planned<'_>, limit: i64, lookup: Lookup) -> String {
    let Lookup {
        prefix,
        digits,
        trigrams,
    } = lookup;
    let Planned {
        kind, table, boost, ..
    } = planned;
    let decl = kind.decl;
    let key = column(table, table.key()).expect("grid keeps the key field");
    let vector = column(table, decl.vector).expect("checked hidden vector field");
    // A normalized kind reads what was typed as its vector was built.
    let normalized = decl.normalized;
    let folded = |value: &str| match normalized {
        true => format!("bilibi_searchable({value})"),
        false => value.to_owned(),
    };
    let tsquery = |words: &str, normalized_words: &str| match normalized {
        true => format!("to_tsquery('simple', bilibi_unaccent({normalized_words}::text))"),
        false => format!("to_tsquery('simple', {words}::text)"),
    };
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
        let word = match normalized {
            true => "bilibi_unaccent(word)",
            false => "word",
        };
        let part = format!("{name} LIKE ('%' || {pattern})");
        // The indexed phrase comparison picks candidates. Each query word
        // must still be present or close, so one good word cannot match alone.
        let close = format!(
            "({typed} <% {name} AND NOT EXISTS (SELECT 1 FROM unnest($8::text[]) AS term(word) WHERE strpos({name}, {word}) = 0 AND NOT ({word} <% {name})))"
        );
        quality = format!(
            "CASE WHEN {name} = {typed} THEN 0 WHEN {matched} THEN 1 WHEN {part} THEN 2 ELSE 3 END"
        );
        rank = format!("CASE WHEN {matched} THEN {rank} ELSE word_similarity({typed}, {name}) END");
        matched = format!("{matched} OR {part} OR {close}");
    }
    let at = time_of(table, table.time_field());
    // A record never updated was last changed when it was made.
    let updated = format!("COALESCE({}, {at})", time_of(table, decl.updated));
    format!(
        "(SELECT {kind}::text AS kind, ({key})::text AS id, {title} AS title, {sub0} AS sub0, {sub1} AS sub1, {state} AS state, {inactive} AS inactive, {quality} AS quality, (({rank}) * {boost:.4})::float8 AS rank, {at} AS at, {updated} AS updated, {related_kind} AS related_kind, {related_id} AS related_id FROM {source} r WHERE {matched} {ORDER} LIMIT {limit})",
        kind = literal(kind.id),
        sub0 = subtitle_of(planned, 0),
        sub1 = subtitle_of(planned, 1),
        related_kind = text_of(table, decl.related.map(|(kind, _)| kind)),
        related_id = text_of(table, decl.related.map(|(_, id)| id)),
        source = table.scoped_source(),
    )
}

// Binds the reader as each owner's source expects ($1 tenant, $2 user, $3
// company), the tsquery ($4), the prefix pattern ($5) and the plain text ($6),
// which every statement references.
fn hits(planned: &[Planned<'_>], limit: i64, lookup: Lookup) -> String {
    let branches = planned
        .iter()
        .map(|kind| branch(kind, limit, lookup))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    format!(
        "WITH input AS (SELECT $1::bigint AS tenant, $2::bigint AS usr, $3::bigint AS company, $4::text AS words, $5::text AS prefix, $6::text AS plain, $7::text AS candidates, $8::text[] AS title_words, $9::text AS normalized_words, $10::text AS normalized_candidates, $11::text AS digits), hits AS ({branches})"
    )
}

// Equal ranks read newest first, then by name, as a person scans them.
const ORDER: &str = "ORDER BY quality, inactive, rank DESC, at DESC NULLS LAST, title, kind, id";
const COLUMNS: &str =
    "kind, id, title, sub0, sub1, state, inactive, updated, related_kind, related_id";

/// The hits (those `filter` keeps) as every caller lists them: each kind's
/// together in their ranking, the kinds in the order of their best hit.
/// Select from `grouped` `ORDER BY lead, pos`.
fn grouped(filter: &str) -> String {
    format!(
        "ranked AS (SELECT *, row_number() OVER ({ORDER}) AS pos FROM hits{filter}), grouped AS (SELECT *, min(pos) OVER (PARTITION BY kind) AS lead FROM ranked)"
    )
}

/// The search box: the best `per_kind` hits of each kind, grouped by kind.
pub fn suggestions(planned: &[Planned<'_>], per_kind: i64, lookup: Lookup) -> String {
    format!(
        "{}, {} SELECT NULL::jsonb AS counts, {COLUMNS} FROM grouped ORDER BY lead, pos",
        hits(planned, per_kind, lookup),
        grouped("")
    )
}

/// A results page: how many records each kind matched (up to
/// [`MAX_KIND_HITS`]) and one page of the hits of the kind `$12` names or of
/// every kind when it is empty, `$13` rows from `$14`, grouped as the search box
/// groups them, so a kind's group continues on the next page. One row carries
/// the counts even when the page is empty.
pub fn page(planned: &[Planned<'_>], lookup: Lookup) -> String {
    format!(
        "{}, counted AS (SELECT kind, count(*) AS n FROM hits GROUP BY kind), {} SELECT (SELECT COALESCE(jsonb_object_agg(kind, n), '{{}}'::jsonb) FROM counted) AS counts, {} FROM (SELECT 1) one LEFT JOIN LATERAL (SELECT * FROM grouped ORDER BY lead, pos LIMIT $13::bigint OFFSET $14::bigint) page ON true",
        hits(planned, MAX_KIND_HITS, lookup),
        grouped(" WHERE ($12::text = '' OR kind = $12::text)"),
        COLUMNS
            .split(", ")
            .map(|name| format!("page.{name}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}
