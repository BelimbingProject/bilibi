//! Off-connection storage lifecycle: reserve, stage, publish, read, delete,
//! cleanup and recovery. Every blocking disk operation runs outside a pooled
//! database checkout (`release_if_idle`), and every final read/publish
//! transaction locks affected owner records via `Owner::lock_for` before
//! locking `base_artifacts` rows.
use crate::{
    bounded, evidence, storage, stored, Document, Error, Metadata, Operation, Owned, Owner,
    Recovery, Reference, Result, Retention, Stored, COLUMNS,
};
use bilibi_database::{Change, Db, MutationTransaction};
use serde_json::{json, Value};
use std::{any::type_name, future::Future};
use tokio_postgres::GenericClient;

/// Release the pooled connection unless the caller marked session state
/// (such as a session advisory lock held across a privacy erasure step).
pub(crate) fn release_if_idle(db: &mut Db) {
    if !db.has_session_state() {
        db.release();
    }
}

fn sorted_refs(target: &Reference, source: Option<&Metadata>) -> Vec<Reference> {
    let mut refs = vec![target.clone()];
    if let Some(source) = source {
        if source.reference != *target {
            refs.push(source.reference.clone());
            refs.sort_by(|a, b| (&a.subject, &a.kind).cmp(&(&b.subject, &b.kind)));
        }
    }
    refs
}

impl crate::Artifacts {
    pub async fn max_bytes(&self, client: &(impl GenericClient + Sync)) -> Result<u64> {
        self.settings
            .get_global(client, "artifacts.max_bytes")
            .await?
            .as_u64()
            .ok_or(Error::Policy)
            .map(|bytes| bytes.min(storage::MAX_BYTES as u64))
    }
}

impl<O: Owner> Owned<'_, O> {
    async fn storage_policy(
        &self,
        client: &(impl GenericClient + Sync),
        expiry_days: Option<i64>,
    ) -> Result<(String, i64, u64)> {
        let root = self
            .store
            .settings
            .get_global(client, "artifacts.storage_root")
            .await?
            .as_str()
            .ok_or(Error::Policy)?
            .to_owned();
        let days = self
            .store
            .settings
            .get_global(client, "artifacts.retention_days")
            .await?
            .as_i64()
            .filter(|d| *d > 0 && *d <= 36500)
            .ok_or(Error::Policy)?;
        let days = expiry_days.map_or(days, |shorter| shorter.min(days));
        let max = self.store.max_bytes(client).await?;
        Ok((root, days, max))
    }

    async fn lookup_reference(&self, db: &Db, id: &str) -> Result<Option<Reference>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let row = client
            .query_opt(
                "SELECT subject,kind FROM base_artifacts WHERE public_id=$1 AND tenant_id=$2 AND company_id=$3 AND owner_id=$4 AND owner_adapter=$5",
                &[
                    &id,
                    &self.scope.tenant(),
                    &self.company.get(),
                    &self.owner.owner_id(),
                    &type_name::<O>(),
                ],
            )
            .await?;
        Ok(row.map(|row| Reference {
            subject: row.get(0),
            kind: row.get(1),
        }))
    }

    /// Reserve metadata durably, stage and sync private bytes outside the DB
    /// checkout, then link and publish under the owner and row locks. A
    /// failure or ambiguous commit leaves tracked metadata; recovery never
    /// removes bytes belonging to a ready document, and a delayed or cancelled
    /// writer can never recreate a purged path.
    pub async fn put(
        &self,
        db: &mut Db,
        reference: Reference,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<Metadata> {
        self.store(
            db,
            reference,
            bytes.into(),
            content_type,
            (None, None),
            None,
        )
        .await
    }

    /// Like `put`, for a document wanted only briefly (a prepared report
    /// export, a data-subject export): it expires after `days`, never later
    /// than `artifacts.retention_days` would, so an owner can shorten a
    /// document's life but not extend it.
    pub async fn put_expiring(
        &self,
        db: &mut Db,
        reference: Reference,
        bytes: &[u8],
        content_type: &str,
        days: i64,
    ) -> Result<Metadata> {
        if days <= 0 {
            return Err(Error::Invalid);
        }
        let policy = (None, Some(days));
        self.store(db, reference, bytes.into(), content_type, policy, None)
            .await
    }

    /// Like `put`, but the document is records-grade from publication: it has a
    /// retain-until (and optionally a legal hold) instead of an expiry. The
    /// owner must also authorize `Operation::Retain`. Retention is applied in
    /// the publication transaction, so a failed upload stays an ordinary
    /// reservation that recovery can tombstone.
    pub async fn put_retained(
        &self,
        db: &mut Db,
        reference: Reference,
        bytes: &[u8],
        content_type: &str,
        retention: Retention,
    ) -> Result<Metadata> {
        retention.validate()?;
        self.store(
            db,
            reference,
            bytes.into(),
            content_type,
            (Some(retention), None),
            None,
        )
        .await
    }

    pub(crate) async fn store(
        &self,
        db: &mut Db,
        reference: Reference,
        payload: storage::Payload,
        content_type: &str,
        policy: (Option<Retention>, Option<i64>),
        source: Option<&Metadata>,
    ) -> Result<Metadata> {
        let (retention, expiry_days) = policy;
        let size = payload.len()?;
        if !bounded(&reference.subject, 255)
            || !bounded(&reference.kind, 100)
            || !bounded(content_type, 255)
            || size == 0
            || size > storage::MAX_BYTES as u64
        {
            return Err(Error::Invalid);
        }
        // Pre-flight check and policy read before touching disk.
        let mut prepared_root = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.authorize(&**client, Operation::Create, Some(&reference))
                .await?;
            if retention.is_some() {
                self.authorize(&**client, Operation::Retain, Some(&reference))
                    .await?;
            }
            let (root, _, max) = self.storage_policy(&**client, expiry_days).await?;
            if size > max {
                return Err(Error::Invalid);
            }
            root
        };
        release_if_idle(db);
        let sha256 = storage::prepare_and_hash(prepared_root.clone(), payload.clone()).await?;

        // Reserve metadata durably without doing filesystem work inside the tx.
        let byte_size = size as i64;
        let reserved = {
            let mut attempt = 0;
            loop {
                let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
                let mut tx = self.begin(client, "artifacts.reserve").await?;
                if let Some(proof) = self.creation_proof {
                    proof.verify(tx.sql()).await?;
                }

                let lock_refs = sorted_refs(&reference, source);
                self.owner
                    .lock_for(&tx, self.scope, self.company, Operation::Create, &lock_refs)
                    .await?;
                self.authorize(tx.sql(), Operation::Create, Some(&reference))
                    .await?;
                if retention.is_some() {
                    self.authorize(tx.sql(), Operation::Retain, Some(&reference))
                        .await?;
                }
                let (root, days, max) = self.storage_policy(tx.sql(), expiry_days).await?;
                if size > max {
                    tx.rollback().await?;
                    return Err(Error::Invalid);
                }
                if root != prepared_root {
                    if attempt > 0 {
                        tx.rollback().await?;
                        return Err(Error::Policy);
                    }
                    attempt += 1;
                    tx.rollback().await?;
                    release_if_idle(db);
                    storage::prepare_root(root.clone()).await?;
                    prepared_root = root;
                    continue;
                }
                let id = uuid::Uuid::new_v4().to_string();
                let row = tx
                    .sql()
                    .query_one(
                        &format!("INSERT INTO base_artifacts(public_id,tenant_id,company_id,owner_id,owner_adapter,subject,kind,content_type,byte_size,sha256,storage_root,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,clock_timestamp()+$12::bigint * interval '1 day') RETURNING {COLUMNS}"),
                        &[
                            &id,
                            &self.scope.tenant(),
                            &self.company.get(),
                            &self.owner.owner_id(),
                            &type_name::<O>(),
                            &reference.subject,
                            &reference.kind,
                            &content_type,
                            &byte_size,
                            &sha256,
                            &root,
                            &days,
                        ],
                    )
                    .await?;
                let row = stored(row);
                tx.record(Change {
                    kind: "base/artifacts.document".into(),
                    id: row.key,
                    old: Value::Null,
                    new: evidence(&row),
                })
                .await?;
                self.audit(&tx, &row, "artifacts.reserve").await?;
                tx.commit().await?;
                break row;
            }
        };
        release_if_idle(db);

        // Stage and fsync bytes to a private per-attempt file off-connection.
        let id = reserved.metadata.id.clone();
        let mut staged = storage::stage_write(reserved.root.clone(), id.clone(), payload).await?;

        // Publish under owner lock -> artifact row lock, linking the synced
        // staged file into `<root>/<id>` only while the reservation is still live.
        let lock_refs = sorted_refs(&reference, source);
        let published = async {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self.begin(client, "artifacts.publish").await?;
            let step = async {
                if let Some(proof) = self.creation_proof {
                    proof.verify(tx.sql()).await?;
                }

                self.owner
                    .lock_for(&tx, self.scope, self.company, Operation::Create, &lock_refs)
                    .await?;
                if let Some(source) = source {
                    self.check_copy_source(&tx, source).await?;
                }
                let row = self.fetch(&tx, &id).await?;
                self.authorize(tx.sql(), Operation::Create, Some(&row.metadata.reference))
                    .await?;
                if retention.is_some() {
                    self.authorize(tx.sql(), Operation::Retain, Some(&row.metadata.reference))
                        .await?;
                }
                if row.deleted || row.ready || row.expired || row.purged {
                    return Err(Error::NotFound);
                }
                storage::publish_staged(&mut staged, &row.root)?;
                let mut row = self.transition(&mut tx, &row, "ready").await?;
                if let Some(retention) = &retention {
                    row = self.retain_published(&mut tx, row, retention).await?;
                }
                self.audit(&tx, &row, "artifacts.publish").await?;
                Ok::<_, Error>(row.metadata)
            }
            .await;
            match step {
                Ok(metadata) => {
                    tx.commit().await?;
                    Ok(metadata)
                }
                Err(error) => {
                    let _ = tx.rollback().await;
                    Err(error)
                }
            }
        }
        .await;
        release_if_idle(db);

        match published {
            Ok(metadata) => {
                if let Err(error) = storage::finish_staged(staged, true).await {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "artifacts: post-commit staging cleanup failed" => "artifacts: post-commit staging cleanup failed ({})",
                        error.code()
                    );
                }
                Ok(metadata)
            }
            Err(error) => {
                let _ = storage::finish_staged(staged, false).await;
                Err(error)
            }
        }
    }

    async fn check_copy_source(
        &self,
        tx: &MutationTransaction<'_>,
        expected: &Metadata,
    ) -> Result<()> {
        let row = self.fetch(tx, &expected.id).await?;
        self.authorize(tx.sql(), Operation::Read, Some(&row.metadata.reference))
            .await?;
        if !row.readable() {
            return Err(Error::NotFound);
        }
        if row.metadata.sha256 != expected.sha256
            || row.metadata.content_type != expected.content_type
            || row.metadata.byte_size != expected.byte_size
            || row.metadata.reference.subject != expected.reference.subject
            || row.metadata.reference.kind != expected.reference.kind
        {
            return Err(Error::InvalidPdf);
        }
        Ok(())
    }

    pub async fn readable_ids(
        &self,
        client: &(impl GenericClient + Sync),
        ids: &[String],
    ) -> Result<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<Stored> = client.query(
            &format!("SELECT {COLUMNS} FROM base_artifacts WHERE tenant_id=$1 AND company_id=$2 AND owner_id=$3 AND owner_adapter=$4 AND public_id=ANY($5)"),
            &[&self.scope.tenant(), &self.company.get(), &self.owner.owner_id(), &type_name::<O>(), &ids],
        ).await.map_err(Error::from)?.into_iter().map(stored).filter(Stored::readable).collect();
        let references: Vec<Reference> = rows
            .iter()
            .map(|row| row.metadata.reference.clone())
            .collect();
        if !references.is_empty() {
            self.authorize_all(client, Operation::Read, &references)
                .await?;
        }
        Ok(rows.into_iter().map(|row| row.metadata.id).collect())
    }

    /// Authorize, read and verify byte count/digest outside the checkout, then
    /// lock owner records and the artifact row, reauthorize and commit read
    /// evidence before returning any bytes. Never cache this result for another
    /// caller.
    pub async fn read(&self, db: &mut Db, id: &str) -> Result<Document> {
        let (metadata, bytes) = self
            .read_in(
                db,
                false,
                id,
                None,
                &(),
                |_, _| Box::pin(async { Ok(()) }),
                storage::read_and_verify,
            )
            .await?;
        Ok(Document { metadata, bytes })
    }

    /// [`read`](Self::read) bounded to `max_bytes`. Authorization, state and
    /// expiry run before the size check, so unauthorized callers never learn a
    /// file's size and oversized files are refused before reading bytes from
    /// disk.
    pub async fn read_within(&self, db: &mut Db, id: &str, max_bytes: usize) -> Result<Document> {
        let (metadata, bytes) = self
            .read_in(
                db,
                false,
                id,
                Some(max_bytes),
                &(),
                |_, _| Box::pin(async { Ok(()) }),
                storage::read_and_verify,
            )
            .await?;
        Ok(Document { metadata, bytes })
    }

    pub async fn read_checked<C: Sync>(
        &self,
        db: &mut Db,
        id: &str,
        context: &C,
        check: for<'a> fn(
            &'a C,
            &'a tokio_postgres::Transaction<'_>,
        ) -> bilibi_tenancy::ProofFuture<'a, ()>,
    ) -> Result<Document> {
        self.read_checked_bounded(db, id, None, context, check)
            .await
    }

    /// [`read_checked`](Self::read_checked) bounded to `max_bytes`, checking
    /// the limit after authorization and `check` succeed, before reading bytes
    /// from disk.
    pub async fn read_checked_within<C: Sync>(
        &self,
        db: &mut Db,
        id: &str,
        max_bytes: usize,
        context: &C,
        check: for<'a> fn(
            &'a C,
            &'a tokio_postgres::Transaction<'_>,
        ) -> bilibi_tenancy::ProofFuture<'a, ()>,
    ) -> Result<Document> {
        self.read_checked_bounded(db, id, Some(max_bytes), context, check)
            .await
    }

    async fn read_checked_bounded<C: Sync>(
        &self,
        db: &mut Db,
        id: &str,
        max_bytes: Option<usize>,
        context: &C,
        check: for<'a> fn(
            &'a C,
            &'a tokio_postgres::Transaction<'_>,
        ) -> bilibi_tenancy::ProofFuture<'a, ()>,
    ) -> Result<Document> {
        let mut retries_left = 2;
        loop {
            let result = self
                .read_in(
                    db,
                    true,
                    id,
                    max_bytes,
                    context,
                    check,
                    storage::read_and_verify,
                )
                .await;
            let serialization_failure = match &result {
                Err(Error::Database(error)) => error.is_serialization_failure(),
                Err(Error::Sql(error)) => {
                    error.code()
                        == Some(&tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE)
                }
                _ => false,
            };
            if !serialization_failure || retries_left == 0 {
                return result.map(|(metadata, bytes)| Document { metadata, bytes });
            }
            retries_left -= 1;
        }
    }

    /// `repeatable` reads in one repeatable-read snapshot, for `read_checked`.
    /// `load` verifies the stored file and returns what the caller gets of it.
    pub(crate) async fn read_in<C: Sync, T, F: Future<Output = Result<T>>>(
        &self,
        db: &mut Db,
        repeatable: bool,
        id: &str,
        max_bytes: Option<usize>,
        context: &C,
        check: for<'a> fn(
            &'a C,
            &'a tokio_postgres::Transaction<'_>,
        ) -> bilibi_tenancy::ProofFuture<'a, ()>,
        load: impl FnOnce(String, String, usize, String) -> F,
    ) -> Result<(Metadata, T)> {
        // Phase 1: check authorization and metadata before reading bytes off disk.
        let reference_hint = self.lookup_reference(db, id).await?;
        let (root, expected) = {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let tx = self
                .store
                .boundary
                .begin_audited_read(client, self.scope.mutation_context("artifacts.read"))
                .await?;
            if repeatable {
                tx.sql()
                    .batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                    .await?;
            }
            self.owner
                .lock_for(
                    &tx,
                    self.scope,
                    self.company,
                    Operation::Read,
                    reference_hint.as_slice(),
                )
                .await?;
            let row = self.fetch(&tx, id).await?;
            let refused = self
                .authorize(tx.sql(), Operation::Read, Some(&row.metadata.reference))
                .await;
            if let Err(error) = refused {
                if matches!(error, Error::Database(bilibi_database::Error::Forbidden)) {
                    // The denial rolls back with the read, which must not commit
                    // as a read: decide again outside it, so the decision log
                    // keeps the refusal. The read stays refused either way.
                    let _ = tx.rollback().await;
                    let _ = self
                        .authorize(&**client, Operation::Read, Some(&row.metadata.reference))
                        .await;
                } else {
                    let _ = tx.rollback().await;
                }
                return Err(error);
            }
            if !row.readable() {
                tx.rollback().await?;
                return Err(Error::NotFound);
            }
            check(context, tx.sql()).await?;
            if self.fetch(&tx, id).await?.expired {
                tx.rollback().await?;
                return Err(Error::NotFound);
            }
            if let Some(limit) = max_bytes {
                if row.metadata.byte_size < 0 || row.metadata.byte_size as u64 > limit as u64 {
                    tx.rollback().await?;
                    return Err(Error::TooLarge {
                        max_bytes: limit,
                        byte_size: row.metadata.byte_size,
                    });
                }
            }
            tx.rollback().await?;
            (row.root, row.metadata)
        };
        release_if_idle(db);

        // Phase 2: read bytes and verify SHA-256 completely outside the checkout.
        let loaded = match load(
            root,
            id.to_owned(),
            expected.byte_size as usize,
            expected.sha256.clone(),
        )
        .await
        {
            Ok(loaded) => loaded,
            Err(Error::Storage(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                let client = db.get().await.map_err(bilibi_database::Error::from)?;
                let row = self.find(&**client, id, "").await?;
                if !row.readable() {
                    return Err(Error::NotFound);
                }
                return Err(Error::Storage(error));
            }
            Err(error) => return Err(error),
        };

        // Phase 3: lock owner records -> artifact row, reauthorize, recheck
        // state/expiry/callback and commit read evidence before returning bytes.
        let metadata = {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let tx = self
                .store
                .boundary
                .begin_audited_read(client, self.scope.mutation_context("artifacts.read"))
                .await?;
            if repeatable {
                tx.sql()
                    .batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                    .await?;
            }
            self.owner
                .lock_for(
                    &tx,
                    self.scope,
                    self.company,
                    Operation::Read,
                    std::slice::from_ref(&expected.reference),
                )
                .await?;
            let row = self.fetch(&tx, id).await?;
            let refused = self
                .authorize(tx.sql(), Operation::Read, Some(&row.metadata.reference))
                .await;
            if let Err(error) = refused {
                if matches!(error, Error::Database(bilibi_database::Error::Forbidden)) {
                    let _ = tx.rollback().await;
                    let _ = self
                        .authorize(&**client, Operation::Read, Some(&row.metadata.reference))
                        .await;
                } else {
                    let _ = tx.rollback().await;
                }
                return Err(error);
            }
            if !row.readable() {
                tx.rollback().await?;
                return Err(Error::NotFound);
            }
            if row.metadata.sha256 != expected.sha256
                || row.metadata.byte_size != expected.byte_size
            {
                tx.rollback().await?;
                return Err(Error::Integrity);
            }
            check(context, tx.sql()).await?;
            // The callback may wait (an owner's eligibility queries) past the
            // deadline; judge expiry again on the live clock before committing.
            if self.fetch(&tx, id).await?.expired {
                tx.rollback().await?;
                return Err(Error::NotFound);
            }
            self.audit(&tx, &row, "artifacts.read").await?;
            tx.commit().await?;
            row.metadata
        };
        release_if_idle(db);
        Ok((metadata, loaded))
    }

    /// A tombstone commits before unlink. Failed unlink/commit is retried
    /// idempotently; a missing file still requires successful audit to purge.
    pub async fn delete(&self, db: &mut Db, id: &str) -> Result<()> {
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self.begin(client, "artifacts.delete").await?;
            let candidate = self.find(tx.sql(), id, "").await?;
            let expiring = candidate.expired && candidate.refusal().is_none();
            if expiring {
                self.authorize(
                    tx.sql(),
                    Operation::Delete,
                    Some(&candidate.metadata.reference),
                )
                .await?;
                self.owner
                    .expire(&mut tx, self.company, &candidate.metadata)
                    .await?;
            }
            let row = self.fetch(&tx, id).await?;
            self.authorize(tx.sql(), Operation::Delete, Some(&row.metadata.reference))
                .await?;
            if expiring != (row.expired && row.refusal().is_none()) {
                tx.rollback().await?;
                return Err(row.refusal().unwrap_or(Error::Policy));
            }
            if !row.deleted {
                if let Some(refusal) = row.refusal() {
                    // The refusal itself is evidence: commit it, then refuse.
                    self.audit_with(
                        &tx,
                        &row,
                        "artifacts.delete_refused",
                        json!({"reason":refusal.code()}),
                    )
                    .await?;
                    tx.commit().await?;
                    return Err(refusal);
                }
                let row = self.transition(&mut tx, &row, "deleted").await?;
                self.audit(&tx, &row, "artifacts.delete").await?;
            }
            tx.commit().await?;
        }
        self.cleanup(db, id).await
    }

    /// Tombstones a set only after every document is authorized and free of
    /// retention or legal hold. This prevents a multi-file owner from
    /// deleting part of a record before a protected file refuses deletion.
    /// Physical cleanup remains idempotent and may be retried with the same
    /// set after an interruption.
    pub async fn delete_batch(&self, db: &mut Db, ids: &[String]) -> Result<()> {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self.begin(client, "artifacts.delete_batch").await?;
            let mut rows = Vec::with_capacity(ids.len());
            for id in &ids {
                let row = self.fetch(&tx, id).await?;
                self.authorize(tx.sql(), Operation::Delete, Some(&row.metadata.reference))
                    .await?;
                if !row.deleted {
                    if let Some(refusal) = row.refusal() {
                        self.audit_with(
                            &tx,
                            &row,
                            "artifacts.delete_refused",
                            json!({"reason":refusal.code(),"batch":true}),
                        )
                        .await?;
                        tx.commit().await?;
                        return Err(refusal);
                    }
                }
                rows.push(row);
            }
            for row in &rows {
                if !row.deleted {
                    let next = self.transition(&mut tx, row, "deleted").await?;
                    self.audit_with(&tx, &next, "artifacts.delete", json!({"batch":true}))
                        .await?;
                }
            }
            tx.commit().await?;
        }
        for id in &ids {
            self.cleanup(db, id).await?;
        }
        Ok(())
    }

    async fn cleanup(&self, db: &mut Db, id: &str) -> Result<()> {
        // Phase 1: verify tombstone and delete authority, capture root.
        let root = {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let tx = self.begin(client, "artifacts.purge").await?;
            let row = self.fetch(&tx, id).await?;
            self.authorize(tx.sql(), Operation::Delete, Some(&row.metadata.reference))
                .await?;
            if !row.deleted {
                tx.rollback().await?;
                return Err(Error::Invalid);
            }
            if row.purged {
                tx.commit().await?;
                return Ok(());
            }
            tx.rollback().await?;
            row.root
        };
        release_if_idle(db);

        // Phase 2: unlink bytes + any leftover staging files and sync root off-connection.
        storage::delete(root, id.to_owned()).await?;

        // Phase 3: lock tombstone row, reauthorize and commit purge evidence.
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self.begin(client, "artifacts.purge").await?;
            let row = self.fetch(&tx, id).await?;
            self.authorize(tx.sql(), Operation::Delete, Some(&row.metadata.reference))
                .await?;
            if !row.deleted {
                tx.rollback().await?;
                return Err(Error::Invalid);
            }
            if !row.purged {
                let row = self.transition(&mut tx, &row, "purged").await?;
                self.audit(&tx, &row, "artifacts.purge").await?;
            }
            tx.commit().await?;
        }
        release_if_idle(db);
        Ok(())
    }

    /// Owner-scoped bounded maintenance. Reconciles tombstones and reservations
    /// older than one hour; ready documents are left to `purge_expired`'s
    /// retention policy. Documents whose purge an operator must resolve
    /// (`list_purge_holds`) are skipped. Candidate locking rechecks state so a
    /// delayed writer cannot be purged.
    pub async fn recover(&self, db: &mut Db, limit: i64) -> Result<Recovery> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::Invalid);
        }
        let ids: Vec<String> = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.authorize(&**client, Operation::Purge, None).await?;
            client
                .query(
                    "SELECT public_id FROM base_artifacts WHERE tenant_id=$1 AND company_id=$2 AND owner_id=$3 AND owner_adapter=$4 AND purged_at IS NULL AND purge_held_at IS NULL AND (deleted_at IS NOT NULL OR (ready_at IS NULL AND created_at < clock_timestamp()-interval '1 hour')) ORDER BY created_at,id LIMIT $5",
                    &[
                        &self.scope.tenant(),
                        &self.company.get(),
                        &self.owner.owner_id(),
                        &type_name::<O>(),
                        &limit,
                    ],
                )
                .await?
                .into_iter()
                .map(|row| row.get(0))
                .collect()
        };
        let mut report = Recovery::default();
        for id in ids {
            match self.recover_one(db, &id).await {
                Ok(true) => report.purged.push(id),
                Ok(false) => {}
                Err(error) => report.failed.push((id, error)),
            }
        }
        Ok(report)
    }

    async fn recover_one(&self, db: &mut Db, id: &str) -> Result<bool> {
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self.begin(client, "artifacts.recover").await?;
            let row = self.fetch(&tx, id).await?;
            self.authorize(tx.sql(), Operation::Purge, None).await?;
            self.authorize(tx.sql(), Operation::Delete, Some(&row.metadata.reference))
                .await?;
            if row.purged || (row.ready && !row.deleted) {
                tx.rollback().await?;
                return Ok(false);
            }
            if !row.deleted {
                let row = self.transition(&mut tx, &row, "deleted").await?;
                self.audit(&tx, &row, "artifacts.delete").await?;
            }
            tx.commit().await?;
        }
        self.cleanup(db, id).await?;
        Ok(true)
    }
}
