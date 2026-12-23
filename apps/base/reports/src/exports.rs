//! Prepared exports: a result too large to download at once runs on the
//! Queue as the person who asked (`base/reports.export`, re-proved by Queue
//! on every attempt), is stored as a private artifact of the workplace where
//! they requested it, expires after `reports.export_days`, and appears in the
//! bell when ready.
//! Only the requester reads it, and only while what they may see of the
//! report is what it was when the file was made. A job Queue ends without
//! finishing it (the requester lost the right first, or it ran out of
//! attempts) moves its export to `failed` through Queue's ending hook, as the
//! `reports-monitor` principal. Each export is audited like a download.
use crate::{authorize, contributions, export::Format, store, ReportError, Reports, EXPORT};
use bilibi_artifacts::{Metadata, Operation, Owner, Reference};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_notifications::Notice;
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{
    Ended, Ending, EndingFuture, Execution, Handler, HandlerFuture, Outcome as JobOutcome,
};
use bilibi_tenancy::{ProofFuture, Scope};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
static PARTIES: OnceLock<Arc<bilibi_tenancy::PartyProofs>> = OnceLock::new();

pub(crate) fn bind_parties(
    parties: Arc<bilibi_tenancy::PartyProofs>,
) -> bilibi_module_registry::Result<()> {
    PARTIES.set(parties).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate report parties binding".into())
    })
}

async fn export_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
) -> Result<Vec<i64>, Error> {
    let parties = PARTIES.get().ok_or(Error::Forbidden)?;
    let named = parties.work_organisations(client, scope, &[EXPORT]).await?;
    Ok(named.into_iter().map(|company| company.id.get()).collect())
}

/// The queue worker that prepares one export.
pub const WORKER: &str = "base/reports-export";
/// The system principal Queue's ending hook runs as to fail an export whose
/// job ended without finishing (`System · reports-monitor`).
pub const MONITOR: &str = "reports-monitor";
const KIND: &str = "base_report_export";
/// Exports one person's list shows at most.
const LISTED: i64 = 20;

/// One prepared export as its requester sees it.
#[derive(Clone, Debug, Serialize)]
pub struct Prepared {
    pub id: i64,
    pub report_id: i64,
    pub report_name: String,
    pub format: &'static str,
    /// `queued`, `ready`, `failed` or `expired`.
    pub state: &'static str,
    pub filename: Option<String>,
    pub rows: Option<i32>,
    pub message: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    /// Where a ready export downloads, for its requester only.
    pub path: Option<String>,
}

pub fn path(id: i64) -> String {
    format!("/report-exports/{id}")
}

/// What a requester is told of a request whose job Queue ended without the
/// export finishing it.
const STOPPED: &str = "This export stopped before it was prepared. Prepare it again.";

/// One row as its requester sees it.
fn prepared(row: &tokio_postgres::Row) -> Prepared {
    let id: i64 = row.get(0);
    let state: String = row.get(4);
    let expired: bool = row.get(10);
    let state = match (state.as_str(), expired) {
        ("ready", true) => "expired",
        ("ready", false) => "ready",
        ("failed", _) => "failed",
        _ => "queued",
    };
    let message: Option<String> = row.get(7);
    let format: String = row.get(3);
    Prepared {
        id,
        report_id: row.get(1),
        report_name: row.get(2),
        format: if format == "pdf" { "pdf" } else { "csv" },
        state,
        filename: row.get(5),
        rows: row.get(6),
        message,
        created_at: row.get(8),
        expires_at: row.get(9),
        path: (state == "ready").then(|| path(id)),
    }
}
const COLUMNS: &str = "id, report_id, report_name, format, state, filename, rows, message, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), COALESCE(expires_at <= now(), false)";

/// The artifact owner: an export's bytes belong to its requester, in the
/// company the export was asked in.
pub(crate) struct ExportOwner;
fn subject(id: i64) -> String {
    format!("report-export-{id}")
}
impl Owner for ExportOwner {
    fn owner_id(&self) -> &'static str {
        "base/reports.exports"
    }
    fn lock_for<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
        scope: &'a Scope,
        company: OrganisationId,
        _operation: Operation,
        references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let mut ids: Vec<i64> = references
                .iter()
                .filter_map(|r| r.subject.strip_prefix("report-export-"))
                .filter_map(|id| id.parse::<i64>().ok())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                return Ok(());
            }
            tx.sql()
                .query(
                    "SELECT 1 FROM base_report_exports WHERE tenant_id=$1 AND company_id=$2 AND id=ANY($3) ORDER BY id FOR SHARE",
                    &[&scope.tenant(), &company.get(), &ids],
                )
                .await?;
            Ok(())
        })
    }
    fn authorize<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        operation: Operation,
        reference: Option<&'a Reference>,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let companies = export_companies(client, scope).await?;
            if !companies.contains(&company.get()) {
                return Err(Error::Forbidden);
            }
            let state = match operation {
                Operation::Create => "queued",
                Operation::Read | Operation::Delete => "ready",
                // Expired exports of the company are removed by whoever asks
                // for a new one: they are past use to everyone.
                Operation::Purge => return Ok(()),
                Operation::Retain => return Err(Error::Forbidden),
            };
            let id = reference
                .and_then(|r| r.subject.strip_prefix("report-export-"))
                .and_then(|id| id.parse::<i64>().ok())
                .ok_or(Error::Forbidden)?;
            let found = client
                .query_opt(
                    "SELECT 1 FROM base_report_exports WHERE tenant_id=$1 AND id=$2 AND requester_id=$3 AND company_id=$4 AND state=$5",
                    &[&scope.tenant(), &id, &scope.user(), &company.get(), &state],
                )
                .await?;
            found.map(|_| ()).ok_or(Error::Forbidden)
        })
    }
}

impl Reports {
    /// Asks for a prepared export of a report the reader may run, inside the
    /// caller's audited transaction: the request row and its queue job
    /// commit together. Needs `reports.export` and a current workplace to keep
    /// it in.
    pub async fn prepare_export(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        answers: &BTreeMap<usize, Value>,
        format: Format,
    ) -> Result<i64, ReportError> {
        authorize(tx.sql(), scope, EXPORT).await?;
        let companies = export_companies(tx.sql(), scope).await?;
        let company = scope
            .current_company()
            .map(|company| company.get())
            .filter(|id| companies.contains(id))
            .or_else(|| (companies.len() == 1).then(|| companies[0]))
            .ok_or_else(|| {
                // TODO(copy): several reachable companies and no current company.
                ReportError::Refused(
                    "Prepared exports are kept with a desk, and you have none. Ask your administrator for one."
                        .into(),
                )
            })?;
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        let report = match store::read(tx.sql(), scope.tenant(), scope.user(), id, false).await {
            Err(Error::NotFound) => return Err(ReportError::NotFound),
            other => other?,
        };
        if report.definition.oversight {
            return Err(ReportError::Refused(
                "Oversight results cannot be retained in the parent. Use a live download.".into(),
            ));
        }
        // Each waiting export takes a Queue slot of the whole installation
        // when it runs: one person holds only a few at once.
        let limit = self
            .setting(tx.sql(), scope, contributions::MAX_QUEUED_EXPORTS_KEY)
            .await? as i64;
        let waiting: i64 = tx
            .sql()
            .query_one(
                "SELECT count(*) FROM base_report_exports WHERE tenant_id=$1 AND requester_id=$2 AND state='queued'",
                &[&scope.tenant(), &scope.user()],
            )
            .await
            .map_err(Error::from)?
            .get(0);
        if waiting >= limit {
            return Err(ReportError::Refused(format!(
                "You already have {waiting} exports being prepared, the most allowed at once. Wait for one to be ready, then prepare this one."
            )));
        }
        let answers: BTreeMap<String, Value> = answers
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let answers = json!(answers);
        let (tenant, user, name) = (scope.tenant(), scope.user(), report.name.clone());
        let format_key = format.key();
        let mut export = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let export: i64 = sql
                        .query_one(
                            "INSERT INTO base_report_exports(tenant_id,requester_id,company_id,report_id,report_name,format,answers) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING id",
                            &[&tenant, &user, &company.get(), &id, &name, &format_key, &answers],
                        )
                        .await?
                        .get(0);
                    let new = json!({"report_id": id, "format": format_key, "state": "queued"});
                    Ok((export, vec![Change { kind: KIND.into(), id: export, old: Value::Null, new }]))
                })
            })
            .await?;
        let job = self
            .queue
            .enqueue_for(tx, scope, WORKER, json!({"export": export}))
            .await?
            .id();
        export = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE base_report_exports SET job_id=$3 WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &export, &job],
                    )
                    .await?;
                    Ok((
                        export,
                        vec![Change {
                            kind: KIND.into(),
                            id: export,
                            old: json!({"job_id": null}),
                            new: json!({"job_id": job}),
                        }],
                    ))
                })
            })
            .await?;
        Ok(export)
    }

    /// The reader's own recent exports, newest first; of one report when
    /// `report` is given. Needs `reports.export`.
    pub async fn exports(
        &self,
        db: &Db,
        scope: &Scope,
        report: Option<i64>,
    ) -> Result<Vec<Prepared>, ReportError> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, EXPORT).await?;
        let companies = export_companies(&**client, scope).await?;
        let rows = client
            .query(
                &format!("SELECT {COLUMNS} FROM base_report_exports WHERE tenant_id=$1 AND requester_id=$2 AND company_id = ANY($3) AND ($4::bigint IS NULL OR report_id=$4) ORDER BY created_at DESC, id DESC LIMIT {LISTED}"),
                &[&scope.tenant(), &scope.user(), &companies, &report],
            )
            .await
            .map_err(Error::from)?;
        Ok(rows.iter().map(prepared).collect())
    }

    /// A ready export's file, for its requester only, until it expires, and
    /// only while what they may see of the report is what it was when the
    /// file was made: a lost share, source or field refuses it.
    pub async fn exported(
        &self,
        db: &mut Db,
        scope: &Scope,
        export: i64,
    ) -> Result<crate::File, ReportError> {
        self.exported_bounded(db, scope, export, None).await
    }

    /// [`exported`](Self::exported) bounded to `max_bytes` for inline reads
    /// (such as AI Connect). Authorization, requester, company, expiry and
    /// live report-access checks run before the size cap and before reading
    /// bytes from disk.
    pub async fn exported_within(
        &self,
        db: &mut Db,
        scope: &Scope,
        export: i64,
        max_bytes: usize,
    ) -> Result<crate::File, ReportError> {
        self.exported_bounded(db, scope, export, Some(max_bytes))
            .await
    }

    async fn exported_bounded(
        &self,
        db: &mut Db,
        scope: &Scope,
        export: i64,
        max_bytes: Option<usize>,
    ) -> Result<crate::File, ReportError> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, EXPORT).await?;
        let companies = export_companies(&**client, scope).await?;
        let row = client
            .query_opt(
                "SELECT artifact_id, filename, format, rows, company_id, report_id, access, reference_names, answers FROM base_report_exports WHERE tenant_id=$1 AND id=$2 AND requester_id=$3 AND company_id = ANY($4) AND state='ready' AND (expires_at IS NULL OR expires_at > now())",
                &[&scope.tenant(), &export, &scope.user(), &companies],
            )
            .await
            .map_err(Error::from)?
            .ok_or(ReportError::NotFound)?;
        let (artifact, filename, format, rows): (String, String, String, Option<i32>) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        let company = OrganisationId::new(row.get(4)).map_err(|_| Error::Internal)?;
        let (report, made): (i64, Option<String>) = (row.get(5), row.get(6));
        let reference_names: Vec<crate::ReferenceName> =
            serde_json::from_value(row.get(7)).map_err(|_| Error::Internal)?;
        let answers: Value = row.get(8);
        db.release();
        let current_report = match self.access_report(db, scope, report).await {
            Err(ReportError::Database(error)) => return Err(error.into()),
            other => other.ok(),
        };
        let Some((definition, access)) =
            current_report.filter(|(_, access)| Some(access) == made.as_ref())
        else {
            return Err(ReportError::Refused(
                "What you may see of this report has changed since the file was made. Prepare it again.".into(),
            ));
        };
        if access.contains(":subject:") {
            let format = Format::from_key(&format).ok_or(Error::Internal)?;
            let cap = self.queued_rows(db, scope).await?;
            let input = crate::RunInput {
                answers: serde_json::from_value(answers).map_err(|_| Error::Internal)?,
                ..crate::RunInput::default()
            };
            let file = self
                .export_within(db, scope, definition, &input, format, cap, true)
                .await?;
            if let Some(limit) = max_bytes {
                if file.bytes.len() > limit {
                    return Err(ReportError::TooLarge {
                        max_bytes: limit,
                        byte_size: file.bytes.len() as i64,
                    });
                }
            }
            return Ok(file);
        }
        if !self
            .reference_names_current(db, scope, &reference_names)
            .await?
        {
            return Err(ReportError::Refused(
                "What you may see of this report has changed since the file was made. Prepare it again.".into(),
            ));
        }
        let owned = self.artifacts.for_owner(scope, company, &ExportOwner);
        let document = match max_bytes {
            Some(limit) => owned.read_within(db, &artifact, limit).await,
            None => owned.read(db, &artifact).await,
        }
        .map_err(|error| match error {
            bilibi_artifacts::Error::TooLarge {
                max_bytes,
                byte_size,
            } => ReportError::TooLarge {
                max_bytes,
                byte_size,
            },
            bilibi_artifacts::Error::Database(Error::Forbidden) => ReportError::Forbidden,
            bilibi_artifacts::Error::Database(error) => ReportError::Database(error),
            _ => ReportError::NotFound,
        })?;
        Ok(crate::File {
            reference_names,
            filename,
            content_type: Format::from_key(&format)
                .unwrap_or(Format::Csv)
                .content_type(),
            bytes: document.bytes,
            rows: rows.unwrap_or_default().max(0) as usize,
            empty: false,
        })
    }

    /// One attempt at a prepared export, as its requester. A refusal the
    /// reader can act on (too many rows, a hidden filter) finishes the
    /// request as failed with that sentence; a transient fault retries. A
    /// scheduled delivery rings no bell for a refusal (the delivery records
    /// why instead), and with `skip_empty` an empty result is refused before
    /// anything is stored or announced.
    pub(crate) async fn prepare(
        &self,
        db: &mut Db,
        execution: &Execution,
        export: i64,
        purpose: Purpose,
    ) -> JobOutcome {
        let quiet = matches!(purpose, Purpose::Delivery { .. });
        let Some(scope) = execution.scope() else {
            return JobOutcome::Cancel("not_a_user_job");
        };
        let Some(current) = scope.current_company() else {
            return JobOutcome::Cancel("company_missing");
        };
        let Ok(client) = db.get_mut().await else {
            return JobOutcome::Retry("database_unavailable");
        };
        let row = client
            .query_opt(
                "SELECT report_id, format, answers, company_id, state FROM base_report_exports WHERE tenant_id=$1 AND id=$2 AND requester_id=$3 AND company_id=$4",
                &[&scope.tenant(), &export, &scope.user(), &current.get()],
            )
            .await;
        let row = match row {
            Ok(Some(row)) => row,
            Ok(None) => return JobOutcome::Cancel("export_missing"),
            Err(_) => return JobOutcome::Retry("database_unavailable"),
        };
        // Already finished by an earlier attempt: nothing to do twice.
        if row.get::<_, String>(4) != "queued" {
            return JobOutcome::Completed;
        }
        let (report, format, answers): (i64, String, Value) = (row.get(0), row.get(1), row.get(2));
        let Ok(company) = OrganisationId::new(row.get(3)) else {
            return JobOutcome::Cancel("export_invalid");
        };
        let format = Format::from_key(&format).unwrap_or(Format::Csv);
        let answers: BTreeMap<usize, Value> = answers
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| Some((k.parse().ok()?, v.clone())))
                    .collect()
            })
            .unwrap_or_default();
        let owned = self.artifacts.for_owner(scope, company, &ExportOwner);
        // Expired exports of the company go first; a failure here is not
        // this export's concern.
        let _ = owned.purge_expired(db).await;
        db.release();
        let cap = match self.queued_rows(db, scope).await {
            Ok(cap) => cap,
            Err(_) => {
                return self
                    .give_up(db, execution, scope, export, "settings_unavailable", quiet)
                    .await;
            }
        };
        // What the requester may see is taken before the run: if it changes
        // during the run, the file is refused at download either way.
        let made = async {
            let (definition, access) = self.access_report(db, scope, report).await?;
            let input = crate::RunInput {
                answers,
                ..crate::RunInput::default()
            };
            let file = self
                .export_within(db, scope, definition, &input, format, cap, true)
                .await?;
            Ok::<_, ReportError>((access, file))
        }
        .await;
        let (access, file) = match made {
            Ok((_, file))
                if file.empty && matches!(purpose, Purpose::Delivery { skip_empty: true }) =>
            {
                return match self
                    .finish(db, execution, scope, export, Finished::Failed(EMPTY), quiet)
                    .await
                {
                    Ok(()) => JobOutcome::Completed,
                    Err(_) => JobOutcome::Retry("finish_failed"),
                };
            }
            Ok(made) => made,
            Err(ReportError::Database(_)) => {
                return self
                    .give_up(db, execution, scope, export, "report_unavailable", quiet)
                    .await;
            }
            Err(refused) => {
                let message = refused.to_string();
                return match self
                    .finish(
                        db,
                        execution,
                        scope,
                        export,
                        Finished::Failed(&message),
                        quiet,
                    )
                    .await
                {
                    Ok(()) => JobOutcome::Completed,
                    Err(_) => JobOutcome::Retry("finish_failed"),
                };
            }
        };
        let days = {
            let Ok(client) = db.get().await else {
                return self
                    .give_up(db, execution, scope, export, "database_unavailable", quiet)
                    .await;
            };
            match self
                .setting(&**client, scope, contributions::EXPORT_DAYS_KEY)
                .await
            {
                Ok(days) => days as i64,
                Err(_) => {
                    db.release();
                    return self
                        .give_up(db, execution, scope, export, "settings_unavailable", quiet)
                        .await;
                }
            }
        };
        let reference = Reference {
            subject: subject(export),
            kind: "report-export".into(),
        };
        let stored = owned
            .put_expiring(db, reference, &file.bytes, file.content_type, days)
            .await;
        db.release();
        let metadata = match stored {
            Ok(metadata) => metadata,
            Err(_) => {
                return self
                    .give_up(db, execution, scope, export, "store_failed", quiet)
                    .await;
            }
        };
        match self
            .finish(
                db,
                execution,
                scope,
                export,
                Finished::Ready(&metadata, &file, &access),
                false,
            )
            .await
        {
            Ok(()) => JobOutcome::Completed,
            Err(_) => JobOutcome::Retry("finish_failed"),
        }
    }

    /// A fault that may pass: retried, until the job's last attempt, which
    /// fails the request in words so it never waits for ever.
    async fn give_up(
        &self,
        db: &mut Db,
        execution: &Execution,
        scope: &Scope,
        export: i64,
        code: &'static str,
        quiet: bool,
    ) -> JobOutcome {
        if !last_attempt(execution) {
            return JobOutcome::Retry(code);
        }
        let message = match code {
            "store_failed" => {
                "The file could not be stored. Ask your administrator to check the private document folder setting."
            }
            _ => "The export could not be prepared after several tries. Try again later.",
        };
        match self
            .finish(
                db,
                execution,
                scope,
                export,
                Finished::Failed(message),
                quiet,
            )
            .await
        {
            Ok(()) => JobOutcome::Completed,
            Err(_) => JobOutcome::Retry(code),
        }
    }

    /// Records the outcome and rings the requester's bell, in one audited
    /// transaction fenced by the job's lease.
    async fn finish(
        &self,
        db: &mut Db,
        execution: &Execution,
        scope: &Scope,
        export: i64,
        outcome: Finished<'_>,
        quiet: bool,
    ) -> Result<(), Error> {
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(&mut *client, "reports.export.finish")
            .await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let (state, artifact, filename, rows, message, expires, access) = match &outcome {
            Finished::Ready(metadata, file, access) => (
                "ready",
                Some(metadata.id.clone()),
                Some(file.filename.clone()),
                Some(file.rows as i32),
                None,
                metadata.expires_at.clone(),
                Some(access.to_string()),
            ),
            Finished::Failed(message) => (
                "failed",
                None,
                None,
                None,
                Some(message.chars().take(500).collect::<String>()),
                None,
                None,
            ),
        };
        let reference_names = match &outcome {
            Finished::Ready(_, file, _) => {
                serde_json::to_value(&file.reference_names).map_err(|_| Error::Internal)?
            }
            Finished::Failed(_) => json!([]),
        };
        let new = json!({"state": state, "rows": rows});
        let name: String = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_opt(
                            "UPDATE base_report_exports SET state=$4, artifact_id=$5, filename=$6, rows=$7, message=$8, expires_at=$9::text::timestamptz, access=$10, reference_names=$11, finished_at=now() WHERE tenant_id=$1 AND id=$2 AND requester_id=$3 AND state='queued' RETURNING report_name",
                            &[&tenant, &export, &user, &state, &artifact, &filename, &rows, &message, &expires, &access, &reference_names],
                        )
                        .await?
                        .ok_or(Error::Conflict)?;
                    Ok((row.get(0), vec![Change { kind: KIND.into(), id: export, old: json!({"state": "queued"}), new }]))
                })
            })
            .await?;
        if quiet && matches!(outcome, Finished::Failed(_)) {
            return tx.commit().await;
        }
        let notice = match outcome {
            Finished::Ready(..) => Notice::new("Your export is ready")
                .body(format!("{name}: download it before it expires."))
                .url(path(export))
                .icon("export"),
            Finished::Failed(message) => Notice::new("Your export could not be prepared")
                .body(format!("{name}: {message}"))
                .url("/reports")
                .icon("error"),
        };
        self.notifications
            .notify(&mut tx, scope, &[user], &notice)
            .await?;
        tx.commit().await
    }
}

enum Finished<'a> {
    /// Stored, with what the requester could see when it was made.
    Ready(&'a Metadata, &'a crate::File, &'a str),
    Failed(&'a str),
}

/// Why an export is prepared: the requester asked, or a scheduled delivery
/// fills it.
#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Request,
    Delivery { skip_empty: bool },
}

/// The sentence an empty delivery is skipped with.
pub(crate) const EMPTY: &str = "The result was empty.";

/// Whether this is the job's last attempt.
pub(crate) fn last_attempt(execution: &Execution) -> bool {
    execution.attempt >= execution.max_attempts
}

/// The queue handler bound to [`WORKER`].
pub(crate) struct Preparer(pub Arc<Reports>);
impl Handler for Preparer {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            match args["export"].as_i64() {
                Some(export) if export > 0 => {
                    self.0
                        .prepare(db, execution, export, Purpose::Request)
                        .await
                }
                _ => JobOutcome::Cancel("invalid_arguments"),
            }
        })
    }
}

/// Queue's ending hook for [`WORKER`] (`bilibi_queue::ENDINGS`): an export
/// job that ended without finishing (its requester was refused before it ran,
/// or it ran out of attempts) fails its export, as the monitor principal, so
/// the request never waits in `queued` for a job that is gone. The requester
/// prepares it again from the report.
pub(crate) struct ExportEnded(pub Arc<Reports>);
impl Ending for ExportEnded {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            if scope.principal() != Some(MONITOR) {
                return Err(Error::Forbidden);
            }
            let Some(export) = job.args["export"].as_i64() else {
                return Ok(());
            };
            let (tenant, job_id) = (scope.tenant(), job.job_id);
            // Fenced by the job the export waits on: an ending told late for
            // an earlier job changes nothing, and a settled export owes nothing.
            let Some(row) = tx
                .sql()
                .query_opt(
                    "SELECT report_name, requester_id FROM base_report_exports WHERE tenant_id=$1 AND id=$2 AND job_id=$3 AND state='queued' FOR UPDATE",
                    &[&tenant, &export, &job_id],
                )
                .await?
            else {
                return Ok(());
            };
            let (name, requester): (String, i64) = (row.get(0), row.get(1));
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE base_report_exports SET state='failed', message=$4, finished_at=now() WHERE tenant_id=$1 AND id=$2 AND job_id=$3 AND state='queued'",
                        &[&tenant, &export, &job_id, &STOPPED],
                    )
                    .await?;
                    let change = Change {
                        kind: KIND.into(),
                        id: export,
                        old: json!({"state": "queued"}),
                        new: json!({"state": "failed"}),
                    };
                    Ok(((), vec![change]))
                })
            })
            .await?;
            let notice = Notice::new("Your export could not be prepared")
                .body(format!("{name}: {STOPPED}"))
                .url("/reports")
                .icon("error");
            self.0
                .notifications
                .notify(tx, scope, &[requester], &notice)
                .await
        })
    }
}

/// The worker's arguments: exactly `{"export": <id>}`.
pub(crate) fn validate(args: Value) -> bilibi_database::Result<Value> {
    match args.as_object() {
        Some(object)
            if object.len() == 1
                && object
                    .get("export")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0) =>
        {
            Ok(args)
        }
        _ => Err(Error::Invalid),
    }
}
