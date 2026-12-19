//! Storing a new attachment draft, from bytes the caller holds
//! (`upload_attachment`) or from a reader it streams (`upload_attachment_stream`,
//! for files too large to hold, such as a call recording a connector fetches).
//! Both ask the owner, check size and type, write off-connection, then ask the
//! owner again inside the registering transaction.
use super::{facts, Attachment, AttachmentState, AttachmentSubject, Uploader};
use crate::{
    release_if_idle, storage, upload, Error, Media, NewAsset, Placement, Result, Rules,
    StreamUpload, SubjectAction, Upload,
};
use bilibi_database::{Change, Db};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio::io::AsyncRead;

/// Who may store, and the limits that apply, settled before any bytes move.
pub(super) struct Admitted {
    pub(super) uploader: Uploader,
    pub(super) max_bytes: u64,
    pub(super) types: Vec<String>,
}
/// Where the bytes go.
struct Place {
    disk: String,
    key: String,
    roots: Value,
}

impl Media {
    /// Validate, authorize `Upload`, store the bytes privately and create a
    /// draft naming the sealed user or declared system principal. `rules` may
    /// narrow the operator's size and type limits for this subject, never widen
    /// them. Releases the pooled checkout around upload inspection and storage
    /// writes; the owner is asked again inside the registering transaction.
    pub async fn upload_attachment(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        file: Upload,
        rules: Rules,
    ) -> Result<Attachment> {
        let admitted = self.admit(db, scope, subject, "media.max_bytes").await?;
        let inspected = upload::inspect(
            &file,
            true,
            &rules,
            upload::Limits {
                max_bytes: admitted.max_bytes,
                attachment_types: &admitted.types,
            },
        )
        .await?;
        let place = self.attachment_place(db, scope, &admitted.uploader).await?;
        storage::write(&place.roots, &place.disk, &place.key, &file.bytes).await?;
        self.register_draft(db, scope, subject, admitted.uploader, place, inspected)
            .await
    }

    /// [`Media::upload_attachment`] for a file read from `file.reader` as it
    /// arrives, never held in memory whole: its type is detected from its
    /// first bytes before anything is written, then each chunk is counted
    /// against `media.stream_max_bytes` (narrowed by `rules`) and hashed, and
    /// the declared SHA-256, if any, must match. A refused, failed or
    /// oversized file is removed. No pooled connection is held while the
    /// reader is read, so bound its time yourself (a fetch through
    /// `base/integration` does). The draft is scanned and served like any other.
    pub async fn upload_attachment_stream<R: AsyncRead + Unpin + Send>(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        file: StreamUpload<R>,
        rules: Rules,
    ) -> Result<Attachment> {
        let admitted = self
            .admit(db, scope, subject, "media.stream_max_bytes")
            .await?;
        let place = self.attachment_place(db, scope, &admitted.uploader).await?;
        let inspected = upload::receive(
            file,
            &rules,
            upload::Limits {
                max_bytes: admitted.max_bytes,
                attachment_types: &admitted.types,
            },
            &place.roots,
            &place.disk,
            &place.key,
        )
        .await?;
        self.register_draft(db, scope, subject, admitted.uploader, place, inspected)
            .await
    }

    /// The uploader, the owner's `Upload`, the ceiling named by `ceiling` and
    /// the allow-list: the operator's attachment types, plus its audio types
    /// when the subject's owner accepts audio.
    pub(super) async fn admit(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        ceiling: &str,
    ) -> Result<Admitted> {
        let AttachmentSubject { kind, id } = subject;
        // An undeclared principal stores no bytes at all; registration asks again.
        let uploader = Self::uploader(&scope.mutation_context("media.attachment.upload"), scope)?;
        let admitted = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.subjects
                .authorize(&**client, scope, kind, SubjectAction::Upload, id)
                .await?;
            let (_, mut types) = self.limits(&**client).await?;
            if self.subjects.accepts_audio(kind) {
                let audio = self.setting(&**client, "media.audio_allowed_types").await?;
                types.extend(
                    audio
                        .as_array()
                        .ok_or(Error::InvalidRules)?
                        .iter()
                        .filter_map(Value::as_str)
                        // The setting admits only audio types; checked again here.
                        .filter(|kind| kind.starts_with("audio/"))
                        .map(str::to_owned),
                );
            }
            let max_bytes = self
                .setting(&**client, ceiling)
                .await?
                .as_u64()
                .ok_or(Error::InvalidRules)?;
            Admitted {
                uploader,
                max_bytes,
                types,
            }
        };
        release_if_idle(db);
        Ok(admitted)
    }

    /// The attachment disk, refused before any bytes are written when scanning
    /// is required and unavailable, and room under the uploader's draft cap.
    async fn attachment_place(
        &self,
        db: &mut Db,
        scope: &Scope,
        uploader: &Uploader,
    ) -> Result<Place> {
        let disk = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            let disk = self
                .setting(&**client, "media.attachment_disk")
                .await?
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::StorageNotConfigured)?;
            // Refused before any bytes are written; registration decides again.
            self.initial_state(&**client, &disk).await?;
            disk
        };
        self.room_for_draft(db, scope.tenant(), uploader).await?;
        let roots = {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.disks(&**client).await?
        };
        release_if_idle(db);
        let key = format!(
            "tenants/{}/attachments/{}",
            scope.tenant(),
            uuid::Uuid::new_v4()
        );
        Ok(Place { disk, key, roots })
    }

    /// Registers the written file as a draft in its own transaction, asking the
    /// owner again; a failure before commit removes the file.
    async fn register_draft(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        uploader: Uploader,
        place: Place,
        inspected: upload::Inspected,
    ) -> Result<Attachment> {
        let AttachmentSubject { kind, id } = subject;
        let Place { disk, key, roots } = place;
        let mut committing = false;
        let mut tx_clean = true;
        let result = async {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let mut tx = self
                .boundary
                .begin(client, scope.mutation_context("media.attachment.upload"))
                .await?;
            tx_clean = false;
            let step = async {
                self.subjects
                    .authorize(tx.sql(), scope, kind, SubjectAction::Upload, id)
                    .await?;
                self.insert_draft(
                    &mut tx,
                    scope,
                    subject,
                    uploader,
                    Placement {
                        disk: &disk,
                        key: &key,
                    },
                    inspected,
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
        // A failed commit may still have committed: keep the bytes rather
        // than leave a draft naming a missing file.
        if result.is_err() && !committing {
            let _ = storage::delete(&roots, &disk, &key).await;
        }
        result
    }

    pub(super) async fn insert_draft(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        subject: AttachmentSubject<'_>,
        uploader: Uploader,
        placement: Placement<'_>,
        inspected: upload::Inspected,
    ) -> Result<Attachment> {
        let asset = self
            .register_original(
                tx,
                scope,
                placement,
                NewAsset {
                    original_filename: Some(inspected.filename),
                    mime_type: Some(inspected.mime_type),
                    file_size: Some(inspected.size),
                    metadata: None,
                    private: true,
                },
            )
            .await?;
        let (tenant, subject_type, subject_id, public_id) = (
            scope.tenant(),
            subject.kind.to_owned(),
            subject.id.to_owned(),
            ulid::Ulid::generate().to_string(),
        );
        let summary = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO base_media_attachments(public_id,tenant_id,media_asset_id,subject_type,subject_id,state,uploaded_by_type,uploaded_by_id,uploaded_by_principal) VALUES($1,$2,$3,$4,$5,'draft',$6,$7,$8) RETURNING id",
                            &[
                                &public_id,
                                &tenant,
                                &asset.id,
                                &subject_type,
                                &subject_id,
                                &uploader.kind(),
                                &uploader.user(),
                                &uploader.principal(),
                            ],
                        )
                        .await?;
                    let row_id: i64 = row.get("id");
                    let summary = Attachment {
                        public_id,
                        subject_type,
                        subject_id,
                        state: AttachmentState::Draft,
                        uploaded_by: uploader,
                        original_filename: asset.original_filename,
                        mime_type: asset.mime_type,
                        file_size: asset.file_size,
                        scan_state: asset.scan_state,
                        submitted_at: None,
                        retained_at: None,
                        created_at: asset.created_at,
                    };
                    let change = Change {
                        kind: "base/media/attachment".into(),
                        id: row_id,
                        old: json!({}),
                        new: facts(&summary),
                    };
                    Ok((summary, vec![change]))
                })
            })
            .await?;
        Ok(summary)
    }
}
