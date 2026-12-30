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
            match self.checked(tx, scope, plan, need, inputs).await? {
                Some(checked) => allowed.push(checked),
                None => return Ok(None),
            }
        }
        Ok(Some(allowed))
    }

    /// Ranks one checked kind's matches once, then puts them to its record
    /// owner, best first and a batch at a time, until `need` are readable, the
    /// matches run out or [`query::MAX_CHECKED`] were asked about. `None` when
    /// the matches are too many to rank within the bounds.
    async fn checked(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        plan: &Planned<'_>,
        need: i64,
        (lookup, related_targets, survivors_sql, params): Inputs<'_, '_>,
    ) -> Result<Option<Checked>> {
        let record_kind = plan.kind.record_kind.ok_or(Error::Internal)?;
        let targets = match plan.kind.decl.related {
            Some(_) => related_targets,
            None => &[],
        };
        let related = !targets.is_empty();
        let sql = query::candidates(plan, lookup, targets, survivors_sql);
        let mut rows = query::execute(tx, scope, &sql, params, related).await?;
        if rows.is_none() && related {
            // As the search itself does: direct matches only.
            let sql = query::candidates(plan, lookup, &[], survivors_sql);
            rows = query::execute(tx, scope, &sql, params, false).await?;
        }
        let Some(rows) = rows else {
            return Ok(None);
        };
        let mut ids: Vec<String> = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<std::result::Result<_, _>>()?;
        let past = ids.len() > query::MAX_CHECKED;
        ids.truncate(query::MAX_CHECKED);
        let need = usize::try_from(need).map_err(|_| Error::Internal)?;
        // The search box needs a few; a results page counts up to its bound.
        let most = query::MAX_KIND_HITS as usize;
        let mut batch = (need * 4).clamp(20, most);
        let mut keys = Vec::new();
        let mut rest = &ids[..];
        while !rest.is_empty() && keys.len() < need {
            let (asked, later) = rest.split_at(batch.min(rest.len()));
            let readable = self
                .records
                .readable_many(tx, scope, record_kind, asked)
                .await?;
            keys.extend(asked.iter().filter(|id| readable.contains(*id)).cloned());
            rest = later;
            batch = (batch * 2).min(most);
        }
        Ok(Some(Checked {
            kind: plan.kind.id,
            more: past && keys.len() < need,
            keys,
        }))
    }
}
