//! Who may act on a run and read its file. A run is the tenant's, but the
//! records of a company-scoped type belong to one company, only the person
//! who uploaded a file changes its mapping, and another person's file cells
//! follow the same rules as the records.
use crate::{
    artifact, csv, files::FILES, record::Registered, structured, BulkData, Format, Mapping, Pass,
    Run, SampleRows, WriteError,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use std::collections::HashSet;
use tokio_postgres::GenericClient;

pub(crate) const OTHER_COMPANY: &str = "This import writes records of one company. Switch to your desk there to check, import, continue or undo it. Ask a tenant owner for a desk there if you have none.";
pub(crate) const OTHER_STARTER: &str =
    "Only the person who uploaded this file can change its mapping or check it.";

pub(crate) enum FileAccess<'a> {
    /// The person's own upload: every value of it.
    Own,
    /// Another person's upload, less the person's restricted fields.
    Shared(&'a Registered, HashSet<String>),
    Hidden,
}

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
/// a message quotes only what the pass read from the file or the mapping.
pub(crate) fn messages_readable(
    registered: &Registered,
    run: &Run,
    mapping: Option<&Mapping>,
    restricted: &HashSet<String>,
) -> bool {
    let open = |field: &str| !may_hold_restricted(registered, field, restricted);
    restricted.is_empty()
        || match run.format {
            Format::Csv => {
                mapping.is_some_and(|mapping| mapping.fields.iter().all(|entry| open(&entry.field)))
            }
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
    pub(crate) async fn file_access(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
    ) -> Result<FileAccess<'_>> {
        if run.started_by == scope.user() {
            return Ok(FileAccess::Own);
        }
        let Some(registered) = self.types.get(run.record_type.as_str()) else {
            return Ok(FileAccess::Hidden);
        };
        if outside_run_company(scope, registered.company_scoped, run) {
            return Ok(FileAccess::Hidden);
        }
        match registered.authorize_import(client, scope).await {
            Ok(()) => Ok(FileAccess::Shared(
                registered,
                registered.restrictions_for(client, scope).await?,
            )),
            Err(Error::Forbidden | Error::NotFound) => Ok(FileAccess::Hidden),
            Err(error) => Err(error),
        }
    }

    /// A pass's job runs as the person who queues it, so a file field
    /// restricted for them would fail every row.
    pub(crate) async fn require_fields(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        run: &Run,
        mapping: Option<&Mapping>,
    ) -> std::result::Result<(), WriteError> {
        let restricted = self.offered(client, scope, registered).await?.1;
        let used: Vec<&String> = match run.format {
            Format::Csv => mapping
                .into_iter()
                .flat_map(|mapping| mapping.fields.iter().map(|entry| &entry.field))
                .collect(),
            Format::Jsonl => run.header.iter().collect(),
        };
        match used
            .into_iter()
            .find(|name| restricted.iter().any(|field| field.name == **name))
        {
            Some(name) => Err(crate::refused(
                "run_id",
                &format!("Field '{name}' is restricted for you, so you cannot import it."),
            )),
            None => Ok(()),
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
        let shared = match self.file_access(&**client, scope, run).await? {
            FileAccess::Own => None,
            FileAccess::Shared(registered, restricted) => Some((registered, restricted)),
            FileAccess::Hidden => return Ok(SampleRows::Csv(Vec::new())),
        };
        let offered = match &shared {
            Some((registered, _)) if run.format == Format::Jsonl => {
                self.offered(&**client, scope, registered).await?.0
            }
            _ => Vec::new(),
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
                    if let Some((registered, restricted)) = &shared {
                        for row in &mut parsed.rows {
                            redact_cells(
                                registered,
                                run.mapping.as_ref(),
                                &parsed.header,
                                row,
                                restricted,
                            );
                        }
                    }
                    Ok(SampleRows::Csv(parsed.rows))
                }
                Err(_) => Ok(SampleRows::None),
            },
            Format::Jsonl => match structured::sample_jsonl(&document.bytes, limit) {
                Ok(parsed) => {
                    let mut rows = parsed.rows;
                    if let Some((registered, restricted)) = &shared {
                        for row in &mut rows {
                            row.retain(|key, value| {
                                offered.iter().any(|field| field.name == *key)
                                    && !registered.value_restricted(key, value, restricted)
                            });
                        }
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
        let shared = match self.file_access(&**client, scope, &run).await? {
            FileAccess::Own => None,
            FileAccess::Shared(registered, restricted) => Some((registered, restricted)),
            FileAccess::Hidden => return Err(Error::Forbidden),
        };
        let offered = match &shared {
            Some((registered, _)) if run.format == Format::Jsonl => {
                self.offered(&**client, scope, registered).await?.0
            }
            _ => Vec::new(),
        };
        let mapping = run.produced_mapping(pass);
        let messages = shared.as_ref().is_none_or(|(registered, restricted)| {
            messages_readable(registered, &run, mapping, restricted)
        });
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
                    if let Some((registered, restricted)) = &shared {
                        redact_cells(registered, mapping, &parsed.header, &mut cells, restricted);
                    }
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
                        if let Some((registered, restricted)) = &shared {
                            object.retain(|key, value| {
                                !registered.value_restricted(key, value, restricted)
                                    && (restricted.is_empty()
                                        || offered.iter().any(|field| field.name == *key))
                            });
                        }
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
