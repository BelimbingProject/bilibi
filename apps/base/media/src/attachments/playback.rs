//! Opening a private attachment for the Web host to send, whole or as one byte
//! range (an `<audio>` player seeking in a long recording). Every request,
//! ranged or not, asks the owner before and after the file is opened and
//! audits a refusal. A delivered whole file is always recorded as
//! `media.attachment.downloaded`. One playback sends many ranged requests,
//! so a delivered range is recorded unless the same reader's delivery of
//! the same file was recorded in the last [`WINDOW`] by this process: at
//! least one record per reader, file and window, never one per seek.
use super::{audit_download, DOWNLOADED};
use crate::{release_if_idle, ByteRange, Error, FileStream, Media, Part, Result};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a recorded delivery covers later ranges of the same file for the
/// same reader.
const WINDOW: Duration = Duration::from_secs(600);
/// Readers and files remembered at once. When full of live entries it starts
/// again empty, which records more, never less.
const MAX_REMEMBERED: usize = 10_000;

/// When this process last recorded each reader's delivery of each file.
#[derive(Default)]
pub(crate) struct Playbacks {
    recorded: Mutex<HashMap<String, Instant>>,
}
impl Playbacks {
    fn recorded(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Whether a range delivered to this reader now needs its own record.
    fn due(&self, key: &str) -> bool {
        self.recorded()
            .get(key)
            .is_none_or(|at| at.elapsed() >= WINDOW)
    }
    /// A delivery was recorded just now.
    fn noted(&self, key: String) {
        let mut recorded = self.recorded();
        if recorded.len() >= MAX_REMEMBERED {
            recorded.retain(|_, at| at.elapsed() < WINDOW);
            if recorded.len() >= MAX_REMEMBERED {
                recorded.clear();
            }
        }
        recorded.insert(key, Instant::now());
    }
}

/// The reader as the audit trail names it, and the file.
fn reader_key(scope: &Scope, public_id: &str) -> String {
    let who = bilibi_audit::Attribution::from_scope(scope);
    format!(
        "{}|{public_id}|{}|{}|{:?}|{:?}|{:?}",
        scope.tenant(),
        who.actor_type,
        who.actor_id,
        who.impersonator_id,
        who.system_principal,
        who.client_identity
    )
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
    /// at most once per reader and file every ten minutes per process.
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
            let key = reader_key(scope, public_id);
            let record = match file.as_ref().map(|file| file.part) {
                Some(Part::Whole) => true,
                Some(Part::Range { first, last, size }) => {
                    trail["range"] = json!(format!("{first}-{last}/{size}"));
                    self.playbacks.due(&key)
                }
                Some(Part::Unsatisfiable { .. }) | None => false,
            };
            if record {
                audit_download(&**client, scope, DOWNLOADED, trail).await?;
                self.playbacks.noted(key);
            }
        }
        release_if_idle(db);
        file.ok_or(Error::StorageUnavailable)
    }
}
