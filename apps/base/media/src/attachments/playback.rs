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
use crate::{release_if_idle, ByteRange, Error, FileStream, Media, Part, Result};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_postgres::GenericClient;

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
/// claim the same window.
async fn claim(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    public_id: &str,
    whole: bool,
) -> Result<bool> {
    let reader = reader_key(scope);
    let claimed = client
        .query_opt(
            "INSERT INTO base_media_playback_windows AS w (tenant_id, attachment_public_id, reader, recorded_at) \
             VALUES ($1, $2, $3, now()) \
             ON CONFLICT (tenant_id, attachment_public_id, reader) DO UPDATE SET recorded_at = now() \
             WHERE $4 OR w.recorded_at <= now() - make_interval(secs => $5) \
             RETURNING 1",
            &[&scope.tenant(), &public_id, &reader, &whole, &WINDOW_SECONDS],
        )
        .await?
        .is_some();
    if claimed {
        // Windows that ended are of no use: keep one file's rows to its live readers.
        client
            .execute(
                "DELETE FROM base_media_playback_windows WHERE tenant_id=$1 AND attachment_public_id=$2 \
                 AND recorded_at <= now() - make_interval(secs => $3)",
                &[&scope.tenant(), &public_id, &WINDOW_SECONDS],
            )
            .await?;
    }
    Ok(claimed)
}

impl Media {
    /// [`Media::download_attachment`] opened for the Web host to send as it
    /// reads: releases the pooled checkout before opening storage, then
    /// rechecks live owner permission and scan state and records the audit
    /// action before returning the stream (`Busy` when no stream slot is free).
    pub async fn open_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        public_id: &str,
    ) -> Result<FileStream> {
        self.open_attachment_range(db, scope, public_id, None).await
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
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let (current, mut trail) = self.downloadable(&**client, scope, public_id).await?;
            if current.asset.id != asset.asset.id
                || current.disk != asset.disk
                || current.key != asset.key
            {
                return Err(Error::NotFound);
            }
            let record = match file.as_ref().map(|file| file.part) {
                Some(Part::Whole) => claim(&**client, scope, public_id, true).await?,
                Some(Part::Range { first, last, size }) => {
                    trail["range"] = json!(format!("{first}-{last}/{size}"));
                    claim(&**client, scope, public_id, false).await?
                }
                Some(Part::Unsatisfiable { .. }) | None => false,
            };
            if record {
                audit_download(&**client, scope, DOWNLOADED, trail).await?;
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }
}
