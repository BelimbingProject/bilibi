//! Visibility proofs for `base/records` and activity row actions.
use super::{get, own, reader, MINE};
use crate::Activity;
use bilibi_authz::{holds_proof, reach_proof, Reach};
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};

/// A shared activity's related record is one the reader may view, by its
/// owner's own read check (`base/records`' `authorize`), on the caller's
/// client. A private one, or one with no related record, never is.
pub(super) async fn shared_readable(
    client: &dyn ProofClient,
    scope: &Scope,
    activity: &Activity,
) -> Result<bool> {
    let (true, Some(related)) = (activity.shared, &activity.related) else {
        return Ok(false);
    };
    let Some(kind) = crate::records()?.kind(&related.kind) else {
        return Ok(false);
    };
    Ok(matches!(
        kind.owner.authorize(client, scope, &related.id).await?,
        bilibi_records::Access::Readable
    ))
}

/// Whether the reader may see `id`, for `base/records`: `NotFound` when the
/// tenant has no such live activity.
pub(crate) async fn readable_proof(client: &dyn ProofClient, scope: &Scope, id: i64) -> Result<()> {
    get(client, scope, id).await.map(|_| ())
}

/// Batched `readable_proof`: returns the subset of `ids` that `scope` may see,
/// checking oversight and participation in one query and batching shared
/// related-record checks once per related kind.
pub(crate) async fn readable_proof_many(
    client: &dyn ReadClient,
    scope: &Scope,
    ids: &[i64],
) -> Result<BTreeSet<i64>> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let reader = match reader(client, scope).await {
        Ok(reader) => reader,
        Err(Error::Forbidden) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    let sql = format!(
        "SELECT a.id, ({} OR {MINE}) AS mine, a.shared, a.related_kind, a.related_id FROM core_activities a WHERE a.tenant_id=$1 AND a.id=ANY($4) AND a.deleted_at IS NULL",
        reader.oversees()
    );
    let mut readable = BTreeSet::new();
    let mut pending_shared: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for row in client
        .query(&sql, &[&reader.tenant, &reader.user, &reader.all, &ids])
        .await?
    {
        let id: i64 = row.get(0);
        if row.get::<_, bool>(1) {
            readable.insert(id);
        } else if row.get::<_, bool>(2) {
            if let (Some(kind), Some(related_id)) = (
                row.get::<_, Option<String>>(3),
                row.get::<_, Option<String>>(4),
            ) {
                pending_shared
                    .entry(kind)
                    .or_default()
                    .push((id, related_id));
            }
        }
    }
    if pending_shared.is_empty() {
        return Ok(readable);
    }
    let records = crate::records()?;
    for (kind_key, entries) in pending_shared {
        let Some(kind) = records.kind(&kind_key) else {
            continue;
        };
        let wanted: Vec<String> = entries
            .iter()
            .map(|(_, related_id)| related_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut allowed = BTreeSet::new();
        for chunk in wanted.chunks(bilibi_records::MAX_PER_KIND) {
            allowed.extend(kind.owner.authorize_many(client, scope, chunk).await?);
        }
        for (activity_id, related_id) in entries {
            if allowed.contains(&related_id) {
                readable.insert(activity_id);
            }
        }
    }
    Ok(readable)
}

/// Presentation only. Writes still recheck the locked activity in authorize_edit.
/// Evaluate team reach against the assignees on the page, using the same Authz
/// predicate as reach_admits with no filing team.
pub(crate) async fn editable_rows(
    client: &dyn ReadClient,
    scope: &Scope,
    entries: &[Activity],
) -> Result<BTreeSet<i64>> {
    let mut editable = BTreeSet::new();
    if entries.is_empty() || !holds_proof(client, scope, crate::MANAGE).await? {
        return Ok(editable);
    }
    let mut others = Vec::new();
    for activity in entries {
        if activity.shape() == crate::Shape::Note {
            continue;
        }
        if own(scope, activity) {
            editable.insert(activity.id);
        } else {
            others.push(activity);
        }
    }
    if others.is_empty() {
        return Ok(editable);
    }
    match reach_proof(client, scope, crate::MANAGE_ALL).await? {
        Some(Reach::All) => editable.extend(others.iter().map(|a| a.id)),
        Some(Reach::Team) => {
            let owners: Vec<_> = others.iter().map(|a| a.assignee_user_id).collect();
            let sql = format!(
                "SELECT u.id FROM unnest($3::bigint[]) u(id) WHERE {}",
                Reach::Team.predicate("u.id", None)
            );
            let admitted: BTreeSet<i64> = client
                .query(&sql, &[&scope.tenant(), &scope.user(), &owners])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            editable.extend(
                others
                    .iter()
                    .filter(|a| admitted.contains(&a.assignee_user_id))
                    .map(|a| a.id),
            );
        }
        Some(Reach::Own) | None => {}
    }
    Ok(editable)
}
