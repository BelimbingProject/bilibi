//! CSV import through agent operation contracts.
//!
//! Bulk Data discovers eligible create contracts and accepts explicit import
//! configuration through `RecordType`. A person uploads a CSV file, maps its
//! columns, checks it in a dry run and runs it in the background. Every row is one
//! call to the owner's contract as that person, from a queued job
//! (`bilibi_agent_api::job`, ADR 10), each in its own short transaction with
//! its result recorded beside it, so the owner's validation, permissions and
//! audit apply as when the person edits one record. An export takes a list's
//! filtered records and shown columns out to CSV the same way, reading as the
//! person (`export`), and a bulk update sets one field on many records
//! through the owner's update contract (`update`).
mod access;
mod agent;
mod contributions;
mod csv;
mod custom;
mod discovery;
mod export;
mod files;
mod import;
mod load;
mod mapping;
mod privacy;
mod record;
mod result;
mod schema;
mod stats;
mod store;
mod structured;
mod undo;
mod update;
mod web;

pub use custom::{CustomImport, CUSTOM_IMPORTS};
pub use export::{ExportRun, ExportState, EXPORTED};
pub use files::{RunFiles, ARTIFACT_OWNER, FILES};
pub use load::{LoadRequest, LoadSource, UploadOptions};
pub use mapping::{FieldMap, Mapping, Policy};
pub use record::{
    BulkUpdate, Duplicates, Export, Field, Import, KeepDesk, Kind, Lookup, RecordType, Reference,
    Structure, KEEP_DESK, RECORD_TYPES,
};
pub use record::{
    DuplicateConflictCheck, ImportDuplicateConflict, ImportMatching, IMPORT_DUPLICATE_CONFLICTS,
    IMPORT_MATCHING,
};
pub use result::{ImportOutcome, ImportResult, ImportResults, ResultLink, IMPORT_RESULTS};
pub use store::{
    Counts, Outcome, Pass, RowResult, Run, RunState, SavedMapping, UndoCounts, UndoOutcome,
};
pub use structured::Format;
pub use undo::{import_run_id_schema, ImportUndo, IMPORT_UNDO};
pub use update::{Offers, UpdateRow, UpdateRun, UpdateState};

use bilibi_agent_api::job::JobContracts;
use bilibi_artifacts::Artifacts;
use bilibi_database::{Change, Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_notifications::NotificationBoundary;
use bilibi_party_ids::OrganisationId;
use bilibi_queue::Queue;
use bilibi_settings::Settings;
use bilibi_tenancy::{PartyProofs, Scope};
use mapping::FieldErrors;
use record::Registered;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::broadcast;
use tokio_postgres::GenericClient;

pub const SERVICE: &str = "base/bulk_data.imports";
/// Reach the Imports pages and read the tenant's runs and saved mappings.
pub const VIEW: &str = "admin.import.view";
/// Opens Export history and the CSV export operations.
pub const EXPORT_VIEW: &str = "admin.export.view";
/// Opens Bulk update history and the bulk update operations.
pub const UPDATE_VIEW: &str = "admin.bulk-update.view";
/// Upload, work the tenant's import runs and save mappings; only a file's
/// uploader maps or checks it. Each record type's own import capability, and
/// each contract's, still apply.
pub const CREATE: &str = "admin.import.create";
/// The largest file accepted, in bytes.
pub const MAX_BYTES: &str = "bulk_data.import_max_bytes";
/// The most data rows one file may hold.
pub const MAX_ROWS: &str = "bulk_data.import_max_rows";
/// The most records one export takes.
pub const EXPORT_MAX_ROWS: &str = "bulk_data.export_max_rows";
/// Days an uploaded import file and an exported file are kept.
pub const FILE_DAYS: &str = "bulk_data.file_days";
/// The most records one bulk update takes.
pub const UPDATE_MAX_RECORDS: &str = "bulk_data.update_max_records";
/// Days after a completed import during which its created records may be removed.
pub const UNDO_DAYS: &str = "bulk_data.import_undo_days";
pub(crate) const WORKER: &str = "base/bulk_data-import";

/// A record type the person may import, with what they may fill.
#[derive(Clone, Debug)]
pub struct TypeInfo {
    pub key: &'static str,
    pub label: String,
    pub operation: &'static str,
    pub company_scoped: bool,
    pub supports_csv: bool,
    /// Whether the New Import page offers it.
    pub in_picker: bool,
    pub formats: Vec<&'static str>,
    pub path: Option<&'static str>,
    /// Fields a column or fixed value may fill.
    pub fields: Vec<Field>,
    /// Fields of the contract restricted for this person: not offered.
    pub restricted: Vec<String>,
    /// The fields a row is matched on, when the type finds duplicates.
    pub matches: Vec<&'static str>,
    pub undo: bool,
}

/// Query options for reading a run's row results.
pub(crate) struct RowQuery<'a> {
    pub pass: Pass,
    pub outcome: Option<Outcome>,
    pub undo: Option<&'a str>,
    pub offset: i64,
    pub limit: i64,
    pub newest_first: bool,
}

/// Sample rows read from a run's uploaded source file before importing.
#[derive(Clone, Debug)]
pub(crate) enum SampleRows {
    None,
    Csv(Vec<Vec<String>>),
    Jsonl(Vec<serde_json::Map<String, Value>>),
}

/// A refused write, typed for the contracts and pages.
#[derive(Debug)]
pub enum WriteError {
    NotFound,
    /// The run or mapping changed since it was read: reload.
    Stale,
    Invalid(FieldErrors),
    Access,
    Backend(Error),
}
impl From<Error> for WriteError {
    fn from(error: Error) -> Self {
        match error {
            Error::NotFound => Self::NotFound,
            Error::Forbidden => Self::Access,
            error if error.is_conflict() => Self::Stale,
            error => Self::Backend(error),
        }
    }
}
/// Ticked or left-out ids as a contract takes them: at most `max`, each
/// once, none blank or longer than 100 characters.
fn distinct_ids(key: &str, ids: &[String], max: i64) -> std::result::Result<(), WriteError> {
    if ids.len() as i64 > max {
        return Err(refused(key, &format!("name at most {max} records")));
    }
    let mut seen = std::collections::HashSet::new();
    if ids
        .iter()
        .any(|id| id.trim().is_empty() || id.len() > 100 || !seen.insert(id.as_str()))
    {
        return Err(refused(key, "name each record once"));
    }
    Ok(())
}
/// An id as the owner's contracts take it: a number when it is one.
fn typed(id: &str) -> Value {
    id.parse::<i64>().map_or_else(|_| json!(id), Value::from)
}
fn refused(key: &str, message: &str) -> WriteError {
    WriteError::Invalid(FieldErrors::from([(
        key.to_owned(),
        vec![message.to_owned()],
    )]))
}

/// A reviewed write the contracts carry: preview it, then apply it.
#[derive(Clone, Debug)]
pub enum Action {
    /// Map the run and check every row, writing nothing (the dry run).
    Preview {
        run: i64,
        version: i64,
        mapping: Mapping,
    },
    /// Map the run and import its rows.
    Start {
        run: i64,
        version: i64,
        mapping: Mapping,
    },
    /// Pause a run that is working; rows already written stay and Continue picks up from `next_row`.
    Pause {
        run: i64,
        version: i64,
    },
    /// Continue a paused (or stopped) run from its next unrecorded row.
    Resume {
        run: i64,
        version: i64,
    },
    /// Stop a run that is working or paused; rows already written stay.
    Cancel {
        run: i64,
        version: i64,
    },
    /// Remove untouched records this completed run created.
    Undo {
        run: i64,
        version: i64,
    },
    /// Save a mapping by name for a record type, shared in the tenant.
    SaveMapping {
        record_type: String,
        run: Option<i64>,
        name: String,
        mapping: Mapping,
    },
    DeleteMapping {
        mapping: i64,
        version: i64,
    },
    /// Take a list's filtered records (or the ticked ones), with the columns
    /// it shows, out to CSV.
    Export {
        record_type: String,
        /// For a company-scoped record type, the company its records belong to;
        /// when not given, the desk's, else the sole company the person's role
        /// reaches for exporting it (refused, asking, when it reaches several).
        company: Option<i64>,
        /// The list contract's filters, without `page` or `page_size`;
        /// empty when `ids` names the records.
        filter: Value,
        /// Ticked records' ids; empty for every record the filters match.
        ids: Vec<String>,
        /// With the filters, records left out: those unticked after
        /// "Select all N matching".
        except: Vec<String>,
        /// Grid column specs, in the order shown.
        columns: Vec<String>,
    },
    /// Set one field on the ticked records, or on every record the list's
    /// filters match, each through the owner's update contract.
    Update {
        record_type: String,
        field: String,
        /// The value as text, converted as an import converts a cell.
        value: String,
        /// Ticked records' ids, or `None` for the filters.
        ids: Option<Vec<String>>,
        /// The list contract's filters, without `page` or `page_size`.
        filter: Value,
        /// With the filters, records left out: those unticked after
        /// "Select all N matching".
        except: Vec<String>,
    },
    /// Stop a bulk update; records already updated stay.
    CancelUpdate {
        update: i64,
        version: i64,
    },
}

impl Action {
    fn chosen<'a>(
        ids: &'a Option<Vec<String>>,
        filter: &'a Value,
        except: &'a [String],
    ) -> update::Chosen<'a> {
        match ids {
            Some(ids) => update::Chosen::Ids(ids),
            None => update::Chosen::Filter { filter, except },
        }
    }
}

pub struct BulkData {
    boundary: Arc<MutationBoundary>,
    settings: Arc<Settings>,
    custom_fields: Arc<bilibi_custom_fields::CustomFields>,
    picklists: Arc<bilibi_picklists::PickLists>,
    artifacts: Arc<Artifacts>,
    queue: Arc<Queue>,
    jobs: Arc<JobContracts>,
    authentication: Arc<bilibi_tenancy::Authentication>,
    notifications: Arc<NotificationBoundary>,
    types: BTreeMap<&'static str, Registered>,
    changes: broadcast::Sender<bilibi_ui::page::Change>,
}

/// Content-free audit evidence of a run.
fn evidence(run: &Run) -> Value {
    json!({"record_type": run.record_type, "rows": run.row_count, "state": run.state.as_str(), "pass": run.pass.map(Pass::as_str), "version": run.version})
}

impl BulkData {
    /// Changes that wake open Bulk Data pages after a commit.
    pub fn subscribe(&self) -> broadcast::Receiver<bilibi_ui::page::Change> {
        self.changes.subscribe()
    }
    fn wake(&self, tenant: i64, user: i64) {
        let _ = self.changes.send(bilibi_ui::page::Change {
            tenant,
            user: Some(user),
        });
    }
    /// Runs are the tenant's, so their changes wake everyone's open pages.
    fn wake_runs(&self, tenant: i64) {
        let _ = self
            .changes
            .send(bilibi_ui::page::Change { tenant, user: None });
    }
    async fn enqueue_bulk_job(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        registered: &Registered,
        worker: &str,
        args: Value,
    ) -> Result<bilibi_queue::JobRef> {
        if registered.retains_work_company() {
            self.queue.enqueue_for(tx, scope, worker, args).await
        } else {
            self.queue
                .enqueue_tenant_wide(tx, scope, worker, args)
                .await
        }
    }

    fn registered(&self, key: &str) -> std::result::Result<&Registered, WriteError> {
        self.types
            .get(key)
            .ok_or_else(|| refused("record_type", "is not a registered Bulk Data type"))
    }
    fn parent_types<'a>(&self, parent: &'a str) -> store::ParentTypes<'a> {
        let (company_bound, shared) = std::iter::once(parent)
            .chain(
                self.types
                    .values()
                    .filter(|registered| registered.enrichment.contains(&parent))
                    .map(|registered| registered.key),
            )
            .filter_map(|key| {
                self.types
                    .get(key)
                    .map(|registered| (key, registered.company_scoped))
            })
            .partition::<Vec<_>, _>(|(_, scoped)| *scoped);
        store::ParentTypes {
            shared: shared.into_iter().map(|(key, _)| key).collect(),
            company_bound: company_bound.into_iter().map(|(key, _)| key).collect(),
        }
    }
    /// A field's label on a record type: what a bulk update sets.
    pub fn field_label<'a>(&'a self, key: &str, field: &'a str) -> &'a str {
        self.types
            .get(key)
            .and_then(|registered| {
                registered
                    .bulk_fields
                    .iter()
                    .find(|offered| offered.name == field)
            })
            .map_or(field, |offered| offered.label.as_str())
    }
    /// A record type's record page, with `{id}`, when it has one.
    pub fn record_path(&self, key: &str) -> Option<&'static str> {
        self.types.get(key).and_then(|registered| registered.path)
    }
    /// A record type's Base Records kind, when it registers one: how its
    /// records are named and linked.
    pub(crate) fn record_kind(&self, key: &str) -> Option<&'static str> {
        self.types
            .get(key)
            .and_then(|registered| registered.record_kind)
    }
    /// The list declared by the record's Grid owner.
    pub(crate) fn record_list(&self, key: &str) -> Option<(&'static str, &'static str)> {
        let registered = self.types.get(key)?;
        let table = bilibi_grid::installed().ok()?.table(registered.table?)?;
        let path = table
            .list_address()
            .or_else(|| registered.path?.strip_suffix("/{id}"))?;
        Some((path, table.label()))
    }
    /// Whether a record type's owner reports business actions.
    pub(crate) fn reports_actions(&self, key: &str) -> bool {
        self.types
            .get(key)
            .is_some_and(|registered| registered.results.is_some())
    }
    /// Whether any mounted record type's owner reports business actions.
    pub(crate) fn any_reports_actions(&self) -> bool {
        self.types
            .values()
            .any(|registered| registered.results.is_some())
    }
    /// Whether any mounted record type belongs to one company.
    pub(crate) fn any_company_scoped(&self) -> bool {
        self.types
            .values()
            .any(|registered| registered.company_scoped)
    }
    /// Whether any mounted exportable record type belongs to one company.
    pub(crate) fn any_company_scoped_export(&self) -> bool {
        self.types.values().any(|registered| {
            registered.company_scoped
                && registered
                    .record_type()
                    .is_some_and(|record| record.export.is_some())
        })
    }
    /// What a record type's records are called; its key when unmounted.
    pub fn label<'a>(&'a self, key: &'a str) -> &'a str {
        self.types
            .get(key)
            .map_or(key, |registered| registered.label.as_str())
    }

    /// The fields this person may fill, and those restricted for them.
    async fn offered(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
    ) -> Result<(Vec<Field>, Vec<Field>)> {
        let definitions = self.custom_definitions(client, scope, registered).await?;
        self.offered_from(client, scope, registered, &definitions)
            .await
    }
    /// The active custom fields an import type offers, if it takes any.
    async fn custom_definitions(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
    ) -> Result<Vec<bilibi_custom_fields::Definition>> {
        match registered.custom {
            Some(binding) => Ok(self
                .custom_fields
                .active(client, scope, binding.record_type)
                .await?),
            None => Ok(Vec::new()),
        }
    }
    async fn offered_from(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        definitions: &[bilibi_custom_fields::Definition],
    ) -> Result<(Vec<Field>, Vec<Field>)> {
        let restricted = registered.restrictions_for(client, scope).await?;
        let mut fields = registered.fields.clone();
        for field in &mut fields {
            if let Some(properties) = registered.nested_fields.get(&field.name) {
                field.blocked_properties.extend(
                    properties
                        .iter()
                        .filter(|name| restricted.contains(*name))
                        .cloned(),
                );
            }
        }
        fields.extend(definitions.iter().map(custom::field));
        Ok(fields
            .into_iter()
            .partition(|field| !registered.path_restricted(&field.name, &restricted)))
    }
    async fn info(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        codes: &mut BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<TypeInfo> {
        let import = registered.import()?;
        let definitions = self.custom_definitions(client, scope, registered).await?;
        let (mut fields, restricted) = self
            .offered_from(client, scope, registered, &definitions)
            .await?;
        self.fill_live_choices(client, scope, registered, &definitions, codes, &mut fields)
            .await?;
        let restricted: Vec<String> = restricted
            .into_iter()
            .map(|field| field.name)
            .chain(registered.withheld_fields.iter().cloned())
            .collect();
        let matches = import
            .duplicates
            .iter()
            .flat_map(|duplicates| duplicates.fields)
            .filter(|name| !restricted.iter().any(|blocked| blocked == **name))
            .copied()
            .collect();
        Ok(TypeInfo {
            key: registered.key,
            label: registered.label.clone(),
            operation: import.create,
            company_scoped: registered.company_scoped,
            supports_csv: registered.supports_csv,
            in_picker: registered.in_picker,
            formats: schema::formats_for(registered),
            path: registered.path,
            fields,
            restricted,
            matches,
            undo: registered.undo.is_some(),
        })
    }

    /// The record types this person may import, by label, across the tenant
    /// and every company they reach (ADR 19).
    pub async fn types(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<TypeInfo>> {
        self.authorize_view(client, scope).await?;
        let held = bilibi_authz::effective_capabilities(client, scope).await?;
        let allows = |registered: &Registered, caps: &std::collections::BTreeSet<&'static str>| {
            registered
                .import()
                .is_ok_and(|import| caps.contains(import.capability))
                && registered
                    .create_capability
                    .is_none_or(|key| caps.contains(key))
        };
        let mut company_keys: Vec<&'static str> = self
            .types
            .values()
            .filter(|registered| registered.company_scoped)
            .filter_map(|registered| registered.import().ok().map(|import| import.capability))
            .collect();
        company_keys.sort_unstable();
        company_keys.dedup();
        let reachable = self
            .reachable_company_caps(client, scope, &held, &company_keys)
            .await?;
        let scope_for = |registered: &Registered| -> Option<&Scope> {
            if !registered.company_scoped {
                return allows(registered, &held).then_some(scope);
            }
            reachable
                .iter()
                .find(|(_, caps)| allows(registered, caps))
                .map(|(at, _)| at)
        };
        let mut types = Vec::new();
        let mut codes = BTreeMap::new();
        for registered in self.types.values() {
            let Some(at) = scope_for(registered) else {
                continue;
            };
            if registered
                .enrichment
                .iter()
                .filter_map(|key| self.types.get(key))
                .any(|other| scope_for(other).is_some())
            {
                continue;
            }
            let info = self.info(client, at, registered, &mut codes).await?;
            if !registered
                .fields
                .iter()
                .any(|field| field.required && info.restricted.contains(&field.name))
            {
                types.push(info);
            }
        }
        types.sort_by(|a, b| a.label.cmp(&b.label).then(a.key.cmp(b.key)));
        Ok(types)
    }
    /// One record type the person may import, tenant-wide or in any company
    /// they reach (ADR 19).
    pub async fn record_type(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<TypeInfo> {
        let registered = self.types.get(key).ok_or(Error::NotFound)?;
        let at = self
            .require_any_import_scope(client, scope, registered)
            .await?;
        self.info(client, &at, registered, &mut BTreeMap::new())
            .await
    }

    /// Stores a file the person chose and opens its run, ready to map:
    /// `Ok(Err(why))` when the file is refused, in words for the page.
    /// The page's `upload` event calls this outside a contract (a listed
    /// allowance): Artifacts takes bytes on a plain connection, and a plan's
    /// input is bounded at 1 MiB.
    pub async fn upload(
        &self,
        db: &mut Db,
        scope: &Scope,
        record_type: &str,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<std::result::Result<i64, String>> {
        match self
            .upload_raw(
                db,
                scope,
                UploadOptions {
                    record_type,
                    format: Format::Csv,
                    file_name,
                    start_immediately: false,
                    dry_run: false,
                    duplicates: None,
                    source_key: None,
                    company: None,
                },
                bytes,
                None,
            )
            .await?
        {
            Ok(run) => Ok(Ok(run.id)),
            Err(why) => Ok(Err(why)),
        }
    }

    /// The tenant's operating companies the person may import `record_type`
    /// into: the eligible workplaces where they hold the import capability (ADR 19).
    pub(crate) async fn import_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        record_type: &str,
    ) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
        let Some(registered) = self.types.get(record_type) else {
            return Ok(Vec::new());
        };
        let Ok(import) = registered.import() else {
            return Ok(Vec::new());
        };
        let mut reached = Vec::new();
        for company in files::operating_named(client, scope, &[import.capability]).await? {
            if company.archived {
                continue;
            }
            if self
                .import_scope(client, scope, registered, company.id.get())
                .await?
                .is_some()
            {
                reached.push(company);
            }
        }
        Ok(reached)
    }

    /// The largest file and the most rows one import accepts.
    pub async fn limits(&self, client: &(impl GenericClient + Sync)) -> Result<(u64, u64)> {
        let get = |key| async move {
            self.settings
                .get_global(client, key)
                .await?
                .as_u64()
                .ok_or(Error::Internal)
        };
        let artifact_max = self.artifacts.max_bytes(client).await.map_err(artifact)?;
        Ok((
            get(MAX_BYTES).await?.min(artifact_max),
            get(MAX_ROWS).await?,
        ))
    }

    async fn keep_live_sources(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        runs: &mut [Run],
    ) -> Result<()> {
        let mut live = std::collections::HashSet::new();
        let mut companies: Vec<i64> = runs.iter().map(|run| run.company).collect();
        companies.sort_unstable();
        companies.dedup();
        for company in companies {
            let ids: Vec<String> = runs
                .iter()
                .filter(|run| run.company == company)
                .filter_map(|run| run.source.clone())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
            live.extend(
                self.artifacts
                    .for_owner(scope, company, &files::FILES)
                    .readable_ids(client, &ids)
                    .await
                    .map_err(artifact)?,
            );
        }
        for run in runs {
            if run
                .source
                .as_ref()
                .is_some_and(|source| !live.contains(source))
            {
                run.source = None;
            }
        }
        Ok(())
    }

    async fn source_available(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
    ) -> Result<bool> {
        let Some(source) = &run.source else {
            return Ok(false);
        };
        let company = OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
        self.artifacts
            .for_owner(scope, company, &files::FILES)
            .readable_ids(client, std::slice::from_ref(source))
            .await
            .map(|ids| !ids.is_empty())
            .map_err(artifact)
    }

    /// One run of the tenant, restricted to the person's desks for company-scoped types.
    pub async fn run(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Run> {
        self.authorize_view(client, scope).await?;
        let mut run = store::load(client, scope, id, false).await?;
        self.authorize_run_view(client, scope, &run).await?;
        self.keep_live_sources(client, scope, std::slice::from_mut(&mut run))
            .await?;
        self.redact_run_mappings(client, scope, std::slice::from_mut(&mut run))
            .await?;
        Ok(run)
    }
    /// Visible runs, newest first: tenant-wide runs and company-scoped runs in the person's desks.
    pub async fn runs(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<Run>, i64)> {
        let companies = crate::files::operating(client, scope, &[VIEW]).await?;
        let tenant_wide = bilibi_authz::holds_proof(client, scope, VIEW).await?;
        if !tenant_wide && companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, VIEW).await?;
        }
        let (scoped, shared) = self.history_types();
        let (mut runs, total) = store::list(
            client,
            scope,
            offset,
            limit.clamp(1, 100),
            tenant_wide,
            (&scoped, &shared),
            &companies,
        )
        .await?;
        self.keep_live_sources(client, scope, &mut runs).await?;
        self.redact_run_mappings(client, scope, &mut runs).await?;
        Ok((runs, total))
    }

    async fn redact_run_mappings(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        runs: &mut [Run],
    ) -> Result<()> {
        if !runs.iter().any(|run| {
            run.mapping
                .as_ref()
                .is_some_and(|mapping| mapping.fields.iter().any(|entry| entry.value.is_some()))
        }) {
            return Ok(());
        }
        let restricted = bilibi_authz::fields::restricted(client, scope).await?;
        for run in runs {
            if run
                .mapping
                .as_ref()
                .is_none_or(|mapping| mapping.fields.iter().all(|entry| entry.value.is_none()))
            {
                continue;
            }
            let readable = match self.file_access(client, scope, run).await? {
                access::FileAccess::Own => match self.types.get(run.record_type.as_str()) {
                    Some(registered) => Some((registered, registered.restrictions(&restricted)?)),
                    None => None,
                },
                access::FileAccess::Shared(registered, fields, _) => Some((registered, fields)),
                access::FileAccess::Hidden => None,
            };
            let Some(mapping) = &mut run.mapping else {
                continue;
            };
            match readable {
                Some((registered, fields)) => mapping.redact_fixed_values(|field, fixed| {
                    registered.field_restricted(field, Some(fixed), &fields)
                }),
                None => mapping.redact_fixed_values(|_, _| true),
            }
        }
        Ok(())
    }

    async fn run_reply(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        mut run: Run,
    ) -> Result<Value> {
        self.redact_run_mappings(client, scope, std::slice::from_mut(&mut run))
            .await?;
        Ok(run.json(self.label(&run.record_type)))
    }

    /// One pass's row results of a run.
    pub async fn rows(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: i64,
        pass: Pass,
        outcome: Option<Outcome>,
        undo: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<RowResult>, i64)> {
        self.rows_query(
            client,
            scope,
            run,
            RowQuery {
                pass,
                outcome,
                undo,
                offset,
                limit,
                newest_first: false,
            },
        )
        .await
    }
    /// One pass's row results, optionally newest-first for live progress streaming.
    pub(crate) async fn rows_query(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: i64,
        query: RowQuery<'_>,
    ) -> Result<(Vec<RowResult>, i64)> {
        let run = self.run(client, scope, run).await?;
        let (mut rows, total) = store::rows(
            client,
            scope.tenant(),
            run.id,
            query.pass,
            query.outcome,
            query.undo,
            (query.offset.max(0), query.limit.clamp(1, 100)),
            query.newest_first,
        )
        .await?;
        if run.erased {
            // Blank from the moment the run is marked, not only once the
            // erasure's clean-up has reached these rows.
            for row in &mut rows {
                row.source_key = None;
                row.message = None;
                row.record_version = None;
                row.undo_message = None;
                row.data = None;
            }
        }
        if !run.erased
            && rows
                .iter()
                .any(|row| row.data.is_some() || row.source_key.is_some() || row.message.is_some())
        {
            match self.file_access(client, scope, &run).await? {
                access::FileAccess::Own => {}
                access::FileAccess::Shared(registered, restricted, _) => {
                    let produced = run.produced_mapping(query.pass);
                    let messages =
                        access::messages_readable(registered, &run, produced, &restricted);
                    for row in &mut rows {
                        let key_readable = produced.is_some_and(|mapping| {
                            mapping.source_key.as_deref().is_none_or(|column| {
                                let value = row.source_key.as_deref().unwrap_or_default();
                                match run.format {
                                    Format::Csv => access::cell_readable(
                                        registered,
                                        Some(mapping),
                                        column,
                                        value,
                                        &restricted,
                                    ),
                                    Format::Jsonl => !registered.field_restricted(
                                        column,
                                        Some(value),
                                        &restricted,
                                    ),
                                }
                            })
                        });
                        if !key_readable {
                            row.source_key = None;
                        }
                        if let Some(data) = row.data.as_mut() {
                            data.retain(|field, value| {
                                !registered.value_restricted(field, value, &restricted)
                            });
                        }
                        if !messages {
                            row.message = None;
                        }
                    }
                }
                access::FileAccess::Hidden => {
                    for row in &mut rows {
                        row.data = None;
                        row.source_key = None;
                        row.message = None;
                    }
                }
            }
        }
        if run.source.is_none() || !self.source_available(client, scope, &run).await? {
            for row in &mut rows {
                row.data = None;
                row.source_key = None;
                row.message = None;
            }
        }
        Ok((rows, total))
    }
    /// Mappings saved for a record type in the tenant; with a header, only
    /// those whose columns the file has.
    pub async fn mappings(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        record_type: &str,
        header: Option<&[String]>,
    ) -> Result<Vec<SavedMapping>> {
        let registered = self.types.get(record_type).ok_or(Error::NotFound)?;
        self.authorize_view(client, scope).await?;
        let at = self
            .require_any_import_scope(client, scope, registered)
            .await?;
        let mut saved = store::mappings(client, &at, record_type).await?;
        let restricted = registered.restrictions_for(client, &at).await?;
        saved.retain(|saved| {
            saved.mapping.fields.iter().all(|entry| {
                !registered.field_restricted(&entry.field, entry.value.as_deref(), &restricted)
            }) && header.is_none_or(|header| saved.mapping.fits(header))
        });
        Ok(saved)
    }
    /// The tenant's completed imports a field of this record type may name
    /// as its parent, by field.
    pub async fn parents(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        record_type: &str,
    ) -> Result<BTreeMap<&'static str, Vec<Run>>> {
        let registered = self.types.get(record_type).ok_or(Error::NotFound)?;
        let import = registered.import()?;
        let mut parents = BTreeMap::new();
        for reference in import.references {
            if let Some(parent) = reference.parent {
                let mut runs = store::completed(client, scope, &self.parent_types(parent)).await?;
                self.redact_run_mappings(client, scope, &mut runs).await?;
                parents.insert(reference.field, runs);
            }
        }
        Ok(parents)
    }

    /// The review of a write: what it will do, writing nothing.
    pub async fn review(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        action: &Action,
    ) -> std::result::Result<Value, WriteError> {
        match action {
            Action::Export {
                record_type,
                company,
                filter,
                ids,
                except,
                columns,
            } => {
                let request = export::Request {
                    record_type,
                    company: *company,
                    filter,
                    ids,
                    except,
                    columns,
                };
                self.ready_export(client, scope, &request).await?;
                let label = self.label(record_type).to_lowercase();
                let what = match (ids.is_empty(), except.is_empty()) {
                    (true, true) => label,
                    (true, false) => format!("{label} but {} unticked", except.len()),
                    _ => format!("{} ticked {label}", ids.len()),
                };
                return Ok(
                    json!({"summary": format!("Export {what} with the shown columns to CSV"), "record_type": record_type, "columns": columns, "filter": filter, "ids": ids, "except_ids": except}),
                );
            }
            Action::Update {
                record_type,
                field,
                value,
                ids,
                filter,
                except,
            } => {
                let set = self
                    .ready_update(
                        client,
                        scope,
                        record_type,
                        field,
                        value,
                        &Action::chosen(ids, filter, except),
                    )
                    .await?;
                let label = self.label(record_type).to_lowercase();
                let which = match ids {
                    Some(ids) => format!("{} ticked {label}", ids.len()),
                    None if except.is_empty() => {
                        format!("every {label} record the list's filters match")
                    }
                    None => format!(
                        "every {label} record the list's filters match but {} unticked",
                        except.len()
                    ),
                };
                return Ok(
                    json!({"summary": format!("Set {} to {} on {which}, each through its own update, in the background", self.field_label(record_type, field).to_lowercase(), set.as_str().map_or_else(|| set.to_string(), str::to_owned)), "record_type": record_type, "field": field, "value": set, "ids": ids, "filter": filter, "except_ids": except}),
                );
            }
            Action::CancelUpdate { update, version } => {
                let run = self
                    .cancellable_update(client, scope, *update, *version, false)
                    .await?;
                return Ok(
                    json!({"summary": format!("Stop the bulk update of {}; records already updated stay", self.label(&run.record_type).to_lowercase()), "update_id": update}),
                );
            }
            _ => {}
        }
        bilibi_authz::authorize_key(client, scope, CREATE).await?;
        match action {
            Action::Preview {
                run,
                version,
                mapping,
            }
            | Action::Start {
                run,
                version,
                mapping,
            } => {
                let pass = if matches!(action, Action::Preview { .. }) {
                    Pass::Preview
                } else {
                    Pass::Run
                };
                let run = store::load(client, scope, *run, false).await?;
                self.ready(client, scope, &run, *version, pass, mapping)
                    .await?;
                let label = self.label(&run.record_type);
                let summary = match pass {
                    Pass::Preview => format!(
                        "Check {} rows of {} as {label}; nothing is written",
                        run.row_count, run.file_name
                    ),
                    Pass::Run => format!(
                        "Import {} rows of {} as {label}",
                        run.row_count, run.file_name
                    ),
                };
                Ok(
                    json!({"summary": summary, "run_id": run.id, "version": run.version, "rows": run.row_count, "pass": pass.as_str(), "mapping": mapping}),
                )
            }
            Action::Pause { run, version } => {
                let run = self.load_authorized_run(client, scope, *run, false).await?;
                Self::pausable(&run, *version)?;
                let summary = if run.state == RunState::Running {
                    format!(
                        "Pause the import of {} before row {} and keep rows already written",
                        run.file_name,
                        run.next_row + 1
                    )
                } else {
                    format!(
                        "Pause the check of {} before row {} with no records written",
                        run.file_name,
                        run.next_row + 1
                    )
                };
                Ok(json!({
                    "summary": summary,
                    "run_id": run.id,
                    "version": run.version,
                    "done": run.next_row,
                    "rows": run.row_count,
                }))
            }
            Action::Resume { run, version } => {
                let run = store::load(client, scope, *run, false).await?;
                self.resumable(client, scope, &run, *version).await?;
                Ok(json!({
                    "summary": format!(
                        "Continue {} of {} from row {} of {}",
                        if run.pass == Some(Pass::Preview) { "the check" } else { "the import" },
                        run.file_name,
                        run.next_row + 1,
                        run.row_count
                    ),
                    "run_id": run.id,
                    "version": run.version,
                    "done": run.next_row,
                    "rows": run.row_count,
                }))
            }
            Action::Cancel { run, version } => {
                let run = self.load_authorized_run(client, scope, *run, false).await?;
                Self::cancellable(&run, *version)?;
                let summary = if run.pass == Some(Pass::Run) {
                    format!(
                        "Stop the import of {} and keep rows already written",
                        run.file_name
                    )
                } else {
                    format!(
                        "Stop the check of {} with no records written",
                        run.file_name
                    )
                };
                Ok(
                    json!({"summary": summary, "run_id": run.id, "version": run.version, "done": run.next_row, "rows": run.row_count}),
                )
            }
            Action::Undo { run, version } => {
                bilibi_authz::authorize_key(client, scope, VIEW).await?;
                let (run, _) = self.ready_undo(client, scope, *run, *version).await?;
                Ok(json!({
                    "summary": format!("{} the undo of {}; only records it created and nobody changed are removed", if run.state == RunState::Undoing { "Resume" } else { "Start" }, run.file_name),
                    "run_id": run.id,
                    "version": run.version,
                    "created": run.run.create,
                }))
            }
            Action::SaveMapping {
                record_type,
                run,
                name,
                mapping,
            } => {
                let mut at = scope.clone();
                if let Some(id) = run {
                    let source = store::row(client, scope, *id, false).await?;
                    at = self
                        .check_mapping_source(client, scope, &source, record_type)
                        .await?;
                }
                let (name, existing) = self
                    .saveable(client, &at, record_type, name, mapping, false)
                    .await?;
                Ok(
                    json!({"summary": if existing.is_some() { format!("Replace the saved mapping {name}") } else { format!("Save the mapping {name}") }, "record_type": record_type, "name": name, "columns": mapping.columns(), "replaces": existing.is_some()}),
                )
            }
            // Answered before the import capability is asked.
            Action::Export { .. } | Action::Update { .. } | Action::CancelUpdate { .. } => {
                Err(WriteError::Backend(Error::Internal))
            }
            Action::DeleteMapping { mapping, version } => {
                let saved = self.deletable(client, scope, *mapping, *version).await?;
                Ok(
                    json!({"summary": format!("Delete the saved mapping {}", saved.name), "mapping_id": saved.id, "version": saved.version}),
                )
            }
        }
    }

    /// The write, rechecked and applied on the caller's transaction.
    pub async fn apply(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        action: &Action,
    ) -> std::result::Result<Value, WriteError> {
        let started = match action {
            Action::Export {
                record_type,
                company,
                filter,
                ids,
                except,
                columns,
            } => Some(json!(
                self.start_export(
                    tx,
                    scope,
                    &export::Request {
                        record_type,
                        company: *company,
                        filter,
                        ids,
                        except,
                        columns,
                    }
                )
                .await?
            )),
            Action::Update {
                record_type,
                field,
                value,
                ids,
                filter,
                except,
            } => Some(json!(
                self.start_update(
                    tx,
                    scope,
                    record_type,
                    field,
                    value,
                    &Action::chosen(ids, filter, except)
                )
                .await?
            )),
            Action::CancelUpdate { update, version } => Some(json!(
                self.cancel_update(tx, scope, *update, *version).await?
            )),
            _ => None,
        };
        if let Some(answer) = started {
            let changes = self.changes.clone();
            let tenant = scope.tenant();
            let user = matches!(action, Action::Export { .. }).then(|| scope.user());
            tx.after_commit(move || {
                let _ = changes.send(bilibi_ui::page::Change { tenant, user });
            });
            return Ok(answer);
        }
        bilibi_authz::authorize_key(tx.sql(), scope, CREATE).await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let answer = match action {
            Action::Preview {
                run,
                version,
                mapping,
            }
            | Action::Start {
                run,
                version,
                mapping,
            } => {
                let pass = if matches!(action, Action::Preview { .. }) {
                    Pass::Preview
                } else {
                    Pass::Run
                };
                let old = store::load(tx.sql(), scope, *run, true).await?;
                let at = self
                    .ready(tx.sql(), scope, &old, *version, pass, mapping)
                    .await?;
                let registered = self.registered(&old.record_type)?;
                let job = self
                    .enqueue_bulk_job(
                        tx,
                        &at,
                        registered,
                        WORKER,
                        json!({"run": old.id, "pass": pass.as_str()}),
                    )
                    .await?;
                let work_company = access::capture_work_company(registered, &at);
                let trace = tx.context().trace_id.clone();
                let mapping = serde_json::to_value(mapping).map_err(|_| Error::Internal)?;
                let state = match pass {
                    Pass::Preview => "previewing",
                    Pass::Run => "running",
                };
                let id = old.id;
                let run = tx.mutate(move |sql| Box::pin(async move {
                    let cleared = sql.execute("DELETE FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass=$3", &[&tenant, &id, &pass.as_str()]).await?;
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_runs SET mapping=$3,state=$4,pass=$5,next_row=0,job_id=$6,trace_id=$7,work_company_id=$8,finished_at=NULL,pass_mappings=CASE WHEN $5::text IS NOT NULL AND jsonb_typeof($3::jsonb)='object' THEN jsonb_set(pass_mappings, ARRAY[$5::text], $3::jsonb, true) ELSE pass_mappings END,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}", store::COLUMNS), &[&tenant, &id, &mapping, &state, &pass.as_str(), &job.id(), &trace, &work_company]).await?;
                    let run = Run::from_row(&row)?;
                    let mut new = evidence(&run);
                    new["cleared_rows"] = json!(cleared);
                    Ok((run, vec![Change { kind: "base/bulk_data.run".into(), id, old: evidence(&old), new }]))
                })).await?;
                self.run_reply(tx.sql(), scope, run).await?
            }
            Action::Pause { run, version } => {
                let old = self
                    .load_authorized_run(tx.sql(), scope, *run, true)
                    .await?;
                Self::pausable(&old, *version)?;
                let id = old.id;
                let run = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    &format!(
                                        "UPDATE base_bulk_data_runs SET state='paused',version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}",
                                        store::COLUMNS
                                    ),
                                    &[&tenant, &id],
                                )
                                .await?;
                            let run = Run::from_row(&row)?;
                            Ok((
                                run.clone(),
                                vec![Change {
                                    kind: "base/bulk_data.run".into(),
                                    id,
                                    old: evidence(&old),
                                    new: evidence(&run),
                                }],
                            ))
                        })
                    })
                    .await?;
                self.run_reply(tx.sql(), scope, run).await?
            }
            Action::Resume { run, version } => {
                let old = store::load(tx.sql(), scope, *run, true).await?;
                let (pass, at) = self.resumable(tx.sql(), scope, &old, *version).await?;
                let id = old.id;
                let kept = old.held && access::release_held(tx, scope, old.job_id).await?;
                let run = if kept {
                    let old_ev = {
                        let mut ev = evidence(&old);
                        ev["held"] = json!(true);
                        ev
                    };
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    &format!(
                                        "UPDATE base_bulk_data_runs SET version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}",
                                        store::COLUMNS
                                    ),
                                    &[&tenant, &id],
                                )
                                .await?;
                            let run = Run::from_row(&row)?;
                            let mut new_ev = evidence(&run);
                            new_ev["held"] = json!(false);
                            Ok((
                                run.clone(),
                                vec![Change {
                                    kind: "base/bulk_data.run".into(),
                                    id,
                                    old: old_ev,
                                    new: new_ev,
                                }],
                            ))
                        })
                    })
                    .await?
                } else {
                    let job = self
                        .enqueue_bulk_job(
                            tx,
                            &at,
                            self.registered(&old.record_type)?,
                            WORKER,
                            json!({"run": old.id, "pass": pass.as_str()}),
                        )
                        .await?;
                    let state = match pass {
                        Pass::Preview => "previewing",
                        Pass::Run => "running",
                    };
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    &format!(
                                        "UPDATE base_bulk_data_runs SET state=$3,job_id=$4,finished_at=NULL,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}",
                                        store::COLUMNS
                                    ),
                                    &[&tenant, &id, &state, &job.id()],
                                )
                                .await?;
                            let run = Run::from_row(&row)?;
                            Ok((
                                run.clone(),
                                vec![Change {
                                    kind: "base/bulk_data.run".into(),
                                    id,
                                    old: evidence(&old),
                                    new: evidence(&run),
                                }],
                            ))
                        })
                    })
                    .await?
                };
                self.run_reply(tx.sql(), scope, run).await?
            }
            Action::Cancel { run, version } => {
                let old = self
                    .load_authorized_run(tx.sql(), scope, *run, true)
                    .await?;
                Self::cancellable(&old, *version)?;
                if old.held {
                    if let Some(job_id) = old.job_id {
                        bilibi_queue::cancel_for(tx, scope, job_id).await?;
                    }
                }
                // A cancelled check returns to mapping; a cancelled import ends.
                let state = if old.pass == Some(Pass::Preview) {
                    "draft"
                } else {
                    "cancelled"
                };
                let id = old.id;
                let run = tx.mutate(move |sql| Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_runs SET state=$3,pass=CASE WHEN $3='draft' THEN NULL ELSE pass END,finished_at=clock_timestamp(),version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}", store::COLUMNS), &[&tenant, &id, &state]).await?;
                    let run = Run::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.run".into(), id, old: evidence(&old), new: evidence(&run) }]))
                })).await?;
                self.run_reply(tx.sql(), scope, run).await?
            }
            Action::Undo { run, version } => {
                bilibi_authz::authorize_key(tx.sql(), scope, VIEW).await?;
                let (old, at) = self.ready_undo(tx.sql(), scope, *run, *version).await?;
                let resuming = old.state == RunState::Undoing;
                let id = old.id;
                let kept =
                    resuming && old.held && access::release_held(tx, scope, old.job_id).await?;
                let run = if kept {
                    let old_ev = {
                        let mut ev = evidence(&old);
                        ev["held"] = json!(true);
                        ev
                    };
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql
                                .query_one(
                                    &format!(
                                        "UPDATE base_bulk_data_runs SET version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}",
                                        store::COLUMNS
                                    ),
                                    &[&tenant, &id],
                                )
                                .await?;
                            let run = Run::from_row(&row)?;
                            let mut new_ev = evidence(&run);
                            new_ev["held"] = json!(false);
                            Ok((
                                run.clone(),
                                vec![Change {
                                    kind: "base/bulk_data.run".into(),
                                    id,
                                    old: old_ev,
                                    new: new_ev,
                                }],
                            ))
                        })
                    })
                    .await?
                } else {
                    let job = self
                        .enqueue_bulk_job(
                            tx,
                            &at,
                            self.registered(&old.record_type)?,
                            undo::WORKER,
                            json!({"run": old.id}),
                        )
                        .await?;
                    tx.mutate(move |sql| Box::pin(async move {
                        let row = sql.query_one(&format!("UPDATE base_bulk_data_runs SET state='undoing',undo_next_row=CASE WHEN $4 THEN undo_next_row ELSE 0 END,job_id=$3,undo_started_at=CASE WHEN $4 THEN undo_started_at ELSE clock_timestamp() END,undo_finished_at=NULL,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {}", store::COLUMNS), &[&tenant, &id, &job.id(), &resuming]).await?;
                        let run = Run::from_row(&row)?;
                        Ok((run.clone(), vec![Change { kind: "base/bulk_data.run".into(), id, old: evidence(&old), new: evidence(&run) }]))
                    })).await?
                };
                self.run_reply(tx.sql(), scope, run).await?
            }
            Action::SaveMapping {
                record_type,
                run,
                name,
                mapping,
            } => {
                let registered = self.registered(record_type)?;
                self.guard_import_copy(tx.sql(), scope, registered).await?;
                let mut at = scope.clone();
                if let Some(id) = run {
                    let source = store::lock(tx.sql(), scope, *id).await?;
                    at = self
                        .check_mapping_source(tx.sql(), scope, &source, record_type)
                        .await?;
                }
                let (name, existing) = self
                    .saveable(tx.sql(), &at, record_type, name, mapping, true)
                    .await?;
                let columns = json!(mapping.columns());
                let value = serde_json::to_value(mapping).map_err(|_| Error::Internal)?;
                let record_type = record_type.clone();
                let saved = tx.mutate(move |sql| Box::pin(async move {
                    let row = match &existing {
                        Some(old) => sql.query_one("UPDATE base_bulk_data_mappings SET columns=$3,mapping=$4,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING id,record_type,name,columns,mapping,version", &[&tenant, &old.id, &columns, &value]).await?,
                        None => sql.query_one("INSERT INTO base_bulk_data_mappings(tenant_id,record_type,name,columns,mapping,created_by) VALUES($1,$2,$3,$4,$5,$6) RETURNING id,record_type,name,columns,mapping,version", &[&tenant, &record_type, &name, &columns, &value, &user]).await?,
                    };
                    let saved = store::saved(&row)?;
                    let old = existing.as_ref().map_or(Value::Null, |old| json!({"record_type": old.record_type, "name": old.name, "columns": old.columns, "version": old.version}));
                    Ok((saved.clone(), vec![Change { kind: "base/bulk_data.mapping".into(), id: saved.id, old, new: json!({"record_type": saved.record_type, "name": saved.name, "columns": saved.columns, "version": saved.version}) }]))
                })).await?;
                json!(saved)
            }
            // Applied before the import capability is asked.
            Action::Export { .. } | Action::Update { .. } | Action::CancelUpdate { .. } => {
                return Err(WriteError::Backend(Error::Internal))
            }
            Action::DeleteMapping { mapping, version } => {
                let saved = self.deletable(tx.sql(), scope, *mapping, *version).await?;
                let id = saved.id;
                tx.mutate(move |sql| Box::pin(async move {
                    sql.execute("DELETE FROM base_bulk_data_mappings WHERE tenant_id=$1 AND id=$2", &[&tenant, &id]).await?;
                    Ok(((), vec![Change { kind: "base/bulk_data.mapping".into(), id, old: json!({"record_type": saved.record_type, "name": saved.name, "columns": saved.columns, "version": saved.version}), new: Value::Null }]))
                })).await?;
                json!({"mapping_id": id, "deleted": true})
            }
        };
        let changes = self.changes.clone();
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
        });
        Ok(answer)
    }

    /// The run is unchanged and waiting for a pass, its file is stored, the
    /// type is the person's to import, the mapping fits and, unless they
    /// uploaded the file, they import it with the mapping it already has.
    async fn ready(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
        version: i64,
        pass: Pass,
        mapping: &Mapping,
    ) -> std::result::Result<Scope, WriteError> {
        self.authorize_run_view(client, scope, run).await?;
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if !run.state.open() {
            return Err(refused(
                "run_id",
                "is not waiting to be mapped: it is being checked or imported, or it has ended",
            ));
        }
        if !self.source_available(client, scope, run).await? {
            return Err(refused("run_id", "has no stored file; upload it again"));
        }
        let registered = self.registered(&run.record_type)?;
        let import = registered.import()?;
        let at = self
            .require_import_scope(client, scope, registered, run.company)
            .await?;
        if run.started_by != scope.user()
            && (pass == Pass::Preview || run.mapping.as_ref() != Some(mapping))
        {
            return Err(refused("run_id", access::OTHER_STARTER));
        }
        // Only the uploader of a CSV has a mapping form to mark fields on.
        if run.format == Format::Jsonl || run.started_by != scope.user() {
            self.require_fields(client, &at, registered, run, Some(mapping))
                .await?;
        }
        if run.format == Format::Jsonl {
            mapping.check_structured(&run.header, import.duplicates.is_some())?;
            return Ok(at);
        }
        let (offered, restricted) = self.offered(client, &at, registered).await?;
        let restricted: Vec<&Field> = restricted.iter().collect();
        let mut errors = mapping
            .check(
                &offered,
                &restricted,
                Some(&run.header),
                import.duplicates.is_some(),
            )
            .err()
            .unwrap_or_default();
        for entry in &mapping.fields {
            let (Some(parent), Some(parent_type)) = (
                entry.parent_run,
                offered
                    .iter()
                    .find(|field| field.name == entry.field)
                    .and_then(|field| field.reference)
                    .and_then(|reference| reference.parent),
            ) else {
                continue;
            };
            let found =
                store::completed_parent(client, &at, &self.parent_types(parent_type), parent)
                    .await?;
            if !found {
                errors
                    .entry(format!("fields.{}", entry.field))
                    .or_default()
                    .push(
                        "names a parent import that is not a completed import of that record type"
                            .into(),
                    );
            }
        }
        if errors.is_empty() {
            Ok(at)
        } else {
            Err(WriteError::Invalid(errors))
        }
    }
    fn pausable(run: &Run, version: i64) -> std::result::Result<(), WriteError> {
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if !run.state.pausable() || run.stopped || run.held {
            return Err(refused("run_id", "is not running or checking"));
        }
        Ok(())
    }
    async fn resumable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
        version: i64,
    ) -> std::result::Result<(Pass, Scope), WriteError> {
        self.authorize_run_view(client, scope, run).await?;
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if run.erased || !self.source_available(client, scope, run).await? {
            return Err(refused("run_id", "has no stored file; upload it again"));
        }
        let can_resume =
            run.state == RunState::Paused || ((run.stopped || run.held) && run.state.pausable());
        if !can_resume {
            return Err(refused("run_id", "is not paused, held or stopped"));
        }
        if run.held && scope.agent().is_some() {
            return Err(WriteError::Access);
        }
        let pass = run
            .pass
            .ok_or_else(|| refused("run_id", "has no pass to continue"))?;
        let registered = self.registered(&run.record_type)?;
        let at = self
            .continuing_import_scope(client, scope, registered, run)
            .await?;
        self.require_fields(client, &at, registered, run, run.mapping.as_ref())
            .await?;
        Ok((pass, at))
    }
    fn cancellable(run: &Run, version: i64) -> std::result::Result<(), WriteError> {
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if !matches!(
            run.state,
            RunState::Previewing | RunState::Running | RunState::Paused
        ) {
            return Err(refused(
                "run_id",
                "is not being checked, imported or paused",
            ));
        }
        Ok(())
    }
    async fn check_mapping_source(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &Run,
        record_type: &str,
    ) -> std::result::Result<Scope, WriteError> {
        self.authorize_run_view(client, scope, run).await?;
        if run.record_type != record_type
            || run.erased
            || !run.state.open()
            || !self.source_available(client, scope, run).await?
        {
            return Err(WriteError::NotFound);
        }
        if run.started_by != scope.user() {
            return Err(refused("run_id", access::OTHER_STARTER));
        }
        let registered = self.registered(record_type)?;
        self.require_import_scope(client, scope, registered, run.company)
            .await
    }

    async fn saveable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        record_type: &str,
        name: &str,
        mapping: &Mapping,
        lock: bool,
    ) -> std::result::Result<(String, Option<SavedMapping>), WriteError> {
        let registered = self.registered(record_type)?;
        let at = self
            .require_any_import_scope(client, scope, registered)
            .await?;
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
            return Err(refused("name", "must be 1 to 120 characters"));
        }
        let (offered, restricted) = self.offered(client, &at, registered).await?;
        let restricted: Vec<&Field> = restricted.iter().collect();
        mapping
            .check(
                &offered,
                &restricted,
                None,
                registered.import()?.duplicates.is_some(),
            )
            .map_err(WriteError::Invalid)?;
        if mapping
            .fields
            .iter()
            .any(|entry| entry.parent_run.is_some())
        {
            return Err(refused(
                "mapping",
                "names a parent import, which belongs to one run; save it without the parent",
            ));
        }
        let existing = client
            .query_opt(
                &format!("SELECT id,record_type,name,columns,mapping,version FROM base_bulk_data_mappings WHERE tenant_id=$1 AND record_type=$2 AND lower(name)=lower($3){}", if lock { " FOR UPDATE" } else { "" }),
                &[&scope.tenant(), &record_type, &name],
            )
            .await
            .map_err(Error::from)?
            .as_ref()
            .map(store::saved)
            .transpose()?;
        Ok((name, existing))
    }
    async fn deletable(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<SavedMapping, WriteError> {
        let saved = client
            .query_opt(
                "SELECT id,record_type,name,columns,mapping,version FROM base_bulk_data_mappings WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&scope.tenant(), &id],
            )
            .await
            .map_err(Error::from)?
            .as_ref()
            .map(store::saved)
            .transpose()?
            .ok_or(WriteError::NotFound)?;
        let registered = self.registered(&saved.record_type)?;
        self.require_any_import_scope(client, scope, registered)
            .await?;
        if saved.version != version {
            return Err(WriteError::Stale);
        }
        Ok(saved)
    }
}

/// A byte count as people read it: "512 KB", "10 MB".
pub(crate) fn size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MB", bytes.div_ceil(1024 * 1024))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn artifact(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::Database(error) => error,
        bilibi_artifacts::Error::NotFound => Error::NotFound,
        _ => Error::Internal,
    }
}

macro_rules! provenance {
    () => {
        bilibi_module_registry::Provenance {
            module: "base/bulk_data",
            source: file!(),
            line: line!(),
        }
    };
}
pub(crate) use provenance;

inventory::submit! { bilibi_module_registry::Module {
    id: "base/bulk_data", layer: bilibi_module_registry::Layer::Base,
    dependencies: &["base/table_columns", "base/module_registry", "base/agent_api", "base/artifacts", "base/authz", "base/custom_fields", "base/database", "base/datetime", "base/grid", "base/locale", "base/menu", "base/notifications", "base/personal_data", "base/picklists", "base/queue", "base/records", "base/schedule", "base/settings", "base/tenancy", "base/ui"],
    migrations: &[
        ("base-bulk-data-001-imports", include_str!("../migrations/001-imports.sql")),
        ("base-bulk-data-002-exports", include_str!("../migrations/002-exports.sql")),
        ("base-bulk-data-003-updates", include_str!("../migrations/003-updates.sql")),
        ("base-bulk-data-004-export-erasure", include_str!("../migrations/004-export-erasure.sql")),
        ("base-bulk-data-005-import-results", include_str!("../migrations/005-import-results.sql")),
        ("base-bulk-data-006-import-erasure", include_str!("../migrations/006-import-erasure.sql")),
        ("base-bulk-data-007-import-undo", include_str!("../migrations/007-import-undo.sql")),
        ("base-bulk-data-008-preview-reservations", include_str!("../migrations/008-preview-reservations.sql")),
        ("base-bulk-data-009-universal-ai-imports", include_str!("../migrations/009-universal-ai-imports.sql")),
        ("base-bulk-data-010-pass-mappings", include_str!("../migrations/010-pass-mappings.sql")),
        ("base-bulk-data-011-tenant-wide-mappings", include_str!("../migrations/011-tenant-wide-mappings.sql")),
        ("base-bulk-data-012-work-company", include_str!("../migrations/012-work-company.sql")),
    ],
    services: &[
        bilibi_module_registry::Service { id: SERVICE, factory: |services| {
            let jobs = services.get::<JobContracts>(bilibi_agent_api::job::SERVICE)?;
            let records = services.get::<bilibi_records::Records>(bilibi_records::SERVICE)?;
            let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
            let types = record::register(&catalog, &jobs, &records)?;
            let type_scopes = types.values().map(|r| (r.key, r.company_scoped)).collect();
            files::bind(services.get::<PartyProofs>("base/tenancy.parties")?, type_scopes)?;
            let bulk = Arc::new(BulkData {
                boundary: services.get("base/database.mutations")?,
                settings: services.get("base/settings.store")?,
                custom_fields: services.get(bilibi_custom_fields::SERVICE)?,
                picklists: services.get(bilibi_picklists::SERVICE)?,
                artifacts: services.get("base/artifacts.store")?,
                queue: services.get("base/queue.store")?,
                jobs,
                authentication: services.get("base/tenancy.authentication")?,
                notifications: services.get("base/notifications.sink")?,
                types,
                changes: broadcast::channel(64).0,
            });
            agent::bind(bulk.clone())?;
            Ok(bulk)
        }},
        bilibi_module_registry::Service { id: import::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(import::ImportJob(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: undo::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(undo::UndoJob(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: export::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(export::ExportJob(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: files::SWEEP, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(files::Sweep {
                schedule: services.get("base/schedule.store")?,
                artifacts: services.get("base/artifacts.store")?,
                }))))
        }},
        bilibi_module_registry::Service { id: update::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(update::UpdateJob(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: web::PAGES, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages::new(services)?))))
        }},
        bilibi_module_registry::Service { id: web::FILES, factory: |services| {
            Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(files::FailedRows(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: web::TEMPLATES, factory: |services| {
            Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(files::TemplateFile(services.get(SERVICE)?)))))
        }},
        bilibi_module_registry::Service { id: web::EXPORT_FILES, factory: |services| {
            Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(files::ExportFile(services.get(SERVICE)?)))))
        }},
    ],
} }

bilibi_authz::page_history!(
    "base/bulk_data",
    web::PAGES,
    ["index", "exports", "updates", "new", "detail", "export", "update"],
    bilibi_authz::history::Shows::None(
        "Each run lists its own steps, and the records it changes keep their own History."
    )
);
