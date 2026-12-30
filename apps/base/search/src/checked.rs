//! A checked kind (`Searchable::checked`): its matches go to its record owner,
//! best first and in bounded batches, before the search counts and lists them.
use crate::{query, query::Planned, Search};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;

/// The keys of a checked kind's matches its owner let the reader read, best
/// first, and whether matches were left unasked.
pub(crate) struct Checked {
    pub(crate) kind: &'static str,
    pub(crate) keys: Vec<String>,
    pub(crate) more: bool,
}

/// What every checked kind's candidate read binds and builds with: the
/// lookup, the related targets, the survivors relation and `$1` to `$11`.
pub(crate) type Inputs<'a, 'b> = (
    query::Lookup<'a>,
    &'a [query::RelatedTarget<'b>],
    &'a str,
    &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
);

impl Search {
    /// Each checked kind of `planned`, in order, with the keys its owner let
    /// the reader read. `None` when one kind's matches are too many to rank.
    pub(crate) async fn allowed(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        planned: &[Planned<'_>],
        need: i64,
        inputs: Inputs<'_, '_>,
    ) -> Result<Option<Vec<Checked>>> {
        let mut allowed = Vec::new();
        for plan in planned.iter().filter(|plan| plan.kind.decl.checked) {
            let (lookup, targets, survivors_sql, params) = inputs;
            match self
                .checked(
                    tx,
                    scope,
                    plan,
                    need,
                    lookup,
                    targets,
                    survivors_sql,
                    params,
                )
                .await?
            {
                Some(checked) => allowed.push(checked),
                None => return Ok(None),
            }
        }
        Ok(Some(allowed))
    }

    /// Puts one checked kind's matches to its record owner, best first and a
    /// batch at a time, until `need` are readable, the matches run out or
    /// [`query::MAX_CHECKED`] were asked about. `None` when the matches are
    /// too many to rank within the bounds.
    pub(crate) async fn checked(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        plan: &Planned<'_>,
        need: i64,
        lookup: query::Lookup<'_>,
        related_targets: &[query::RelatedTarget<'_>],
        survivors_sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Option<Checked>> {
        let record_kind = plan.kind.record_kind.ok_or(Error::Internal)?;
        // The search box needs a few; a results page counts up to its bound.
        let mut batch = (need * 4).clamp(20, query::MAX_KIND_HITS);
        let mut targets = match plan.kind.decl.related {
            Some(_) => related_targets,
            None => &[],
        };
        let mut keys = Vec::new();
        let mut asked = 0i64;
        loop {
            let limit = batch.min(query::MAX_CHECKED - asked);
            let rows = match query::execute(
                tx,
                scope,
                &query::candidates(plan, limit, asked, lookup, targets, survivors_sql),
                params,
                !targets.is_empty(),
            )
            .await?
            {
                Some(rows) => rows,
                None if !targets.is_empty() => {
                    // As the search itself does: direct matches only, ranked afresh.
                    targets = &[];
                    keys.clear();
                    asked = 0;
                    batch = (need * 4).clamp(20, query::MAX_KIND_HITS);
                    continue;
                }
                None => return Ok(None),
            };
            let ids: Vec<String> = rows
                .iter()
                .map(|row| row.try_get(0))
                .collect::<std::result::Result<_, _>>()?;
            let readable = self
                .records
                .readable_many(tx, scope, record_kind, &ids)
                .await?;
            asked += ids.len() as i64;
            keys.extend(ids.iter().filter(|id| readable.contains(*id)).cloned());
            if keys.len() as i64 >= need || (ids.len() as i64) < limit {
                return Ok(Some(Checked {
                    kind: plan.kind.id,
                    keys,
                    more: false,
                }));
            }
            if asked >= query::MAX_CHECKED {
                return Ok(Some(Checked {
                    kind: plan.kind.id,
                    keys,
                    more: true,
                }));
            }
            batch = (batch * 2).min(query::MAX_KIND_HITS);
        }
    }
}
