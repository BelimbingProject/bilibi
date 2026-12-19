//! Multi-file attachment inspection and plan-scoped draft staging for write
//! contracts (`Media::inspect_attachments`, `Media::upload_attachments_for_plan`).
use super::{drafts, Attachment, AttachmentSubject, MAX_BIND};
use crate::{release_if_idle, storage, upload, Error, Media, Placement, Rules, SubjectAction};
use bilibi_agent_api::plans::PlanAuthority;
use bilibi_database::Db;
use bilibi_tenancy::Scope;

/// Borrowed file input for multi-file inspection or plan-scoped attachment
/// staging. Deliberately omits any caller-claimed content type.
#[derive(Clone, Copy, Debug)]
pub struct UploadRef<'a> {
    pub filename: &'a str,
    pub bytes: &'a [u8],
}

impl<'a> From<bilibi_agent_api::ContractFileRef<'a>> for UploadRef<'a> {
    fn from(file: bilibi_agent_api::ContractFileRef<'a>) -> Self {
        Self {
            filename: file.filename,
            bytes: file.bytes,
        }
    }
}

/// Detected metadata for one file validated by [`Media::inspect_attachments`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedAttachment {
    pub filename: String,
    pub mime_type: String,
    pub file_size: i64,
}

/// Failure from a multi-file attachment inspect or staging call, separating
/// batch-level refusals from a refusal on one file in the batch.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentBatchError {
    #[error(transparent)]
    Batch(#[from] Error),
    #[error("{filename}: {error}")]
    File {
        index: usize,
        filename: String,
        #[source]
        error: Error,
    },
}

impl Media {
    /// Read-only inspection of a batch of files for `subject`: checks batch
    /// bounds, refuses impersonated sessions, authorizes `Upload`, verifies
    /// attachment disk / scan policy / live draft cap, and runs libmagic +
    /// size/type rules off-connection without writing any bytes or database
    /// rows.
    pub async fn inspect_attachments(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        files: &[UploadRef<'_>],
        rules: &Rules,
    ) -> std::result::Result<Vec<InspectedAttachment>, AttachmentBatchError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        if files.len() > MAX_BIND || rules.max_bytes == Some(0) {
            return Err(AttachmentBatchError::Batch(Error::InvalidRules));
        }
        if scope.impersonator().is_some() {
            return Err(AttachmentBatchError::Batch(
                bilibi_database::Error::Forbidden.into(),
            ));
        }
        let admitted = self.admit(db, scope, subject, "media.max_bytes").await?;
        {
            let client = db.get().await.map_err(Error::from)?;
            let disk = self
                .setting(&**client, "media.attachment_disk")
                .await?
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::StorageNotConfigured)?;
            self.initial_state(&**client, &disk).await?;
            let current =
                drafts::live_unretained(client, scope.tenant(), &admitted.uploader).await?;
            let incoming = i64::try_from(files.len()).map_err(|_| Error::InvalidRules)?;
            if current.saturating_add(incoming) > drafts::MAX_DRAFTS {
                return Err(AttachmentBatchError::Batch(Error::TooManyDrafts));
            }
        }
        release_if_idle(db);

        let limits = upload::Limits {
            max_bytes: admitted.max_bytes,
            attachment_types: &admitted.types,
        };
        let mut inspected = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            match upload::inspect_bytes(file.filename, file.bytes, true, rules, limits).await {
                Ok(item) => inspected.push(InspectedAttachment {
                    filename: item.filename,
                    mime_type: item.mime_type,
                    file_size: item.size,
                }),
                Err(error) => {
                    return Err(AttachmentBatchError::File {
                        index,
                        filename: upload::clean_filename(file.filename),
                        error,
                    });
                }
            }
        }
        Ok(inspected)
    }

    /// Stages a batch of private attachment drafts for a write contract's
    /// `prepare` / `prepare_with_files` phase.
    ///
    /// Every file is inspected off-connection before ANY bytes are written to
    /// disk, so a refusal on file #2 leaves zero disk files and zero draft
    /// rows. Each file's registering transaction re-proves the plan authority
    /// (`reprove_stage_scope`), re-authorizes `SubjectAction::Upload`, registers
    /// the private asset (enqueuing `base/media-scan` when a scanner is bound),
    /// and inserts a draft attachment row with a fresh ULID. Any pre-commit
    /// failure deletes the newly written file off-connection and best-effort
    /// discards drafts created earlier in the batch.
    pub async fn upload_attachments_for_plan(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        subject: AttachmentSubject<'_>,
        files: &[UploadRef<'_>],
        rules: &Rules,
    ) -> std::result::Result<Vec<Attachment>, AttachmentBatchError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        if files.len() > MAX_BIND || rules.max_bytes == Some(0) {
            return Err(AttachmentBatchError::Batch(Error::InvalidRules));
        }
        if scope.impersonator().is_some() {
            return Err(AttachmentBatchError::Batch(
                bilibi_database::Error::Forbidden.into(),
            ));
        }
        let admitted = self.admit(db, scope, subject, "media.max_bytes").await?;
        let disk = {
            let client = db.get().await.map_err(Error::from)?;
            let disk = self
                .setting(&**client, "media.attachment_disk")
                .await?
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::StorageNotConfigured)?;
            self.initial_state(&**client, &disk).await?;
            disk
        };
        self.room_for_drafts(db, scope.tenant(), &admitted.uploader, files.len())
            .await?;
        let roots = {
            let client = db.get().await.map_err(Error::from)?;
            self.disks(&**client).await?
        };
        release_if_idle(db);

        let limits = upload::Limits {
            max_bytes: admitted.max_bytes,
            attachment_types: &admitted.types,
        };
        let mut inspected = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            match upload::inspect_bytes(file.filename, file.bytes, true, rules, limits).await {
                Ok(item) => inspected.push(item),
                Err(error) => {
                    return Err(AttachmentBatchError::File {
                        index,
                        filename: upload::clean_filename(file.filename),
                        error,
                    });
                }
            }
        }

        let mut created = Vec::with_capacity(files.len());
        for (file, item) in files.iter().zip(inspected) {
            let key = format!(
                "tenants/{}/attachments/{}",
                scope.tenant(),
                uuid::Uuid::new_v4()
            );
            if let Err(error) = storage::write(&roots, &disk, &key, file.bytes).await {
                self.discard_batch_drafts(db, scope, &created).await;
                return Err(AttachmentBatchError::Batch(error));
            }
            let mut committing = false;
            let mut tx_clean = true;
            let registered = async {
                let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
                let mut tx = self
                    .boundary
                    .begin(client, scope.mutation_context("media.attachment.upload"))
                    .await?;
                tx_clean = false;
                let step = async {
                    let verified = self.reprove_stage_scope(tx.sql(), scope, authority).await?;
                    if verified.impersonator().is_some() {
                        return Err(bilibi_database::Error::Forbidden.into());
                    }
                    let uploader = Self::uploader(tx.context(), &verified)?;
                    self.subjects
                        .authorize(
                            tx.sql(),
                            &verified,
                            subject.kind,
                            SubjectAction::Upload,
                            subject.id,
                        )
                        .await?;
                    self.insert_draft(
                        &mut tx,
                        &verified,
                        subject,
                        uploader,
                        Placement {
                            disk: &disk,
                            key: &key,
                        },
                        item,
                    )
                    .await
                }
                .await;
                match step {
                    Ok(summary) => {
                        committing = true;
                        tx.commit().await?;
                        tx_clean = true;
                        Ok(summary)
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
            match registered {
                Ok(summary) => created.push(summary),
                Err(error) => {
                    if !committing {
                        let _ = storage::delete(&roots, &disk, &key).await;
                    }
                    self.discard_batch_drafts(db, scope, &created).await;
                    return Err(AttachmentBatchError::Batch(error));
                }
            }
        }
        Ok(created)
    }

    async fn discard_batch_drafts(&self, db: &mut Db, scope: &Scope, drafts: &[Attachment]) {
        for prev in drafts {
            let _ = self.discard_draft(db, scope, &prev.public_id).await;
        }
    }
}
