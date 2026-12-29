//! Who may act on a run and read its file. A run is the tenant's, but the
//! records of a company-scoped type belong to one company, only the person
//! who uploaded a file changes its mapping, and another person's file cells
//! follow the same rules as the records.
use crate::{
    artifact, csv, files::FILES, record::Registered, structured, BulkData, ExportRun, Format,
    Mapping, Pass, Run, SampleRows, WriteError,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use futures_util::TryStreamExt;
use std::collections::{btree_map::Entry, BTreeMap, HashSet};
use tokio_postgres::GenericClient;

pub(crate) const OTHER_STARTER: &str =
    "Only the person who uploaded this file can change its mapping or check it.";

pub(crate) enum FileAccess<'a> {
    /// The person's own upload: every value of it.
    Own,
    /// Another person's upload, less the person's restricted fields, read
    /// as this scope.
    Shared(&'a Registered, HashSet<String>, Box<Scope>),
    Hidden,
}

/// Whether a job's `scope` works outside the one company this run's records
/// belong to.
pub(crate) fn outside_company(scope: &Scope, company_scoped: bool, company: i64) -> bool {
    company_scoped && scope.current_company().map(OrganisationId::get) != Some(company)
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
pub(crate) fn cell_readable(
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

pub(crate) fn capture_work_company(registered: &Registered, scope: &Scope) -> Option<i64> {
    registered
        .keep_desk
        .then(|| scope.current_company().map_or(0, OrganisationId::get))
}

impl BulkData {
    pub(crate) async fn continuing_desk(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        work_company: Option<i64>,
        field: &str,
    ) -> std::result::Result<Scope, WriteError> {
        match work_company {
            None => Err(crate::refused(
                field,
                "The original workplace is unavailable.",
            )),
            Some(0) => Ok(self
                .authentication
                .reprove_without_work_company(client, scope)
                .await?),
            Some(id) => {
                let company = OrganisationId::new(id).map_err(|_| Error::Internal)?;
                self.reprove_scope(client, scope, company)
                    .await?
                    .ok_or_else(|| {
                        crate::refused(
                            field,
                            "You need access to the desk where this work started.",
                        )
                    })
            }
        }
    }

    pub(crate) async fn continuing_import_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        run: &Run,
    ) -> std::result::Result<Scope, WriteError> {
        if !registered.keep_desk {
            return self
                .require_import_scope(client, scope, registered, run.company)
                .await;
        }
        let at = self
            .continuing_desk(client, scope, run.work_company, "run_id")
            .await?;
        registered.authorize_import(client, &at).await?;
        Ok(at)
    }

    /// Re-proves `scope` at `company`, treating both `Forbidden` and
    /// `Unauthorized` (for example a provider-bound AI connection or a saved
    /// permission above the role cap at that company) as no access rather than
    /// a bad token.
    pub(crate) async fn reprove_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<Option<Scope>> {
        match self
            .authentication
            .reprove_work_company(client, scope, company)
            .await
        {
            Ok(at) => Ok(Some(at)),
            Err(Error::Forbidden | Error::Unauthorized) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Admits a reader of tenant-wide imports or of imports at an eligible
    /// workplace. `authorize_run_view` checks access to a specific run.
    pub(crate) async fn authorize_view(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<()> {
        let companies = crate::files::operating(client, scope, &[crate::VIEW]).await?;
        if companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, crate::VIEW).await?;
        }
        Ok(())
    }

    pub(crate) async fn reachable_company_caps(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        held: &std::collections::BTreeSet<&'static str>,
        company_keys: &[&str],
    ) -> Result<Vec<(Scope, std::collections::BTreeSet<&'static str>)>> {
        let mut reachable = Vec::new();
        if company_keys.is_empty() {
            return Ok(reachable);
        }
        for company in crate::files::import_companies(client, scope, company_keys).await? {
            if scope.current_company() == Some(company.id) {
                reachable.push((scope.clone(), held.clone()));
            } else if let Some(at) = self.reprove_scope(client, scope, company.id).await? {
                let caps = bilibi_authz::effective_capabilities(client, &at).await?;
                reachable.push((at, caps));
            }
        }
        Ok(reachable)
    }

    pub(crate) fn history_types(&self) -> (Vec<&'static str>, Vec<&'static str>) {
        self.types
            .values()
            .map(|registered| registered.key)
            .partition(|key| self.types[key].company_scoped)
    }

    pub(crate) async fn load_authorized_run(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run_id: i64,
        lock: bool,
    ) -> Result<Run> {
        self.authorize_view(client, scope).await?;
        let run = crate::store::load(client, scope, run_id, lock).await?;
        self.authorize_run_view(client, scope, &run).await?;
        Ok(run)
    }

    pub(crate) async fn authorize_run_view(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
    ) -> Result<()> {
        let registered = self
            .types
            .get(run.record_type.as_str())
            .ok_or(Error::NotFound)?;
        if registered.company_scoped {
            let companies = crate::files::operating(client, scope, &[crate::VIEW]).await?;
            if !companies.contains(&run.company) {
                return Err(Error::NotFound);
            }
            return Ok(());
        }
        bilibi_authz::authorize_key(client, scope, crate::VIEW).await
    }

    /// One authorized scope for importing `registered`, checking the companies
    /// the person holds a desk (or all-desks) in (ADR 19).
    /// Returns `Err(Error::NotFound)` if `registered` does not support import.
    pub(crate) async fn require_any_import_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
    ) -> Result<Scope> {
        let import = registered.import()?;
        if !registered.company_scoped {
            registered.authorize_import(client, scope).await?;
            return Ok(scope.clone());
        }
        let allows = |held: &std::collections::BTreeSet<&'static str>| {
            held.contains(import.capability)
                && registered
                    .create_capability
                    .is_none_or(|key| held.contains(key))
        };
        for company in crate::files::import_companies(client, scope, &[import.capability]).await? {
            let at = if scope.current_company() == Some(company.id) {
                scope.clone()
            } else {
                let Some(at) = self.reprove_scope(client, scope, company.id).await? else {
                    continue;
                };
                at
            };
            if allows(&bilibi_authz::effective_capabilities(client, &at).await?) {
                registered.authorize_import(client, &at).await?;
                return Ok(at);
            }
        }
        registered.authorize_import(client, scope).await?;
        Err(Error::Forbidden)
    }

    /// The scope the person imports this record type as: their own, or, for
    /// the records of one company, one proved to work there, whatever desk
    /// they are on. `None` when they may not.
    pub(crate) async fn import_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        company: i64,
    ) -> Result<Option<Scope>> {
        let at = if outside_company(scope, registered.company_scoped, company) {
            let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
            match self.reprove_scope(client, scope, company).await? {
                Some(at) => at,
                None => return Ok(None),
            }
        } else {
            scope.clone()
        };
        match registered.authorize_import(client, &at).await {
            Ok(()) => Ok(Some(at)),
            Err(Error::Forbidden | Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The scope the person exports this record type as: their own, or, for
    /// the records of one company, one proved to work there, whatever desk
    /// they are on. `None` when they may not.
    pub(crate) async fn export_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        export: &crate::Export,
        company: i64,
    ) -> Result<Option<Scope>> {
        let at = if outside_company(scope, registered.company_scoped, company) {
            let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
            match self.reprove_scope(client, scope, company).await? {
                Some(at) => at,
                None => return Ok(None),
            }
        } else {
            scope.clone()
        };
        match bilibi_authz::authorize_key(client, &at, export.capability).await {
            Ok(()) => Ok(Some(at)),
            Err(Error::Forbidden | Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The tenant's operating companies (archived included, since export is
    /// read-only) that the person may export `registered` from (ADR 19).
    pub(crate) async fn export_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        export: &crate::Export,
    ) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
        let mut reached = Vec::new();
        for company in crate::files::operating_named(client, scope, &[export.capability]).await? {
            let id = company.id.get();
            let at = if outside_company(scope, registered.company_scoped, id) {
                let Some(at) = self.reprove_scope(client, scope, company.id).await? else {
                    continue;
                };
                at
            } else {
                scope.clone()
            };
            if bilibi_authz::effective_capabilities(client, &at)
                .await?
                .contains(export.capability)
            {
                reached.push(company);
            }
        }
        Ok(reached)
    }

    /// The company an export targets and is filed under (ADR 19). For a
    /// company-scoped record type: the company named in the request, else the
    /// desk's, else the sole live operating company the person can access for
    /// exporting it; when it reaches several, the request asks, never guesses.
    /// Any tenant-wide export uses the desk or the tenant's primary company
    /// (storage only, needing no desk).
    pub(crate) async fn export_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        export: &crate::Export,
        named: Option<i64>,
    ) -> std::result::Result<OrganisationId, WriteError> {
        registered.validate_company(named)?;
        if !registered.company_scoped {
            return crate::files::filing_company(client, scope, false, None).await;
        }
        if let Some(id) = named {
            let company = OrganisationId::new(id)
                .map_err(|_| crate::refused("company_id", "Choose a company of this tenant."))?;
            if !crate::files::has_live_company(client, scope, company).await? {
                return Err(crate::refused(
                    "company_id",
                    "Choose a company of this tenant.",
                ));
            }
            return Ok(company);
        }
        if let Some(desk) = default_company(scope)? {
            return Ok(desk);
        }
        match self
            .export_companies(client, scope, registered, export)
            .await?
            .as_slice()
        {
            [only] => Ok(only.id),
            [] if crate::files::live_companies(client, scope)
                .await?
                .is_empty() =>
            {
                Err(crate::refused(
                    "company",
                    "This tenant has no company yet. Add the tenant's own company first.",
                ))
            }
            [] => Err(crate::refused(
                "company_id",
                &format!(
                    "You have no access to export {} for any company; ask your administrator for a desk and a role at one.",
                    registered.label.to_lowercase()
                ),
            )),
            _ => Err(crate::refused(
                "company_id",
                "Choose the company these records belong to.",
            )),
        }
    }

    /// [`Self::export_scope`], refusing with `WriteError::Access` (`Forbidden`,
    /// never `Unauthorized` / `invalid_token`).
    pub(crate) async fn require_export_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        export: &crate::Export,
        company: i64,
    ) -> std::result::Result<Scope, WriteError> {
        self.export_scope(client, scope, registered, export, company)
            .await?
            .ok_or(WriteError::Access)
    }

    /// The company a new run and its file are filed under (ADR 19). The
    /// records of a company-scoped type belong to the company the upload
    /// names, else the desk's, else the sole company the person's role
    /// reaches for importing them (a tenant with one company is the simplest
    /// case); when it reaches several, the upload asks, never guesses. Any
    /// other run is filed as [`crate::files::filing_company`] says.
    pub(crate) async fn import_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        named: Option<i64>,
    ) -> std::result::Result<OrganisationId, WriteError> {
        registered.validate_company(named)?;
        let chosen =
            named.is_some() || (registered.company_scoped && default_company(scope)?.is_some());
        if !registered.company_scoped || chosen {
            return crate::files::filing_company(client, scope, registered.company_scoped, named)
                .await;
        }
        match self.import_companies(client, scope, registered.key).await?.as_slice() {
            [only] => Ok(only.id),
            [] if crate::files::companies(client, scope).await?.is_empty() => {
                crate::files::filing_company(client, scope, registered.company_scoped, named).await
            }
            [] => Err(crate::refused(
                "company_id",
                &format!(
                    "You have no access to import {} for any company; ask your administrator for a desk and a role at one.",
                    registered.label.to_lowercase()
                ),
            )),
            _ => Err(crate::refused("company_id", "Choose the company these records belong to.")),
        }
    }

    /// [`Self::import_scope`], refusing with the company's name.
    pub(crate) async fn require_import_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        company: i64,
    ) -> std::result::Result<Scope, WriteError> {
        if let Some(at) = self
            .import_scope(client, scope, registered, company)
            .await?
        {
            return Ok(at);
        }
        if !registered.company_scoped {
            return Err(Error::Forbidden.into());
        }
        let name = crate::files::company_name(client, scope, company).await?;
        Err(crate::refused(
            "company_id",
            &format!(
                "You have no access to import {} for {name}; ask your administrator for a desk and a role there.",
                registered.label.to_lowercase()
            ),
        ))
    }

    pub(crate) async fn run_scope(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
    ) -> Result<Option<Scope>> {
        match self.types.get(run.record_type.as_str()) {
            Some(registered) => {
                self.import_scope(client, scope, registered, run.company)
                    .await
            }
            None => Ok(None),
        }
    }

    async fn company_names_for(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        entries: &[(i64, &str, i64)],
    ) -> Result<BTreeMap<i64, String>> {
        let mut names = BTreeMap::new();
        let mut by_company: BTreeMap<i64, String> = BTreeMap::new();
        for &(id, record_type, company) in entries {
            if !self
                .types
                .get(record_type)
                .is_some_and(|registered| registered.company_scoped)
            {
                continue;
            }
            let name = match by_company.entry(company) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(unknown) => {
                    unknown.insert(crate::files::company_name(client, scope, company).await?)
                }
            };
            names.insert(id, name.clone());
        }
        Ok(names)
    }

    /// By run id, the name of the company each run writes records for. A run
    /// of a record type that belongs to no one company has none.
    pub(crate) async fn run_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        runs: &[Run],
    ) -> Result<BTreeMap<i64, String>> {
        let entries: Vec<_> = runs
            .iter()
            .map(|run| (run.id, run.record_type.as_str(), run.company))
            .collect();
        self.company_names_for(client, scope, &entries).await
    }

    /// By export id, the name of the company each export reads records from.
    /// An export of a record type that belongs to no one company has none.
    pub(crate) async fn export_run_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        runs: &[ExportRun],
    ) -> Result<BTreeMap<i64, String>> {
        let entries: Vec<_> = runs
            .iter()
            .map(|run| (run.id, run.record_type.as_str(), run.company))
            .collect();
        self.company_names_for(client, scope, &entries).await
    }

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
        match self
            .import_scope(client, scope, registered, run.company)
            .await?
        {
            Some(at) => Ok(FileAccess::Shared(
                registered,
                registered.restrictions_for(client, &at).await?,
                Box::new(at),
            )),
            None => Ok(FileAccess::Hidden),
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
            FileAccess::Shared(registered, restricted, at) => Some((registered, restricted, at)),
            FileAccess::Hidden => return Ok(SampleRows::Csv(Vec::new())),
        };
        let offered = match &shared {
            Some((registered, _, at)) if run.format == Format::Jsonl => {
                self.offered(&**client, at, registered).await?.0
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
                    if let Some((registered, restricted, _)) = &shared {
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
                    if let Some((registered, restricted, _)) = &shared {
                        for row in &mut rows {
                            row.retain(|key, value| {
                                let prefix = format!("{key}.");
                                offered.iter().any(|field| {
                                    field.name == *key || field.name.starts_with(&prefix)
                                }) && !registered.value_restricted(key, value, restricted)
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
            FileAccess::Shared(registered, restricted, at) => Some((registered, restricted, at)),
            FileAccess::Hidden => return Err(Error::Forbidden),
        };
        let offered = match &shared {
            Some((registered, _, at)) if run.format == Format::Jsonl => {
                self.offered(&**client, at, registered).await?.0
            }
            _ => Vec::new(),
        };
        let mapping = run.produced_mapping(pass);
        let messages = shared.as_ref().is_none_or(|(registered, restricted, _)| {
            messages_readable(registered, &run, mapping, restricted)
        });
        let company = OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
        let document = self
            .artifacts
            .for_owner(scope, company, &FILES)
            .read(db, &source)
            .await
            .map_err(artifact)?;
        // One ordered statement gives a consistent set of failures even if
        // the import is still running. Consume it alongside the saved source.
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
            [&scope.tenant(), &run.id, &pass.as_str()];
        let failed = db.get().await?.query_raw(
                "SELECT row_number,message FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass=$3 AND outcome='error' ORDER BY row_number",
                params,
            ).await?;
        tokio::pin!(failed);
        let mut position = 0_i32;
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
                let (header, mut source) =
                    csv::open(&document.bytes, false).map_err(|_| Error::Internal)?;
                let column = if header.iter().any(|name| name == "Error") {
                    "Import error"
                } else {
                    "Error"
                };
                let mut out = csv::Writer::new(
                    header
                        .iter()
                        .map(String::as_str)
                        .chain(std::iter::once(column)),
                );
                while let Some(row) = failed.try_next().await? {
                    let target: i32 = row.get(0);
                    while position < target {
                        let mut cells = source
                            .next_data(header.len(), run.row_count as usize)
                            .map_err(|_| Error::Internal)?
                            .ok_or(Error::Internal)?;
                        position += 1;
                        if position == target {
                            if let Some((registered, restricted, _)) = &shared {
                                redact_cells(registered, mapping, &header, &mut cells, restricted);
                            }
                            cells.push(reason(&row));
                            out.row(cells.iter().map(String::as_str));
                        }
                    }
                }
                let bytes = out.finish();
                let stem = run
                    .file_name
                    .strip_suffix(".csv")
                    .or_else(|| run.file_name.strip_suffix(".CSV"))
                    .unwrap_or(&run.file_name);
                Ok((format!("{stem}-{suffix}.csv"), bytes, "text/csv"))
            }
            Format::Jsonl => {
                let mut source =
                    structured::json_lines(&document.bytes).map_err(|_| Error::Internal)?;
                let mut bytes = Vec::new();
                while let Some(row) = failed.try_next().await? {
                    let target: i32 = row.get(0);
                    let skip =
                        usize::try_from(target - position - 1).map_err(|_| Error::Internal)?;
                    let (_, line) = source.nth(skip).ok_or(Error::Internal)?;
                    position = target;
                    let mut object: serde_json::Map<String, serde_json::Value> =
                        serde_json::from_str(line).map_err(|_| Error::Internal)?;
                    if let Some((registered, restricted, _)) = &shared {
                        object.retain(|key, value| {
                            let prefix = format!("{key}.");
                            !registered.value_restricted(key, value, restricted)
                                && (restricted.is_empty()
                                    || offered.iter().any(|field| {
                                        field.name == *key || field.name.starts_with(&prefix)
                                    }))
                        });
                    }
                    structured::write_failed_jsonl(&mut bytes, object, reason(&row))
                        .map_err(|_| Error::Internal)?;
                }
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

fn default_company(scope: &Scope) -> std::result::Result<Option<OrganisationId>, WriteError> {
    scope
        .default_company()
        .map_err(|withheld| crate::refused("company_id", &withheld.refusal()))
}
