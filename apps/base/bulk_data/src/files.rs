//! A run's files (issue 133): the uploaded CSV is a private artifact owned by
//! the run (Artifacts owner `base.bulk_data`), and the file of failed rows is
//! written from it on every download, through a `Download` contribution that
//! reads the artifact each time. An export's file is a private artifact owned
//! by the export (kind `export`, subject `export:{id}`), served the same way.
//! Neither is read once an owner's erasure has marked its run or export
//! (`privacy`), which also lets that erasure delete it.
//! `RunFiles::authorize` applies the import or export access rules to each
//! file, including the workplace proof for company-scoped types.
//! Both kinds expire after `bulk_data.file_days`;
//! each upload and each export first purges the company's expired ones
//! (Artifacts' bounded batch, as Reports' prepared exports do), and an hourly
//! scheduled sweep purges the rest in every tenant, so expired bytes go even
//! from a company where nobody uploads or exports again.
use crate::{BulkData, Pass, CREATE, EXPORTED, EXPORT_VIEW, VIEW};
use bilibi_artifacts::{Operation, Owner, Reference};
use bilibi_authz::authorize_proof;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::Erasure;
use bilibi_tenancy::{NamedOrganisation, PartyProofs, ProofClient, ProofFuture, Scope};
use bilibi_ui::download::{Download, DownloadFuture, DownloadRequest, FileBody};
use std::sync::{Arc, OnceLock};

/// The stable Artifacts owner id; Base also binds the adapter type.
pub const ARTIFACT_OWNER: &str = "base.bulk_data";
/// The artifact kind of an uploaded file.
pub const SOURCE: &str = "import-source";

pub struct RunFiles;
/// The one adapter instance Base and the facade share.
pub static FILES: RunFiles = RunFiles;
static PARTIES: OnceLock<Arc<PartyProofs>> = OnceLock::new();
static TYPE_SCOPES: OnceLock<std::collections::HashMap<&'static str, bool>> = OnceLock::new();

pub(crate) fn is_company_scoped(record_type: &str) -> Result<bool> {
    TYPE_SCOPES
        .get()
        .and_then(|types| types.get(record_type))
        .copied()
        .ok_or(Error::NotFound)
}

pub(crate) async fn operating_named(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    keys: &[&str],
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let Some(parties) = PARTIES.get() else {
        return Ok(Vec::new());
    };
    parties.work_organisations(client, scope, keys).await
}

pub(crate) async fn import_companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    keys: &[&str],
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let mut companies = operating_named(client, scope, keys).await?;
    companies.retain(|company| !company.archived);
    if let Some(index) = companies
        .iter()
        .position(|company| Some(company.id) == scope.current_company())
    {
        companies[..=index].rotate_right(1);
    }
    Ok(companies)
}

pub(crate) async fn operating(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    keys: &[&str],
) -> Result<Vec<i64>> {
    Ok(operating_named(client, scope, keys)
        .await?
        .into_iter()
        .map(|company| company.id.get())
        .collect())
}

pub(crate) fn bind(
    parties: Arc<PartyProofs>,
    type_scopes: std::collections::HashMap<&'static str, bool>,
) -> bilibi_module_registry::Result<()> {
    let _ = TYPE_SCOPES.set(type_scopes);
    PARTIES.set(parties).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate import files binding".into())
    })
}

/// Every live company of the tenant, archived included, for read-only exports.
pub(crate) async fn live_companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> bilibi_database::Result<Vec<NamedOrganisation>> {
    let parties = PARTIES.get().ok_or(Error::Forbidden)?;
    parties.organisations_in_scope(client, scope).await
}

/// Whether `company` is a live company of the tenant (archived included).
pub(crate) async fn has_live_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: OrganisationId,
) -> bilibi_database::Result<bool> {
    let parties = PARTIES.get().ok_or(Error::Forbidden)?;
    Ok(parties
        .organisation_name(client, scope, company)
        .await?
        .is_some())
}

/// The tenant's companies a run of a company-scoped record type may be for.
pub(crate) async fn companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> bilibi_database::Result<Vec<NamedOrganisation>> {
    let mut companies = live_companies(client, scope).await?;
    companies.retain(|company| !company.archived);
    Ok(companies)
}

pub(crate) async fn company_name(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: i64,
) -> bilibi_database::Result<String> {
    let parties = PARTIES.get().ok_or(Error::Forbidden)?;
    let id = OrganisationId::new(company).map_err(|_| Error::Internal)?;
    Ok(parties
        .organisation_name(client, scope, id)
        .await?
        .map_or_else(|| format!("company {company}"), |found| found.name))
}

/// The company a new run and its file are filed under, once
/// `BulkData::import_company` has settled a company-scoped type's default.
/// The records of a company-scoped type belong to the `named` company, else
/// the desk's. Any other run takes the desk's company or the tenant's primary
/// one: that filing is storage only, grants nothing and needs no desk (ADR 19).
pub(crate) async fn filing_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_scoped: bool,
    named: Option<i64>,
) -> std::result::Result<OrganisationId, crate::WriteError> {
    let no_company = || {
        crate::refused(
            "company",
            "This tenant has no company yet. Add the tenant's own company first.",
        )
    };
    let desk = scope.current_company();
    if company_scoped {
        let companies = companies(client, scope).await?;
        let company = match named.or(desk.map(OrganisationId::get)) {
            Some(id) => companies
                .iter()
                .find(|company| company.id.get() == id)
                .ok_or_else(|| {
                    crate::refused(
                        "company_id",
                        "Choose a company of this tenant that is not archived.",
                    )
                })?,
            None if companies.is_empty() => return Err(no_company()),
            None => {
                return Err(crate::refused(
                    "company_id",
                    "Choose the company these records belong to.",
                ))
            }
        }
        .id;
        return Ok(company);
    }
    if let Some(company) = desk {
        return Ok(company);
    }
    let parties = PARTIES.get().ok_or(Error::Forbidden)?;
    let company = parties
        .primary_organisation(client, scope)
        .await?
        .ok_or_else(no_company)?;
    parties.organisation(client, scope, company).await?;
    Ok(company)
}

impl Owner for RunFiles {
    fn owner_id(&self) -> &'static str {
        ARTIFACT_OWNER
    }
    // The filing company can be storage only. The owner checks work access
    // when the run's registered record type is company-scoped.
    fn requires_desk(&self, _operation: Operation) -> bool {
        false
    }
    fn lock_for<'a>(
        &'a self,
        tx: &'a bilibi_database::MutationTransaction<'_>,
        scope: &'a Scope,
        company: OrganisationId,
        _operation: Operation,
        references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let mut runs = Vec::new();
            let mut exports = Vec::new();
            for reference in references {
                match reference.kind.as_str() {
                    SOURCE => {
                        if let Ok(id) = reference.subject.parse::<i64>() {
                            runs.push(id);
                        }
                    }
                    EXPORTED => {
                        if let Some(id) = reference
                            .subject
                            .strip_prefix("export:")
                            .and_then(|s| s.parse::<i64>().ok())
                        {
                            exports.push(id);
                        }
                    }
                    _ => {}
                }
            }
            runs.sort_unstable();
            runs.dedup();
            if !runs.is_empty() {
                tx.sql()
                    .query(
                        "SELECT 1 FROM base_bulk_data_runs WHERE tenant_id=$1 AND company_id=$2 AND id=ANY($3) ORDER BY id FOR SHARE",
                        &[&scope.tenant(), &company.get(), &runs],
                    )
                    .await?;
            }
            exports.sort_unstable();
            exports.dedup();
            if !exports.is_empty() {
                tx.sql()
                    .query(
                        "SELECT 1 FROM base_bulk_data_exports WHERE tenant_id=$1 AND company_id=$2 AND id=ANY($3) ORDER BY id FOR SHARE",
                        &[&scope.tenant(), &company.get(), &exports],
                    )
                    .await?;
            }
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
            let parties = PARTIES.get().ok_or(Error::Forbidden)?;
            match operation {
                Operation::Create | Operation::Delete => {
                    parties.organisation(client, scope, company).await?;
                }
                _ => {
                    parties
                        .organisation_name(client, scope, company)
                        .await?
                        .ok_or(Error::NotFound)?;
                }
            }
            if operation == Operation::Purge {
                let capability = match reference.map(|reference| reference.kind.as_str()) {
                    Some(EXPORTED) => EXPORT_VIEW,
                    Some(SOURCE) => CREATE,
                    None => VIEW,
                    _ => return Err(Error::NotFound),
                };
                if reference.is_some_and(|reference| reference.kind == EXPORTED)
                    && scope.principal().is_none()
                    && !bilibi_authz::holds_proof(client, scope, capability).await?
                {
                    parties
                        .work_target(client, scope, company, capability)
                        .await?;
                    return Ok(());
                }
                return authorize_proof(client, scope, capability).await;
            }
            let reference = reference.ok_or(Error::NotFound)?;
            let (table, id, capability) = match reference.kind.as_str() {
                SOURCE => (
                    "base_bulk_data_runs",
                    reference.subject.parse::<i64>(),
                    if operation == Operation::Read {
                        VIEW
                    } else {
                        CREATE
                    },
                ),
                EXPORTED => (
                    "base_bulk_data_exports",
                    reference
                        .subject
                        .strip_prefix("export:")
                        .ok_or(Error::NotFound)?
                        .parse::<i64>(),
                    EXPORT_VIEW,
                ),
                _ => return Err(Error::NotFound),
            };
            if !bilibi_authz::holds_proof(client, scope, capability).await? {
                parties
                    .work_target(client, scope, company, capability)
                    .await?;
            }
            let id = id.map_err(|_| Error::NotFound)?;
            let live = operation == Operation::Read
                || (reference.kind == SOURCE && operation == Operation::Create);
            let starter = if table == "base_bulk_data_exports" {
                Some(scope.user())
            } else {
                None
            };
            let record_type: String = client
                .query_opt(
                    &format!("SELECT record_type FROM {table} WHERE tenant_id=$1 AND id=$2 AND ($3::bigint IS NULL OR started_by=$3) AND company_id=$4{}",
                        if live { " AND cardinality(erased_for)=0" } else { "" }),
                    &[&scope.tenant(), &id, &starter, &company.get()],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
            if is_company_scoped(&record_type)? && scope.principal().is_none() {
                // Another desk's file answers as a missing one does.
                parties
                    .work_target(client, scope, company, capability)
                    .await
                    .map_err(|error| match error {
                        Error::Forbidden => Error::NotFound,
                        other => other,
                    })?;
            } else {
                authorize_proof(client, scope, capability).await?;
            }
            Ok(())
        })
    }
    fn expire<'a>(
        &'a self,
        tx: &'a mut bilibi_database::MutationTransaction<'_>,
        company: OrganisationId,
        metadata: &'a bilibi_artifacts::Metadata,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            if metadata.reference.kind != SOURCE {
                return Ok(());
            }
            let run: i64 = metadata
                .reference
                .subject
                .parse()
                .map_err(|_| Error::Internal)?;
            let tenant = tx.context().tenant;
            let artifact = metadata.id.clone();
            tx.mutate(move |sql| Box::pin(async move {
                if sql.execute(
                    "UPDATE base_bulk_data_runs SET source_artifact=NULL WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND source_artifact=$4",
                    &[&tenant, &company.get(), &run, &artifact],
                ).await? == 0 {
                    return Ok(((), Vec::new()));
                }
                let cleared = sql.execute(
                    "UPDATE base_bulk_data_rows SET row_data=NULL WHERE tenant_id=$1 AND run_id=$2 AND row_data IS NOT NULL",
                    &[&tenant, &run],
                ).await?;
                Ok(((), vec![bilibi_database::Change {
                    kind: "base/bulk_data.run".into(), id: run,
                    old: serde_json::json!({"has_source": true}),
                    new: serde_json::json!({"has_source": false, "expired_row_snapshots": cleared}),
                }]))
            })).await
        })
    }
    fn erasure_subject<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        grant: &'a Erasure,
        subject: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            // An export's subject is `export:{id}`; an import run's is its id.
            let (table, id) = match subject.strip_prefix("export:") {
                Some(id) => ("base_bulk_data_exports", id),
                None => ("base_bulk_data_runs", subject),
            };
            let (Ok(id), Some(person)) = (id.parse::<i64>(), grant.person()) else {
                return Ok(false);
            };
            Ok(client
                .query_opt(
                    &format!(
                        "SELECT 1 FROM {table} WHERE tenant_id=$1 AND id=$2 AND $3=ANY(erased_for)"
                    ),
                    &[&grant.tenant(), &id, &person.get()],
                )
                .await?
                .is_some())
        })
    }
}

/// `/imports/{id}/failed-rows`: the rows of a pass that did not go in, with
/// the file's own columns and an Error column, ready to fix and upload again.
/// `pass=preview` gives the dry run's.
pub(crate) struct FailedRows(pub Arc<BulkData>);

impl Download<Scope, Error> for FailedRows {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            let id = request
                .path
                .get("id")
                .and_then(|id| id.parse::<i64>().ok())
                .ok_or(Error::NotFound)?;
            let pass = match request.query.get("pass").map(String::as_str) {
                Some("preview") => Pass::Preview,
                None | Some("run") => Pass::Run,
                Some(_) => return Err(Error::NotFound),
            };
            let (name, bytes, media_type) = self
                .0
                .failed_rows(request.db, request.scope, id, pass)
                .await?;
            Ok(FileBody::attachment(bytes, media_type, &name))
        })
    }
}

/// `/imports/template?record_type=...`: downloadable CSV header template for
/// any flat-compatible importable record type.
pub(crate) struct TemplateFile(pub Arc<BulkData>);

impl Download<Scope, Error> for TemplateFile {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            let record_type = request
                .query
                .get("record_type")
                .map(String::as_str)
                .filter(|value| !value.is_empty())
                .ok_or(Error::NotFound)?;
            let object = request.db.get().await?;
            let client: &tokio_postgres::Client = object;
            let (name, bytes) = self
                .0
                .csv_template(client, request.scope, record_type)
                .await?;
            Ok(FileBody::attachment(bytes, "text/csv", &name))
        })
    }
}

/// `/exports/{id}/file`: a finished export's CSV, read through Artifacts on
/// every download, so each one is audited.
pub(crate) struct ExportFile(pub Arc<BulkData>);

impl Download<Scope, Error> for ExportFile {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            let id = request
                .path
                .get("id")
                .and_then(|id| id.parse::<i64>().ok())
                .ok_or(Error::NotFound)?;
            let (name, bytes) = self.0.export_file(request.db, request.scope, id).await?;
            Ok(FileBody::attachment(bytes, "text/csv", &name))
        })
    }
}

impl BulkData {
    /// Purges the company's expired run files: Artifacts' bounded batch, so
    /// a backlog drains over the next uploads and exports. A file that
    /// cannot be purged is logged by its content-free code, and Artifacts
    /// records the attempt and holds it for an operator after its limit.
    pub(crate) async fn purge(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: OrganisationId,
        kind: &str,
    ) {
        match self
            .artifacts
            .for_owner(scope, company, &FILES)
            .purge_expired_kind(db, kind)
            .await
        {
            Ok(report) => {
                for (_, error) in &report.failed {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: an expired bulk-data file could not be purged: {}",
                        error.code()
                    );
                }
            }
            Err(error) => bilibi_module_registry::server_log!(
                Warning,
                "warning: expired bulk-data files could not be purged: {}",
                error.code()
            ),
        }
    }
}

pub(crate) const SWEEP: &str = "base/bulk_data.file-sweep";
const SWEEP_WORKER: &str = "base/bulk_data-file-sweep";

fn no_arguments(args: serde_json::Value) -> bilibi_database::Result<serde_json::Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::WORKERS, SWEEP_WORKER, crate::provenance!(), &bilibi_queue::Worker { max_attempts: 3, validate: |args| bilibi_schedule::worker::validate(args, no_arguments) }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::HANDLERS, SWEEP_WORKER, crate::provenance!(), &bilibi_queue::HandlerBinding { service: SWEEP, capability: bilibi_schedule::EXECUTE }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_schedule::DEFINITIONS, "base/bulk_data-file-sweep", crate::provenance!(), &bilibi_schedule::Definition {
    name: "Purge expired import and export files", expression: "41 * * * *", timezone: "Etc/UTC",
    task_name: "Base Bulk Data file sweep", worker: SWEEP_WORKER, args: || serde_json::json!({}),
    overlap: bilibi_schedule::Overlap::Forbid, misfire: bilibi_schedule::Misfire::Coalesce, reach: bilibi_schedule::Reach::Installation, owner_route: None,
}) }

/// The hourly sweep: one bounded batch of expired run files in every tenant,
/// purged by Artifacts as its sweeper. A file that cannot be purged is logged
/// by its content-free code; Artifacts records the attempt and holds it for
/// an operator after its limit, as for any purge.
pub(crate) struct Sweep {
    pub schedule: Arc<bilibi_schedule::Schedule>,
    pub artifacts: Arc<bilibi_artifacts::Artifacts>,
}
impl bilibi_queue::Handler for Sweep {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a bilibi_queue::Execution,
        args: serde_json::Value,
    ) -> bilibi_queue::HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            let swept = self.artifacts.sweep_expired(db, &FILES).await;
            match swept {
                Ok(report) => {
                    for (_, error) in &report.failed {
                        bilibi_module_registry::server_log!(
                            Warning,
                            "warning: an expired bulk-data file could not be purged: {}",
                            error.code()
                        );
                    }
                    bilibi_queue::Outcome::Completed
                }
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: expired bulk-data files could not be swept: {}",
                        error.code()
                    );
                    bilibi_queue::Outcome::Retry("files_unavailable")
                }
            }
        }))
    }
}
