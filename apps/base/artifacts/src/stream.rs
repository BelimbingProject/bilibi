//! Large documents without holding them in memory: a scratch file to build
//! one in, storing it from that file, and reading a stored one as a file.
use crate::{
    lifecycle::release_if_idle, storage, Artifacts, Error, Metadata, Owned, Owner, Reference,
    Result,
};
use bilibi_database::Db;
use std::sync::Arc;

impl Artifacts {
    /// An empty private file with no name, on the storage volume, to build a
    /// large document in. It is gone once the handle drops, stored or not.
    pub async fn scratch_file(&self, db: &mut Db) -> Result<std::fs::File> {
        let root = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.settings
                .get_global(&**client, "artifacts.storage_root")
                .await?
                .as_str()
                .ok_or(Error::Policy)?
                .to_owned()
        };
        release_if_idle(db);
        storage::scratch(root).await
    }
}

impl<O: Owner> Owned<'_, O> {
    /// `put` for a document already in a file: the same checks and metadata,
    /// read from the file instead of held in memory.
    pub async fn put_file(
        &self,
        db: &mut Db,
        reference: Reference,
        file: std::fs::File,
        content_type: &str,
    ) -> Result<Metadata> {
        let payload = storage::Payload::File(Arc::new(file));
        self.store(db, reference, payload, content_type, (None, None), None)
            .await
    }

    /// `put_expiring` for a document already in a file.
    pub async fn put_file_expiring(
        &self,
        db: &mut Db,
        reference: Reference,
        file: std::fs::File,
        content_type: &str,
        days: i64,
    ) -> Result<Metadata> {
        if days <= 0 {
            return Err(Error::Invalid);
        }
        let payload = storage::Payload::File(Arc::new(file));
        let policy = (None, Some(days));
        self.store(db, reference, payload, content_type, policy, None)
            .await
    }

    /// `read` as an open file: the same checks, digest verification and read
    /// audit.
    pub async fn open(&self, db: &mut Db, id: &str) -> Result<(Metadata, tokio::fs::File)> {
        self.read_in(
            db,
            false,
            id,
            None,
            &(),
            |_, _| Box::pin(async { Ok(()) }),
            storage::open_and_verify,
        )
        .await
    }
}
