//! Bulk updates (issue 133): one field set on many records of one record
//! type, the records ticked on a list or every record its filters match, each
//! through the type's own update contract as the person who started it (or,
//! once held, as whoever in its company continued it).
//!
//! A page (or an agent) starts an update with the field, its value and the
//! selection. A queued job, as that person (ADR 10), first resolves the
//! records once, with the version each has then; the filter's values are
//! dropped once resolved. It then writes each record in its own short
//! transaction (`Execution::begin`) with the record's result beside it: it
//! reads the record through the owner's read, keeps the fields it does not
//! set, and calls the owner's update with the resolved version, so a record
//! changed since is refused by the owner's version fence and reported, never
//! overwritten. The type's bulk-update capability is checked again for every
//! record. A pass works in bounded slices and queues its own continuation
//! from the next unrecorded record, so a retried or resumed attempt never
//! writes a record twice. Cancelling keeps what was written.
use crate::export::{maybe_stamp, stamp, Failed};
use crate::import::{bounded, error_of, refusal, text_id};
use crate::stats::Written;
use crate::store::instant;
use crate::{
    mapping::convert, record::Registered, refused, BulkData, Counts, Field, Outcome, WriteError,
    EXPORT_VIEW, UPDATE_MAX_RECORDS, UPDATE_VIEW,
};
use bilibi_agent_api::Error as ContractError;
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_notifications::Notice;
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome as JobOutcome};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_postgres::{GenericClient, Row};

pub(crate) const SERVICE: &str = "base/bulk_data.update-job";
pub(crate) const WORKER: &str = "base/bulk_data-update";
/// How long one attempt works before it queues its continuation.
const SLICE: Duration = Duration::from_secs(120);
/// Records written between wakes of open pages.
const WAKE_EVERY: usize = 25;
const COLUMNS: &str = "id,record_type,company_id,work_company_id,started_by,field,value,chosen,filter,ids,except_ids,jsonb_array_length(targets) AS records,state,next_row,error,job_id,trace_id,version,floor(extract(epoch FROM created_at))::bigint AS created,floor(extract(epoch FROM finished_at))::bigint AS finished";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    /// The job is finding the records, once.
    Resolving,
    /// The job is updating the records.
    Running,
    Completed,
    /// Stopped by a person; records already updated stay.
    Cancelled,
    /// It ended before updating anything; `error` says why.
    Failed,
}
impl UpdateState {
    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "resolving" => Self::Resolving,
            "running" => Self::Running,
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            "failed" => Self::Failed,
            _ => return Err(Error::Internal),
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolving => "resolving",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
    /// Its job still has work to do.
    pub fn working(self) -> bool {
        matches!(self, Self::Resolving | Self::Running)
    }
}

/// One bulk update, as its company reads it.
#[derive(Clone, Debug, Serialize)]
pub struct UpdateRun {
    pub id: i64,
    pub record_type: String,
    #[serde(skip)]
    pub company: i64,
    #[serde(skip)]
    work_company: Option<i64>,
    #[serde(skip)]
    started_by: i64,
    /// The field set, and the value it is set to.
    pub field: String,
    pub value: Value,
    /// The field is restricted for the viewer, who did not start the update:
    /// `value` is null.
    pub restricted: bool,
    /// How the records were chosen: `selected` ticked records, or every
    /// record the list's filters matched.
    pub selection: &'static str,
    /// The records found when the job started; `None` until then.
    pub records: Option<i32>,
    #[serde(skip)]
    filter: Option<Value>,
    #[serde(skip)]
    ids: Option<Vec<String>>,
    /// With the filters, records left out until the update has resolved.
    #[serde(skip)]
    except: Vec<String>,
    pub state: UpdateState,
    /// Records done so far.
    pub progress: i32,
    /// Results so far: updated, left as they were (already set), or not
    /// updated (`create` is always 0).
    pub counts: Counts,
    pub error: Option<String>,
    #[serde(skip)]
    pub job_id: Option<i64>,
    /// Its job ended without finishing (its person lost access, or every
    /// attempt failed): cancel it and start again.
    pub stopped: bool,
    /// Its job was held when an administrator turned AI Connect off for the
    /// tenant; anyone holding the update capability in its company can continue
    /// or cancel it in the browser.
    pub held: bool,
    /// Reason the job is held (for example `ai_tenant_off`), when `held` is true.
    pub hold_reason: Option<String>,
    pub trace_id: Option<String>,
    pub version: i64,
    #[serde(serialize_with = "stamp")]
    pub created_at: Timestamp,
    #[serde(serialize_with = "maybe_stamp")]
    pub finished_at: Option<Timestamp>,
}
impl UpdateRun {
    fn from_row(row: &Row) -> Result<Self> {
        let ids: Option<Value> = row.get("ids");
        let filter: Option<Value> = row.get("filter");
        Ok(Self {
            id: row.get("id"),
            record_type: row.get("record_type"),
            company: row.get("company_id"),
            work_company: row.get("work_company_id"),
            started_by: row.get("started_by"),
            field: row.get("field"),
            value: row.get("value"),
            restricted: false,
            selection: if row.get::<_, &str>("chosen") == "selected" {
                "selected"
            } else {
                "filter"
            },
            records: row.get("records"),
            filter,
            ids: ids
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| Error::Internal)?,
            except: row
                .get::<_, Option<Value>>("except_ids")
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| Error::Internal)?
                .unwrap_or_default(),
            state: UpdateState::parse(row.get("state"))?,
            progress: row.get("next_row"),
            counts: Counts::default(),
            error: row.get("error"),
            job_id: row.get("job_id"),
            stopped: false,
            held: false,
            hold_reason: None,
            trace_id: row.get("trace_id"),
            version: row.get("version"),
            created_at: instant(row.get("created")),
            finished_at: row.get::<_, Option<i64>>("finished").map(instant),
        })
    }
    /// Content-free audit evidence: never the filter's values.
    fn evidence(&self) -> Value {
        json!({"record_type": self.record_type, "field": self.field, "records": self.records, "done": self.progress, "state": self.state.as_str(), "version": self.version})
    }
}

/// What a person may do in bulk with a record type's list
/// ([`BulkData::offers`]).
#[derive(Clone, Debug, Default)]
pub struct Offers {
    /// They may export it.
    pub export: bool,
    /// The fields they may set in bulk; empty when they may set none.
    pub fields: Vec<Field>,
}

/// One record's result.
#[derive(Clone, Debug, Serialize)]
pub struct UpdateRow {
    pub row: i32,
    pub record_id: String,
    pub outcome: Outcome,
    pub message: Option<String>,
}

/// An update of the tenant, whoever started it (#1179, ADR 19): everyone
/// holding the update capability in the tenant may follow, stop or continue
/// it without needing a desk.
pub(crate) async fn load(
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
    lock: bool,
) -> Result<UpdateRun> {
    let sql = format!(
        "SELECT {COLUMNS} FROM base_bulk_data_updates WHERE tenant_id=$1 AND id=$2{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    client
        .query_opt(&sql, &[&scope.tenant(), &id])
        .await?
        .map(|row| UpdateRun::from_row(&row))
        .transpose()?
        .ok_or(Error::NotFound)
}

/// The records an update resolved, each with its version then; read once
/// per attempt, not with every load.
async fn targets(
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
) -> Result<Vec<(String, Option<i64>)>> {
    let row = client
        .query_one(
            "SELECT targets FROM base_bulk_data_updates WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &id],
        )
        .await?;
    match row.get::<_, Option<Value>>(0) {
        Some(targets) => serde_json::from_value(targets).map_err(|_| Error::Internal),
        None => Ok(Vec::new()),
    }
}

/// Each update's results so far, counted in one query for them all.
async fn count(client: &impl GenericClient, tenant: i64, runs: &mut [UpdateRun]) -> Result<()> {
    let ids: Vec<i64> = runs.iter().map(|run| run.id).collect();
    for row in client
        .query(
            "SELECT update_id, outcome, count(*) FROM base_bulk_data_update_rows WHERE tenant_id=$1 AND update_id=ANY($2) GROUP BY update_id, outcome",
            &[&tenant, &ids],
        )
        .await?
    {
        let (id, n): (i64, i64) = (row.get(0), row.get(2));
        let Some(run) = runs.iter_mut().find(|run| run.id == id) else {
            continue;
        };
        match Outcome::parse(row.get(1)) {
            Some(Outcome::Update) => run.counts.update = n,
            Some(Outcome::Skip) => run.counts.skip = n,
            Some(Outcome::Error) => run.counts.error = n,
            _ => {}
        }
    }
    Ok(())
}

/// Marks updates whose job Queue ended or held while they still had work,
/// with one look at Queue for them all.
async fn mark_stopped(
    client: &impl GenericClient,
    tenant: i64,
    runs: &mut [UpdateRun],
) -> Result<()> {
    let jobs: Vec<i64> = runs
        .iter()
        .filter(|run| run.state.working())
        .filter_map(|run| run.job_id)
        .collect();
    if jobs.is_empty() {
        return Ok(());
    }
    let mut ended = std::collections::HashSet::new();
    let mut held = std::collections::HashMap::new();
    for status in bilibi_queue::states(client, tenant, &jobs).await? {
        if status.state.terminal() {
            ended.insert(status.id);
        } else if status.state == bilibi_queue::State::Held {
            held.insert(status.id, status.hold_reason);
        }
    }
    let candidates: Vec<i64> = runs
        .iter()
        .filter(|run| {
            run.state.working()
                && run
                    .job_id
                    .is_some_and(|job| ended.contains(&job) || held.contains_key(&job))
        })
        .map(|run| run.id)
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    for row in client
        .query(
            "SELECT id,job_id FROM base_bulk_data_updates WHERE tenant_id=$1 AND id=ANY($2) AND state IN ('resolving','running')",
            &[&tenant, &candidates],
        )
        .await?
    {
        let id: i64 = row.get(0);
        let job: Option<i64> = row.get(1);
        if let Some(run) = runs.iter_mut().find(|run| run.id == id && run.job_id == job) {
            if job.is_some_and(|jid| ended.contains(&jid)) {
                run.stopped = true;
            } else if let Some(reason) = job.and_then(|jid| held.get(&jid)) {
                run.held = true;
                run.hold_reason = reason.clone();
            }
        }
    }
    Ok(())
}

/// Locks the update and answers how many records are done, while it is
/// still running.
async fn running(tx: &MutationTransaction<'_>, scope: &Scope, id: i64) -> Result<Option<i32>> {
    let row = tx
        .sql()
        .query_opt(
            "SELECT state, next_row FROM base_bulk_data_updates WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    Ok((row.get::<_, &str>(0) == "running").then(|| row.get(1)))
}

/// Why an update whose job ended before it found its records did not start.
const STRANDED: &str =
    "The update stopped before it changed anything: its job ended first, for instance when the access of the person running it changed. Start it again.";

/// What the bulk update was asked to take.
pub(crate) enum Chosen<'a> {
    /// Ticked records, by id.
    Ids(&'a [String]),
    /// The list contract's filters, without `page` or `page_size`, less the
    /// records unticked after "Select all N matching".
    Filter {
        filter: &'a Value,
        except: &'a [String],
    },
}

/// The live workplaces where the person holds both Bulk updates
/// (`admin.bulk-update.view`) and the type's bulk-update capability. A list of
/// keys means any of them, so each is asked on its own.
async fn update_companies(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    capability: &str,
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let mut companies = crate::files::import_companies(client, scope, &[UPDATE_VIEW]).await?;
    let updating = crate::files::import_companies(client, scope, &[capability]).await?;
    companies.retain(|company| updating.iter().any(|other| other.id == company.id));
    Ok(companies)
}

impl BulkData {
    fn updatable(
        &self,
        key: &str,
    ) -> std::result::Result<(&Registered, &crate::BulkUpdate), WriteError> {
        let registered = self.registered(key)?;
        let bulk = registered
            .record_type()
            .and_then(|record| record.bulk_update.as_ref())
            .ok_or_else(|| refused("record_type", "cannot be updated in bulk"))?;
        Ok((registered, bulk))
    }

    /// Whether the person may update this record type in bulk: its
    /// bulk-update capability and the Imports pages, where updates are
    /// followed. Pages ask before offering it.
    pub async fn may_update(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        key: &str,
    ) -> Result<bool> {
        let held = bilibi_authz::effective_capabilities(client, scope).await?;
        Ok(self
            .updatable(key)
            .is_ok_and(|(_, bulk)| held.contains(UPDATE_VIEW) && held.contains(bulk.capability)))
    }

    /// The fields this person may set in bulk on a record type: those the
    /// owner offers, less any restricted for them. Empty when they may not.
    pub async fn update_fields(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<Vec<Field>> {
        let Ok((registered, _)) = self.updatable(key) else {
            return Ok(Vec::new());
        };
        let Some(table) = registered.table else {
            return Ok(Vec::new());
        };
        let restricted = bilibi_authz::restrictions_for(client, scope, table).await?;
        Ok(self.offers(client, scope, key, &restricted).await?.fields)
    }

    /// What a person may do in bulk with a record type's list: export it,
    /// and set which fields, from one look at their capabilities. A list
    /// page passes the table's restricted fields it already read.
    pub async fn offers(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
        restricted: &std::collections::HashSet<String>,
    ) -> Result<Offers> {
        let held = bilibi_authz::effective_capabilities(client, scope).await?;
        let Ok(registered) = self.registered(key) else {
            return Ok(Offers::default());
        };
        let Some(definition) = registered.record_type() else {
            return Ok(Offers::default());
        };
        let export = match &definition.export {
            Some(export) if held.contains(EXPORT_VIEW) => {
                if registered.company_scoped && scope.current_company().is_none() {
                    !self
                        .export_companies(client, scope, registered, export)
                        .await?
                        .is_empty()
                } else {
                    held.contains(export.capability)
                }
            }
            _ => false,
        };
        let fields = match &definition.bulk_update {
            Some(bulk) => {
                let allowed = if registered.company_scoped {
                    let companies = update_companies(client, scope, bulk.capability).await?;
                    match scope.current_company() {
                        Some(current) => companies.iter().any(|company| company.id == current),
                        None => companies.len() == 1,
                    }
                } else {
                    held.contains(UPDATE_VIEW) && held.contains(bulk.capability)
                };
                if allowed {
                    registered
                        .bulk_fields
                        .iter()
                        .filter(|field| !restricted.contains(&field.name))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                }
            }
            None => Vec::new(),
        };
        Ok(Offers { export, fields })
    }

    /// The bulk field of this name, unless it is restricted for the person.
    async fn settable<'a>(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        registered: &'a Registered,
        name: &str,
    ) -> std::result::Result<&'a Field, WriteError> {
        let table = registered
            .table
            .ok_or_else(|| refused("record_type", "cannot be updated in bulk"))?;
        let restricted = bilibi_authz::restrictions_for(client, scope, table).await?;
        registered
            .bulk_fields
            .iter()
            .find(|offered| offered.name == name && !restricted.contains(&offered.name))
            .ok_or_else(|| refused("field", "is not a field you may set on these records"))
    }

    /// Blanks the value of another person's update whose field is restricted
    /// for the viewer.
    async fn redact_values(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        runs: &mut [UpdateRun],
    ) -> Result<()> {
        let restricted = bilibi_authz::fields::restricted(client, scope).await?;
        for run in runs.iter_mut().filter(|run| run.started_by != scope.user()) {
            let table = self
                .types
                .get(run.record_type.as_str())
                .and_then(|registered| registered.table);
            let open = match table {
                Some(table) => {
                    !bilibi_authz::fields::for_table(table, &restricted)?.contains(&run.field)
                }
                None => false,
            };
            if !open {
                run.value = Value::Null;
                run.restricted = true;
            }
        }
        Ok(())
    }

    pub(crate) async fn may_update_run(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &UpdateRun,
    ) -> Result<bool> {
        let Ok((registered, bulk)) = self.updatable(&run.record_type) else {
            return Ok(false);
        };
        let at = if registered.company_scoped {
            let company =
                bilibi_party_ids::OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
            if scope.current_company() == Some(company) {
                scope.clone()
            } else {
                match self.reprove_scope(client, scope, company).await? {
                    Some(at) => at,
                    None => return Ok(false),
                }
            }
        } else {
            scope.clone()
        };
        let held = bilibi_authz::effective_capabilities(client, &at).await?;
        Ok(held.contains(UPDATE_VIEW) && held.contains(bulk.capability))
    }

    async fn authorize_update_view(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        run: &UpdateRun,
    ) -> Result<()> {
        let registered = self
            .types
            .get(run.record_type.as_str())
            .ok_or(Error::NotFound)?;
        if registered.company_scoped {
            let companies = crate::files::operating(client, scope, &[UPDATE_VIEW]).await?;
            if !companies.contains(&run.company) {
                return Err(Error::NotFound);
            }
            return Ok(());
        }
        bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await
    }

    async fn update_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        registered: &Registered,
        capability: &str,
    ) -> std::result::Result<(i64, Scope), WriteError> {
        if !registered.company_scoped {
            bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await?;
            bilibi_authz::authorize_key(client, scope, capability).await?;
            let company = crate::files::filing_company(client, scope, false, None)
                .await?
                .get();
            return Ok((company, scope.clone()));
        }
        let companies = update_companies(client, scope, capability).await?;
        let company = match scope.current_company() {
            Some(current) if companies.iter().any(|c| c.id == current) => current,
            Some(_) => return Err(WriteError::Access),
            None if companies.len() == 1 => companies[0].id,
            None if companies.is_empty() => return Err(WriteError::Access),
            None => return Err(refused("company", "Choose a desk first.")),
        };
        let at = if scope.current_company() == Some(company) {
            scope.clone()
        } else {
            self.reprove_scope(client, scope, company)
                .await?
                .ok_or(WriteError::Access)?
        };
        bilibi_authz::authorize_key(client, &at, UPDATE_VIEW).await?;
        bilibi_authz::authorize_key(client, &at, capability).await?;
        Ok((company.get(), at))
    }

    /// Checks an update request before it starts, and answers the value as
    /// the update contract takes it.
    pub(crate) async fn ready_update(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        record_type: &str,
        field: &str,
        value: &str,
        chosen: &Chosen<'_>,
    ) -> std::result::Result<Value, WriteError> {
        let (registered, bulk) = self.updatable(record_type)?;
        let (_, at) = self
            .update_company(client, scope, registered, bulk.capability)
            .await?;
        let field = self.settable(client, &at, registered, field).await?;
        let value = match convert(field, value) {
            Ok(Some(value)) => value,
            Ok(None) => return Err(refused("value", "give the value to set")),
            Err(message) => return Err(refused("value", &message)),
        };
        let max = self
            .settings
            .get_global(client, UPDATE_MAX_RECORDS)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        match chosen {
            Chosen::Ids(ids) => {
                if ids.is_empty() {
                    return Err(refused("ids", "tick at least one record"));
                }
                crate::distinct_ids("ids", ids, max)?;
            }
            Chosen::Filter { filter, except } => {
                // Leaving records out adds no work, so it is bounded only by
                // what a list's selection may hold, not by the record limit.
                crate::distinct_ids("except_ids", except, bilibi_ui::Selection::MAX_KEYS as i64)?;
                self.ready_filter(bulk.list, filter)?;
            }
        }
        Ok(value)
    }

    /// Opens an update and queues its job, on the caller's transaction.
    pub(crate) async fn start_update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        record_type: &str,
        field: &str,
        value: &str,
        chosen: &Chosen<'_>,
    ) -> std::result::Result<UpdateRun, WriteError> {
        let value = self
            .ready_update(tx.sql(), scope, record_type, field, value, chosen)
            .await?;
        let (registered, bulk) = self.updatable(record_type)?;
        let (company, at) = self
            .update_company(tx.sql(), scope, registered, bulk.capability)
            .await?;
        self.finish_stranded_updates(tx, scope).await?;
        let (tenant, user, kind, field) = (
            scope.tenant(),
            scope.user(),
            registered.key,
            field.to_owned(),
        );
        let (chosen, filter, ids, except) = match chosen {
            Chosen::Ids(ids) => ("selected", None, Some(json!(ids)), None),
            Chosen::Filter { filter, except } => (
                "filter",
                Some((*filter).clone()),
                None,
                (!except.is_empty()).then(|| json!(except)),
            ),
        };
        let trace = tx.context().trace_id.clone();
        let work_company = crate::access::capture_work_company(registered, &at);
        let opened = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("INSERT INTO base_bulk_data_updates(tenant_id,company_id,record_type,started_by,field,value,chosen,filter,ids,except_ids,trace_id,work_company_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING {COLUMNS}"), &[&tenant, &company, &kind, &user, &field, &value, &chosen, &filter, &ids, &except, &trace, &work_company]).await?;
                    let run = UpdateRun::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.update".into(), id: run.id, old: Value::Null, new: run.evidence() }]))
                })
            })
            .await?;
        let job = self
            .enqueue_bulk_job(tx, &at, registered, WORKER, json!({"update": opened.id}))
            .await?;
        let id = opened.id;
        let old = opened.evidence();
        let run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET job_id=$3,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &job.id()]).await?;
                    let run = UpdateRun::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.update".into(), id, old, new: run.evidence() }]))
                })
            })
            .await?;
        Ok(run)
    }

    /// Ends as failed the tenant's updates whose job Queue ended before
    /// they had found their records (their person lost access before it ran,
    /// or every attempt failed): the filter, ticked ids and left-out ids are
    /// dropped, as a search may quote a person, and each starter is told.
    /// Queue calls no owner code for such a job, so this runs when the
    /// tenant's next update starts, in its audited transaction; a bounded
    /// batch. An update stopped after it resolved keeps no filter and stays
    /// as it is, for someone to stop.
    pub(crate) async fn finish_stranded_updates(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let resolving = tx
            .sql()
            .query(
                "SELECT id, job_id FROM base_bulk_data_updates WHERE tenant_id=$1 AND state='resolving' AND job_id IS NOT NULL ORDER BY id LIMIT 100",
                &[&tenant],
            )
            .await?;
        if resolving.is_empty() {
            return Ok(());
        }
        let jobs: Vec<i64> = resolving.iter().map(|row| row.get(1)).collect();
        let ended: std::collections::HashSet<i64> = bilibi_queue::states(tx.sql(), tenant, &jobs)
            .await?
            .into_iter()
            .filter(|status| status.state.terminal())
            .map(|status| status.id)
            .collect();
        for row in resolving {
            let (id, job): (i64, i64) = (row.get(0), row.get(1));
            if !ended.contains(&job) {
                continue;
            }
            // Locked before the audited write, which must change something:
            // an update its job ended meanwhile is left as it is.
            let Some(old) = tx.sql().query_opt(&format!("SELECT {COLUMNS} FROM base_bulk_data_updates WHERE tenant_id=$1 AND id=$2 AND state='resolving' FOR UPDATE"), &[&tenant, &id]).await? else {
                continue;
            };
            let old = UpdateRun::from_row(&old)?.evidence();
            let ended = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET state='failed',error=$3,filter=NULL,ids=NULL,except_ids=NULL,finished_at=clock_timestamp(),version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &STRANDED]).await?;
                        let starter: i64 = row.get("started_by");
                        let run = UpdateRun::from_row(&row)?;
                        Ok(((starter, run.record_type.clone()), vec![Change { kind: "base/bulk_data.update".into(), id, old, new: run.evidence() }]))
                    })
                })
                .await?;
            let (starter, record_type) = ended;
            let notice = Notice::new(format!(
                "Bulk update of {} did not start",
                self.label(&record_type).to_lowercase()
            ))
            .body(STRANDED)
            .kind("bulk_data.update")
            .url(format!("/updates/{id}"));
            self.notifications
                .notify(tx, scope, &[starter], &notice)
                .await?;
        }
        Ok(())
    }

    /// Checks that an update of the tenant may be stopped.
    pub(crate) async fn cancellable_update(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
        lock: bool,
    ) -> std::result::Result<UpdateRun, WriteError> {
        let companies = crate::files::operating(client, scope, &[UPDATE_VIEW]).await?;
        if companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await?;
        }
        let preview = load(client, scope, id, false).await?;
        self.authorize_update_view(client, scope, &preview).await?;
        let mut run = if lock {
            let locked = load(client, scope, id, true).await?;
            self.authorize_update_view(client, scope, &locked).await?;
            locked
        } else {
            preview
        };
        let (registered, bulk) = self.updatable(&run.record_type)?;
        let at = if registered.company_scoped {
            let company =
                bilibi_party_ids::OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
            if scope.current_company() == Some(company) {
                scope.clone()
            } else {
                self.reprove_scope(client, scope, company)
                    .await?
                    .ok_or(WriteError::Access)?
            }
        } else {
            scope.clone()
        };
        bilibi_authz::authorize_key(client, &at, bulk.capability).await?;
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if !run.state.working() {
            return Err(refused("update_id", "has already ended"));
        }
        mark_stopped(client, scope.tenant(), std::slice::from_mut(&mut run)).await?;
        Ok(run)
    }

    /// Checks that a held update of the tenant may be continued in
    /// the browser.
    pub(crate) async fn resumable_update(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
        lock: bool,
    ) -> std::result::Result<(UpdateRun, Scope), WriteError> {
        if scope.agent().is_some() {
            return Err(WriteError::Access);
        }
        let companies = crate::files::operating(client, scope, &[UPDATE_VIEW]).await?;
        if companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await?;
        }
        let preview = load(client, scope, id, false).await?;
        self.authorize_update_view(client, scope, &preview).await?;
        let mut run = if lock {
            let locked = load(client, scope, id, true).await?;
            self.authorize_update_view(client, scope, &locked).await?;
            locked
        } else {
            preview
        };
        let (registered, bulk) = self.updatable(&run.record_type)?;
        let at = if registered.company_scoped {
            let company =
                bilibi_party_ids::OrganisationId::new(run.company).map_err(|_| Error::Internal)?;
            if scope.current_company() == Some(company) {
                scope.clone()
            } else {
                self.reprove_scope(client, scope, company)
                    .await?
                    .ok_or(WriteError::Access)?
            }
        } else if registered.keep_desk {
            self.continuing_desk(client, scope, run.work_company, "update_id")
                .await?
        } else {
            scope.clone()
        };
        bilibi_authz::authorize_key(client, &at, bulk.capability).await?;
        if run.version != version {
            return Err(WriteError::Stale);
        }
        if !run.state.working() {
            return Err(refused("update_id", "has already ended"));
        }
        self.settable(client, &at, registered, &run.field).await?;
        mark_stopped(client, scope.tenant(), std::slice::from_mut(&mut run)).await?;
        if !run.held {
            return Err(refused("update_id", "is not held"));
        }
        Ok((run, at))
    }

    /// Continues a held bulk update of the person's company in the browser
    /// (`Pending::HumanOnly`).
    pub async fn resume_update_in_browser(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<UpdateRun, WriteError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .boundary
            .begin(
                client,
                scope.mutation_context("base.bulk_data.update.resume"),
            )
            .await?;
        let run = self.resume_update(&mut tx, scope, id, version).await?;
        let changes = self.changes.clone();
        let tenant = scope.tenant();
        // Updates are the company's, so their changes wake everyone's pages.
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
        });
        tx.commit().await?;
        Ok(run)
    }

    /// Continues a held bulk update of the person's company in the browser.
    pub(crate) async fn resume_update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<UpdateRun, WriteError> {
        let (old, at) = self
            .resumable_update(tx.sql(), scope, id, version, true)
            .await?;
        // A held job keeps its starter's identity: someone else continuing it
        // cancels that job and queues a new one that runs as them (#1179).
        let job = if crate::access::release_held(tx, &at, old.job_id).await? {
            old.job_id
        } else {
            Some(
                self.enqueue_bulk_job(
                    tx,
                    &at,
                    self.registered(&old.record_type)?,
                    WORKER,
                    json!({"update": id}),
                )
                .await?
                .id(),
            )
        };
        let tenant = scope.tenant();
        let mut old_ev = old.evidence();
        old_ev["held"] = json!(true);
        let run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET job_id=$3,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &job]).await?;
                    let run = UpdateRun::from_row(&row)?;
                    let mut new_ev = run.evidence();
                    new_ev["held"] = json!(false);
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.update".into(), id, old: old_ev, new: new_ev }]))
                })
            })
            .await?;
        Ok(run)
    }

    /// Stops an update of the person's company; records already updated stay.
    pub(crate) async fn cancel_update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> std::result::Result<UpdateRun, WriteError> {
        let old = self
            .cancellable_update(tx.sql(), scope, id, version, true)
            .await?;
        if old.held {
            if let Some(job_id) = old.job_id {
                bilibi_queue::cancel_for(tx, scope, job_id).await?;
            }
        }
        let tenant = scope.tenant();
        let mut run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET state='cancelled',filter=NULL,ids=NULL,except_ids=NULL,finished_at=clock_timestamp(),version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id]).await?;
                    let run = UpdateRun::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.update".into(), id, old: old.evidence(), new: run.evidence() }]))
                })
            })
            .await?;
        self.redact_values(tx.sql(), scope, std::slice::from_mut(&mut run))
            .await?;
        Ok(run)
    }

    /// A visible bulk update, with its counts.
    pub async fn update(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<UpdateRun> {
        let companies = crate::files::operating(client, scope, &[UPDATE_VIEW]).await?;
        if companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await?;
        }
        let mut runs = [load(client, scope, id, false).await?];
        self.authorize_update_view(client, scope, &runs[0]).await?;
        count(client, scope.tenant(), &mut runs).await?;
        mark_stopped(client, scope.tenant(), &mut runs).await?;
        self.redact_values(client, scope, &mut runs).await?;
        let [run] = runs;
        Ok(run)
    }

    /// The newest visible bulk updates, with their counts, marked
    /// as their pages show them.
    pub async fn updates(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        limit: i64,
    ) -> Result<Vec<UpdateRun>> {
        self.update_history(client, scope, 0, limit)
            .await
            .map(|(runs, _)| runs)
    }

    pub(crate) async fn update_history(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<UpdateRun>, i64)> {
        let companies = crate::files::operating(client, scope, &[UPDATE_VIEW]).await?;
        let tenant_wide = bilibi_authz::holds_proof(client, scope, UPDATE_VIEW).await?;
        if !tenant_wide && companies.is_empty() {
            bilibi_authz::authorize_key(client, scope, UPDATE_VIEW).await?;
        }
        let (scoped, shared) = self.history_types();
        let total = client
            .query_one(
                "SELECT count(*) FROM base_bulk_data_updates \
                 WHERE tenant_id=$1 \
                   AND (($2::bool AND record_type=ANY($3::text[])) \
                     OR (record_type=ANY($4::text[]) AND company_id=ANY($5::bigint[])))",
                &[&scope.tenant(), &tenant_wide, &shared, &scoped, &companies],
            )
            .await?
            .get(0);
        let mut runs = client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM base_bulk_data_updates \
                     WHERE tenant_id=$1 \
                       AND (($2::bool AND record_type=ANY($3::text[])) \
                         OR (record_type=ANY($4::text[]) AND company_id=ANY($5::bigint[]))) \
                     ORDER BY id DESC LIMIT $6 OFFSET $7"
                ),
                &[
                    &scope.tenant(),
                    &tenant_wide,
                    &shared,
                    &scoped,
                    &companies,
                    &limit.clamp(1, 100),
                    &offset.max(0),
                ],
            )
            .await?
            .iter()
            .map(UpdateRun::from_row)
            .collect::<Result<Vec<_>>>()?;
        count(client, scope.tenant(), &mut runs).await?;
        mark_stopped(client, scope.tenant(), &mut runs).await?;
        self.redact_values(client, scope, &mut runs).await?;
        Ok((runs, total))
    }

    /// One page of an update's results in record order, and how many there
    /// are, optionally only one outcome.
    pub async fn update_rows(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        outcome: Option<Outcome>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<UpdateRow>, i64)> {
        let run = self.update(client, scope, id).await?;
        let outcome = outcome.map(Outcome::as_str);
        let total: i64 = client
            .query_one(
                "SELECT count(*) FROM base_bulk_data_update_rows WHERE tenant_id=$1 AND update_id=$2 AND ($3::text IS NULL OR outcome=$3)",
                &[&scope.tenant(), &run.id, &outcome],
            )
            .await?
            .get(0);
        let rows = client
            .query(
                "SELECT row_number,record_id,outcome,message FROM base_bulk_data_update_rows WHERE tenant_id=$1 AND update_id=$2 AND ($3::text IS NULL OR outcome=$3) ORDER BY row_number OFFSET $4 LIMIT $5",
                &[&scope.tenant(), &run.id, &outcome, &offset.max(0), &limit.clamp(1, 300)],
            )
            .await?
            .iter()
            .map(|row| {
                Ok(UpdateRow {
                    row: row.get(0),
                    record_id: row.get(1),
                    outcome: Outcome::parse(row.get(2)).ok_or(Error::Internal)?,
                    message: if run.restricted { None } else { row.get(3) },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((rows, total))
    }

    /// The job's work: resolve the records once, then update them in
    /// bounded slices.
    pub(crate) async fn work_update(
        &self,
        db: &mut Db,
        execution: &Execution,
        id: i64,
    ) -> Result<()> {
        let scope = execution.scope().ok_or(Error::Forbidden)?.clone();
        if scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        let object = db.get_mut().await?;
        let client: &mut tokio_postgres::Client = object;
        let mut run = load(&*client, &scope, id, false).await?;
        let Ok((registered, bulk)) = self.updatable(&run.record_type) else {
            return self
                .end_update(
                    execution,
                    client,
                    &scope,
                    id,
                    Err(Failed(
                        "This kind of record can no longer be updated in bulk.".into(),
                    )),
                )
                .await;
        };
        if run.state == UpdateState::Resolving {
            match self
                .resolve(execution, client, &scope, registered, bulk, &run)
                .await?
            {
                Ok(targets) => {
                    let tenant = scope.tenant();
                    let mut tx = execution
                        .begin(client, "base.bulk_data.update.resolve")
                        .await?;
                    let old = load(tx.sql(), &scope, id, true).await?;
                    if old.state != UpdateState::Resolving {
                        return Ok(());
                    }
                    let targets = json!(targets);
                    let old_evidence = old.evidence();
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET targets=$3,filter=NULL,ids=NULL,except_ids=NULL,state='running',version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &targets]).await?;
                            let run = UpdateRun::from_row(&row)?;
                            Ok(((), vec![Change { kind: "base/bulk_data.update".into(), id, old: old_evidence, new: run.evidence() }]))
                        })
                    })
                    .await?;
                    tx.commit().await?;
                    self.wake_runs(tenant);
                    run = load(&*client, &scope, id, false).await?;
                }
                Err(failed) => {
                    return self
                        .end_update(execution, client, &scope, id, Err(failed))
                        .await
                }
            }
        }
        if run.state != UpdateState::Running {
            return Ok(());
        }
        let fields: Vec<Field> = registered.bulk_fields.clone();
        let targets = targets(&*client, &scope, id).await?;
        let started = Instant::now();
        let mut next = usize::try_from(run.progress).map_err(|_| Error::Internal)?;
        let mut written = Written::default();
        while next < targets.len() && started.elapsed() < SLICE {
            let (record, version) = targets[next].clone();
            let row = next as i32 + 1;
            if !self
                .write_one(
                    execution,
                    client,
                    &scope,
                    registered,
                    bulk,
                    &fields,
                    &run,
                    row,
                    &record,
                    version,
                    &mut written,
                )
                .await?
            {
                written.analyze(client).await;
                return Ok(());
            }
            next += 1;
            // Open pages follow along every so many records, not every one.
            if next % WAKE_EVERY == 0 {
                self.wake_runs(scope.tenant());
            }
        }
        self.wake_runs(scope.tenant());
        written.analyze(client).await;
        if next < targets.len() {
            self.continue_update(execution, client, &scope, id).await
        } else {
            self.end_update(execution, client, &scope, id, Ok(())).await
        }
    }

    /// The records the update takes, each with its version now, or why it
    /// cannot start, in words.
    async fn resolve(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        registered: &Registered,
        bulk: &crate::BulkUpdate,
        run: &UpdateRun,
    ) -> Result<std::result::Result<Vec<(String, Option<i64>)>, Failed>> {
        for capability in [UPDATE_VIEW, bulk.capability] {
            match bilibi_authz::authorize_key(client, scope, capability).await {
                Ok(()) => {}
                Err(Error::Forbidden | Error::Unauthorized) => {
                    return Ok(Err(Failed(
                        "You no longer have permission to update these records.".into(),
                    )))
                }
                Err(error) => return Err(error),
            }
        }
        let max = self
            .settings
            .get_global(client, UPDATE_MAX_RECORDS)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let mut targets = Vec::new();
        if let Some(ids) = &run.ids {
            for id in ids {
                let mut input = Map::new();
                input.insert(bulk.get_id.into(), crate::typed(id));
                let version = match self
                    .jobs
                    .read_on(client, execution, bulk.get, &Value::Object(input))
                    .await
                {
                    Ok(answer) => answer["result"]["version"].as_i64(),
                    Err(error) => {
                        if refusal(&error, &[]).is_none() {
                            return Err(error_of(error));
                        }
                        // Not found, or not theirs: reported on its row.
                        None
                    }
                };
                targets.push((id.clone(), version));
            }
        } else {
            // Read until two full reads agree, so a record the list moved
            // while it was paged is never left out of the update.
            let filter = run.filter.clone().ok_or(Error::Internal)?;
            let listed = match self
                .read_list(
                    execution,
                    client,
                    registered,
                    bulk.list,
                    &filter,
                    &run.except,
                    max,
                    Instant::now(),
                    None,
                )
                .await?
            {
                Ok(listed) => listed,
                Err(failed) => return Ok(Err(failed)),
            };
            for (id, version) in listed {
                targets.push((text_id(&id).ok_or(Error::Internal)?, version));
            }
        }
        if targets.is_empty() {
            return Ok(Err(Failed(
                "No records matched, so nothing was changed.".into(),
            )));
        }
        Ok(Ok(targets))
    }

    /// One record: its current values read through the owner, then the
    /// owner's update with the resolved version and the result beside it,
    /// in one transaction. False when the update was cancelled or ended.
    async fn write_one(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        registered: &Registered,
        bulk: &crate::BulkUpdate,
        fields: &[Field],
        run: &UpdateRun,
        row: i32,
        record: &str,
        version: Option<i64>,
        written: &mut Written,
    ) -> Result<bool> {
        // What the row will do, read before the write's transaction.
        let planned: std::result::Result<Option<Value>, String> = match version {
            None => Err("Not found, or not a record you may change.".into()),
            Some(version) => {
                let mut input = Map::new();
                input.insert(bulk.get_id.into(), crate::typed(record));
                match self
                    .jobs
                    .read_on(client, execution, bulk.get, &Value::Object(input))
                    .await
                {
                    Ok(answer) => {
                        let current = &answer["result"];
                        if current.get(&run.field) == Some(&run.value) {
                            Ok(None)
                        } else {
                            let mut values = Map::new();
                            for name in &registered.bulk_update_fields {
                                if let Some(value) = current.get(name).filter(|value| {
                                    !value.is_null() && value.get("restricted").is_none()
                                }) {
                                    values.insert(name.clone(), value.clone());
                                }
                            }
                            values.insert(run.field.clone(), run.value.clone());
                            let mut input = Map::new();
                            input.insert(bulk.update_id.into(), crate::typed(record));
                            input.insert(bulk.update_version.into(), json!(version));
                            if bulk.update_fields.is_empty() {
                                input.extend(values);
                            } else {
                                input.insert(bulk.update_fields.into(), Value::Object(values));
                            }
                            Ok(Some(Value::Object(input)))
                        }
                    }
                    Err(error) => match refusal(&error, fields) {
                        Some(message) => Err(message),
                        None => return Err(error_of(error)),
                    },
                }
            }
        };
        let tenant = scope.tenant();
        let mut tx = execution.begin(client, bulk.update).await?;
        let Some(progress) = running(&tx, scope, run.id).await? else {
            return Ok(false);
        };
        if progress >= row {
            // Another attempt recorded this record already.
            return Ok(true);
        }
        let permitted = match bilibi_authz::authorize_key(tx.sql(), scope, bulk.capability).await {
            Ok(()) => true,
            Err(Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        let (outcome, message) = if !permitted {
            (
                Outcome::Error,
                Some(format!(
                    "You no longer have permission to update {} in bulk.",
                    registered.label.to_lowercase()
                )),
            )
        } else {
            match planned {
                Err(message) => (Outcome::Error, Some(message)),
                Ok(None) => (Outcome::Skip, Some("Already set to this value.".into())),
                Ok(Some(input)) => match self
                    .jobs
                    .commit(&mut tx, execution, bulk.update, &input)
                    .await
                {
                    Ok(_) => (Outcome::Update, None),
                    Err(error) => {
                        let message = match &error {
                            ContractError::Backend(Error::Conflict | Error::Stale { .. }) => {
                                "The record changed after the update started, so it was not overwritten.".to_owned()
                            }
                            _ => match refusal(&error, fields) {
                                Some(message) => message,
                                None => return Err(error_of(error)),
                            },
                        };
                        // The owner's refusal may have poisoned the
                        // transaction: record the result in a fresh one.
                        drop(tx);
                        tx = execution.begin(client, "base.bulk_data.update.row").await?;
                        let Some(progress) = running(&tx, scope, run.id).await? else {
                            return Ok(false);
                        };
                        if progress >= row {
                            return Ok(true);
                        }
                        (Outcome::Error, Some(message))
                    }
                },
            }
        };
        let (update, record) = (run.id, record.to_owned());
        let message = message.map(bounded);
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = sql.query_one("INSERT INTO base_bulk_data_update_rows(tenant_id,update_id,row_number,record_id,outcome,message) VALUES($1,$2,$3,$4,$5,$6) RETURNING id", &[&tenant, &update, &row, &record, &outcome.as_str(), &message]).await?.get(0);
                sql.execute("UPDATE base_bulk_data_updates SET next_row=$3,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &update, &row]).await?;
                Ok(((), vec![Change { kind: "base/bulk_data.update_row".into(), id, old: Value::Null, new: json!({"update": update, "row": row, "record_id": record, "outcome": outcome.as_str()}) }]))
            })
        })
        .await?;
        written.add(tx.sql()).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Queues the rest as its own job, from the next record.
    async fn continue_update(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        id: i64,
    ) -> Result<()> {
        let mut tx = execution
            .begin(client, "base.bulk_data.update.continue")
            .await?;
        let old = load(tx.sql(), scope, id, true).await?;
        if old.state != UpdateState::Running {
            return Ok(());
        }
        let job = self
            .queue
            .enqueue_next(&mut tx, execution, scope, WORKER, json!({"update": id}))
            .await?;
        let tenant = scope.tenant();
        let old = old.evidence();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET job_id=$3,version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &job.id()]).await?;
                let run = UpdateRun::from_row(&row)?;
                Ok(((), vec![Change { kind: "base/bulk_data.update".into(), id, old, new: run.evidence() }]))
            })
        })
        .await?;
        tx.commit().await
    }

    /// Records how the update ended and tells its person.
    async fn end_update(
        &self,
        execution: &Execution,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        id: i64,
        result: std::result::Result<(), Failed>,
    ) -> Result<()> {
        let mut tx = execution
            .begin(client, "base.bulk_data.update.finish")
            .await?;
        let old = load(tx.sql(), scope, id, true).await?;
        if !old.state.working() {
            return Ok(());
        }
        let tenant = scope.tenant();
        let label = self.label(&old.record_type).to_lowercase();
        let started = old.state == UpdateState::Running;
        let (state, error) = match result {
            Ok(()) => ("completed", None),
            Err(Failed(why)) => ("failed", Some(why)),
        };
        let old_evidence = old.evidence();
        let mut run = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_one(&format!("UPDATE base_bulk_data_updates SET state=$3,error=$4,filter=NULL,ids=NULL,except_ids=NULL,finished_at=clock_timestamp(),version=version+1,updated_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id, &state, &error]).await?;
                    let run = UpdateRun::from_row(&row)?;
                    Ok((run.clone(), vec![Change { kind: "base/bulk_data.update".into(), id, old: old_evidence, new: run.evidence() }]))
                })
            })
            .await?;
        count(tx.sql(), tenant, std::slice::from_mut(&mut run)).await?;
        let notice = match run.state {
            UpdateState::Completed => {
                Notice::new(format!("Bulk update of {label} finished")).body(format!(
                    "{} updated, {} already set, {} not updated.",
                    run.counts.update, run.counts.skip, run.counts.error
                ))
            }
            _ if started => Notice::new(format!("Bulk update of {label} stopped"))
                .body(run.error.clone().unwrap_or_default()),
            _ => Notice::new(format!("Bulk update of {label} did not start"))
                .body(run.error.clone().unwrap_or_default()),
        }
        .kind("bulk_data.update")
        .url(format!("/updates/{id}"));
        self.notifications
            .notify(&mut tx, scope, &[scope.user()], &notice)
            .await?;
        tx.commit().await?;
        self.wake_runs(tenant);
        Ok(())
    }
}

pub(crate) struct UpdateJob(pub Arc<BulkData>);

impl Handler for UpdateJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args["update"].as_i64() else {
                return JobOutcome::Cancel("worker_args_refused");
            };
            match self.0.work_update(db, execution, id).await {
                Ok(()) => JobOutcome::Completed,
                Err(Error::Unauthorized | Error::Forbidden) => JobOutcome::Cancel("actor_refused"),
                Err(Error::NotFound) => JobOutcome::Cancel("update_missing"),
                Err(Error::Conflict) => JobOutcome::Retry("lease_lost"),
                Err(_) => JobOutcome::Retry("update_unavailable"),
            }
        })
    }
}

/// Queue's argument check: an update id, nothing else.
pub(crate) fn arguments(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    if object.len() == 1
        && object
            .get("update")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
    {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}
