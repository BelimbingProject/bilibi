//! File-staging write handlers (`core.knowledge.article.create` and
//! `core.knowledge.article.save`) supporting inline base64 files, live-page
//! uploads, `$ref` plan chaining when no files are sent, and `creates()`.
use crate::{
    files::{self, StagedBatch},
    operations::{map_err, owner},
    operations_schemas::{parse_create_input, parse_save_input, revision_json},
    ARTICLE_RECORD, MAX_FILES, MODULE,
};
use bilibi_agent_api::{
    decode_inline_files, has_inline_files, inline_files_len, plans::PlanAuthority,
    refuse_review_files, ContractFileRef, CreatedRecord, OperationClient, OperationFuture,
    PrepareFuture, WriteHandler,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_media::UploadRef;
use bilibi_tenancy::Scope;
use serde_json::Value;
use tokio_postgres::GenericClient;

async fn preview_with_client<C: GenericClient + Sync>(
    input: &Value,
    scope: &Scope,
    client: &C,
    is_create: bool,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    if is_create {
        let parsed = parse_create_input(input)?;
        let res = owner()?
            .preview_create_article(client, scope, &parsed)
            .await
            .map_err(|e| map_err(e, "title"))?;
        Ok(res.into())
    } else {
        let parsed = parse_save_input(input)?;
        let res = owner()?
            .preview_save_article(client, scope, &parsed)
            .await
            .map_err(|e| map_err(e, "article_id"))?;
        Ok(res.into())
    }
}

pub(crate) struct CreateArticleOp;
pub(crate) static CREATE_ARTICLE: CreateArticleOp = CreateArticleOp;

impl WriteHandler for CreateArticleOp {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<CreatedRecord> {
        Some(CreatedRecord {
            kind: ARTICLE_RECORD,
            id_pointer: "/id",
        })
    }
    fn record_name(&self) -> Option<&'static str> {
        Some("Knowledge articles")
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        inline_files_len(input, "files")
    }
    fn prepares(&self) -> bool {
        true
    }
    fn prepares_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepares_preview_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move { refuse_review_files(input, "files") })
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let decoded = decode_inline_files(input, "files", MAX_FILES)?;
            let refs: Vec<UploadRef<'_>> = decoded.iter().map(|f| f.as_ref().into()).collect();
            owner()?
                .inspect_contract_files(db, scope, "new", &refs)
                .await?;
            Ok(None)
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_with_client(input, scope, tx, true).await,
                None => preview_with_client(input, scope, client.sql_client().await?, true).await,
            }
        })
    }
    fn prepare_with_files<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        authority: &'a dyn PlanAuthority,
        files: &'a [ContractFileRef<'a>],
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let inline = decode_inline_files(input, "files", MAX_FILES)?;
            let mut all: Vec<UploadRef<'_>> = files.iter().copied().map(Into::into).collect();
            all.extend(inline.iter().map(|f| UploadRef::from(f.as_ref())));
            if all.is_empty() {
                return Ok(None);
            }
            let subject_id = files::new_staging_subject(scope.user());
            let staged = owner()?
                .stage_contract_files(db, scope, authority, subject_id, &all)
                .await?;
            Ok(staged.and_then(|b| serde_json::to_value(b).ok()))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.commit_prepared(tx, scope, input, None)
    }
    fn commit_prepared<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let parsed = parse_create_input(input)?;
            let staged: Option<StagedBatch> = match prepared {
                Some(v) if !v.is_null() => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|_| bilibi_agent_api::Error::Backend(Error::Internal))?,
                ),
                _ => None,
            };
            let rev = owner()?
                .create_article(tx, scope, &parsed, staged.as_ref())
                .await
                .map_err(|e| map_err(e, "title"))?;
            Ok(revision_json(&rev).into())
        })
    }
}

pub(crate) struct SaveArticleOp;
pub(crate) static SAVE_ARTICLE: SaveArticleOp = SaveArticleOp;

impl WriteHandler for SaveArticleOp {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn accepts_files(&self) -> bool {
        true
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        inline_files_len(input, "files")
    }
    fn prepares(&self) -> bool {
        true
    }
    fn prepares_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    fn prepares_preview_input(&self, input: &Value) -> bool {
        has_inline_files(input, "files")
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move { refuse_review_files(input, "files") })
    }
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let parsed = parse_save_input(input)?;
            let decoded = decode_inline_files(input, "files", MAX_FILES)?;
            let refs: Vec<UploadRef<'_>> = decoded.iter().map(|f| f.as_ref().into()).collect();
            let subj = parsed.article_id.to_string();
            owner()?
                .inspect_contract_files(db, scope, &subj, &refs)
                .await?;
            Ok(None)
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_with_client(input, scope, tx, false).await,
                None => preview_with_client(input, scope, client.sql_client().await?, false).await,
            }
        })
    }
    fn prepare_with_files<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        authority: &'a dyn PlanAuthority,
        files: &'a [ContractFileRef<'a>],
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let parsed = parse_save_input(input)?;
            let inline = decode_inline_files(input, "files", MAX_FILES)?;
            let mut all: Vec<UploadRef<'_>> = files.iter().copied().map(Into::into).collect();
            all.extend(inline.iter().map(|f| UploadRef::from(f.as_ref())));
            if all.is_empty() {
                return Ok(None);
            }
            let staged = owner()?
                .stage_contract_files(db, scope, authority, parsed.article_id.to_string(), &all)
                .await?;
            Ok(staged.and_then(|b| serde_json::to_value(b).ok()))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.commit_prepared(tx, scope, input, None)
    }
    fn commit_prepared<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let parsed = parse_save_input(input)?;
            let staged: Option<StagedBatch> = match prepared {
                Some(v) if !v.is_null() => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|_| bilibi_agent_api::Error::Backend(Error::Internal))?,
                ),
                _ => None,
            };
            let rev = owner()?
                .save_article(tx, scope, &parsed, staged.as_ref())
                .await
                .map_err(|e| map_err(e, "article_id"))?;
            Ok(revision_json(&rev).into())
        })
    }
}
