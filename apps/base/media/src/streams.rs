//! Reading stored bytes back: signed single-asset links, and the two bounds
//! every read passes. A stream (the Web host's media routes) is sent as it is
//! read, never held in memory whole, and takes one of [`MAX_STREAMS`] slots or
//! is refused `Busy`. A read that needs the whole file in memory (an export,
//! a scan, an owner's own use) waits for one of [`MAX_LOADS`] slots.
use crate::{
    release_if_idle, storage, Error, FileStream, Media, Part, Result, Stored, StreamFile, EXTERNAL,
};
use bilibi_database::Db;
use serde_json::Value;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use tokio_postgres::GenericClient;

/// Files sent at once by the media routes. Each holds an open file and a
/// small buffer, no connection; one more is refused `Busy` (503).
pub(crate) const MAX_STREAMS: usize = 64;
/// Whole files in memory at once (each at most [`Media::load_bound`]); one
/// more waits its turn.
pub(crate) const MAX_LOADS: usize = 4;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
fn filename(row: &Stored) -> String {
    row.asset
        .original_filename
        .clone()
        .unwrap_or_else(|| row.key.rsplit('/').next().unwrap_or("download").into())
}

pub struct PublicAssetSource {
    roots: Value,
    row: Stored,
    streams: Arc<Semaphore>,
}

impl PublicAssetSource {
    pub async fn open(self) -> Result<FileStream> {
        let permit = self.streams.try_acquire_owned().map_err(|_| Error::Busy)?;
        let opened = storage::open(&self.roots, &self.row.disk, &self.row.key)
            .await?
            .ok_or(Error::StorageUnavailable)?;
        Ok(FileStream {
            filename: filename(&self.row),
            mime_type: self.row.asset.mime_type,
            len: opened.size(),
            part: Part::Whole,
            reader: opened.into_reader(),
            permit,
        })
    }
}

impl Media {
    /// The most a whole-file read of `row` may hold: `media.stream_max_bytes`,
    /// or the size `row` was stored with when that is larger, so lowering a
    /// setting never makes a stored file unreadable.
    pub(crate) async fn load_bound(
        &self,
        client: &(impl GenericClient + Sync),
        row: &Stored,
    ) -> Result<u64> {
        let stream_max = self
            .setting(client, "media.stream_max_bytes")
            .await?
            .as_u64()
            .ok_or(Error::InvalidRules)?;
        let stored = row
            .asset
            .file_size
            .and_then(|size| u64::try_from(size).ok());
        Ok(stream_max.max(stored.unwrap_or(0)))
    }
    /// The whole file in memory, after waiting for a load slot, without holding
    /// a database checkout. `Ok(None)` means the disk is healthy and the file is
    /// absent on disk. A file larger than `max` on disk is refused
    /// [`Error::TooLargeToLoad`] before any byte is read.
    pub(crate) async fn load(
        &self,
        roots: &Value,
        disk: &str,
        key: &str,
        max: u64,
    ) -> Result<Option<Vec<u8>>> {
        let _slot = self
            .loads
            .acquire()
            .await
            .map_err(|_| Error::StorageUnavailable)?;
        let Some(opened) = storage::open(roots, disk, key).await? else {
            return Ok(None);
        };
        if opened.size() > max {
            return Err(Error::TooLargeToLoad);
        }
        Ok(Some(opened.read_all().await?))
    }
    /// `row`'s file opened for sending, holding a stream slot and no database
    /// checkout: `Busy` when every slot is taken, `Ok(None)` when the file is
    /// absent on disk.
    pub(crate) async fn stream(&self, roots: &Value, row: &Stored) -> Result<Option<FileStream>> {
        let permit = self
            .streams
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let Some(opened) = storage::open(roots, &row.disk, &row.key).await? else {
            return Ok(None);
        };
        Ok(Some(FileStream {
            filename: filename(row),
            mime_type: row.asset.mime_type.clone(),
            len: opened.size(),
            part: Part::Whole,
            reader: opened.into_reader(),
            permit,
        }))
    }

    /// Safe HTTP(S) link for an `external` asset, else a signed stream path.
    pub async fn display_url(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &bilibi_tenancy::Scope,
        id: i64,
    ) -> Result<String> {
        let row = self.public(client, scope, id).await?;
        if row.disk == EXTERNAL {
            let url = row
                .asset
                .metadata
                .as_ref()
                .and_then(|m| m.get("public_url"))
                .and_then(Value::as_str);
            return url
                .filter(|url| safe_external_url(url))
                .map(str::to_owned)
                .ok_or(Error::InvalidExternalUrl);
        }
        self.stream_url(client, scope, id).await
    }
    /// Relative path with an expiring token. It authorizes this one public
    /// asset for its issued lifetime and is separate from private downloads.
    pub async fn stream_url(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &bilibi_tenancy::Scope,
        id: i64,
    ) -> Result<String> {
        self.tenant_stream_url(client, scope.tenant(), id).await
    }
    /// [`Media::stream_url`] for a page with no session, such as a portal
    /// sign-in card. The caller takes `tenant` from its own record (the portal
    /// site an address names), never from the request, and `id` from the same
    /// record; another tenant's asset is `NotFound`.
    pub async fn tenant_stream_url(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        id: i64,
    ) -> Result<String> {
        let row = self.public_stored(client, tenant, id).await?;
        let ttl = self
            .setting(client, "media.stream_ttl_seconds")
            .await?
            .as_u64()
            .ok_or(Error::InvalidRules)?;
        let token = self.signer.sign(id, row.tenant, now() + ttl)?;
        Ok(format!("/media/assets/{id}/stream?token={token}"))
    }
    /// The checks of the unauthenticated edge. The token alone proves
    /// permission; the row, the tenant it carries and the private-tree rule
    /// are rechecked here.
    async fn signed(
        &self,
        client: &(impl GenericClient + Sync),
        id: i64,
        token: &str,
    ) -> Result<Stored> {
        let claims = self.signer.verify(id, token, now())?;
        self.public_stored(client, claims.tenant, id).await
    }

    /// Read a public asset held by an owner that can prove the tenant and
    /// asset from its own configuration, for example an installed brand.
    /// Releases the pooled checkout before opening storage, then rechecks live
    /// state before returning the stream.
    pub async fn open_tenant_public_asset(
        &self,
        db: &mut Db,
        tenant: i64,
        id: i64,
    ) -> Result<FileStream> {
        let source = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.prepare_tenant_public_asset(&**client, tenant, id)
                .await?
        };
        release_if_idle(db);
        let file = self.stream(&source.roots, &source.row).await?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let current = self.public_stored(&**client, tenant, id).await?;
            if current.disk != source.row.disk || current.key != source.row.key {
                return Err(Error::NotFound);
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }

    pub async fn prepare_tenant_public_asset(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        id: i64,
    ) -> Result<PublicAssetSource> {
        let row = self.public_stored(client, tenant, id).await?;
        Ok(PublicAssetSource {
            roots: self.disks(client).await?,
            row,
            streams: self.streams.clone(),
        })
    }

    async fn public_stored(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        id: i64,
    ) -> Result<Stored> {
        let snapshot = self.fetch_scan_snapshot(client, tenant, id).await?;
        if self.private_tree(client, id).await? {
            return Err(Error::PrivateAsset);
        }
        if snapshot.row.disk == EXTERNAL {
            return Err(Error::SourceNotStored);
        }
        // Rechecked at every read: a link issued while the file was clean
        // stops working if it is rescanned and quarantined.
        snapshot.readable().await
    }
    /// A signed link's bytes in memory, for an owner that needs them whole
    /// (an image in a PDF). Releases the pooled checkout while waiting for a
    /// load slot and reading storage, then rechecks token expiry and live
    /// state before returning bytes.
    pub async fn read_signed_asset(&self, db: &mut Db, id: i64, token: &str) -> Result<StreamFile> {
        let claims = self.signer.verify(id, token, now())?;
        let (row, roots, max) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let row = self.public_stored(&**client, claims.tenant, id).await?;
            let roots = self.disks(&**client).await?;
            let max = self.load_bound(&**client, &row).await?;
            (row, roots, max)
        };
        release_if_idle(db);
        let bytes = self.load(&roots, &row.disk, &row.key, max).await?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let current = self.signed(&**client, id, token).await?;
            if current.disk != row.disk || current.key != row.key {
                return Err(Error::NotFound);
            }
        }
        release_if_idle(db);
        let bytes = bytes.ok_or(Error::StorageUnavailable)?;
        Ok(StreamFile {
            bytes,
            filename: filename(&row),
            mime_type: row.asset.mime_type,
        })
    }
    /// A signed link's file opened for the Web host's stream route: separates
    /// authorized setup from opening storage so no pooled connection is held
    /// across disk I/O, then rechecks token expiry and live state before
    /// returning the stream. `Busy` when every stream slot is taken.
    pub async fn open_signed_asset(&self, db: &mut Db, id: i64, token: &str) -> Result<FileStream> {
        let claims = self.signer.verify(id, token, now())?;
        let (row, roots) = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let row = self.public_stored(&**client, claims.tenant, id).await?;
            let roots = self.disks(&**client).await?;
            (row, roots)
        };
        release_if_idle(db);
        let file = self.stream(&roots, &row).await?;
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let current = self.signed(&**client, id, token).await?;
            if current.disk != row.disk || current.key != row.key {
                return Err(Error::NotFound);
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }
}

fn safe_external_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    url.len() <= 2048
        && !authority.is_empty()
        && !authority.contains('@')
        && url.bytes().all(|b| b.is_ascii_graphic())
}
