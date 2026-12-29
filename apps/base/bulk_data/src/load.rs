//! Fast AI Connect and raw file loading (ADR 39).
//!
//! `base.bulk_data.import.load` accepts Tabular JSON (`columns` + `rows`),
//! JSONL (`jsonl`), or CSV (`csv`), stages the private artifact in
//! `WriteHandler::prepare` outside the commit transaction (ADR 38), and
//! starts the background Queue run immediately on commit (or runs a dry run
//! when `dry_run: true`).
use crate::{
    csv,
    files::FILES,
    mapping::{FieldMap, Mapping, Policy},
    record::{header_key, Registered},
    store, structured, BulkData, Field, Format, Pass, Run, RunState, WriteError, CREATE, FILE_DAYS,
    VIEW, WORKER,
};
use bilibi_agent_api::plans::PlanAuthority;
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Options for a raw file upload (`BulkData::upload_raw`).
#[derive(Clone, Debug)]
pub struct UploadOptions<'a> {
    pub record_type: &'a str,
    pub format: Format,
    pub file_name: &'a str,
    pub start_immediately: bool,
    pub dry_run: bool,
    pub duplicates: Option<Policy>,
    pub source_key: Option<String>,
    /// For a company-scoped record type, the company its records belong to;
    /// when not given, the desk's, else the sole company the person's role
    /// reaches for importing it (refused, asking, when it reaches several).
    pub company: Option<i64>,
}

#[derive(Clone, Debug)]
pub enum LoadSource {
    Tabular {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Jsonl(String),
    Csv {
        text: String,
        mapping: Option<Mapping>,
    },
}

#[derive(Clone, Debug)]
pub struct LoadRequest {
    pub record_type: String,
    pub file_name: Option<String>,
    pub source: LoadSource,
    pub duplicates: Policy,
    pub source_key: Option<String>,
    pub dry_run: bool,
    /// As [`UploadOptions::company`].
    pub company: Option<i64>,
}

struct PreparedBytes {
    format: Format,
    file_name: String,
    header: Vec<String>,
    row_count: i32,
    bytes: Vec<u8>,
    mapping: Mapping,
}

struct SourceFile<'a> {
    format: Format,
    file_name: &'a str,
    header: &'a [String],
    row_count: i32,
    bytes: &'a [u8],
}

struct UploadProof<'a> {
    bulk: &'a BulkData,
    scope: &'a Scope,
    registered: &'a Registered,
    authority: Option<(&'a dyn PlanAuthority, bool)>,
    starts: bool,
    company: OrganisationId,
    prepared: bool,
    byte_count: u64,
}
impl UploadProof<'_> {
    async fn scope(&self, tx: &tokio_postgres::Transaction<'_>) -> Result<Scope> {
        let scope = self
            .bulk
            .upload_authority(tx, self.scope, self.authority, self.prepared)
            .await?;
        self.bulk
            .authorize_upload(tx, &scope, self.registered, self.starts, self.company.get())
            .await?;
        Ok(scope)
    }
}
impl bilibi_artifacts::CreationProof for UploadProof<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, ()> {
        Box::pin(async move {
            let scope = self.scope(tx).await?;
            self.bulk
                .guard_import_copy(tx, &scope, self.registered)
                .await?;
            if self.byte_count > self.bulk.limits(tx).await?.0 {
                return Err(Error::Invalid);
            }
            Ok(())
        })
    }
}

#[derive(Serialize, Deserialize)]
struct StagedLoad {
    run_id: i64,
    artifact: String,
    mapping: Option<Mapping>,
}

fn file_too_large(max_bytes: u64) -> String {
    format!(
        "The file is larger than {}, the most an import accepts.",
        crate::size(max_bytes)
    )
}

fn sanitize_name(raw: Option<&str>, format: Format, record_type: &str) -> String {
    let cleaned: String = raw
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(255)
        .collect();
    if !cleaned.trim().is_empty() {
        return cleaned;
    }
    let slug: String = record_type
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let ext = match format {
        Format::Csv => "csv",
        Format::Jsonl => "jsonl",
    };
    format!("{slug}.{ext}")
}

/// Auto-maps CSV columns to offered fields. Every field's own name and label
/// is matched before any owner synonym, and a column fills one field.
pub(crate) fn auto_mapping(
    offered: &[Field],
    header: &[String],
    duplicates: Policy,
    source_key: Option<String>,
) -> Mapping {
    let eligible: Vec<&Field> = offered
        .iter()
        .filter(|field| {
            field
                .reference
                .is_none_or(|reference| reference.lookup.is_some())
        })
        .collect();
    let mut columns: Vec<Option<&String>> = vec![None; eligible.len()];
    for synonyms in [false, true] {
        for (index, field) in eligible.iter().enumerate() {
            if columns[index].is_some() {
                continue;
            }
            let names: Vec<&String> = if synonyms {
                field.synonyms.iter().collect()
            } else {
                vec![&field.name, &field.label]
            };
            let column = names.into_iter().find_map(|name| {
                let free = |column: &&String| !columns.contains(&Some(*column));
                header
                    .iter()
                    .filter(free)
                    .find(|column| *column == name)
                    .or_else(|| {
                        header.iter().filter(free).find(|column| {
                            let key = header_key(column);
                            !key.is_empty() && key == header_key(name)
                        })
                    })
            });
            columns[index] = column;
        }
    }
    let fields = eligible
        .iter()
        .zip(columns)
        .filter_map(|(field, column)| {
            Some(FieldMap {
                field: field.name.clone(),
                column: Some(column?.clone()),
                ..FieldMap::default()
            })
        })
        .collect();
    Mapping {
        fields,
        source_key,
        duplicates,
    }
}

impl BulkData {
    async fn validate_load(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        request: &LoadRequest,
    ) -> std::result::Result<(&Registered, OrganisationId, PreparedBytes), WriteError> {
        let registered = self.registered(&request.record_type)?;
        let import = registered.import()?;
        bilibi_authz::authorize_key(client, scope, CREATE).await?;
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        let company = self
            .import_company(client, scope, registered, request.company)
            .await?;
        let at = self
            .require_import_scope(client, scope, registered, company.get())
            .await?;
        if request.duplicates == Policy::Update && import.duplicates.is_none() {
            return Err(crate::refused(
                "duplicates",
                "this record type cannot match existing records",
            ));
        }
        let (max_bytes, max_rows) = self.limits(client).await?;
        let (offered, restricted) = self.offered(client, &at, registered).await?;
        let restricted_names: std::collections::HashSet<&str> =
            restricted.iter().map(|f| f.name.as_str()).collect();
        let prepared = match &request.source {
            LoadSource::Tabular { columns, rows } => {
                let parsed = structured::from_tabular(columns, rows, max_rows as usize)
                    .map_err(|why| crate::refused("rows", &why))?;
                if parsed.bytes.len() as u64 > max_bytes {
                    return Err(crate::refused("rows", &file_too_large(max_bytes)));
                }
                if let Some(col) = parsed
                    .header
                    .iter()
                    .find(|col| restricted_names.contains(col.as_str()))
                {
                    return Err(crate::refused(
                        "columns",
                        &format!("column '{col}' is restricted for you, so you cannot import it"),
                    ));
                }
                PreparedBytes {
                    format: Format::Jsonl,
                    file_name: sanitize_name(
                        request.file_name.as_deref(),
                        Format::Jsonl,
                        registered.key,
                    ),
                    header: parsed.header,
                    row_count: parsed.rows.len() as i32,
                    bytes: parsed.bytes,
                    mapping: Mapping {
                        fields: Vec::new(),
                        source_key: request.source_key.clone(),
                        duplicates: request.duplicates,
                    },
                }
            }
            LoadSource::Jsonl(text) => {
                if text.len() as u64 > max_bytes {
                    return Err(crate::refused("jsonl", &file_too_large(max_bytes)));
                }
                let parsed = structured::parse_jsonl(text.as_bytes(), max_rows as usize)
                    .map_err(|why| crate::refused("jsonl", &why))?;
                if parsed.bytes.len() as u64 > max_bytes {
                    return Err(crate::refused("jsonl", &file_too_large(max_bytes)));
                }
                if let Some(col) = parsed
                    .header
                    .iter()
                    .find(|col| restricted_names.contains(col.as_str()))
                {
                    return Err(crate::refused(
                        "jsonl",
                        &format!("field '{col}' is restricted for you, so you cannot import it"),
                    ));
                }
                PreparedBytes {
                    format: Format::Jsonl,
                    file_name: sanitize_name(
                        request.file_name.as_deref(),
                        Format::Jsonl,
                        registered.key,
                    ),
                    header: parsed.header,
                    row_count: parsed.rows.len() as i32,
                    bytes: parsed.bytes,
                    mapping: Mapping {
                        fields: Vec::new(),
                        source_key: request.source_key.clone(),
                        duplicates: request.duplicates,
                    },
                }
            }
            LoadSource::Csv { text, mapping } => {
                if !registered.supports_csv {
                    return Err(crate::refused(
                        "csv",
                        "this record type requires nested fields; send Tabular JSON (columns + rows) or JSONL instead",
                    ));
                }
                if text.len() as u64 > max_bytes {
                    return Err(crate::refused("csv", &file_too_large(max_bytes)));
                }
                let parsed = csv::parse(text.as_bytes(), max_rows as usize)
                    .map_err(|why| crate::refused("csv", &why.message()))?;
                if parsed.rows.is_empty() {
                    return Err(crate::refused("csv", "The file has a header but no rows."));
                }
                let mapping = mapping.clone().unwrap_or_else(|| {
                    auto_mapping(
                        &offered,
                        &parsed.header,
                        request.duplicates,
                        request.source_key.clone(),
                    )
                });
                let restricted_refs: Vec<&Field> = restricted.iter().collect();
                mapping
                    .check(
                        &offered,
                        &restricted_refs,
                        Some(&parsed.header),
                        import.duplicates.is_some(),
                    )
                    .map_err(WriteError::Invalid)?;
                PreparedBytes {
                    format: Format::Csv,
                    file_name: sanitize_name(
                        request.file_name.as_deref(),
                        Format::Csv,
                        registered.key,
                    ),
                    header: parsed.header,
                    row_count: parsed.rows.len() as i32,
                    bytes: text.as_bytes().to_vec(),
                    mapping,
                }
            }
        };
        if prepared.format == Format::Jsonl {
            prepared
                .mapping
                .check_structured(&prepared.header, import.duplicates.is_some())?;
        }
        Ok((registered, company, prepared))
    }

    /// Previews a single-call fast load without creating any run or artifact.
    pub(crate) async fn review_load(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        request: &LoadRequest,
    ) -> std::result::Result<Value, WriteError> {
        let (registered, _, prepared) = self.validate_load(client, scope, request).await?;
        let verb = if request.dry_run { "Check" } else { "Import" };
        let summary = format!(
            "{verb} {} rows of {} as {}{}",
            prepared.row_count,
            prepared.file_name,
            registered.label,
            if request.dry_run {
                "; nothing is written"
            } else if registered.undo.is_some() {
                " (undo available on the run page)"
            } else {
                ""
            }
        );
        Ok(json!({
            "summary": summary,
            "record_type": registered.key,
            "label": registered.label,
            "file_name": prepared.file_name,
            "format": prepared.format.as_str(),
            "rows": prepared.row_count,
            "columns": prepared.header,
            "dry_run": request.dry_run,
            "undo": registered.undo.is_some(),
            "duplicates": prepared.mapping.duplicates.as_str(),
        }))
    }

    async fn upload_authority(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        authority: Option<(&dyn PlanAuthority, bool)>,
        prepared: bool,
    ) -> Result<Scope> {
        let Some((authority, direct_write)) = authority else {
            return Ok(scope.clone());
        };
        let mut verified = authority.verify(tx).await?.scope;
        if prepared
            && verified.agent().is_some()
            && verified.current_company() != scope.current_company()
        {
            let company = scope.current_company().ok_or(Error::Unauthorized)?;
            verified = self
                .authentication
                .reprove_work_company(tx, &verified, company)
                .await?;
        }
        let connection = |scope: &Scope| scope.agent().map(|agent| agent.connection());
        if verified.tenant() != scope.tenant()
            || verified.user() != scope.user()
            || verified.current_company() != scope.current_company()
            || connection(&verified) != connection(scope)
            || verified.actor().person() != scope.actor().person()
            || verified.actor().organisation() != scope.actor().organisation()
            || verified.actor().affiliation() != scope.actor().affiliation()
            || (prepared
                && verified.agent().map(|agent| agent.permission())
                    != scope.agent().map(|agent| agent.permission()))
        {
            return Err(Error::Unauthorized);
        }
        if direct_write
            && !verified
                .agent()
                .is_some_and(|agent| agent.permission().skips_review())
        {
            return Err(Error::Forbidden);
        }
        Ok(verified)
    }

    async fn authorize_upload(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        starts: bool,
        company: i64,
    ) -> Result<Scope> {
        bilibi_authz::authorize_key(client, scope, CREATE).await?;
        if starts {
            bilibi_authz::authorize_key(client, scope, VIEW).await?;
        }
        self.import_scope(client, scope, registered, company)
            .await?
            .ok_or(Error::Forbidden)
    }

    async fn stage_source(
        &self,
        db: &mut Db,
        company: OrganisationId,
        source: SourceFile<'_>,
        proof: &UploadProof<'_>,
    ) -> Result<std::result::Result<(i64, String), String>> {
        if source.header.iter().any(|name| name.contains('\0')) {
            return Ok(Err("Column names must not contain a NUL character.".into()));
        }
        let (tenant, user, kind) = (
            proof.scope.tenant(),
            proof.scope.user(),
            proof.registered.key,
        );
        let name = source.file_name.to_owned();
        let format = source.format.as_str();
        let header = json!(source.header);
        let rows = source.row_count;
        let mut tx = self
            .boundary
            .begin(
                db.get_mut().await?,
                proof.scope.mutation_context("base.bulk_data.import.upload"),
            )
            .await?;
        let live_scope = proof.scope(tx.sql()).await?;
        let scope = &live_scope;
        self.guard_import_copy(tx.sql(), scope, proof.registered)
            .await?;
        let max_bytes = self.limits(tx.sql()).await?.0;
        if proof.byte_count > max_bytes {
            return Ok(Err(file_too_large(max_bytes)));
        }
        let id = tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_one(
                &format!("INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,format,header,row_count) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING {}", store::COLUMNS),
                &[&tenant, &company.get(), &kind, &user, &name, &format, &header, &rows],
            ).await?;
            let run = Run::from_row(&row)?;
            Ok((run.id, vec![Change { kind: "base/bulk_data.run".into(), id: run.id, old: Value::Null, new: crate::evidence(&run) }]))
        })).await?;
        tx.commit().await?;
        self.purge(db, scope, company, crate::files::SOURCE).await;
        let days = self
            .settings
            .get_global(&**db.get().await?, FILE_DAYS)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let files = self
            .artifacts
            .for_owner(scope, company, &FILES)
            .with_creation_proof(proof);
        let stored = files
            .put_expiring(
                db,
                bilibi_artifacts::Reference {
                    subject: id.to_string(),
                    kind: crate::files::SOURCE.into(),
                },
                source.bytes,
                source.format.media_type(),
                days,
            )
            .await;
        match stored {
            Ok(metadata) => Ok(Ok((id, metadata.id))),
            Err(bilibi_artifacts::Error::NotFound) => Err(Error::NotFound),
            Err(bilibi_artifacts::Error::Invalid) => Ok(Err(
                "The file is larger than private documents may be. Split it into smaller files."
                    .into(),
            )),
            Err(bilibi_artifacts::Error::Database(error)) => Err(error),
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Error,
                    "error: an import file could not be stored as a private document: {}",
                    error.code()
                );
                Ok(Err("The file could not be stored: private documents are not available on this server. Ask your administrator.".into()))
            }
        }
    }

    /// Reserves an owned import run and stages its private file before commit.
    pub(crate) async fn prepare_load(
        &self,
        db: &mut Db,
        scope: &Scope,
        request: &LoadRequest,
        authority: &dyn PlanAuthority,
    ) -> std::result::Result<Value, WriteError> {
        let client = db.get().await.map_err(Error::from)?;
        let (registered, company, prepared) = self.validate_load(&**client, scope, request).await?;
        let proof = UploadProof {
            bulk: self,
            scope,
            registered,
            authority: Some((authority, false)),
            starts: true,
            company,
            prepared: true,
            byte_count: prepared.bytes.len() as u64,
        };
        let (run_id, artifact) = self
            .stage_source(
                db,
                company,
                SourceFile {
                    format: prepared.format,
                    file_name: &prepared.file_name,
                    header: &prepared.header,
                    row_count: prepared.row_count,
                    bytes: &prepared.bytes,
                },
                &proof,
            )
            .await?
            .map_err(|message| crate::refused("rows", &message))?;
        serde_json::to_value(StagedLoad {
            run_id,
            artifact,
            mapping: Some(prepared.mapping),
        })
        .map_err(|_| Error::Internal.into())
    }

    /// Publishes a staged file and starts the run inside the caller's transaction.
    pub(crate) async fn commit_load(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        request: &LoadRequest,
        prepared: Option<&Value>,
    ) -> std::result::Result<Value, WriteError> {
        let registered = self.registered(&request.record_type)?;
        registered.validate_company(request.company)?;
        let staged = serde_json::from_value(prepared.cloned().ok_or(Error::Invalid)?)
            .map_err(|_| Error::Internal)?;
        let pass = if request.dry_run {
            Pass::Preview
        } else {
            Pass::Run
        };
        let run = self
            .publish_source(tx, scope, registered, staged, Some(pass))
            .await?;
        let mut answer = self.run_reply(tx.sql(), scope, run).await?;
        answer["undo_available"] = json!(registered.undo.is_some());
        Ok(answer)
    }

    async fn publish_source(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        registered: &Registered,
        staged: StagedLoad,
        pass: Option<Pass>,
    ) -> Result<Run> {
        self.guard_import_copy(tx.sql(), scope, registered).await?;
        let StagedLoad {
            run_id: id,
            artifact,
            mapping,
        } = staged;
        let old = store::load(tx.sql(), scope, id, true).await?;
        if old.erased
            || old.state != RunState::Draft
            || old.source.is_some()
            || old.record_type != registered.key
        {
            return Err(Error::NotFound);
        }
        let at = self
            .authorize_upload(tx.sql(), scope, registered, pass.is_some(), old.company)
            .await?;
        let mapping = mapping
            .map(|mapping| serde_json::to_value(mapping).map_err(|_| Error::Internal))
            .transpose()?;
        let job = if let Some(pass) = pass {
            Some(
                self.enqueue_bulk_job(
                    tx,
                    &at,
                    registered,
                    WORKER,
                    json!({"run": id, "pass": pass.as_str()}),
                )
                .await?
                .id(),
            )
        } else {
            None
        };
        let state = match pass {
            Some(Pass::Preview) => "previewing",
            Some(Pass::Run) => "running",
            None => "draft",
        };
        let pass = pass.map(Pass::as_str);
        let work_company = job.and_then(|_| crate::access::capture_work_company(registered, &at));
        let trace = job.map(|_| tx.context().trace_id.clone());
        let tenant = scope.tenant();
        let run = tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_opt(&format!(
                "UPDATE base_bulk_data_runs SET source_artifact=$3,mapping=$4,state=$5,pass=$6,job_id=$7,trace_id=$8,work_company_id=$9,pass_mappings=CASE WHEN $6::text IS NOT NULL AND jsonb_typeof($4::jsonb)='object' THEN jsonb_set(pass_mappings, ARRAY[$6::text], $4::jsonb, true) ELSE pass_mappings END,version=version+CASE WHEN $7::bigint IS NULL THEN 0 ELSE 1 END,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 AND source_artifact IS NULL AND cardinality(erased_for)=0 RETURNING {}",
                store::COLUMNS,
            ), &[&tenant, &id, &artifact, &mapping, &state, &pass, &job, &trace, &work_company]).await?.ok_or(Error::NotFound)?;
            let run = Run::from_row(&row)?;
            let change = Change { kind: "base/bulk_data.run".into(), id, old: crate::evidence(&old), new: crate::evidence(&run) };
            Ok((run, vec![change]))
        })).await?;
        let changes = self.changes.clone();
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
        });
        Ok(run)
    }

    /// Uploads a raw CSV or JSONL file (up to `bulk_data.import_max_bytes`),
    /// optionally starting the background import immediately. Used by
    /// `POST /api/v1/bulk-data/uploads` for multi-megabyte agent uploads.
    pub async fn upload_raw(
        &self,
        db: &mut Db,
        scope: &Scope,
        options: UploadOptions<'_>,
        bytes: &[u8],
        authority: Option<&dyn PlanAuthority>,
    ) -> Result<std::result::Result<Run, String>> {
        if scope.agent().is_some() != authority.is_some() {
            return Err(Error::Unauthorized);
        }
        let UploadOptions {
            record_type,
            format,
            file_name,
            start_immediately,
            dry_run,
            duplicates,
            source_key,
            company,
        } = options;
        if format == Format::Csv
            && !start_immediately
            && (duplicates.is_some() || source_key.is_some())
        {
            return Ok(Err(
                "Set duplicates and source_key when mapping this CSV draft.".into(),
            ));
        }
        let duplicates = duplicates.unwrap_or_default();
        let registered = self.types.get(record_type).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        let object = db.get_mut().await?;
        let client: &mut tokio_postgres::Client = object;
        bilibi_authz::authorize_key(&*client, scope, CREATE).await?;
        if start_immediately {
            bilibi_authz::authorize_key(&*client, scope, VIEW).await?;
        }
        let filed = match self
            .import_company(&*client, scope, registered, company)
            .await
        {
            Ok(company) => self
                .require_import_scope(&*client, scope, registered, company.get())
                .await
                .map(|at| (company, at)),
            Err(error) => Err(error),
        };
        let (company, at) = match filed {
            Ok(filed) => filed,
            Err(WriteError::Invalid(fields)) => {
                return Ok(Err(fields
                    .into_values()
                    .flatten()
                    .next()
                    .unwrap_or_default()))
            }
            Err(WriteError::Backend(error)) => return Err(error),
            Err(WriteError::Access) => return Err(Error::Forbidden),
            Err(WriteError::NotFound) => return Err(Error::NotFound),
            Err(_) => return Err(Error::Internal),
        };
        if duplicates == Policy::Update && import.duplicates.is_none() {
            return Ok(Err("This record type cannot match existing records.".into()));
        }
        let (max_bytes, max_rows) = self.limits(&*client).await?;
        if bytes.len() as u64 > max_bytes {
            return Ok(Err(file_too_large(max_bytes)));
        }
        let (offered, restricted) = self.offered(&*client, &at, registered).await?;
        let restricted_names: std::collections::HashSet<&str> =
            restricted.iter().map(|f| f.name.as_str()).collect();
        let (header, row_count, stored_bytes, mapping) = match format {
            Format::Csv => {
                if !registered.supports_csv {
                    return Ok(Err(
                        "This record type requires nested fields; upload JSONL instead.".into(),
                    ));
                }
                let parsed = match csv::parse(bytes, max_rows as usize) {
                    Ok(parsed) => parsed,
                    Err(why) => return Ok(Err(why.message())),
                };
                if parsed.rows.is_empty() {
                    return Ok(Err("The file has a header but no rows.".into()));
                }
                let mapping = if start_immediately {
                    let mapped =
                        auto_mapping(&offered, &parsed.header, duplicates, source_key.clone());
                    let restricted_refs: Vec<&Field> = restricted.iter().collect();
                    if let Err(errors) = mapped.check(
                        &offered,
                        &restricted_refs,
                        Some(&parsed.header),
                        import.duplicates.is_some(),
                    ) {
                        let summary = errors
                            .into_iter()
                            .map(|(k, msgs)| format!("{k}: {}", msgs.join(", ")))
                            .collect::<Vec<_>>()
                            .join("; ");
                        return Ok(Err(summary));
                    }
                    Some(mapped)
                } else {
                    None
                };
                (
                    parsed.header,
                    parsed.rows.len() as i32,
                    bytes.to_vec(),
                    mapping,
                )
            }
            Format::Jsonl => {
                let parsed = match structured::parse_jsonl(bytes, max_rows as usize) {
                    Ok(parsed) => parsed,
                    Err(why) => return Ok(Err(why)),
                };
                if let Some(col) = parsed
                    .header
                    .iter()
                    .find(|col| restricted_names.contains(col.as_str()))
                {
                    return Ok(Err(format!(
                        "Field '{col}' is restricted for you, so you cannot import it."
                    )));
                }
                let mapping = Mapping {
                    fields: Vec::new(),
                    source_key,
                    duplicates,
                };
                if let Err(error) =
                    mapping.check_structured(&parsed.header, import.duplicates.is_some())
                {
                    return Ok(Err(match error {
                        WriteError::Invalid(fields) => {
                            fields.into_values().flatten().next().unwrap_or_default()
                        }
                        _ => return Err(Error::Internal),
                    }));
                }
                (
                    parsed.header,
                    parsed.rows.len() as i32,
                    parsed.bytes,
                    Some(mapping),
                )
            }
        };
        if stored_bytes.len() as u64 > max_bytes {
            return Ok(Err(file_too_large(max_bytes)));
        }
        let pass = start_immediately.then_some(if dry_run { Pass::Preview } else { Pass::Run });
        let direct_write = pass == Some(Pass::Run);
        let authority = authority.map(|authority| (authority, direct_write));
        let file_name = sanitize_name(Some(file_name), format, registered.key);
        let proof = UploadProof {
            bulk: self,
            scope,
            registered,
            authority,
            starts: start_immediately,
            company,
            prepared: false,
            byte_count: stored_bytes.len() as u64,
        };
        let staged = self
            .stage_source(
                db,
                company,
                SourceFile {
                    format,
                    file_name: &file_name,
                    header: &header,
                    row_count,
                    bytes: &stored_bytes,
                },
                &proof,
            )
            .await?;
        let (run_id, artifact) = match staged {
            Ok(staged) => staged,
            Err(message) => return Ok(Err(message)),
        };
        let audit_scope = if direct_write {
            scope.clone().saving_without_review()
        } else {
            scope.clone()
        };
        let mut tx = self
            .boundary
            .begin(
                db.get_mut().await?,
                audit_scope.mutation_context("base.bulk_data.import.upload"),
            )
            .await?;
        let live_scope = self
            .upload_authority(tx.sql(), scope, authority, false)
            .await?;
        let mut run = self
            .publish_source(
                &mut tx,
                &live_scope,
                registered,
                StagedLoad {
                    run_id,
                    artifact,
                    mapping,
                },
                pass,
            )
            .await?;
        self.redact_run_mappings(tx.sql(), &live_scope, std::slice::from_mut(&mut run))
            .await?;
        tx.commit().await?;
        Ok(Ok(run))
    }
}
