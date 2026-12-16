//! Bounded cleanup for expired staged image uploads and due retired slot
//! images: removes rows in batches (skipping held or still-referenced assets),
//! releasing any idle pooled connection before deleting disk files
//! off-connection.
use super::{claim::lock_tenant_images, owner_referenced_assets};
use crate::{
    audit, release_if_idle, storage, stored, Cleanup, Error, Media, Result, ASSET_KIND, COLUMNS,
};
use bilibi_database::{Change, Context, Db};
use bilibi_personal_data::RecordHolds;
use serde_json::{json, Value};
use tokio_postgres::Client;

const CLEANUP_PRINCIPAL: &str = "media.staged_images.cleanup";
const CLEANUP_BATCH: i64 = 500;

#[derive(Clone, Copy)]
enum QueueKind {
    Staged,
    Retired,
}

enum BatchStep {
    Skip,
    Unqueued,
    Removed((String, String)),
}

impl Media {
    async fn require_live_tenant(&self, db: &Db, tenant: i64) -> Result<()> {
        let client = db.get().await?;
        let live = client
            .query_opt(
                "SELECT 1 FROM tenants WHERE id=$1 AND deleted_at IS NULL",
                &[&tenant],
            )
            .await?;
        if live.is_none() {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Remove one tenant's expired staged images (not under a legal hold),
    /// releasing any idle pooled connection before removing each batch's files
    /// off-connection. Attributed to system principal
    /// `media.staged_images.cleanup`.
    pub async fn cleanup_staged_images(&self, db: &mut Db, tenant: i64) -> Result<Cleanup> {
        self.require_live_tenant(db, tenant).await?;
        self.cleanup_staged_images_for(db, tenant, None).await
    }

    /// Remove one tenant's retired slot images whose `delete_after` grace
    /// period has elapsed (not under a legal hold and with zero remaining slot
    /// references), releasing any idle pooled connection before removing each
    /// batch's files off-connection. Attributed to system principal
    /// `media.staged_images.cleanup`.
    pub async fn cleanup_retired_images(&self, db: &mut Db, tenant: i64) -> Result<Cleanup> {
        self.require_live_tenant(db, tenant).await?;
        self.cleanup_retired_images_for(db, tenant, None).await
    }

    pub(super) async fn cleanup_staged_images_for(
        &self,
        db: &mut Db,
        tenant: i64,
        uploader: Option<i64>,
    ) -> Result<Cleanup> {
        self.cleanup_queue(db, tenant, uploader, QueueKind::Staged)
            .await
    }

    pub(super) async fn cleanup_retired_images_for(
        &self,
        db: &mut Db,
        tenant: i64,
        uploader: Option<i64>,
    ) -> Result<Cleanup> {
        self.cleanup_queue(db, tenant, uploader, QueueKind::Retired)
            .await
    }

    async fn cleanup_queue(
        &self,
        db: &mut Db,
        tenant: i64,
        uploader: Option<i64>,
        kind: QueueKind,
    ) -> Result<Cleanup> {
        let query = match kind {
            QueueKind::Staged => {
                "SELECT media_asset_id FROM base_media_staged_images \
                 WHERE tenant_id=$1 AND expires_at <= now() AND media_asset_id > $2 \
                 AND ($3::bigint IS NULL OR uploaded_by_id=$3) \
                 ORDER BY media_asset_id LIMIT $4"
            }
            QueueKind::Retired => {
                "SELECT media_asset_id FROM base_media_retired_images \
                 WHERE tenant_id=$1 AND delete_after <= now() AND media_asset_id > $2 \
                 AND ($3::bigint IS NULL OR uploaded_by_id=$3) \
                 ORDER BY media_asset_id LIMIT $4"
            }
        };
        let mut state = StagedCleanupState::default();
        let mut after = 0_i64;
        loop {
            state.files.clear();
            state.clean = true;
            let batch = async {
                let client = db.get_mut().await?;
                let candidates: Vec<i64> = client
                    .query(query, &[&tenant, &after, &uploader, &CLEANUP_BATCH])
                    .await?
                    .into_iter()
                    .map(|row| row.get(0))
                    .collect();
                let Some(&last) = candidates.last() else {
                    return Ok::<Option<StagedBatchOutcome>, Error>(None);
                };
                after = last;
                let roots = self.disks(&**client).await;
                let (holds, mut hold_guard) = match RecordHolds::acquire(client, tenant).await {
                    Ok(acquired) => acquired,
                    Err(error) => {
                        state.clean = false;
                        return Err(error.into());
                    }
                };
                let mut removed = self
                    .remove_image_batch(
                        hold_guard.client(),
                        tenant,
                        &candidates,
                        &holds,
                        kind,
                        &mut state,
                    )
                    .await;
                if state.clean {
                    if let Err(error) = hold_guard.release().await {
                        state.clean = false;
                        if removed.is_ok() {
                            removed = Err(error.into());
                        }
                    }
                }
                Ok(Some(StagedBatchOutcome {
                    len: candidates.len() as i64,
                    removed,
                    roots,
                }))
            }
            .await;
            if state.clean {
                release_if_idle(db);
            } else {
                db.discard();
            }
            let Some(outcome) = batch? else {
                break;
            };
            if !state.files.is_empty() {
                match outcome.roots {
                    Ok(roots) => {
                        for (disk, key) in &state.files {
                            if storage::delete(&roots, disk, key).await.is_err() {
                                state.report.file_failures += 1;
                            }
                        }
                    }
                    Err(_) => {
                        state.report.file_failures += state.files.len() as u64;
                    }
                }
            }
            outcome.removed?;
            if outcome.len < CLEANUP_BATCH {
                break;
            }
        }
        Ok(state.report)
    }

    async fn remove_image_batch(
        &self,
        client: &mut Client,
        tenant: i64,
        candidates: &[i64],
        holds: &RecordHolds,
        kind: QueueKind,
        state: &mut StagedCleanupState,
    ) -> Result<()> {
        let held_assets = holds.records(&*client, ASSET_KIND, candidates).await?;
        for &asset_id in candidates {
            if held_assets.contains_key(&asset_id) {
                continue;
            }
            let context = Context::system(tenant, CLEANUP_PRINCIPAL, "media.image.cleanup");
            let mut tx = self.boundary.begin(client, context).await?;
            state.clean = false;
            let step = async {
                // Canonical lock order: tenant image lock -> base_media_assets -> queue row.
                lock_tenant_images(tx.sql(), tenant).await?;
                let Some(row) = tx
                    .sql()
                    .query_opt(
                        &format!(
                            "SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 FOR UPDATE"
                        ),
                        &[&asset_id, &tenant],
                    )
                    .await?
                    .map(|row| stored(&row))
                else {
                    return Ok::<_, Error>(BatchStep::Skip);
                };
                match kind {
                    QueueKind::Staged => {
                        if !row.private {
                            return Ok(BatchStep::Skip);
                        }
                        let expired = tx
                            .sql()
                            .query_opt(
                                "SELECT 1 FROM base_media_staged_images \
                                 WHERE media_asset_id=$1 AND tenant_id=$2 AND expires_at <= now() FOR UPDATE",
                                &[&asset_id, &tenant],
                            )
                            .await?
                            .is_some();
                        if !expired {
                            return Ok(BatchStep::Skip);
                        }
                    }
                    QueueKind::Retired => {
                        let due = tx
                            .sql()
                            .query_opt(
                                "SELECT 1 FROM base_media_retired_images \
                                 WHERE media_asset_id=$1 AND tenant_id=$2 AND delete_after <= now() FOR UPDATE",
                                &[&asset_id, &tenant],
                            )
                            .await?
                            .is_some();
                        if !due {
                            return Ok(BatchStep::Skip);
                        }
                        let still_referenced = tx
                            .sql()
                            .query_opt(
                                "SELECT 1 WHERE EXISTS (SELECT 1 FROM base_media_image_slots WHERE tenant_id=$1 AND media_asset_id=$2) \
                                 OR EXISTS (SELECT 1 FROM base_media_staged_images WHERE tenant_id=$1 AND media_asset_id=$2) \
                                 OR EXISTS (SELECT 1 FROM base_media_assets WHERE parent_id=$2) \
                                 OR EXISTS (SELECT 1 FROM base_media_attachments WHERE media_asset_id=$2)",
                                &[&tenant, &asset_id],
                            )
                            .await?
                            .is_some();
                        let owner_live = !owner_referenced_assets(tx.sql(), tenant, &[asset_id])
                            .await?
                            .is_empty();
                        if still_referenced || owner_live {
                            // Remove the stale retirement entry while keeping the asset row and file intact.
                            tx.sql()
                                .execute(
                                    "DELETE FROM base_media_retired_images WHERE media_asset_id=$1 AND tenant_id=$2",
                                    &[&asset_id, &tenant],
                                )
                                .await?;
                            return Ok(BatchStep::Unqueued);
                        }
                    }
                }
                let old = audit(&row);
                let (disk, key) = (row.disk, row.key);
                let delete_queue = match kind {
                    QueueKind::Staged => {
                        "DELETE FROM base_media_staged_images WHERE media_asset_id=$1 AND tenant_id=$2"
                    }
                    QueueKind::Retired => {
                        "DELETE FROM base_media_retired_images WHERE media_asset_id=$1 AND tenant_id=$2"
                    }
                };
                let file = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            sql.execute(delete_queue, &[&asset_id, &tenant]).await?;
                            sql.execute(
                                "DELETE FROM base_media_assets WHERE id=$1 AND tenant_id=$2",
                                &[&asset_id, &tenant],
                            )
                            .await?;
                            let change = Change {
                                kind: "base/media/asset".into(),
                                id: asset_id,
                                old,
                                new: json!({}),
                            };
                            Ok(((disk, key), vec![change]))
                        })
                    })
                    .await?;
                Ok(BatchStep::Removed(file))
            }
            .await;
            match step {
                Ok(BatchStep::Removed(file)) => {
                    tx.commit().await?;
                    state.clean = true;
                    state.report.removed += 1;
                    state.files.push(file);
                }
                Ok(BatchStep::Unqueued) => {
                    tx.commit().await?;
                    state.clean = true;
                }
                Ok(BatchStep::Skip) => {
                    tx.rollback().await?;
                    state.clean = true;
                }
                Err(error) => {
                    if tx.rollback().await.is_ok() {
                        state.clean = true;
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct StagedCleanupState {
    report: Cleanup,
    files: Vec<(String, String)>,
    clean: bool,
}

struct StagedBatchOutcome {
    len: i64,
    removed: Result<()>,
    roots: Result<Value>,
}
