//! Closing a task a named principal filed, once its reason to exist is gone.
use super::{audit_values, from_row, stale, Store, COLUMNS, RECORD};
use crate::model::{text, DESCRIPTION_MAX};
use crate::{Activities, FieldError, Reference, Status, WriteError, WriteResult};
use bilibi_authz::authorize_proof;
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_tenancy::Scope;

impl Activities {
    /// Closes open task `id` as deferred, not completed, because nobody did
    /// it, and adds `reason` as the last line of its description so its
    /// assignee sees why (left out only when the description has no room).
    /// For the named principal that filed it with `create_system_task`, under
    /// the same `core.activity.system.create` and in its own transaction:
    /// `id` and `related` are what the caller kept from filing it. `false`,
    /// and nothing written, when the task is gone, already closed, no longer
    /// about `related`, or filed by a person or another principal.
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
        // Who asks comes first, so a refused person leaves no allowed decision.
        let principal = scope.actor().principal().ok_or(Error::Forbidden)?;
        if tx.context().tenant != scope.tenant()
            || tx.context().actor.kind != "system"
            || tx.context().actor.id != principal
            || tx.context().impersonator.is_some()
        {
            return Err(Error::Forbidden.into());
        }
        authorize_proof(tx.sql(), scope, crate::SYSTEM_CREATE).await?;
        let reason = reason.trim();
        let mut errors = Vec::new();
        if reason.is_empty() {
            errors.push(FieldError::new("reason", "can't be blank"));
        }
        text(
            &mut errors,
            "reason",
            &Some(reason.to_owned()),
            DESCRIPTION_MAX,
        );
        if !errors.is_empty() {
            return Err(WriteError::Invalid(errors));
        }
        let row = tx
            .sql()
            .query_opt(
                &format!("SELECT {COLUMNS} FROM core_activities a WHERE a.tenant_id=$1 AND a.id=$2 AND a.related_kind=$3 AND a.related_id=$4 AND a.filed_by_principal=$5 AND a.deleted_at IS NULL AND a.closed_at IS NULL FOR UPDATE"),
                &[&scope.tenant(), &id, &related.kind, &related.id, &principal],
            )
            .await
            .map_err(Error::from)?;
        let Some(before) = row.as_ref().map(from_row).transpose()? else {
            return Ok(false);
        };
        if before.shape() != crate::Shape::Task {
            return Ok(false);
        }
        let text = match before.description.as_deref() {
            Some(text) => format!("{text}\n\n{reason}"),
            None => reason.to_owned(),
        };
        let description = if text.chars().count() <= DESCRIPTION_MAX {
            Some(text)
        } else {
            before.description.clone()
        };
        let tenant = scope.tenant();
        let earlier = before.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_opt(
                        &format!("UPDATE core_activities a SET status=$4,description=$5,previous_open_status=a.status,closed_at=now(),version=a.version+1,updated_at=now() WHERE a.tenant_id=$1 AND a.id=$2 AND a.version=$3 AND a.deleted_at IS NULL AND a.closed_at IS NULL RETURNING {COLUMNS}"),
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
