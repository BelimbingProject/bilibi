//! Destination image verification, transactional claiming with slot ownership,
//! and replacement/removal retirement.
use super::{owner_referenced_assets, ImageRules};
use crate::{audit, scan, stored, Error, Media, Result, Stored, COLUMNS, EXTERNAL};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// What a destination save expects when checking or claiming an image asset.
#[derive(Clone, Copy, Debug)]
pub struct ImageClaim<'a> {
    pub kind: &'a str,
    pub target_key: &'a str,
    pub rules: ImageRules,
}

/// Serializes all staged-image, slot-ownership, retirement and cleanup writes
/// for one tenant so concurrent uploads, claims and sweeps cannot race or
/// deadlock.
pub(super) async fn lock_tenant_images(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<()> {
    sql.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('base_media_staged_images', $1))",
        &[&tenant],
    )
    .await?;
    Ok(())
}

fn check_asset_rules(row: &Stored, rules: ImageRules) -> Result<()> {
    if row.disk == EXTERNAL {
        return Err(Error::SourceNotStored);
    }
    let allowed_type = row
        .asset
        .mime_type
        .as_deref()
        .is_some_and(|mime| rules.types.mime_types().contains(&mime));
    if !allowed_type {
        return Err(Error::DisallowedType);
    }
    let allowed_size = row.asset.file_size.is_some_and(|bytes| {
        (1..=rules.max_bytes).contains(&u64::try_from(bytes).unwrap_or_default())
    });
    if !allowed_size {
        return Err(Error::InvalidSize);
    }
    Ok(())
}

async fn unslotted_previous_asset(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    asset_id: i64,
) -> Result<Option<(i64, Option<i64>)>> {
    let row = sql
        .query_opt(
            "SELECT id, created_by_id FROM base_media_assets \
             WHERE id=$1 AND tenant_id=$2 AND NOT private",
            &[&asset_id, &tenant],
        )
        .await?;
    Ok(row.map(|row| {
        let id: i64 = row.get("id");
        let created_by: Option<i64> = row.get("created_by_id");
        (id, created_by.filter(|uid| *uid > 0))
    }))
}

impl Media {
    async fn stream_ttl_seconds(&self, client: &(impl GenericClient + Sync)) -> Result<u64> {
        self.setting(client, "media.stream_ttl_seconds")
            .await?
            .as_u64()
            .ok_or(Error::InvalidRules)
    }

    async fn retire_if_unreferenced(
        &self,
        sql: &(impl GenericClient + Sync),
        tenant: i64,
        asset_id: i64,
        uploaded_by_id: Option<i64>,
    ) -> Result<()> {
        let still_slotted = sql
            .query_opt(
                "SELECT 1 FROM base_media_image_slots WHERE tenant_id=$1 AND media_asset_id=$2 LIMIT 1",
                &[&tenant, &asset_id],
            )
            .await?
            .is_some();
        if still_slotted {
            return Ok(());
        }
        if !owner_referenced_assets(sql, tenant, &[asset_id])
            .await?
            .is_empty()
        {
            return Ok(());
        }
        let ttl = self.stream_ttl_seconds(sql).await? as f64;
        sql.execute(
            "INSERT INTO base_media_retired_images (media_asset_id, tenant_id, uploaded_by_id, delete_after) \
             VALUES ($1, $2, $3, now() + make_interval(secs => $4)) \
             ON CONFLICT (media_asset_id) DO UPDATE \
             SET delete_after = GREATEST(base_media_retired_images.delete_after, EXCLUDED.delete_after)",
            &[&asset_id, &tenant, &uploaded_by_id, &ttl],
        )
        .await?;
        Ok(())
    }

    /// Read-only destination check for previews: accepts either an unexpired
    /// staged image uploaded by this caller for `claim`, or an already-public
    /// readable image of this tenant matching `claim.rules`.
    pub async fn check_image(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        asset_id: i64,
        claim: ImageClaim<'_>,
    ) -> Result<()> {
        let snapshot = self
            .fetch_scan_snapshot(client, scope.tenant(), asset_id)
            .await?;
        check_asset_rules(&snapshot.row, claim.rules)?;
        let staged = client
            .query_opt(
                "SELECT uploaded_by_id, destination_kind, target_key, (expires_at > now()) AS live \
                 FROM base_media_staged_images WHERE media_asset_id=$1 AND tenant_id=$2",
                &[&asset_id, &scope.tenant()],
            )
            .await?;
        if let Some(staged) = staged {
            let uploaded_by: i64 = staged.get("uploaded_by_id");
            let kind: String = staged.get("destination_kind");
            let target_key: String = staged.get("target_key");
            let live: bool = staged.get("live");
            if !live
                || scope.user() <= 0
                || uploaded_by != scope.user()
                || kind != claim.kind
                || target_key != claim.target_key
                || !snapshot.row.private
            {
                return Err(Error::NotFound);
            }
            snapshot.readable().await?;
            return Ok(());
        }
        if self.private_tree(client, asset_id).await? {
            return Err(Error::PrivateAsset);
        }
        snapshot.readable().await?;
        Ok(())
    }

    /// Transactional destination claim for commits: locks the asset (and its
    /// staging row, if staged), verifies `claim`, promotes a staged upload by
    /// deleting its staging row and setting `private = false` with an audited
    /// `base/media/asset` change, records destination ownership in
    /// `base_media_image_slots`, and retires any replaced asset (tracked in
    /// the slot or passed as `previous_asset_id`) that no slot or live
    /// [`super::ImageOwner`] still references. Call after writing the
    /// destination's own record inside the same transaction so owner reference
    /// checks observe the updated destination state.
    pub async fn claim_image(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        asset_id: i64,
        claim: ImageClaim<'_>,
        previous_asset_id: Option<i64>,
    ) -> Result<()> {
        let tenant = scope.tenant();
        lock_tenant_images(tx.sql(), tenant).await?;
        let row = tx
            .sql()
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 FOR UPDATE"
                ),
                &[&asset_id, &tenant],
            )
            .await?
            .map(|row| stored(&row))
            .ok_or(Error::NotFound)?;
        check_asset_rules(&row, claim.rules)?;
        Self::check_readability(
            row.asset.scan_state,
            row.purge_requested,
            self.settings.get_global(tx.sql(), scan::POLICY),
        )
        .await?;
        let staged = tx
            .sql()
            .query_opt(
                "SELECT uploaded_by_id, destination_kind, target_key, (expires_at > now()) AS live \
                 FROM base_media_staged_images WHERE media_asset_id=$1 AND tenant_id=$2 FOR UPDATE",
                &[&asset_id, &tenant],
            )
            .await?;
        let owner_user = if let Some(staged) = staged {
            let uploaded_by: i64 = staged.get("uploaded_by_id");
            let kind: String = staged.get("destination_kind");
            let target_key: String = staged.get("target_key");
            let live: bool = staged.get("live");
            if !live
                || scope.user() <= 0
                || uploaded_by != scope.user()
                || kind != claim.kind
                || target_key != claim.target_key
                || !row.private
            {
                return Err(Error::NotFound);
            }
            Self::acting(tx, scope)?;
            let old = audit(&row);
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "DELETE FROM base_media_staged_images WHERE media_asset_id=$1 AND tenant_id=$2",
                        &[&asset_id, &tenant],
                    )
                    .await?;
                    let updated = sql
                        .query_one(
                            &format!(
                                "UPDATE base_media_assets SET private=false, updated_at=now() \
                                 WHERE id=$1 AND tenant_id=$2 AND private=true RETURNING {COLUMNS}"
                            ),
                            &[&asset_id, &tenant],
                        )
                        .await?;
                    let updated = stored(&updated);
                    let change = Change {
                        kind: "base/media/asset".into(),
                        id: asset_id,
                        old,
                        new: audit(&updated),
                    };
                    Ok(((), vec![change]))
                })
            })
            .await?;
            Some(uploaded_by)
        } else {
            if self.private_tree(tx.sql(), asset_id).await? {
                return Err(Error::PrivateAsset);
            }
            row.created_by
                .filter(|id| *id > 0)
                .or_else(|| (scope.user() > 0).then_some(scope.user()))
        };

        let previous = tx
            .sql()
            .query_opt(
                "SELECT media_asset_id, uploaded_by_id FROM base_media_image_slots \
                 WHERE tenant_id=$1 AND destination_kind=$2 AND target_key=$3 FOR UPDATE",
                &[&tenant, &claim.kind, &claim.target_key],
            )
            .await?;
        tx.sql()
            .execute(
                "INSERT INTO base_media_image_slots \
                 (tenant_id, destination_kind, target_key, media_asset_id, uploaded_by_id) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (tenant_id, destination_kind, target_key) DO UPDATE \
                 SET media_asset_id=EXCLUDED.media_asset_id, \
                     uploaded_by_id=EXCLUDED.uploaded_by_id, \
                     claimed_at=now()",
                &[
                    &tenant,
                    &claim.kind,
                    &claim.target_key,
                    &asset_id,
                    &owner_user,
                ],
            )
            .await?;
        tx.sql()
            .execute(
                "DELETE FROM base_media_retired_images WHERE media_asset_id=$1 AND tenant_id=$2",
                &[&asset_id, &tenant],
            )
            .await?;
        let replaced = match previous {
            Some(previous) => {
                let old_asset_id: i64 = previous.get("media_asset_id");
                let old_uploaded_by: Option<i64> = previous.get("uploaded_by_id");
                (old_asset_id != asset_id).then_some((old_asset_id, old_uploaded_by))
            }
            None => match previous_asset_id.filter(|prev| *prev > 0 && *prev != asset_id) {
                Some(prev_id) => unslotted_previous_asset(tx.sql(), tenant, prev_id).await?,
                None => None,
            },
        };
        if let Some((old_asset_id, old_uploaded_by)) = replaced {
            self.retire_if_unreferenced(tx.sql(), tenant, old_asset_id, old_uploaded_by)
                .await?;
        }
        Ok(())
    }

    /// Releases a destination's owned image slot inside the caller's
    /// transaction (for example when clearing a profile picture, site logo, or
    /// image setting). Call after clearing the destination's own record so
    /// live owner reference checks observe the cleared state. If no other slot
    /// or live [`super::ImageOwner`] still references the previously owned
    /// asset (tracked in the slot or passed as `previous_asset_id`), queues it
    /// in `base_media_retired_images` for cleanup after
    /// `media.stream_ttl_seconds`.
    pub async fn release_image(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        kind: &str,
        target_key: &str,
        previous_asset_id: Option<i64>,
    ) -> Result<()> {
        let tenant = scope.tenant();
        lock_tenant_images(tx.sql(), tenant).await?;
        let removed = tx
            .sql()
            .query_opt(
                "DELETE FROM base_media_image_slots \
                 WHERE tenant_id=$1 AND destination_kind=$2 AND target_key=$3 \
                 RETURNING media_asset_id, uploaded_by_id",
                &[&tenant, &kind, &target_key],
            )
            .await?;
        let released = match removed {
            Some(removed) => Some((
                removed.get::<_, i64>("media_asset_id"),
                removed.get::<_, Option<i64>>("uploaded_by_id"),
            )),
            None => match previous_asset_id.filter(|prev| *prev > 0) {
                Some(prev_id) => unslotted_previous_asset(tx.sql(), tenant, prev_id).await?,
                None => None,
            },
        };
        if let Some((old_asset_id, old_uploaded_by)) = released {
            self.retire_if_unreferenced(tx.sql(), tenant, old_asset_id, old_uploaded_by)
                .await?;
        }
        Ok(())
    }
}
