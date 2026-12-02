//! Fast AI Connect and raw streaming import loading (ADR 39).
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
    record::Registered,
    store, structured, work_company, BulkData, Field, Format, Pass, Run, RunState, WriteError,
    CREATE, FILE_DAYS, WORKER,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Options for a raw streaming file upload (`BulkData::upload_raw`).
#[derive(Clone, Debug)]
pub struct UploadOptions<'a> {
    pub record_type: &'a str,
    pub format: Format,
    pub file_name: &'a str,
    pub start_immediately: bool,
    pub dry_run: bool,
    pub duplicates: Policy,
    pub source_key: Option<String>,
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
}

struct PreparedBytes {
    format: Format,
    file_name: String,
    header: Vec<String>,
    row_count: i32,
    bytes: Vec<u8>,
    mapping: Mapping,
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

fn normal(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Auto-maps CSV columns to offered fields when the caller supplies CSV without
/// an explicit mapping.
pub(crate) fn auto_mapping(
    offered: &[Field],
    header: &[String],
    duplicates: Policy,
    source_key: Option<String>,
) -> Mapping {
    let fields = offered
        .iter()
        .filter(|field| {
            field
                .reference
                .is_none_or(|reference| reference.lookup.is_some())
        })
        .filter_map(|field| {
            let column = header.iter().find(|col| *col == &field.name).or_else(|| {
                let target = normal(&field.name);
                let label = normal(&field.label);
                header.iter().find(|col| {
                    let norm = normal(col);
                    norm == target || norm == label
                })
            })?;
            Some(FieldMap {
                field: field.name.clone(),
                column: Some(column.clone()),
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
    ) -> std::result::Result<(&Registered, PreparedBytes), WriteError> {
        bilibi_authz::authorize_key(client, scope, CREATE).await?;
        let registered = self.registered(&request.record_type)?;
        let import = registered.import()?;
        bilibi_authz::authorize_key(client, scope, import.capability).await?;
        work_company(scope, "import")?;
        if request.duplicates == Policy::Update && import.duplicates.is_none() {
            return Err(crate::refused(
                "duplicates",
                "this record type cannot match existing records",
            ));
        }
        let (max_bytes, max_rows) = self.limits(client).await?;
        let (offered, restricted) = self.offered(client, scope, registered).await?;
        let restricted_names: std::collections::HashSet<&str> =
            restricted.iter().map(|f| f.name.as_str()).collect();
        let prepared = match &request.source {
            LoadSource::Tabular { columns, rows } => {
                let parsed = structured::from_tabular(columns, rows, max_rows as usize)
                    .map_err(|why| crate::refused("rows", &why))?;
                if parsed.bytes.len() as u64 > max_bytes {
                    return Err(crate::refused(
                        "rows",
                        &format!(
                            "The payload is larger than {}, the most an import accepts.",
                            crate::size(max_bytes)
                        ),
                    ));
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
                if let Some(key) = &request.source_key {
                    if !parsed.header.iter().any(|col| col == key) {
                        return Err(crate::refused(
                            "source_key",
                            "names a column the payload does not have",
                        ));
                    }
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
                    return Err(crate::refused(
                        "jsonl",
                        &format!(
                            "The payload is larger than {}, the most an import accepts.",
                            crate::size(max_bytes)
                        ),
                    ));
                }
                let parsed = structured::parse_jsonl(text.as_bytes(), max_rows as usize)
                    .map_err(|why| crate::refused("jsonl", &why))?;
                if parsed.bytes.len() as u64 > max_bytes {
                    return Err(crate::refused(
                        "jsonl",
                        &format!(
                            "The payload is larger than {}, the most an import accepts.",
                            crate::size(max_bytes)
                        ),
                    ));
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
                    return Err(crate::refused(
                        "csv",
                        &format!(
                            "The file is larger than {}, the most an import accepts.",
                            crate::size(max_bytes)
                        ),
                    ));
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
        Ok((registered, prepared))
    }

    /// Previews a single-call fast load without creating any run or artifact.
    pub(crate) async fn review_load(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        request: &LoadRequest,
    ) -> std::result::Result<Value, WriteError> {
        let (registered, prepared) = self.validate_load(client, scope, request).await?;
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

    /// Stages the run row and private artifact outside the commit transaction
    /// (`WriteHandler::prepare`, ADR 38).
    pub(crate) async fn prepare_load(
        &self,
        db: &mut Db,
        scope: &Scope,
        request: &LoadRequest,
    ) -> std::result::Result<Value, WriteError> {
        let object = db
            .get_mut()
            .await
            .map_err(|error| WriteError::from(Error::from(error)))?;
        let client: &mut tokio_postgres::Client = object;
        let (registered, prepared) = self.validate_load(&*client, scope, request).await?;
        let company = work_company(scope, "import")?;
        let (tenant, user, kind) = (scope.tenant(), scope.user(), registered.key);
        let name = prepared.file_name.clone();
        let format_str = prepared.format.as_str();
        let header = json!(prepared.header);
        let rows = prepared.row_count;
        let mut tx = self
            .boundary
            .begin(
                client,
                scope.mutation_context("base.bulk_data.import.upload"),
            )
            .await?;
        let id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,format,header,row_count) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING {}", store::COLUMNS), &[&tenant, &company.get(), &kind, &user, &name, &format_str, &header, &rows]).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.id, vec![Change { kind: "base/bulk_data.run".into(), id: run.id, old: Value::Null, new: crate::evidence(&run) }]))
                })
            })
            .await?;
        tx.commit().await?;
        self.purge(client, scope, company).await;
        let days = self
            .settings
            .get_global(&*client, FILE_DAYS)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let stored = self
            .artifacts
            .for_owner(scope, company, &FILES)
            .put_expiring(
                client,
                bilibi_artifacts::Reference {
                    subject: id.to_string(),
                    kind: crate::files::SOURCE.into(),
                },
                &prepared.bytes,
                prepared.format.media_type(),
                days,
            )
            .await;
        let artifact = match stored {
            Ok(metadata) => metadata.id,
            Err(bilibi_artifacts::Error::Invalid) => return Err(crate::refused(
                "rows",
                "The file is larger than private documents may be. Split it into smaller batches.",
            )),
            Err(bilibi_artifacts::Error::Database(error)) => return Err(error.into()),
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Error,
                    "error: an AI import file could not be stored as a private document: {}",
                    error.code()
                );
                return Err(WriteError::Backend(Error::Internal));
            }
        };
        Ok(json!({
            "run_id": id,
            "artifact": artifact,
            "mapping": prepared.mapping,
        }))
    }

    /// Binds the staged artifact to the reserved run and immediately enqueues
    /// the background import (or preview) job inside the caller's transaction.
    pub(crate) async fn commit_load(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        request: &LoadRequest,
        prepared: Option<&Value>,
    ) -> std::result::Result<Value, WriteError> {
        bilibi_authz::authorize_key(tx.sql(), scope, CREATE).await?;
        let registered = self.registered(&request.record_type)?;
        let import = registered.import()?;
        bilibi_authz::authorize_key(tx.sql(), scope, import.capability).await?;
        work_company(scope, "import")?;
        let Some(staged) = prepared else {
            return Err(WriteError::Backend(Error::Invalid));
        };
        let run_id = staged["run_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(WriteError::Backend(Error::Internal))?;
        let artifact = staged["artifact"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(WriteError::Backend(Error::Internal))?
            .to_owned();
        let mapping = staged["mapping"].clone();
        let old = store::load(tx.sql(), scope, run_id, true).await?;
        if old.state != RunState::Draft || old.source.is_some() || old.record_type != registered.key
        {
            return Err(WriteError::Stale);
        }
        let pass = if request.dry_run {
            Pass::Preview
        } else {
            Pass::Run
        };
        let state = match pass {
            Pass::Preview => "previewing",
            Pass::Run => "running",
        };
        let job = self
            .queue
            .enqueue_for(
                tx,
                scope,
                WORKER,
                json!({"run": old.id, "pass": pass.as_str()}),
            )
            .await?;
        let trace = tx.context().trace_id.clone();
        let tenant = scope.tenant();
        let user = scope.user();
        let id = old.id;
        let label = registered.label.clone();
        let undo_supported = registered.undo.is_some();
        let run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(
                        &format!(
                            "UPDATE base_bulk_data_runs SET source_artifact=$3,mapping=$4,state=$5,pass=$6,next_row=0,job_id=$7,trace_id=$8,finished_at=NULL,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 AND source_artifact IS NULL RETURNING {}",
                            store::COLUMNS
                        ),
                        &[&tenant, &id, &artifact, &mapping, &state, &pass.as_str(), &job.id(), &trace],
                    ).await?;
                    let run = Run::from_row(&row)?;
                    Ok((
                        run.clone(),
                        vec![Change {
                            kind: "base/bulk_data.run".into(),
                            id,
                            old: crate::evidence(&old),
                            new: crate::evidence(&run),
                        }],
                    ))
                })
            })
            .await?;
        let changes = self.changes.clone();
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change {
                tenant,
                user: Some(user),
            });
        });
        let mut answer = run.json(&label);
        answer["undo_available"] = json!(undo_supported);
        Ok(answer)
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
    ) -> Result<std::result::Result<Run, String>> {
        let UploadOptions {
            record_type,
            format,
            file_name,
            start_immediately,
            dry_run,
            duplicates,
            source_key,
        } = options;
        let registered = self.types.get(record_type).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        let object = db.get_mut().await?;
        let client: &mut tokio_postgres::Client = object;
        bilibi_authz::authorize_key(&*client, scope, CREATE).await?;
        bilibi_authz::authorize_key(&*client, scope, import.capability).await?;
        let company = match work_company(scope, "import") {
            Ok(company) => company,
            Err(WriteError::Invalid(fields)) => {
                return Ok(Err(fields
                    .into_values()
                    .flatten()
                    .next()
                    .unwrap_or_default()))
            }
            Err(_) => return Err(Error::Internal),
        };
        if duplicates == Policy::Update && import.duplicates.is_none() {
            return Ok(Err("This record type cannot match existing records.".into()));
        }
        let (max_bytes, max_rows) = self.limits(&*client).await?;
        if bytes.len() as u64 > max_bytes {
            return Ok(Err(format!(
                "The file is larger than {}, the most an import accepts.",
                crate::size(max_bytes)
            )));
        }
        let (offered, restricted) = self.offered(&*client, scope, registered).await?;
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
                (
                    parsed.header,
                    parsed.rows.len() as i32,
                    parsed.bytes,
                    Some(Mapping {
                        fields: Vec::new(),
                        source_key,
                        duplicates,
                    }),
                )
            }
        };
        let name = sanitize_name(Some(file_name), format, registered.key);
        let format_str = format.as_str();
        let header_json = json!(header);
        let (tenant, user, kind) = (scope.tenant(), scope.user(), registered.key);
        let mut tx = self
            .boundary
            .begin(
                client,
                scope.mutation_context("base.bulk_data.import.upload"),
            )
            .await?;
        let id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,format,header,row_count) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING {}", store::COLUMNS), &[&tenant, &company.get(), &kind, &user, &name, &format_str, &header_json, &row_count]).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.id, vec![Change { kind: "base/bulk_data.run".into(), id: run.id, old: Value::Null, new: crate::evidence(&run) }]))
                })
            })
            .await?;
        tx.commit().await?;
        self.purge(client, scope, company).await;
        let days = self
            .settings
            .get_global(&*client, FILE_DAYS)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let stored = self
            .artifacts
            .for_owner(scope, company, &FILES)
            .put_expiring(
                client,
                bilibi_artifacts::Reference {
                    subject: id.to_string(),
                    kind: crate::files::SOURCE.into(),
                },
                &stored_bytes,
                format.media_type(),
                days,
            )
            .await;
        let artifact = match stored {
            Ok(metadata) => metadata.id,
            Err(bilibi_artifacts::Error::Invalid) => return Ok(Err(
                "The file is larger than private documents may be. Split it into smaller files."
                    .into(),
            )),
            Err(bilibi_artifacts::Error::Database(error)) => return Err(error),
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Error,
                    "error: an import file could not be stored as a private document: {}",
                    error.code()
                );
                return Ok(Err(
                    "The file could not be stored: private documents are not available on this server. Ask your administrator."
                        .into(),
                ));
            }
        };
        let mut tx = self
            .boundary
            .begin(
                client,
                scope.mutation_context("base.bulk_data.import.upload"),
            )
            .await?;
        let run = if start_immediately {
            let pass = if dry_run { Pass::Preview } else { Pass::Run };
            let state = if dry_run { "previewing" } else { "running" };
            let job = self
                .queue
                .enqueue_for(
                    &mut tx,
                    scope,
                    WORKER,
                    json!({"run": id, "pass": pass.as_str()}),
                )
                .await?;
            let trace = tx.context().trace_id.clone();
            let mapping_json =
                serde_json::to_value(mapping.unwrap_or_default()).map_err(|_| Error::Internal)?;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(
                        &format!(
                            "UPDATE base_bulk_data_runs SET source_artifact=$3,mapping=$4,state=$5,pass=$6,next_row=0,job_id=$7,trace_id=$8,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 AND source_artifact IS NULL RETURNING {}",
                            store::COLUMNS
                        ),
                        &[&tenant, &id, &artifact, &mapping_json, &state, &pass.as_str(), &job.id(), &trace],
                    ).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.run".into(), id, old: Value::Null, new: crate::evidence(&run) }]))
                })
            })
            .await?
        } else {
            let mapping_json = mapping
                .map(|m| serde_json::to_value(m).map_err(|_| Error::Internal))
                .transpose()?;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(
                        &format!(
                            "UPDATE base_bulk_data_runs SET source_artifact=$3,mapping=COALESCE($4,mapping),updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 AND source_artifact IS NULL RETURNING {}",
                            store::COLUMNS
                        ),
                        &[&tenant, &id, &artifact, &mapping_json],
                    ).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.run".into(), id, old: Value::Null, new: json!({"source": "stored", "version": run.version}) }]))
                })
            })
            .await?
        };
        tx.commit().await?;
        self.wake(tenant, user);
        Ok(Ok(run))
    }
}
