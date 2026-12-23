//! Closing a task a named principal filed, once its reason to exist is gone.
use super::{audit_values, from_row, stale, Store, COLUMNS, RECORD};
use crate::{Activities, Reference, Status, WriteResult};
use bilibi_authz::authorize_proof;
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_tenancy::Scope;

/// The longest description an activity keeps (`model::text`).
const DESCRIPTION_MAX: usize = 10_000;

impl Activities {
    /// Closes open task `id` as deferred, not completed, because nobody did
    /// it, and adds `reason` as the last line of its description so its
    /// assignee sees why. For the named principal that filed it with
    /// `create_system_task`, under the same `core.activity.system.create`:
    /// `id` and `related` are what the caller kept from filing it. `false`,
    /// and nothing written, when the task is gone, already closed or no
    /// longer about `related`.
    pub async fn close_system_task(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        related: &Reference,
        reason: &str,
    ) -> WriteResult<bool> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .close_system_task(tx, &scope, id, related, reason)
            .await
    }
}

impl Store<'_> {
    async fn close_system_task(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        related: &Reference,
        reason: &str,
    ) -> WriteResult<bool> {
        authorize_proof(tx.sql(), scope, crate::SYSTEM_CREATE).await?;
        if scope.actor().principal().is_none() || tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden.into());
        }
        let row = tx
            .sql()
            .query_opt(
                &format!("SELECT {COLUMNS} FROM core_activities a WHERE a.tenant_id=$1 AND a.id=$2 AND a.related_kind=$3 AND a.related_id=$4 AND a.deleted_at IS NULL AND a.closed_at IS NULL FOR UPDATE"),
                &[&scope.tenant(), &id, &related.kind, &related.id],
            )
            .await
            .map_err(Error::from)?;
        let Some(before) = row.as_ref().map(from_row).transpose()? else {
            return Ok(false);
        };
        if before.shape() != crate::Shape::Task {
            return Ok(false);
        }
        let reason = reason.trim();
        let description = match before.description.as_deref() {
            None => Some(reason.to_owned()).filter(|text| !text.is_empty()),
            Some(text) => Some(format!("{text}\n\n{reason}").trim_end().to_owned()),
        }
        .filter(|text| text.chars().count() <= DESCRIPTION_MAX)
        .or_else(|| before.description.clone());
        let tenant = scope.tenant();
        let earlier = before.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_opt(
                        &format!("UPDATE core_activities a SET status=$4,description=$5,closed_at=now(),version=a.version+1,updated_at=now() WHERE a.tenant_id=$1 AND a.id=$2 AND a.version=$3 AND a.deleted_at IS NULL AND a.closed_at IS NULL RETURNING {COLUMNS}"),
                        &[&tenant, &before.id, &before.version, &Status::Deferred.code(), &description],
                    )
                    .await?
                    .ok_or(Error::Conflict)?;
                let after = from_row(&row)?;
                let change = Change {
                    kind: RECORD.into(),
                    id: after.id,
                    old: audit_values(&before),
                    new: audit_values(&after),
                };
                Ok(((), vec![change]))
            })
        })
        .await
        .map_err(stale)?;
        self.refresh_bells(tx, &earlier, None).await?;
        Ok(true)
    }
}
