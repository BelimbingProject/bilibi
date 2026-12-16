//! Bounded expired-stage cleanup for AI Connect image uploads: removes expired
//! `base_media_staged_images` and their private `base_media_assets` rows in
//! batches (skipping held assets), releasing any idle pooled connection before
//! deleting disk files off-connection.
use crate::{
    audit, release_if_idle, storage, stored, Cleanup, Error, Media, Result, ASSET_KIND, COLUMNS,
};
use bilibi_database::{Change, Context, Db};
use bilibi_personal_data::RecordHolds;
use serde_json::{json, Value};
use tokio_postgres::Client;

const CLEANUP_PRINCIPAL: &str = "media.staged_images.cleanup";
const CLEANUP_BATCH: i64 = 500;

impl Media {
    /// Remove one tenant's expired staged images (not under a legal hold),
    /// releasing any idle pooled connection before removing each batch's files
    /// off-connection. Attributed to system principal
    /// `media.staged_images.cleanup`.
    pub async fn cleanup_staged_images(&self, db: &mut Db, tenant: i64) -> Result<Cleanup> {
        {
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
        }
        self.cleanup_staged_images_for(db, tenant, None).await
    }

    pub(super) async fn cleanup_staged_images_for(
        &self,
        db: &mut Db,
        tenant: i64,
        uploader: Option<i64>,
    ) -> Result<Cleanup> {
        let mut state = StagedCleanupState::default();
        let mut after = 0_i64;
        loop {
            state.files.clear();
            state.clean = true;
            let batch = async {
                let client = db.get_mut().await?;
                let candidates: Vec<i64> = client
                    .query(
                        "SELECT media_asset_id FROM base_media_staged_images \
                         WHERE tenant_id=$1 AND expires_at <= now() AND media_asset_id > $2 \
                         AND ($3::bigint IS NULL OR uploaded_by_id=$3) \
                         ORDER BY media_asset_id LIMIT $4",
                        &[&tenant, &after, &uploader, &CLEANUP_BATCH],
                    )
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
                    .remove_staged_batch(
                        hold_guard.client(),
                        tenant,
                        &candidates,
                        &holds,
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

    async fn remove_staged_batch(
        &self,
        client: &mut Client,
        tenant: i64,
        candidates: &[i64],
        holds: &RecordHolds,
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
                // Canonical lock order: base_media_assets before base_media_staged_images.
                let Some(row) = tx
                    .sql()
                    .query_opt(
                        &format!("SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 FOR UPDATE"),
                        &[&asset_id, &tenant],
                    )
                    .await?
                    .map(|row| stored(&row))
                else {
                    return Ok::<_, Error>(None);
                };
                if !row.private {
                    return Ok(None);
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
                    return Ok(None);
                }
                let old = audit(&row);
                let (disk, key) = (row.disk, row.key);
                let file = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            sql.execute(
                                "DELETE FROM base_media_staged_images WHERE media_asset_id=$1 AND tenant_id=$2",
                                &[&asset_id, &tenant],
                            )
                            .await?;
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
                Ok(Some(file))
            }
            .await;
            match step {
                Ok(Some(file)) => {
                    tx.commit().await?;
                    state.clean = true;
                    state.report.removed += 1;
                    state.files.push(file);
                }
                Ok(None) => {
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
