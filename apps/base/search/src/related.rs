//! Related-record matching SQL builders for `query.rs`: resolves visible
//! target records whose live title matches the query (via each target's GIN
//! vector and bare-title trigram index, bounded to [`MAX_RELATED_TARGETS`] per
//! kind) and maps stored references through `base/records` merge redirects.
use crate::model::Kind;
use bilibi_grid::{FieldType, Table};

/// The most matching related target records (and mixed-query holder rows)
/// considered per kind in one search so broad terms stay bounded.
pub const MAX_RELATED_TARGETS: i64 = 200;

/// One searchable `base/records` kind this reader may view, whose live title
/// may match a holder's `.related(kind, id)` reference.
pub struct RelatedTarget<'a> {
    pub record_kind: &'static str,
    pub kind: &'static Kind,
    pub table: &'a Table,
}

/// One visible target kind's branch inside `rel_targets`: uses the target's
/// GIN search vector (full query, not any-word OR) and bare-title trigram
/// index (`*_name_searchable_trgm`) to find live records whose title matches
/// the query, deterministically capped at [`MAX_RELATED_TARGETS`] newest rows
/// (`ORDER BY key DESC`) per kind.
fn target_branch(target: &RelatedTarget<'_>, lookup: crate::query::Lookup<'_>) -> String {
    let decl = target.kind.decl;
    let table = target.table;
    let key = crate::query::column_on("t", table, table.key()).expect("grid keeps the key field");
    let vector =
        crate::query::column_on("t", table, decl.vector).expect("checked hidden vector field");
    let title = crate::query::text_of_on("t", table, Some(decl.title));
    let normalized = decl.normalized;
    let typed_plain = crate::query::folded_expr(normalized, "$6::text");
    let target_query = if lookup.prefix {
        format!(
            "({} || plainto_tsquery('simple', {typed_plain}))",
            crate::query::tsquery_expr(normalized, "$4", "$9")
        )
    } else {
        crate::query::tsquery_expr(normalized, "$4", "$9")
    };
    let title_text = format!("COALESCE({title}, '')");
    let title_vec = format!(
        "to_tsvector('simple', {})",
        crate::query::folded_expr(normalized, &title_text)
    );
    let fts_cond = format!("({vector} @@ {target_query} AND {title_vec} @@ {target_query})");
    let (where_cond, trigram_hit) = if decl.title_trigrams && lookup.trigrams {
        // Bare title expression matches the owner's expression index (`lower(bilibi_searchable(title))`).
        let name = format!("lower({})", crate::query::folded_expr(normalized, &title));
        let typed = format!("lower({typed_plain})");
        let pattern = match normalized {
            true => "lower(bilibi_searchable($5::text))",
            false => "$5::text",
        };
        let part = format!("{name} LIKE ('%' || {pattern})");
        let close = crate::query::trigram_close(&name, &typed, normalized, lookup.title_words);
        let trigram = format!("({part} OR {close})");
        (format!("{fts_cond} OR {trigram}"), trigram)
    } else {
        (fts_cond, "false".to_owned())
    };
    format!(
        "(SELECT {rk}::text AS rk, ({key})::text AS tid, {title} AS tname, ({trigram_hit}) AS trigram_hit FROM {source} t WHERE {where_cond} ORDER BY {key} DESC LIMIT {MAX_RELATED_TARGETS})",
        rk = crate::query::literal(target.record_kind),
        source = table.scoped_source(),
    )
}

/// Shared CTEs resolving visible target records whose title matches the query
/// and expanding them to any merged predecessor ids through `base/records`.
pub(crate) fn ctes(
    related_targets: &[RelatedTarget<'_>],
    lookup: crate::query::Lookup<'_>,
    survivors_sql: &str,
) -> String {
    let target_branches = related_targets
        .iter()
        .map(|target| target_branch(target, lookup))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    format!(
        "rel_targets AS ({target_branches}), rel_refs AS (SELECT rk, tid AS ref_id, tname, trigram_hit FROM rel_targets UNION ALL SELECT rt.rk, red.from_id AS ref_id, rt.tname, rt.trigram_hit FROM rel_targets rt JOIN ({survivors_sql}) red ON red.tenant_id = $1 AND red.kind = rt.rk AND red.to_id = rt.tid)"
    )
}

/// Per-target PK lookup subquery for one holder row's `(rk_col, rid_col)`
/// (following `base/records` merge redirects), reused for both mixed-query
/// matching and `-word` negation guards.
pub(crate) fn pk_lookup(
    related_targets: &[RelatedTarget<'_>],
    rk_col: &str,
    rid_col: &str,
    survivors_sql: &str,
) -> String {
    related_targets
        .iter()
        .map(|target| {
            let table = target.table;
            let key =
                crate::query::column_on("t", table, table.key()).expect("grid keeps the key field");
            let title = crate::query::text_of_on("t", table, Some(target.kind.decl.title));
            let rk = crate::query::literal(target.record_kind);
            let key_match = if table.key_field().ty == FieldType::Integer {
                format!("{key} = (CASE WHEN eff.id ~ '^[0-9]{{1,18}}$' THEN eff.id::bigint END)")
            } else {
                format!("({key})::text = eff.id")
            };
            format!(
                "SELECT {title} AS tname FROM (SELECT COALESCE((SELECT red.to_id FROM ({survivors_sql}) red WHERE red.tenant_id = $1 AND red.kind = {rk} AND red.from_id = {rid_col} LIMIT 1), {rid_col}) AS id) eff JOIN {source} t ON {key_match} WHERE {rk_col} = {rk}",
                source = table.scoped_source(),
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

/// Excludes an own-matched holder row when a `-word` negation matches its
/// visible related record's live title. Hidden targets are absent from
/// `related_targets`, so a negated term never acts as an existence oracle.
pub(crate) fn negation_guard(
    related_targets: &[RelatedTarget<'_>],
    rk_col: &str,
    rid_col: &str,
    ranked: &str,
    query: &str,
    normalized: bool,
    survivors_sql: &str,
) -> String {
    let branches = pk_lookup(related_targets, rk_col, rid_col, survivors_sql);
    let folded_nt = crate::query::folded_expr(normalized, "COALESCE(nt.tname, '')");
    format!(
        " AND ({rk_col} IS NULL OR NOT EXISTS (SELECT 1 FROM ({branches}) nt WHERE NOT (({ranked} || setweight(to_tsvector('simple', {folded_nt}), 'B')) @@ {query})))"
    )
}
