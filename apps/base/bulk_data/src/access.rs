//! Who may act on a run and read its file. A run is the tenant's, but the
//! records of a company-scoped type belong to one company, and a file's
//! cells follow the same rules as the records.
use crate::{
    artifact, csv, files::FILES, record::Registered, structured, BulkData, Format, Mapping, Pass,
    Run, SampleRows, WriteError,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use std::collections::HashSet;
use tokio_postgres::GenericClient;

pub(crate) const OTHER_COMPANY: &str = "This import writes records of one company. Only someone with a desk there can check, import, continue or undo it. Ask a tenant owner for a desk if you need one.";

/// Whether `scope` works outside the one company this run's records belong to.
pub(crate) fn outside_run_company(scope: &Scope, company_scoped: bool, run: &Run) -> bool {
    company_scoped && scope.current_company().map(OrganisationId::get) != Some(run.company)
}

/// Releases a held job for the person continuing the run. Their own job runs
/// on (`true`); another person's is cancelled, so nothing more runs as them,
/// and the caller queues one as the person continuing.
pub(crate) async fn release_held(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    job: Option<i64>,
) -> std::result::Result<bool, WriteError> {
    let job = job.ok_or(WriteError::Backend(Error::Conflict))?;
    let own = bilibi_queue::runs_as(tx.sql(), scope, job).await?;
    if own {
        bilibi_queue::resume_for(tx, scope, job).await?;
    } else {
        bilibi_queue::cancel_for(tx, scope, job).await?;
    }
    Ok(own)
}

fn may_hold_restricted(registered: &Registered, field: &str, restricted: &HashSet<String>) -> bool {
    registered.field_restricted(field, None, restricted)
        || registered
            .nested_fields
            .get(field)
            .is_some_and(|names| names.iter().any(|name| restricted.contains(name)))
}

/// Whether a pass's row messages are free of values this viewer cannot read:
/// a message quotes only what the pass read from the file.
pub(crate) fn messages_readable(
    registered: &Registered,
    run: &Run,
    mapping: Option<&Mapping>,
    restricted: &HashSet<String>,
) -> bool {
    let open = |field: &str| !may_hold_restricted(registered, field, restricted);
    restricted.is_empty()
        || match run.format {
            Format::Csv => mapping.is_some_and(|mapping| {
                mapping
                    .fields
                    .iter()
                    .all(|entry| entry.column.is_none() || open(&entry.field))
            }),
            Format::Jsonl => run.header.iter().all(|key| open(key)),
        }
}

/// A CSV cell is judged by the fields its column was mapped to. A viewer with
/// restrictions reads no column the mapping does not account for.
fn cell_readable(
    registered: &Registered,
    mapping: Option<&Mapping>,
    column: &str,
    value: &str,
    restricted: &HashSet<String>,
) -> bool {
    let open = |field: &str| !registered.field_restricted(field, Some(value), restricted);
    open(column)
        && (restricted.is_empty()
            || mapping.is_some_and(|mapping| {
                let mut fields = mapping
                    .fields
                    .iter()
                    .filter(|entry| entry.column.as_deref() == Some(column))
                    .peekable();
                fields.peek().is_some() && fields.all(|entry| open(&entry.field))
            }))
}

fn redact_cells(
    registered: &Registered,
    mapping: Option<&Mapping>,
    header: &[String],
    cells: &mut [String],
    restricted: &HashSet<String>,
) {
    for (column, value) in header.iter().zip(cells) {
        if !cell_readable(registered, mapping, column, value, restricted) {
            value.clear();
        }
    }
}

impl BulkData {
    /// The run's type and the viewer's restricted fields of it, or `None`
    /// when they may read none of its file's values.
    pub(crate) async fn readable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
    ) -> Result<Option<(&Registered, HashSet<String>)>> {
        let Some(registered) = self.types.get(run.record_type.as_str()) else {
            return Ok(None);
        };
        if outside_run_company(scope, registered.company_scoped, run) {
            return Ok(None);
        }
        match registered.authorize_import(client, scope).await {
            Ok(()) => Ok(Some((
                registered,
                registered.restrictions_for(client, scope).await?,
            ))),
            Err(Error::Forbidden | Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// First `limit` parsed rows of the run's uploaded source file for pre-import preview.
    pub(crate) async fn sample_rows(
        &self,
        db: &mut Db,
        scope: &Scope,
        run: &Run,
        limit: usize,
    ) -> Result<SampleRows> {
        if run.erased {
            return Ok(SampleRows::None);
        }
        let Some(source) = run.source.as_deref() else {
            return Ok(SampleRows::None);
        };
        let client = db.get().await?;
        let Some((registered, restricted)) = self.readable(&**client, scope, run).await? else {
            return Ok(SampleRows::Csv(Vec::new()));
        };
        let offered = if run.format == Format::Jsonl {
            self.offered(&**client, scope, registered).await?.0
        } else {
            Vec::new()
        };
        let company = OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
        let document = match self
            .artifacts
            .for_owner(scope, company, &FILES)
            .read(db, source)
            .await
        {
            Ok(doc) => doc,
            Err(_) => return Ok(SampleRows::None),
        };
        match run.format {
            Format::Csv => match csv::sample(&document.bytes, limit) {
                Ok(mut parsed) => {
                    for row in &mut parsed.rows {
                        redact_cells(
                            registered,
                            run.mapping.as_ref(),
                            &parsed.header,
                            row,
                            &restricted,
                        );
                    }
                    Ok(SampleRows::Csv(parsed.rows))
                }
                Err(_) => Ok(SampleRows::None),
            },
            Format::Jsonl => match structured::sample_jsonl(&document.bytes, limit) {
                Ok(parsed) => {
                    let mut rows = parsed.rows;
                    for row in &mut rows {
                        row.retain(|key, value| {
                            offered.iter().any(|field| field.name == *key)
                                && !registered.value_restricted(key, value, &restricted)
                        });
                    }
                    Ok(SampleRows::Jsonl(rows))
                }
                Err(_) => Ok(SampleRows::None),
            },
        }
    }

    /// The file of a pass's failed rows: the file's own columns (or JSONL
    /// objects) plus why each failed, as far as the viewer may read them.
    pub async fn failed_rows(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        pass: Pass,
    ) -> Result<(String, Vec<u8>, &'static str)> {
        let client = db.get().await?;
        let run = self.run(&**client, scope, id).await?;
        let source = run.source.clone().ok_or(Error::NotFound)?;
        let (registered, restricted) = self
            .readable(&**client, scope, &run)
            .await?
            .ok_or(Error::Forbidden)?;
        let offered = if run.format == Format::Jsonl {
            self.offered(&**client, scope, registered).await?.0
        } else {
            Vec::new()
        };
        let mapping = run.produced_mapping(pass);
        let messages = messages_readable(registered, &run, mapping, &restricted);
        let company = OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
        let document = self
            .artifacts
            .for_owner(scope, company, &FILES)
            .read(db, &source)
            .await
            .map_err(artifact)?;
        let failed = db
            .get()
            .await?
            .query(
                "SELECT row_number,message FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass=$3 AND outcome='error' ORDER BY row_number",
                &[&scope.tenant(), &run.id, &pass.as_str()],
            )
            .await?;
        let reason = |row: &tokio_postgres::Row| {
            row.get::<_, Option<String>>(1)
                .filter(|_| messages)
                .unwrap_or_default()
        };
        let suffix = match pass {
            Pass::Preview => "dry-run-errors",
            Pass::Run => "failed-rows",
        };
        match run.format {
            Format::Csv => {
                let parsed =
                    csv::parse(&document.bytes, usize::MAX).map_err(|_| Error::Internal)?;
                let rows = failed.iter().filter_map(|row| {
                    let index = usize::try_from(row.get::<_, i32>(0)).ok()?.checked_sub(1)?;
                    let mut cells = parsed.rows.get(index)?.clone();
                    redact_cells(registered, mapping, &parsed.header, &mut cells, &restricted);
                    cells.push(reason(row));
                    Some(cells)
                });
                let column = if parsed.header.iter().any(|name| name == "Error") {
                    "Import error"
                } else {
                    "Error"
                };
                let bytes = csv::write(
                    parsed
                        .header
                        .iter()
                        .map(String::as_str)
                        .chain(std::iter::once(column)),
                    rows,
                );
                let stem = run
                    .file_name
                    .strip_suffix(".csv")
                    .or_else(|| run.file_name.strip_suffix(".CSV"))
                    .unwrap_or(&run.file_name);
                Ok((format!("{stem}-{suffix}.csv"), bytes, "text/csv"))
            }
            Format::Jsonl => {
                let parsed = structured::parse_jsonl(&document.bytes, usize::MAX)
                    .map_err(|_| Error::Internal)?;
                let rows: Vec<_> = failed
                    .iter()
                    .filter_map(|row| {
                        let index = usize::try_from(row.get::<_, i32>(0)).ok()?.checked_sub(1)?;
                        let mut object = parsed.rows.get(index)?.clone();
                        object.retain(|key, value| {
                            !registered.value_restricted(key, value, &restricted)
                                && (restricted.is_empty()
                                    || offered.iter().any(|field| field.name == *key))
                        });
                        Some((object, reason(row)))
                    })
                    .collect();
                let bytes = structured::write_failed_jsonl(
                    rows.iter().map(|(object, error)| (object, error.clone())),
                );
                let stem = run
                    .file_name
                    .strip_suffix(".jsonl")
                    .or_else(|| run.file_name.strip_suffix(".JSONL"))
                    .or_else(|| run.file_name.strip_suffix(".json"))
                    .unwrap_or(&run.file_name);
                Ok((
                    format!("{stem}-{suffix}.jsonl"),
                    bytes,
                    "application/x-ndjson",
                ))
            }
        }
    }
}
