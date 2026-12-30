//! The trail behind a History panel: the latest mutations of one record or of
//! the sets of records a page edits. Like every read here, it never asks who
//! may read; `base/audit_views` does.
use crate::{read::MUTATION_COLUMNS, MutationEntry};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::{collections::BTreeSet, time::SystemTime};
use tokio_postgres::GenericClient;

/// Part of what [`trail`] reads: the mutations of `kind`, only those of the
/// record `id` when it is named, and only those whose values before or after
/// contain the object `holding` when it is not empty.
#[derive(Clone, Debug)]
pub struct TrailPart {
    pub kind: String,
    pub id: Option<String>,
    pub holding: Value,
}

/// The latest mutations that belong to one of `parts`, newest first, each
/// once. `before` is the time and ID of the last mutation already read.
pub async fn trail(
    client: &impl GenericClient,
    scope: &Scope,
    parts: &[TrailPart],
    before: Option<(SystemTime, i64)>,
    limit: i64,
) -> Result<Vec<MutationEntry>> {
    if parts
        .iter()
        .any(|part| part.kind.is_empty() || !part.holding.is_object())
        || !(1..=200).contains(&limit)
    {
        return Err(Error::Invalid);
    }
    // A named record has an index of its own. The rest scan the tenant's
    // rows of their kinds once, however many parts share a kind.
    let (records, sets): (Vec<&TrailPart>, Vec<&TrailPart>) =
        parts.iter().partition(|part| part.id.is_some());
    let kinds = |parts: &[&TrailPart]| -> Vec<String> {
        parts.iter().map(|part| part.kind.clone()).collect()
    };
    let holdings = |parts: &[&TrailPart]| -> Vec<Value> {
        parts.iter().map(|part| part.holding.clone()).collect()
    };
    let ids: Vec<&str> = records
        .iter()
        .filter_map(|part| part.id.as_deref())
        .collect();
    let (time, id) = before.unzip();
    Ok(client
        .query(
            &format!(
                "SELECT {MUTATION_COLUMNS} FROM base_audit_mutations m JOIN (\
                   SELECT found.id, found.occurred_at FROM (\
                     (SELECT x.id, x.occurred_at \
                      FROM unnest($2::text[], $3::text[], $4::jsonb[]) AS p(kind, record, holding) \
                      CROSS JOIN LATERAL (\
                        SELECT r.id, r.occurred_at FROM base_audit_mutations r \
                        WHERE r.tenant_id=$1 AND r.auditable_type=p.kind AND r.auditable_id=p.record \
                        AND (p.holding='{{}}'::jsonb OR r.old_values @> p.holding OR r.new_values @> p.holding) \
                        AND ($7::timestamptz IS NULL OR (r.occurred_at, r.id) < ($7, $8::bigint)) \
                        ORDER BY r.occurred_at DESC, r.id DESC LIMIT $9) x) \
                     UNION \
                     (SELECT s.id, s.occurred_at FROM base_audit_mutations s \
                      WHERE s.tenant_id=$1 AND s.auditable_type=ANY($5::text[]) \
                      AND EXISTS (SELECT 1 FROM unnest($5::text[], $6::jsonb[]) AS f(kind, holding) \
                        WHERE f.kind=s.auditable_type AND (f.holding='{{}}'::jsonb \
                          OR s.old_values @> f.holding OR s.new_values @> f.holding)) \
                      AND ($7::timestamptz IS NULL OR (s.occurred_at, s.id) < ($7, $8::bigint)) \
                      ORDER BY s.occurred_at DESC, s.id DESC LIMIT $9)\
                   ) found ORDER BY found.occurred_at DESC, found.id DESC LIMIT $9\
                 ) latest ON latest.id=m.id AND latest.occurred_at=m.occurred_at \
                 WHERE m.tenant_id=$1 ORDER BY m.occurred_at DESC, m.id DESC"
            ),
            &[
                &scope.tenant(),
                &kinds(&records),
                &ids,
                &holdings(&records),
                &kinds(&sets),
                &holdings(&sets),
                &time,
                &id,
                &limit,
            ],
        )
        .await?
        .iter()
        .map(MutationEntry::from_row)
        .collect())
}

/// The latest mutations of one record, newest first. A record may be known under several
/// kinds (its current one and a legacy one), so `kinds` is a list.
pub async fn subject_history(
    client: &impl GenericClient,
    scope: &Scope,
    kinds: &[String],
    id: &str,
    limit: i64,
) -> Result<Vec<MutationEntry>> {
    if kinds.is_empty() || kinds.iter().any(String::is_empty) || id.is_empty() {
        return Err(Error::Invalid);
    }
    if !(1..=200).contains(&limit) {
        return Err(Error::Invalid);
    }
    Ok(client
        .query(
            &format!(
                "SELECT {MUTATION_COLUMNS} FROM base_audit_mutations m \
                 WHERE m.tenant_id=$1 AND m.auditable_type=ANY($2) AND m.auditable_id=$3 \
                 ORDER BY m.occurred_at DESC, m.id DESC LIMIT $4"
            ),
            &[&scope.tenant(), &kinds, &id, &limit],
        )
        .await?
        .iter()
        .map(MutationEntry::from_row)
        .collect())
}

/// Which of a bounded set of traces have an action of the given event and
/// evidence. Returns only trace IDs, never the action payload.
pub async fn action_traces(
    client: &impl GenericClient,
    scope: &Scope,
    traces: &[&str],
    event: &str,
    evidence: &Value,
) -> Result<BTreeSet<String>> {
    if traces.is_empty() {
        return Ok(BTreeSet::new());
    }
    if traces.len() > 200 || event.is_empty() || !evidence.is_object() {
        return Err(Error::Invalid);
    }
    Ok(client
        .query(
            "SELECT DISTINCT a.trace_id FROM base_audit_actions a \
             WHERE a.tenant_id=$1 AND a.trace_id=ANY($2) AND a.event=$3 AND a.payload @> $4",
            &[&scope.tenant(), &traces, &event, &evidence],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}
