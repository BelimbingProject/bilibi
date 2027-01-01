//! Private `base/media` attachment ownership (`core.knowledge.article`),
//! staging for 1-step `article.create` and `article.save`, bounded 4 MiB AI
//! file reads (`core.knowledge.file.read`), and portal customer downloads.
use crate::{
    portal, readers, store, Knowledge, AUTHOR, FILE_RECORD, MANAGE, MAX_FILES, PORTAL_VIEW, VIEW,
};
use bilibi_agent_api::{inline_file, InlineFile, INLINE_READ_BYTES};
use bilibi_authz::{authorize_portal, authorize_proof, holds_proof};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_media::{
    Attachment, AttachmentBatchError, AttachmentSubject, FileStream, Rules, SubjectAction,
    SubjectOwner, UploadRef,
};
use bilibi_tenancy::{AccountKind, PortalScope, ProofClient, ProofFuture, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio_postgres::GenericClient;
use uuid::Uuid;

pub const MEDIA_SUBJECT: &str = "core.knowledge.article";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleFile {
    pub public_id: String,
    pub name: String,
    pub position: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedBatch {
    pub subject_id: String,
    pub files: Vec<StagedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedFile {
    pub public_id: String,
    pub name: String,
}

pub struct KnowledgeFiles;
pub static FILES: KnowledgeFiles = KnowledgeFiles;

fn parse_staging_subject(subject_id: &str) -> Option<Option<i64>> {
    if subject_id == "new" {
        return Some(None);
    }
    let rest = subject_id.strip_prefix("new:")?;
    let (user_str, uuid_str) = rest.split_once(':')?;
    let user_id = user_str.parse::<i64>().ok().filter(|n| *n > 0)?;
    Uuid::parse_str(uuid_str).ok()?;
    Some(Some(user_id))
}

impl SubjectOwner for KnowledgeFiles {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            if scope.actor().kind() == AccountKind::Customer {
                return Err(Error::Forbidden);
            }
            if let Some(owner_user) = parse_staging_subject(subject_id) {
                authorize_proof(client, scope, AUTHOR).await?;
                match owner_user {
                    None if action == SubjectAction::Upload => return Ok(()),
                    Some(uid)
                        if uid == scope.user()
                            && matches!(
                                action,
                                SubjectAction::Upload
                                    | SubjectAction::Submit
                                    | SubjectAction::Retain
                                    | SubjectAction::Discard
                                    | SubjectAction::Inspect
                            ) =>
                    {
                        return Ok(());
                    }
                    _ => return Err(Error::Forbidden),
                }
            }
            let article_id = subject_id
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(Error::NotFound)?;
            let closed = readers::closed(client, scope).await?;
            let row = client
                .query_opt(
                    &format!(
                        "SELECT a.author_id FROM core_knowledge_articles a \
                         WHERE a.tenant_id=$1 AND a.id=$2 AND a.deleted_at IS NULL AND {}",
                        readers::article_open(3)
                    ),
                    &[&scope.tenant(), &article_id, &closed],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let author_id: i64 = row.get(0);
            match action {
                SubjectAction::Download | SubjectAction::Inspect => {
                    authorize_proof(client, scope, VIEW).await
                }
                SubjectAction::Upload
                | SubjectAction::Submit
                | SubjectAction::Retain
                | SubjectAction::Discard => {
                    authorize_proof(client, scope, AUTHOR).await?;
                    if author_id == scope.user() || holds_proof(client, scope, MANAGE).await? {
                        return Ok(());
                    }
                    // Any author may fork a new revision on a published or expired article.
                    let forkable = client
                        .query_opt(
                            "SELECT 1 FROM core_knowledge_articles a \
                             JOIN core_knowledge_revisions r \
                               ON r.tenant_id=a.tenant_id AND r.id=a.active_revision_id \
                             WHERE a.tenant_id=$1 AND a.id=$2 AND r.status IN ('published', 'expired')",
                            &[&scope.tenant(), &article_id],
                        )
                        .await?
                        .is_some();
                    if forkable {
                        Ok(())
                    } else {
                        Err(Error::Forbidden)
                    }
                }
            }
        })
    }

    fn authorize_attachment<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
        attachment_public_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            if !matches!(action, SubjectAction::Download | SubjectAction::Inspect) {
                return self.authorize(client, scope, action, subject_id).await;
            }
            if scope.actor().kind() == AccountKind::Customer {
                let portal = PortalScope::seal(scope.clone())?;
                authorize_proof(client, scope, PORTAL_VIEW).await?;
                if !store::portal_enabled_proof(client, scope.tenant()).await? {
                    return Err(Error::NotFound);
                }
                portal::enforce_installed_portal_hooks(client, &portal).await?;
                let closed = readers::closed(client, scope).await?;
                let visible = client
                    .query_opt(
                        "SELECT 1 FROM core_knowledge_files f \
                         JOIN core_knowledge_revisions r \
                           ON r.tenant_id=f.tenant_id AND r.id=f.revision_id AND r.deleted_at IS NULL \
                         JOIN core_knowledge_articles a \
                           ON a.tenant_id=r.tenant_id AND a.id=r.article_id \
                          AND a.published_revision_id=r.id AND a.deleted_at IS NULL \
                         WHERE f.tenant_id=$1 AND f.public_id=$2 \
                           AND NOT f.staff_only AND r.status='published' AND r.audience='external' \
                           AND (r.expires_at IS NULL OR r.expires_at > now()) \
                           AND (r.category_id = ANY($3)) IS NOT TRUE \
                         LIMIT 1",
                        &[&scope.tenant(), &attachment_public_id, &closed],
                    )
                    .await?
                    .is_some();
                return if visible {
                    Ok(())
                } else {
                    Err(Error::NotFound)
                };
            }
            // One file may sit on several revisions; any the reader may open
            // is enough, and one on closed revisions only is not theirs.
            let closed = readers::closed(client, scope).await?;
            let bound: Option<bool> = client
                .query_opt(
                    &format!(
                        "SELECT bool_or({}) FROM core_knowledge_files f \
                         JOIN core_knowledge_revisions r \
                           ON r.tenant_id=f.tenant_id AND r.id=f.revision_id AND r.deleted_at IS NULL \
                         JOIN core_knowledge_articles a \
                           ON a.tenant_id=r.tenant_id AND a.id=r.article_id AND a.deleted_at IS NULL \
                         WHERE f.tenant_id=$1 AND f.public_id=$2",
                        readers::readable(3)
                    ),
                    &[&scope.tenant(), &attachment_public_id, &closed],
                )
                .await?
                .and_then(|row| row.get(0));
            match bound {
                Some(true) => authorize_proof(client, scope, VIEW).await,
                Some(false) => Err(Error::NotFound),
                None => self.authorize(client, scope, action, subject_id).await,
            }
        })
    }
}

pub(crate) fn new_staging_subject(user_id: i64) -> String {
    format!("new:{user_id}:{}", Uuid::new_v4())
}

pub(crate) fn map_batch_error(err: AttachmentBatchError) -> bilibi_agent_api::Error {
    match err {
        AttachmentBatchError::File {
            index,
            filename,
            error,
        } => bilibi_agent_api::invalid(&format!("files.{index}"), format!("{filename}: {error}")),
        AttachmentBatchError::Batch(bilibi_media::Error::Database(Error::Forbidden)) => {
            bilibi_agent_api::Error::Forbidden
        }
        AttachmentBatchError::Batch(bilibi_media::Error::Database(Error::NotFound))
        | AttachmentBatchError::Batch(bilibi_media::Error::NotFound) => {
            bilibi_agent_api::Error::NotFound
        }
        AttachmentBatchError::Batch(other) => bilibi_agent_api::invalid("files", other.to_string()),
    }
}

pub(crate) async fn list_for_revision(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    revision_id: i64,
) -> Result<Vec<ArticleFile>> {
    Ok(client
        .query(
            "SELECT public_id, name, position FROM core_knowledge_files \
             WHERE tenant_id=$1 AND revision_id=$2 AND ($3 OR NOT staff_only) ORDER BY position ASC",
            &[&scope.tenant(), &revision_id, &(scope.actor().kind() == AccountKind::Staff)],
        )
        .await?
        .into_iter()
        .map(|row| ArticleFile {
            public_id: row.get(0),
            name: row.get(1),
            position: row.get(2),
        })
        .collect())
}

impl Knowledge {
    pub(crate) async fn attachment_readable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        public_id: &str,
    ) -> Result<bool> {
        use bilibi_media::Error as MediaError;
        match self
            .media
            .inspect_readable_attachment(client, scope, public_id)
            .await
        {
            Ok(_) => Ok(true),
            Err(
                MediaError::ScanPending
                | MediaError::Quarantined
                | MediaError::ScanFailed
                | MediaError::NotScanned
                | MediaError::NotFound
                | MediaError::Database(Error::NotFound | Error::Forbidden),
            ) => Ok(false),
            Err(MediaError::Database(error)) => Err(error),
            Err(_) => Err(Error::Internal),
        }
    }

    pub(crate) async fn readable_files(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        revision_id: i64,
    ) -> Result<Vec<ArticleFile>> {
        let mut readable = Vec::new();
        for file in list_for_revision(client, scope, revision_id).await? {
            if self
                .attachment_readable(client, scope, &file.public_id)
                .await?
            {
                readable.push(file);
            }
        }
        Ok(readable)
    }

    pub(crate) async fn inspect_contract_files(
        &self,
        db: &mut Db,
        scope: &Scope,
        subject_id: &str,
        files: &[UploadRef<'_>],
    ) -> std::result::Result<(), bilibi_agent_api::Error> {
        if files.is_empty() {
            return Ok(());
        }
        if files.len() > MAX_FILES {
            return Err(bilibi_agent_api::invalid(
                "files",
                format!("must contain at most {MAX_FILES} files"),
            ));
        }
        self.media
            .inspect_attachments(
                db,
                scope,
                AttachmentSubject {
                    kind: MEDIA_SUBJECT,
                    id: subject_id,
                },
                files,
                &Rules::default(),
            )
            .await
            .map(|_| ())
            .map_err(map_batch_error)
    }

    pub(crate) async fn stage_contract_files(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn bilibi_agent_api::plans::PlanAuthority,
        subject_id: String,
        files: &[UploadRef<'_>],
    ) -> std::result::Result<Option<StagedBatch>, bilibi_agent_api::Error> {
        if files.is_empty() {
            return Ok(None);
        }
        if files.len() > MAX_FILES {
            return Err(bilibi_agent_api::invalid(
                "files",
                format!("must contain at most {MAX_FILES} files"),
            ));
        }
        let uploaded: Vec<Attachment> = self
            .media
            .upload_attachments_for_plan(
                db,
                scope,
                authority,
                AttachmentSubject {
                    kind: MEDIA_SUBJECT,
                    id: &subject_id,
                },
                files,
                &Rules::default(),
            )
            .await
            .map_err(map_batch_error)?;
        let staged = uploaded
            .into_iter()
            .zip(files.iter())
            .map(|(att, raw)| StagedFile {
                public_id: att.public_id,
                name: att
                    .original_filename
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| raw.filename.trim().to_owned()),
            })
            .collect();
        Ok(Some(StagedBatch {
            subject_id,
            files: staged,
        }))
    }

    /// Read a readable private attachment of a knowledge revision (up to 4 MiB)
    /// inline for an AI caller (UTF-8 text or standard base64).
    pub async fn read_file(
        &self,
        db: &mut Db,
        scope: &Scope,
        revision_id: i64,
        public_id: &str,
    ) -> std::result::Result<Value, bilibi_agent_api::Error> {
        let public_id = public_id.trim();
        let (fresh_scope, display_name, mime_type) = {
            let client = db
                .get()
                .await
                .map_err(|e| bilibi_agent_api::Error::Backend(e.into()))?;
            let fresh_scope = self.fresh(&**client, scope, VIEW).await?;
            let closed = readers::closed(&**client, &fresh_scope).await?;
            let row = client
                .query_opt(
                    &format!(
                        "SELECT f.name FROM core_knowledge_files f \
                         JOIN core_knowledge_revisions r \
                           ON r.tenant_id=f.tenant_id AND r.id=f.revision_id AND r.deleted_at IS NULL \
                         JOIN core_knowledge_articles a \
                           ON a.tenant_id=r.tenant_id AND a.id=r.article_id AND a.deleted_at IS NULL \
                         WHERE f.tenant_id=$1 AND f.revision_id=$2 AND f.public_id=$3 AND {}",
                        readers::readable(4)
                    ),
                    &[&fresh_scope.tenant(), &revision_id, &public_id, &closed],
                )
                .await
                .map_err(|e| bilibi_agent_api::Error::Backend(e.into()))?
                .ok_or(bilibi_agent_api::Error::NotFound)?;
            let name: String = row.get(0);
            let meta = self
                .media
                .inspect_readable_attachment(&**client, &fresh_scope, public_id)
                .await
                .map_err(map_media_read_error)?;
            if let Some(size) = meta.file_size {
                if size > i64::try_from(INLINE_READ_BYTES).unwrap_or(i64::MAX) {
                    return Err(bilibi_agent_api::file_too_large(INLINE_READ_BYTES, size));
                }
            }
            let mime = meta
                .mime_type
                .unwrap_or_else(|| "application/octet-stream".into());
            (fresh_scope, name, mime)
        };
        let stream = self
            .media
            .open_attachment(db, &fresh_scope, public_id)
            .await
            .map_err(map_media_read_error)?;
        if stream.len > u64::try_from(INLINE_READ_BYTES).unwrap_or(u64::MAX) {
            return Err(bilibi_agent_api::file_too_large(
                INLINE_READ_BYTES,
                i64::try_from(stream.len).unwrap_or(i64::MAX),
            ));
        }
        let mut reader = stream
            .into_reader()
            .take(u64::try_from(INLINE_READ_BYTES).unwrap_or(u64::MAX) + 1);
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| bilibi_agent_api::Error::Backend(Error::Internal))?;
        inline_file(
            InlineFile {
                file_name: &display_name,
                content_type: &mime_type,
                bytes: &bytes,
                sha256: None,
            },
            INLINE_READ_BYTES,
        )
    }

    /// Open a readable attachment of a current published customer help article for
    /// a portal customer session.
    pub async fn open_portal_file(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        article_id: i64,
        public_id: &str,
    ) -> Result<FileStream> {
        let public_id = public_id.trim();
        let fresh_portal = {
            let client = db.get().await?;
            let fresh = PortalScope::seal(
                self.authentication
                    .reprove(&**client, portal.scope())
                    .await?,
            )?;
            authorize_portal(&**client, &fresh, PORTAL_VIEW).await?;
            if !store::portal_is_enabled(&self.settings, &**client, fresh.scope().tenant()).await? {
                return Err(Error::NotFound);
            }
            portal::enforce_portal_hooks(&**client, &fresh, &self.portal_hooks).await?;
            let closed = readers::closed(&**client, fresh.scope()).await?;
            let exists = client
                .query_opt(
                    "SELECT 1 FROM core_knowledge_files f \
                     JOIN core_knowledge_revisions r \
                       ON r.tenant_id=f.tenant_id AND r.id=f.revision_id AND r.deleted_at IS NULL \
                     JOIN core_knowledge_articles a \
                       ON a.tenant_id=r.tenant_id AND a.id=r.article_id \
                      AND a.published_revision_id=r.id AND a.deleted_at IS NULL \
                     WHERE f.tenant_id=$1 AND a.id=$2 AND f.public_id=$3 \
                       AND NOT f.staff_only AND r.status='published' AND r.audience='external' \
                       AND (r.expires_at IS NULL OR r.expires_at > now()) \
                       AND (r.category_id = ANY($4)) IS NOT TRUE",
                    &[&fresh.scope().tenant(), &article_id, &public_id, &closed],
                )
                .await?
                .is_some();
            if !exists {
                return Err(Error::NotFound);
            }
            fresh
        };
        self.media
            .open_attachment(db, fresh_portal.scope(), public_id)
            .await
            .map_err(|err| {
                use bilibi_media::Error as MediaError;
                match err {
                    MediaError::Busy => Error::Busy,
                    MediaError::Database(error) => error,
                    MediaError::NotFound
                    | MediaError::AttachmentUnavailable
                    | MediaError::ScanPending
                    | MediaError::Quarantined
                    | MediaError::ScanFailed
                    | MediaError::NotScanned
                    | MediaError::Purged => Error::NotFound,
                    _ => Error::Internal,
                }
            })
    }
}

fn map_media_read_error(err: bilibi_media::Error) -> bilibi_agent_api::Error {
    match err {
        bilibi_media::Error::NotFound | bilibi_media::Error::Database(Error::NotFound) => {
            bilibi_agent_api::Error::NotFound
        }
        bilibi_media::Error::Database(Error::Forbidden) => bilibi_agent_api::Error::Forbidden,
        bilibi_media::Error::Database(other) => bilibi_agent_api::Error::Backend(other),
        other => bilibi_agent_api::invalid("public_id", other.to_string()),
    }
}

pub(crate) fn map_media_db_error(err: bilibi_media::Error) -> Error {
    match err {
        bilibi_media::Error::NotFound => Error::NotFound,
        bilibi_media::Error::Database(db_err) => db_err,
        other => Error::refused(other.to_string()),
    }
}

pub(crate) async fn bind_staged_files_in(
    owner: &Knowledge,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    revision_id: i64,
    staged: Option<&StagedBatch>,
    remove_public_ids: &[String],
) -> Result<()> {
    let tenant = scope.tenant();
    let existing = list_for_revision(tx.sql(), scope, revision_id).await?;
    let prev_count = existing.len();
    let any_removed = existing.iter().any(|f| {
        remove_public_ids
            .iter()
            .any(|rem| rem.trim() == f.public_id)
    });
    let mut retained: Vec<(String, String)> = existing
        .into_iter()
        .filter(|f| {
            !remove_public_ids
                .iter()
                .any(|rem| rem.trim() == f.public_id)
        })
        .map(|f| (f.public_id, f.name))
        .collect();

    if let Some(batch) = staged {
        if !batch.files.is_empty() {
            let public_ids: Vec<&str> = batch.files.iter().map(|f| f.public_id.as_str()).collect();
            owner
                .media
                .submit_attachments(
                    tx,
                    scope,
                    AttachmentSubject {
                        kind: MEDIA_SUBJECT,
                        id: &batch.subject_id,
                    },
                    &public_ids,
                )
                .await
                .map_err(map_media_db_error)?;
            for f in &batch.files {
                if !retained.iter().any(|(pid, _)| pid == &f.public_id) {
                    retained.push((f.public_id.clone(), f.name.clone()));
                }
            }
        }
    }

    if retained.len() > MAX_FILES {
        return Err(Error::refused(format!(
            "An article revision may hold at most {MAX_FILES} attachments."
        )));
    }
    if !any_removed && retained.len() == prev_count {
        return Ok(());
    }

    tx.mutate(move |sql| {
        Box::pin(async move {
            let deleted = sql
                .query(
                    "DELETE FROM core_knowledge_files \
                     WHERE tenant_id=$1 AND revision_id=$2 RETURNING id, public_id, name, staff_only",
                    &[&tenant, &revision_id],
                )
                .await?;
            let mut changes = Vec::new();
            let mut restricted = std::collections::HashSet::new();
            for row in deleted {
                let old_id: i64 = row.get(0);
                let old_pid: String = row.get(1);
                let old_name: String = row.get(2);
                if row.get::<_, bool>(3) {
                    restricted.insert(old_pid.clone());
                }
                if !retained.iter().any(|(pid, _)| pid == &old_pid) {
                    changes.push(Change {
                        kind: FILE_RECORD.into(),
                        id: old_id,
                        old: json!({"revision_id": revision_id, "public_id": old_pid, "name": old_name}),
                        new: json!({}),
                    });
                }
            }
            for (idx, (public_id, name)) in retained.into_iter().enumerate() {
                let pos = i32::try_from(idx).unwrap_or(0);
                let row = sql
                    .query_one(
                        "INSERT INTO core_knowledge_files(tenant_id, revision_id, public_id, name, position, staff_only) \
                         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                        &[&tenant, &revision_id, &public_id, &name, &pos, &restricted.contains(&public_id)],
                    )
                    .await?;
                changes.push(Change {
                    kind: FILE_RECORD.into(),
                    id: row.get(0),
                    old: json!({}),
                    new: json!({
                        "revision_id": revision_id,
                        "public_id": public_id,
                        "name": name,
                        "position": pos,
                    }),
                });
            }
            Ok(((), changes))
        })
    })
    .await
}
