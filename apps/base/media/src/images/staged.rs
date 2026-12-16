//! Staged AI Connect image lifecycle: private unservable staging, request-key
//! idempotency, uploader/tenant caps, transactional claim on destination save,
//! and bounded expired-stage cleanup.
use super::{refusal, ImageOwner, ImageRules};
use crate::{
    audit, public_image_rules, release_if_idle, scan, storage, stored, upload, Asset, Error, Media,
    NewAsset, Placement, Result, COLUMNS, EXTERNAL,
};
use bilibi_agent_api::plans::PlanAuthority;
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_tenancy::{Impersonator, Scope};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio_postgres::GenericClient;

/// How long an unclaimed staged upload stays valid before cleanup removes it.
pub const STAGED_IMAGE_TTL: Duration = Duration::from_secs(3600);
/// Pending staged uploads one uploader may hold in a tenant at once.
pub const MAX_STAGED_PER_UPLOADER: i64 = 10;
/// Pending staged uploads a tenant may hold across all uploaders at once.
pub const MAX_STAGED_PER_TENANT: i64 = 30;

/// What a destination save expects when checking or claiming an image asset.
#[derive(Clone, Copy, Debug)]
pub struct ImageClaim<'a> {
    pub kind: &'a str,
    pub target_key: &'a str,
    pub rules: ImageRules,
}

pub(super) struct StagedImage {
    pub asset: Asset,
    pub expires_at: String,
}

pub(super) struct InspectedImage {
    pub mime_type: String,
    pub reused_asset_id: Option<i64>,
}

struct ExistingStage {
    asset_id: i64,
    content_sha256: String,
    live: bool,
    expires_at: i64,
}

pub(super) struct InspectRequest<'a> {
    pub rules: ImageRules,
    pub kind: &'a str,
    pub target_key: &'a str,
    pub request_key: &'a str,
    pub content_sha256: &'a str,
}

pub(super) struct StageRequest<'a> {
    pub authority: &'a dyn PlanAuthority,
    pub owner: &'a dyn ImageOwner,
    pub target: &'a Value,
    pub kind: &'a str,
    pub target_key: &'a str,
    pub request_key: &'a str,
    pub content_sha256: &'a str,
    pub rules: ImageRules,
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn format_epoch(secs: i64) -> Result<String> {
    jiff::Timestamp::from_second(secs)
        .map(|ts| ts.to_string())
        .map_err(|_| Error::InvalidAsset)
}

async fn existing_staged(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
    kind: &str,
    target_key: &str,
    request_key: &str,
) -> Result<Option<ExistingStage>> {
    let row = client
        .query_opt(
            "SELECT media_asset_id, content_sha256, (expires_at > now()) AS live, \
             floor(extract(epoch FROM expires_at))::bigint AS expires_at \
             FROM base_media_staged_images \
             WHERE tenant_id=$1 AND uploaded_by_id=$2 AND destination_kind=$3 AND target_key=$4 AND request_key=$5",
            &[&tenant, &user, &kind, &target_key, &request_key],
        )
        .await?;
    Ok(row.map(|row| ExistingStage {
        asset_id: row.get("media_asset_id"),
        content_sha256: row.get("content_sha256"),
        live: row.get("live"),
        expires_at: row.get("expires_at"),
    }))
}

async fn staged_counts(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
    live_only: bool,
) -> Result<(i64, i64)> {
    let sql = if live_only {
        "SELECT count(*) FILTER (WHERE uploaded_by_id=$2), count(*) \
         FROM base_media_staged_images WHERE tenant_id=$1 AND expires_at > now()"
    } else {
        "SELECT count(*) FILTER (WHERE uploaded_by_id=$2), count(*) \
         FROM base_media_staged_images WHERE tenant_id=$1"
    };
    let row = client.query_one(sql, &[&tenant, &user]).await?;
    Ok((row.get(0), row.get(1)))
}

fn check_asset_rules(row: &crate::Stored, rules: ImageRules) -> Result<()> {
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

impl Media {
    /// Read-only dry-run check for `base.media.image.upload`: inspects size and
    /// libmagic type off-connection, then checks request-key conflict/reuse and
    /// pending staging caps without writing to disk or the database.
    pub(super) async fn inspect_staged_image(
        &self,
        db: &mut Db,
        scope: &Scope,
        file: &upload::Upload,
        req: InspectRequest<'_>,
    ) -> Result<InspectedImage> {
        if scope.user() <= 0 {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        storage::validate_key(req.rules.directory)?;
        if req.target_key.len() > 512 {
            return Err(Error::InvalidRules);
        }
        let (limit, types) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.limits(&**client).await?
        };
        release_if_idle(db);
        let inspected = upload::inspect(
            file,
            false,
            &public_image_rules(req.rules.max_bytes, req.rules.types.mime_types()),
            upload::Limits {
                max_bytes: limit,
                attachment_types: &types,
            },
        )
        .await?;
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        if let Some(existing) = existing_staged(
            &**client,
            scope.tenant(),
            scope.user(),
            req.kind,
            req.target_key,
            req.request_key,
        )
        .await?
        {
            if existing.live {
                if existing.content_sha256 == req.content_sha256 {
                    return Ok(InspectedImage {
                        mime_type: inspected.mime_type,
                        reused_asset_id: Some(existing.asset_id),
                    });
                }
                return Err(Error::RequestKeyConflict);
            }
        }
        let (uploader_live, tenant_live) =
            staged_counts(&**client, scope.tenant(), scope.user(), true).await?;
        if uploader_live >= MAX_STAGED_PER_UPLOADER || tenant_live >= MAX_STAGED_PER_TENANT {
            return Err(Error::TooManyStagedImages);
        }
        Ok(InspectedImage {
            mime_type: inspected.mime_type,
            reused_asset_id: None,
        })
    }

    /// Stage an image upload privately for one destination: idempotent by
    /// `request_key`, bounded per uploader and per tenant with opportunistic
    /// expired-stage cleanup, and serialized per tenant under a transaction
    /// advisory lock.
    pub(super) async fn stage_image(
        &self,
        db: &mut Db,
        scope: &Scope,
        req: StageRequest<'_>,
        file: upload::Upload,
    ) -> bilibi_agent_api::Result<StagedImage> {
        let map_err = |error: Error| refusal(error, &req.rules);
        if scope.user() <= 0 {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        storage::validate_key(req.rules.directory).map_err(map_err)?;
        if req.target_key.len() > 512 {
            return Err(map_err(Error::InvalidRules));
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let (disk, limit, types, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let disk = self
                .setting(&**client, "media.attachment_disk")
                .await
                .map_err(map_err)?
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| map_err(Error::StorageNotConfigured))?;
            self.initial_state(&**client, &disk)
                .await
                .map_err(map_err)?;
            let (limit, types) = self.limits(&**client).await.map_err(map_err)?;
            let roots = self.disks(&**client).await.map_err(map_err)?;
            (disk, limit, types, roots)
        };
        release_if_idle(db);
        let inspected = upload::inspect(
            &file,
            false,
            &public_image_rules(req.rules.max_bytes, req.rules.types.mime_types()),
            upload::Limits {
                max_bytes: limit,
                attachment_types: &types,
            },
        )
        .await
        .map_err(map_err)?;

        // Check existing request_key before any disk write.
        let mut sweep_uploader = false;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            if let Some(existing) = existing_staged(
                &**client,
                tenant,
                user,
                req.kind,
                req.target_key,
                req.request_key,
            )
            .await
            .map_err(map_err)?
            {
                if existing.live {
                    if existing.content_sha256 == req.content_sha256 {
                        let stored = self
                            .fetch(&**client, tenant, existing.asset_id)
                            .await
                            .map_err(map_err)?;
                        return Ok(StagedImage {
                            asset: stored.asset,
                            expires_at: format_epoch(existing.expires_at).map_err(map_err)?,
                        });
                    }
                    return Err(map_err(Error::RequestKeyConflict));
                }
                sweep_uploader = true;
            }
        }
        if sweep_uploader {
            self.cleanup_staged_images_for(db, tenant, Some(user))
                .await
                .map_err(map_err)?;
        }

        // Enforce caps before disk I/O, sweeping expired rows opportunistically.
        self.ensure_staging_room(db, tenant, user, &req.rules)
            .await?;
        release_if_idle(db);

        let key = format!(
            "tenants/{tenant}/{}/{}",
            req.rules.directory,
            uuid::Uuid::new_v4()
        );
        storage::write(&roots, &disk, &key, &file.bytes)
            .await
            .map_err(map_err)?;

        let mut committing = false;
        let mut reused = false;
        let mut tx_clean = true;
        let result: bilibi_agent_api::Result<StagedImage> = async {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self
                .boundary
                .begin(client, scope.mutation_context("media.image.stage"))
                .await?;
            tx_clean = false;
            let step: bilibi_agent_api::Result<(StagedImage, bool)> = async {
                let verified = self.reprove_stage_scope(tx.sql(), scope, req.authority).await?;
                let live_rules = req.owner.rules(tx.sql(), &verified, req.target).await?;
                let map_live = |error: Error| refusal(error, &live_rules);
                if live_rules.directory != req.rules.directory {
                    return Err(map_live(Error::InvalidRules));
                }
                if !live_rules
                    .types
                    .mime_types()
                    .contains(&inspected.mime_type.as_str())
                {
                    return Err(map_live(Error::DisallowedType));
                }
                if !u64::try_from(inspected.size)
                    .is_ok_and(|bytes| (1..=live_rules.max_bytes).contains(&bytes))
                {
                    return Err(map_live(Error::InvalidSize));
                }
                tx.sql()
                    .execute(
                        "SELECT pg_advisory_xact_lock(hashtextextended('base_media_staged_images', $1))",
                        &[&tenant],
                    )
                    .await
                    .map_err(|error| map_live(error.into()))?;
                if let Some(existing) = existing_staged(
                    tx.sql(),
                    tenant,
                    user,
                    req.kind,
                    req.target_key,
                    req.request_key,
                )
                .await
                .map_err(map_live)?
                {
                    if existing.live {
                        if existing.content_sha256 == req.content_sha256 {
                            let stored = self
                                .fetch(tx.sql(), tenant, existing.asset_id)
                                .await
                                .map_err(map_live)?;
                            return Ok((
                                StagedImage {
                                    asset: stored.asset,
                                    expires_at: format_epoch(existing.expires_at)
                                        .map_err(map_live)?,
                                },
                                true,
                            ));
                        }
                        return Err(map_live(Error::RequestKeyConflict));
                    }
                    return Err(map_live(Error::Held));
                }
                let (uploader_live, tenant_live) = staged_counts(tx.sql(), tenant, user, true)
                    .await
                    .map_err(map_live)?;
                if uploader_live >= MAX_STAGED_PER_UPLOADER || tenant_live >= MAX_STAGED_PER_TENANT
                {
                    return Err(map_live(Error::TooManyStagedImages));
                }
                let asset = self
                    .register_original(
                        &mut tx,
                        &verified,
                        Placement {
                            disk: &disk,
                            key: &key,
                        },
                        NewAsset {
                            original_filename: Some(inspected.filename),
                            mime_type: Some(inspected.mime_type),
                            file_size: Some(inspected.size),
                            metadata: None,
                            private: true,
                        },
                    )
                    .await
                    .map_err(map_live)?;
                let ttl_secs = STAGED_IMAGE_TTL.as_secs_f64();
                let expires_secs: i64 = tx
                    .sql()
                    .query_one(
                        "INSERT INTO base_media_staged_images \
                         (media_asset_id, tenant_id, uploaded_by_id, destination_kind, target_key, request_key, content_sha256, expires_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8)) \
                         RETURNING floor(extract(epoch FROM expires_at))::bigint",
                        &[
                            &asset.id,
                            &tenant,
                            &user,
                            &req.kind,
                            &req.target_key,
                            &req.request_key,
                            &req.content_sha256,
                            &ttl_secs,
                        ],
                    )
                    .await
                    .map_err(|error| map_live(error.into()))?
                    .get(0);
                Ok((
                    StagedImage {
                        asset,
                        expires_at: format_epoch(expires_secs).map_err(map_live)?,
                    },
                    false,
                ))
            }
            .await;
            match step {
                Ok((staged, true)) => {
                    reused = true;
                    if tx.rollback().await.is_ok() {
                        tx_clean = true;
                    }
                    Ok(staged)
                }
                Ok((staged, false)) => {
                    committing = true;
                    tx.commit().await?;
                    tx_clean = true;
                    Ok(staged)
                }
                Err(error) => {
                    if tx.rollback().await.is_ok() {
                        tx_clean = true;
                    }
                    Err(error)
                }
            }
        }
        .await;
        if tx_clean {
            release_if_idle(db);
        } else {
            db.discard();
        }
        if (result.is_err() || reused) && !committing {
            let _ = storage::delete(&roots, &disk, &key).await;
        }
        result
    }

    async fn reprove_stage_scope(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
    ) -> bilibi_agent_api::Result<Scope> {
        let mut verified = authority.verify(tx).await?.scope;
        if verified.agent().is_some() && verified.current_company() != scope.current_company() {
            let company = scope
                .current_company()
                .ok_or(bilibi_database::Error::Unauthorized)?;
            verified = self
                .authentication
                .reprove_work_company(tx, &verified, company)
                .await?;
        }
        let connection = |s: &Scope| s.agent().map(|agent| agent.connection());
        if verified.tenant() != scope.tenant()
            || verified.user() != scope.user()
            || verified.impersonator().map(Impersonator::user)
                != scope.impersonator().map(Impersonator::user)
            || verified.current_company() != scope.current_company()
            || connection(&verified) != connection(scope)
            || verified.actor().person() != scope.actor().person()
            || verified.actor().organisation() != scope.actor().organisation()
            || verified.actor().affiliation() != scope.actor().affiliation()
            || verified.agent().map(|agent| agent.permission())
                != scope.agent().map(|agent| agent.permission())
        {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        Ok(verified)
    }

    async fn ensure_staging_room(
        &self,
        db: &mut Db,
        tenant: i64,
        user: i64,
        rules: &ImageRules,
    ) -> bilibi_agent_api::Result<()> {
        let map_err = |error: Error| refusal(error, rules);
        let (mut uploader_count, mut tenant_count) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            staged_counts(&**client, tenant, user, false)
                .await
                .map_err(map_err)?
        };
        if uploader_count >= MAX_STAGED_PER_UPLOADER {
            self.cleanup_staged_images_for(db, tenant, Some(user))
                .await
                .map_err(map_err)?;
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            (uploader_count, tenant_count) = staged_counts(&**client, tenant, user, false)
                .await
                .map_err(map_err)?;
        }
        if tenant_count >= MAX_STAGED_PER_TENANT {
            self.cleanup_staged_images_for(db, tenant, None)
                .await
                .map_err(map_err)?;
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            (uploader_count, tenant_count) = staged_counts(&**client, tenant, user, false)
                .await
                .map_err(map_err)?;
        }
        if uploader_count >= MAX_STAGED_PER_UPLOADER || tenant_count >= MAX_STAGED_PER_TENANT {
            return Err(map_err(Error::TooManyStagedImages));
        }
        Ok(())
    }

    /// Confirms inside `commit_prepared` that a staged upload still exists,
    /// matches this uploader and destination, and has not expired.
    pub(super) async fn confirm_staged_image(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        asset_id: i64,
        kind: &str,
        target_key: &str,
    ) -> Result<String> {
        if scope.user() <= 0 {
            return Err(Error::NotFound);
        }
        let row = client
            .query_opt(
                "SELECT floor(extract(epoch FROM expires_at))::bigint AS expires_at \
                 FROM base_media_staged_images \
                 WHERE media_asset_id=$1 AND tenant_id=$2 AND uploaded_by_id=$3 \
                 AND destination_kind=$4 AND target_key=$5 AND expires_at > now()",
                &[
                    &asset_id,
                    &scope.tenant(),
                    &scope.user(),
                    &kind,
                    &target_key,
                ],
            )
            .await?
            .ok_or(Error::NotFound)?;
        format_epoch(row.get("expires_at"))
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
    /// staging row, if staged), verifies `claim`, and promotes a staged upload
    /// by deleting its staging row and setting `private = false` with an
    /// audited `base/media/asset` change inside the caller's transaction.
    pub async fn claim_image(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        asset_id: i64,
        claim: ImageClaim<'_>,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let row = tx
            .sql()
            .query_opt(
                &format!("SELECT {COLUMNS} FROM base_media_assets WHERE id=$1 AND tenant_id=$2 FOR UPDATE"),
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
                            &format!("UPDATE base_media_assets SET private=false, updated_at=now() WHERE id=$1 AND tenant_id=$2 AND private=true RETURNING {COLUMNS}"),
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
            return Ok(());
        }
        if self.private_tree(tx.sql(), asset_id).await? {
            return Err(Error::PrivateAsset);
        }
        Ok(())
    }
}
