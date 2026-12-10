//! Opening a private attachment for the Web host to send, whole or as one byte
//! range (an `<audio>` player seeking in a long recording). Every request,
//! ranged or not, asks the owner before and after the file is opened and
//! audits a refusal. A delivered whole file is always recorded as
//! `media.attachment.downloaded`. One playback sends many ranged requests,
//! so a delivered range is recorded unless the same reader's delivery of
//! the same file was recorded in the last ten minutes by any server process
//! (`base_media_playback_windows`): at least one record per reader, file
//! and window, never one per seek.
use super::{audit_download, DOWNLOADED};
use crate::{release_if_idle, storage, ByteRange, Error, FileStream, Media, Part, Result};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_postgres::{Client, GenericClient};

/// How long a recorded delivery covers later ranges of the same file for the
/// same reader.
const WINDOW_SECONDS: f64 = 600.0;

/// The reader as the audit trail names it, hashed with the tenant: the
/// window table holds no person ID.
fn reader_key(scope: &Scope) -> String {
    let who = bilibi_audit::Attribution::from_scope(scope);
    let text = format!(
        "{}|{}|{}|{:?}|{:?}|{:?}",
        scope.tenant(),
        who.actor_type,
        who.actor_id,
        who.impersonator_id,
        who.system_principal,
        who.client_identity
    );
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether this delivery needs its own audit record: always for a whole file
/// (which also restarts the window), for a range only when this reader's
/// delivery of the file was not recorded in the last ten minutes by any
/// server process. One atomic upsert decides, so two processes never both
/// claim the same window. The caller records on the same transaction: a claim
/// stands only with its record.
async fn claim(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    public_id: &str,
    whole: bool,
) -> Result<bool> {
    let reader = reader_key(scope);
    Ok(client
        .query_opt(
            "INSERT INTO base_media_playback_windows AS w (tenant_id, attachment_public_id, reader, recorded_at) \
             VALUES ($1, $2, $3, now()) \
             ON CONFLICT (tenant_id, attachment_public_id, reader) DO UPDATE SET recorded_at = now() \
             WHERE $4 OR w.recorded_at <= now() - make_interval(secs => $5) \
             RETURNING 1",
            &[&scope.tenant(), &public_id, &reader, &whole, &WINDOW_SECONDS],
        )
        .await?
        .is_some())
}

impl Media {
    /// One attachment, after the subject's owner allows `Download` for this
    /// scope *now*, as a stream read from disk and never held whole: releases
    /// the pooled checkout before opening storage, then rechecks live owner
    /// permission and scan state and records the audit action before returning
    /// the stream (`Busy` when no stream slot is free).
    pub async fn open_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
    ) -> Result<FileStream> {
        self.open_attachment_range(db, scope, public_id, None).await
    }

    /// The whole file, for upload settlement only (Artifacts stores it
    /// whole); every other reader uses [`Media::open_attachment`]. Waits for
    /// one of this Media's [`crate::streams::MAX_SETTLEMENTS`] settlement
    /// slots and never a browser stream slot, so open downloads cannot fail or
    /// delay it. Keep the returned slot until the bytes are stored, so at most
    /// that many settlements hold a file at once. The same owner and scan
    /// checks as [`Media::open_attachment`], and the same download audit when
    /// the bytes are returned. `Busy` is not an answer.
    pub async fn read_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
    ) -> Result<(Vec<u8>, tokio::sync::OwnedSemaphorePermit)> {
        let (asset, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (asset, _) = self.downloadable(&**client, scope, public_id).await?;
            let roots = self.disks(&**client).await?;
            (asset, roots)
        };
        release_if_idle(db);
        let slot = self
            .settlements
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::StorageUnavailable)?;
        let bytes = match storage::open(&roots, &asset.disk, &asset.key).await? {
            Some(opened) => Some(opened.read_all().await?),
            None => None,
        };
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (current, trail) = self.downloadable(&**client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            if bytes.is_some() {
                audit_download(&**client, scope, DOWNLOADED, trail).await?;
            }
        }
        release_if_idle(db);
        Ok((bytes.ok_or(Error::StorageUnavailable)?, slot))
    }

    /// Copies the whole attachment into `writer` for upload settlement that
    /// stores it from a file, never holding it whole. Waits for a settlement
    /// slot (never a browser stream slot), and makes the same owner, scan and
    /// download-audit checks as [`Media::read_attachment`]. The caller flushes
    /// `writer`; a failure leaves a partial private file to be discarded.
    pub async fn copy_attachment_to<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
        writer: &mut W,
    ) -> Result<u64> {
        let (asset, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (asset, _) = self.downloadable(&**client, scope, public_id).await?;
            let roots = self.disks(&**client).await?;
            (asset, roots)
        };
        release_if_idle(db);
        let _slot = self
            .settlements
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::StorageUnavailable)?;
        let opened = storage::open(&roots, &asset.disk, &asset.key)
            .await?
            .ok_or(Error::StorageUnavailable)?;
        let mut reader = opened.into_reader();
        let copied = tokio::io::copy(&mut reader, writer)
            .await
            .map_err(|_| Error::StorageUnavailable)?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (current, trail) = self.downloadable(&**client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            audit_download(&**client, scope, DOWNLOADED, trail).await?;
        }
        release_if_idle(db);
        Ok(copied)
    }

    /// [`Media::open_attachment`] narrowed to one byte range, for a player that
    /// seeks. The stream's [`FileStream::part`] says what it yields: the whole
    /// file when `range` is `None`, the range's bytes, or none when the range
    /// cannot be satisfied (nothing delivered, nothing recorded). The owner is
    /// asked and a refusal audited on every call; a delivered range is recorded
    /// at most once per reader and file every ten minutes across processes.
    pub async fn open_attachment_range(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
        range: Option<ByteRange>,
    ) -> Result<FileStream> {
        let (asset, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (asset, _) = self.downloadable(&**client, scope, public_id).await?;
            let roots = self.disks(&**client).await?;
            (asset, roots)
        };
        release_if_idle(db);
        let file = match self.stream(&roots, &asset).await? {
            Some(file) => Some(file.select(range).await?),
            None => None,
        };
        {
            let client: &mut Client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let (current, mut trail) = self.downloadable(&*client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            let delivered_whole = match file.as_ref().map(|file| file.part) {
                Some(Part::Whole) => Some(true),
                Some(Part::Range { first, last, size }) => {
                    trail["range"] = json!(format!("{first}-{last}/{size}"));
                    Some(false)
                }
                Some(Part::Unsatisfiable { .. }) | None => None,
            };
            if let Some(whole) = delivered_whole {
                let tx = client.transaction().await?;
                if claim(&tx, scope, public_id, whole).await? {
                    audit_download(&tx, scope, DOWNLOADED, trail).await?;
                }
                tx.commit().await?;
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }
}
