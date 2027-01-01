//! Data-subject requests (ADR 05): access, portability and erasure, moved
//! through the contributed Workflow flow `privacy.request` (received →
//! verified → approved → running → completed, or refused). Approval starts one
//! idempotent Queue job per mounted store; `runner` answers them and finishes
//! the request with an export bundle or a completion certificate. A job that
//! ends without finishing moves the request to `failed` (`runner::JobEnded`);
//! a person who may approve runs it again. An erasure is approved only
//! through Workflow's shared approval case (`crate::approval`).
use crate::{Privacy, MONITOR, REQUEST_APPROVE, REQUEST_FAIL, REQUEST_RECEIVE, REQUEST_VIEW};
use bilibi_authz::holds_proof;
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_personal_data::{Confirmed, Identifier, Located, People, Subject, MAX_CANDIDATES};
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query, MAX_CEILING};
use bilibi_tenancy::{Channel, Scope};
use bilibi_workflow::{
    ApprovalBlock, Contribution as Flowing, Edge, Flow, Guard, Load, Operation, OwnerFuture,
    Request as Move, Status, Subject as Proven, SubjectAdapter, Transition, CONTRIBUTIONS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::{Client, GenericClient, Row, Transaction};

/// The Workflow subject key and flow code of a request.
pub const SUBJECT: &str = "privacy.request";
pub const FLOW: &str = "privacy.request";
/// The audit record kinds requests and their stores write.
pub(crate) const REQUEST_KIND: &str = "base/privacy.request";
pub(crate) const STORE_KIND: &str = "base/privacy.request_store";
pub(crate) const EXPORT_KIND: &str = "base/privacy.request_export";
pub(crate) const CANDIDATE_KIND: &str = "base/privacy.request_candidate";
/// Tenant setting: days from receipt a request is due (PDPA access period).
pub const DUE_DAYS: &str = "privacy.request.due_days";
pub(crate) const DUE_DEFAULT: i64 = 21;
const MAX_TEXT: usize = 1000;
const MAX_IDENTIFIERS: usize = 10;
/// The text an erased person's requests keep in place of their personal text.
const ERASED: &str = bilibi_personal_data::ERASED;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Access,
    Portability,
    Erasure,
}
impl RequestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Access => "access",
            Self::Portability => "portability",
            Self::Erasure => "erasure",
        }
    }
    pub(crate) fn parse(text: &str) -> Result<Self> {
        match text {
            "access" => Ok(Self::Access),
            "portability" => Ok(Self::Portability),
            "erasure" => Ok(Self::Erasure),
            _ => Err(Error::Invalid),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Access => "Access",
            Self::Portability => "Portability",
            Self::Erasure => "Erasure",
        }
    }
}

/// What the operator enters when a person asks.
#[derive(Clone, Debug)]
pub struct NewRequest {
    pub kind: RequestKind,
    pub person: PersonId,
    pub identifiers: Vec<Identifier>,
    /// The company the export or certificate is filed under.
    pub company: OrganisationId,
}

/// One store's answer to a request.
#[derive(Clone, Debug, Serialize)]
pub struct StoreProgress {
    pub store: String,
    pub label: String,
    /// `pending`, `answered` or `deferred`.
    pub state: String,
    /// Whether nothing is left for the store to do.
    pub finished: bool,
    pub result: Option<Value>,
    pub attempts: i32,
    pub last_error: Option<String>,
    pub answered_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestView {
    pub id: i64,
    pub kind: RequestKind,
    pub person: PersonId,
    /// The contact records saved when it was sent for approval or approved,
    /// the survivor first; empty before that.
    #[serde(skip)]
    pub(crate) people: Vec<i64>,
    pub identifiers: Vec<Identifier>,
    pub company: OrganisationId,
    pub status: String,
    pub version: i64,
    pub received_by: i64,
    pub received_at: String,
    pub due_at: String,
    pub verification: Option<String>,
    pub verified_by: Option<i64>,
    /// The operator who impersonated the receiver or the verifier, if any:
    /// excluded from approving an erasure like them.
    pub received_impersonator: Option<i64>,
    pub verified_impersonator: Option<i64>,
    /// An erasure's latest Workflow approval request, and whether it is open.
    pub approval_request: Option<i64>,
    pub approval_awaiting: bool,
    pub approved_by: Option<i64>,
    pub approved_at: Option<String>,
    pub refused_reason: Option<String>,
    /// When a background job ended without finishing, and its short code
    /// (`cancelled_actor_refused`, `discarded_store_failed`, …), while failed.
    pub failed_at: Option<String>,
    pub failure: Option<String>,
    pub completed_at: Option<String>,
    pub export_artifact: Option<String>,
    pub certificate_artifact: Option<String>,
    /// Open past its due date, failed, or running with a store that has failed.
    pub late: bool,
    /// Failed attempts of the finish step, and the last failure's code.
    pub finish_attempts: i32,
    pub finish_error: Option<String>,
    /// Queue reference for the current finish attempt, not a public job handle.
    #[serde(skip)]
    pub(crate) finish_job: Option<i64>,
    /// An erasure of this person cleared this request's personal text.
    pub erased: bool,
    pub stores: Vec<StoreProgress>,
    /// Records the operator confirmed are the person's, per store.
    pub confirmed: Vec<ConfirmedRecord>,
}
/// One identifier-only record the operator confirmed when verifying.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ConfirmedRecord {
    pub store: String,
    pub kind: String,
    pub id: String,
}

pub(crate) const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";
fn columns() -> String {
    format!(
        "id,kind,person_id,people,identifiers,company_id,status,version,received_by,\
         to_char(received_at AT TIME ZONE 'UTC',{TIME}) AS received_at,\
         to_char(due_at AT TIME ZONE 'UTC',{TIME}) AS due_at,verification,verified_by,\
         received_impersonator,verified_impersonator,approval_request,approval_awaiting,approved_by,\
         to_char(approved_at AT TIME ZONE 'UTC',{TIME}) AS approved_at,refused_reason,\
         to_char(failed_at AT TIME ZONE 'UTC',{TIME}) AS failed_at,failure,\
         to_char(completed_at AT TIME ZONE 'UTC',{TIME}) AS completed_at,export_artifact,certificate_artifact,\
         finish_attempts,finish_error,finish_job_id,erased_at IS NOT NULL AS erased,\
         (status NOT IN ('completed','refused') AND (status = 'failed' OR due_at < clock_timestamp() OR finish_error IS NOT NULL OR EXISTS (\
            SELECT 1 FROM base_privacy_request_stores s WHERE s.request_id=base_privacy_requests.id \
            AND (s.state='pending' OR NOT s.finished) AND s.attempts>0))) AS late"
    )
}
fn view(row: &Row) -> Result<RequestView> {
    Ok(RequestView {
        id: row.get("id"),
        kind: RequestKind::parse(row.get("kind"))?,
        person: PersonId::new(row.get("person_id")).map_err(|_| Error::Internal)?,
        people: row.get::<_, Option<Vec<i64>>>("people").unwrap_or_default(),
        identifiers: serde_json::from_value(row.get("identifiers")).map_err(|_| Error::Internal)?,
        company: OrganisationId::new(row.get("company_id")).map_err(|_| Error::Internal)?,
        status: row.get("status"),
        version: row.get("version"),
        received_by: row.get("received_by"),
        received_at: row.get("received_at"),
        due_at: row.get("due_at"),
        verification: row.get("verification"),
        verified_by: row.get("verified_by"),
        received_impersonator: row.get("received_impersonator"),
        verified_impersonator: row.get("verified_impersonator"),
        approval_request: row.get("approval_request"),
        approval_awaiting: row.get("approval_awaiting"),
        approved_by: row.get("approved_by"),
        approved_at: row.get("approved_at"),
        refused_reason: row.get("refused_reason"),
        failed_at: row.get("failed_at"),
        failure: row.get("failure"),
        completed_at: row.get("completed_at"),
        export_artifact: row.get("export_artifact"),
        certificate_artifact: row.get("certificate_artifact"),
        late: row.get("late"),
        finish_attempts: row.get("finish_attempts"),
        finish_error: row.get("finish_error"),
        finish_job: row.get("finish_job_id"),
        erased: row.get("erased"),
        stores: Vec::new(),
        confirmed: Vec::new(),
    })
}
/// The facts a request change records: never an identifier value.
pub(crate) fn evidence(request: &RequestView) -> Value {
    json!({
        "kind": request.kind.as_str(), "person_id": request.person.get(),
        "people": request.people,
        "identifiers": request.identifiers.len(), "company_id": request.company.get(),
        "status": request.status, "version": request.version,
        "verified_by": request.verified_by, "approved_by": request.approved_by,
        "approval_request": request.approval_request, "approval_awaiting": request.approval_awaiting,
        "failure": request.failure,
        "export_artifact": request.export_artifact, "certificate_artifact": request.certificate_artifact,
    })
}

/// Fixes the contact records the request reaches, once: what is approved, run,
/// run again and cleaned up later, whatever is merged meanwhile.
async fn save_people(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    request: &RequestView,
) -> Result<()> {
    if !request.people.is_empty() {
        return Ok(());
    }
    let people = crate::people::people(tx.sql(), tenant, request)
        .await?
        .ids();
    let (id, before) = (request.id, evidence(request));
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE base_privacy_requests SET people=$3 WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id, &people],
            )
            .await?;
            let after = load(sql, tenant, id, false).await?;
            let change = Change {
                kind: REQUEST_KIND.into(),
                id,
                old: before,
                new: evidence(&after),
            };
            Ok(((), vec![change]))
        })
    })
    .await
}

/// Reads one request of the scope's tenant, optionally locked.
pub(crate) async fn load(
    client: &impl GenericClient,
    tenant: i64,
    id: i64,
    lock: bool,
) -> Result<RequestView> {
    let sql = format!(
        "SELECT {} FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2{}",
        columns(),
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = client
        .query_opt(&sql, &[&tenant, &id])
        .await?
        .ok_or(Error::NotFound)?;
    view(&row)
}
/// The subject one store answers for: the person, the identifiers given and
/// that store's confirmed records. `request.confirmed` must be loaded.
pub(crate) fn subject_for(request: &RequestView, people: &People, store: &str) -> Subject {
    Subject {
        people: people.clone(),
        identifiers: request.identifiers.clone(),
        confirmed: request
            .confirmed
            .iter()
            .filter(|c| c.store == store)
            .map(|c| Confirmed {
                kind: c.kind.clone(),
                id: c.id.clone(),
            })
            .collect(),
    }
}
/// The request's confirmed records, by store.
pub(crate) async fn confirmed(
    client: &impl GenericClient,
    tenant: i64,
    id: i64,
) -> Result<Vec<ConfirmedRecord>> {
    Ok(client
        .query(
            "SELECT store,kind,record_id FROM base_privacy_request_candidates WHERE tenant_id=$1 AND request_id=$2 ORDER BY store,kind,record_id",
            &[&tenant, &id],
        )
        .await?
        .iter()
        .map(|row| ConfirmedRecord {
            store: row.get(0),
            kind: row.get(1),
            id: row.get(2),
        })
        .collect())
}
/// A request's company must be one the approver can administer: their current
/// workplace, or one reached through tenant-wide management. Checked before
/// anything runs, so a request no one here can finish never starts.
pub(crate) async fn eligible(
    privacy: &Privacy,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: OrganisationId,
) -> Result<()> {
    eligible_with(&privacy.parties, client, scope, company, REQUEST_APPROVE).await
}
/// [`eligible`] for `capability` at the company: also the erasure approval
/// case's company rule, for every kind of approval access.
pub(crate) async fn eligible_with(
    parties: &bilibi_tenancy::PartyProofs,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: OrganisationId,
    capability: &str,
) -> Result<()> {
    if scope
        .actor()
        .organisation()
        .is_some_and(|own| own != company)
    {
        return Err(Error::Forbidden);
    }
    parties
        .organisation_target(client, scope, company, capability)
        .await
        .map(|_| ())
}
/// Why `scope` cannot `start` a request of `company`, or `None`. Its stores
/// and its finish run as whoever starts it, and filing the export or the
/// certificate needs their desk in the request's company (ADR 19). An archived
/// company takes no new desk, so it asks for none.
pub(crate) async fn needs_desk(
    parties: &bilibi_tenancy::PartyProofs,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: OrganisationId,
    start: &str,
) -> Result<Option<ApprovalBlock>> {
    let desks = parties.reachable_organisations(client, scope).await?;
    if desks.iter().any(|desk| desk.id == company) {
        return Ok(None);
    }
    let named = parties.organisation_name(client, scope, company).await?;
    if named.as_ref().is_some_and(|company| company.archived) {
        return Ok(None);
    }
    let href = desk_page(client, scope).await?;
    Ok(Some(ApprovalBlock {
        reason: format!(
            "You need a desk in {} to {start}.",
            named.map_or_else(|| "its company".into(), |company| company.name)
        ),
        next: match href {
            Some(_) => "Add one in Users".into(),
            None => "Ask your administrator for one".into(),
        },
        href,
    }))
}
/// Where this person can add their own desk, if they may.
async fn desk_page(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<Option<String>> {
    Ok((holds_proof(client, scope, "admin.user.desk.manage").await?
        && holds_proof(client, scope, "admin.user.view").await?)
        .then(|| format!("/users/{}", scope.user())))
}
/// The start of a request that is an approval, in [`needs_desk`]'s words.
pub(crate) const APPROVE: &str = "approve this request";
/// Whoever starts a request can also finish it: [`eligible_with`] to
/// approve, and a desk where its document is filed.
async fn startable(
    client: &Transaction<'_>,
    scope: &Scope,
    company: OrganisationId,
    start: &str,
) -> Result<()> {
    let parties = &BOUND.get().ok_or(Error::Internal)?.parties;
    eligible_with(parties, client, scope, company, REQUEST_APPROVE).await?;
    match needs_desk(parties, client, scope, company, start).await? {
        Some(block) => Err(block.refusal()),
        None => Ok(()),
    }
}

fn text(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_TEXT
        || value.chars().any(|c| c.is_control() && c != '\n')
    {
        return Err(Error::Invalid);
    }
    Ok(value.to_owned())
}
fn identifiers(list: &[Identifier]) -> Result<Vec<Identifier>> {
    if list.len() > MAX_IDENTIFIERS {
        return Err(Error::Invalid);
    }
    let mut clean = Vec::with_capacity(list.len());
    for identifier in list {
        let normalized = match identifier {
            Identifier::Email(value) => {
                let value = value.trim().to_lowercase();
                if value.len() > 254
                    || !value.contains('@')
                    || value.chars().any(char::is_whitespace)
                {
                    return Err(Error::Invalid);
                }
                Identifier::Email(value)
            }
            Identifier::Phone(value) => {
                let value: String = value
                    .chars()
                    .filter(|c| c.is_ascii_digit() || *c == '+')
                    .collect();
                if !(6..=20).contains(&value.len()) {
                    return Err(Error::Invalid);
                }
                Identifier::Phone(value)
            }
        };
        if !clean.contains(&normalized) {
            clean.push(normalized);
        }
    }
    Ok(clean)
}

/// The services the Workflow adapter and guards need, bound once at boot.
pub(crate) struct Bound {
    pub(crate) parties: Arc<bilibi_tenancy::PartyProofs>,
}
pub(crate) static BOUND: OnceLock<Bound> = OnceLock::new();
pub(crate) fn bind(bound: Bound) -> bilibi_module_registry::Result<()> {
    BOUND.set(bound).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate privacy request binding".into())
    })
}

/// The Workflow owner adapter: requests are proven from `base_privacy_requests`.
pub(crate) struct Requests;
pub(crate) static REQUESTS: Requests = Requests;
impl SubjectAdapter for Requests {
    fn maintenance_load<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a bilibi_authz::SystemScope,
        id: i64,
    ) -> OwnerFuture<'a, Proven> {
        Box::pin(async move {
            let row = tx
                .query_opt(
                    "SELECT kind,status,version FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                    &[&scope.tenant(), &id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let kind = RequestKind::parse(row.get("kind"))?;
            Ok(Proven {
                id,
                tenant: scope.tenant(),
                status: row.get("status"),
                version: row.get("version"),
                facts: json!({"kind": kind.as_str()}),
            })
        })
    }
    fn load<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        id: i64,
        mode: Load,
    ) -> OwnerFuture<'a, Proven> {
        Box::pin(async move {
            let request = load(tx, scope.tenant(), id, matches!(mode, Load::Lock)).await?;
            Ok(Proven {
                id,
                tenant: scope.tenant(),
                status: request.status.clone(),
                version: request.version,
                facts: json!({"kind": request.kind.as_str()}),
            })
        })
    }
    fn authorize<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        _subject: &'a Proven,
        operation: Operation,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            // The monitor reads a request and moves it out of `running` once
            // its job ended without finishing: nothing else, and by its own
            // key, never `privacy.request.view`.
            if scope.principal().is_some() {
                return match operation {
                    Operation::Read | Operation::Transition => {
                        bilibi_authz::authorize_key(tx, scope, REQUEST_FAIL).await
                    }
                    _ => Err(Error::Forbidden),
                };
            }
            match operation {
                // An erasure's approval round: Workflow submits and decides
                // it (`crate::approval` proves each access at the company)
                // and runs its fixed wait; nothing else drives a run here.
                Operation::Read
                | Operation::Transition
                | Operation::ExecuteAction
                | Operation::StartRun
                | Operation::ReadRun
                | Operation::ReconcileRun
                | Operation::CompleteWork => {
                    bilibi_authz::authorize_key(tx, scope, REQUEST_VIEW).await
                }
                // Workflow history is permanent; a comment could hold what an
                // erasure must later remove.
                Operation::RecordComment => Err(Error::Forbidden),
                _ => Err(Error::Forbidden),
            }
        })
    }
    fn persist<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Proven,
        to: &'a str,
        request: &'a Move,
    ) -> OwnerFuture<'a, Vec<Change>> {
        Box::pin(async move {
            let before = load(tx, scope.tenant(), subject.id, true).await?;
            if before.status != subject.status || before.version != subject.version {
                return Err(Error::Conflict);
            }
            let user = scope.user();
            let impersonator = scope.impersonator().map(|operator| operator.user());
            let (tenant, id) = (scope.tenant(), subject.id);
            let mut staged = Vec::new();
            match to {
                "verified" => {
                    let note = request
                        .input
                        .get("verification")
                        .and_then(Value::as_str)
                        .ok_or(Error::Invalid)
                        .and_then(text)?;
                    tx.execute("UPDATE base_privacy_requests SET status='verified',version=version+1,verification=$3,verified_by=$4,verified_impersonator=$5,verified_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &note, &user, &impersonator]).await?;
                }
                "approved" => {
                    // The owner's rules, whoever drives the Workflow engine.
                    approvable(scope, &before)?;
                    startable(tx, scope, before.company, APPROVE).await?;
                    tx.execute("UPDATE base_privacy_requests SET status='approved',version=version+1,approved_by=$3,approved_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &user]).await?;
                }
                "running" => {
                    // Again from `failed`: a person or their agent who can
                    // file under the request's company, never a principal
                    // or a queued job.
                    if before.status == "failed" {
                        if scope.principal().is_some() || scope.channel() == Channel::Job {
                            return Err(Error::Forbidden);
                        }
                        startable(tx, scope, before.company, "run this request again").await?;
                    }
                    // Only once every mounted store has its row and job. A
                    // row of a store no longer mounted may stay: its job
                    // answers it as `unmounted`.
                    let mounted: Vec<&str> = bilibi_personal_data::Stores::installed()
                        .map_err(|_| Error::Internal)?
                        .iter()
                        .map(|(key, _, _)| key)
                        .collect();
                    let started: i64 = tx
                        .query_one(
                            "SELECT count(*) FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=ANY($3)",
                            &[&tenant, &id, &mounted],
                        )
                        .await?
                        .get(0);
                    if started != mounted.len() as i64 {
                        return Err(Error::Invalid);
                    }
                    tx.execute("UPDATE base_privacy_requests SET status='running',version=version+1,runs=runs+1,failed_at=NULL,failure=NULL,finish_error=NULL WHERE tenant_id=$1 AND id=$2", &[&tenant, &id]).await?;
                }
                "failed" => {
                    // Only the monitor, as Queue's ending hook tells it a
                    // job ended, with the job's short code.
                    if scope.principal() != Some(MONITOR) {
                        return Err(Error::Forbidden);
                    }
                    let failure = request
                        .input
                        .get("failure")
                        .and_then(Value::as_str)
                        .filter(|code| failure_code(code))
                        .ok_or(Error::Invalid)?;
                    tx.execute("UPDATE base_privacy_requests SET status='failed',version=version+1,failed_at=clock_timestamp(),failure=$3 WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &failure]).await?;
                    // A failed access request keeps no staged copy of the
                    // person's data: Run again reads every store again.
                    staged = drop_staged(tx, tenant, id).await?;
                }
                "completed" => {
                    // Only when every store the request ran in has answered
                    // and finished and the request's document is filed. Its
                    // own rows, not the stores mounted now: `running` proved
                    // they covered every store mounted then, and a module
                    // mounted or removed since must not strand the request.
                    let open: i64 = tx
                        .query_one(
                            "SELECT count(*) FILTER (WHERE state='pending' OR NOT finished) FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2",
                            &[&tenant, &id],
                        )
                        .await?
                        .get(0);
                    let filed = match before.kind {
                        RequestKind::Erasure => before.certificate_artifact.is_some(),
                        _ => before.export_artifact.is_some(),
                    };
                    if open > 0 || !filed {
                        return Err(Error::Invalid);
                    }
                    tx.execute("UPDATE base_privacy_requests SET status='completed',version=version+1,completed_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id]).await?;
                }
                "refused" => {
                    // From the input, never a Workflow comment: history is
                    // permanent, and the reason may quote personal data. An
                    // erasure waiting for approval is recalled first.
                    if request.comment.is_some() {
                        return Err(Error::Invalid);
                    }
                    if before.approval_awaiting {
                        return Err(Error::Conflict);
                    }
                    let reason = request
                        .input
                        .get("reason")
                        .and_then(Value::as_str)
                        .ok_or(Error::Invalid)
                        .and_then(text)?;
                    tx.execute("UPDATE base_privacy_requests SET status='refused',version=version+1,refused_by=$3,refused_reason=$4,refused_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &user, &reason]).await?;
                }
                _ => return Err(Error::Invalid),
            }
            let after = load(tx, tenant, id, false).await?;
            let mut changes = vec![Change {
                kind: REQUEST_KIND.into(),
                id,
                old: evidence(&before),
                new: evidence(&after),
            }];
            changes.extend(staged);
            Ok(changes)
        })
    }
}

/// Drops a request's staged exports, one `Change` per staged store.
pub(crate) async fn drop_staged(
    sql: &Transaction<'_>,
    tenant: i64,
    request: i64,
) -> Result<Vec<Change>> {
    Ok(sql
        .query(
            "DELETE FROM base_privacy_request_exports WHERE tenant_id=$1 AND request_id=$2 RETURNING id,store",
            &[&tenant, &request],
        )
        .await?
        .iter()
        .map(|row| Change {
            kind: EXPORT_KIND.into(),
            id: row.get(0),
            old: json!({"request": request, "store": row.get::<_, String>(1), "staged": true}),
            new: json!({}),
        })
        .collect())
}

/// `received → verified` needs a note saying how the requester's identity was checked.
struct Verified;
impl Guard for Verified {
    fn check<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Proven,
        _edge: &'a Transition,
        request: &'a Move,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            request
                .input
                .get("verification")
                .and_then(Value::as_str)
                .ok_or(Error::Invalid)
                .and_then(text)
                .map(|_| ())
        })
    }
}
/// `verified → approved`: an erasure only as its approval case applies the
/// final decision; access and portability by a person or their agent.
struct Approved;
impl Guard for Approved {
    fn check<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Proven,
        _edge: &'a Transition,
        _request: &'a Move,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            let erasure = subject.facts.get("kind").and_then(Value::as_str) == Some("erasure");
            if erasure && !crate::approval::applying(scope.tenant(), subject.id) {
                return Err(Error::Forbidden);
            }
            Ok(())
        })
    }
}
/// Who may record `approved`: an erasure only while its approval case applies
/// the final decision (Workflow has proved the approver, their independence
/// and Step-up); access and portability a person or their AI agent (ADR 01),
/// never a system principal or a queued job.
fn approvable(scope: &Scope, request: &RequestView) -> Result<()> {
    let allowed = match request.kind {
        RequestKind::Erasure => crate::approval::applying(scope.tenant(), request.id),
        _ => scope.principal().is_none() && scope.channel() != Channel::Job,
    };
    if !allowed {
        return Err(Error::Forbidden);
    }
    if request.kind != RequestKind::Erasure && request.erased {
        return Err(Error::Refused(
            "The request details were erased. Refuse the request.".into(),
        ));
    }
    Ok(())
}
/// `running → failed`: only the monitor principal, never a person, whatever
/// grants an administrator gives (the owner rechecks this in `persist`).
struct Failed;
impl Guard for Failed {
    fn check<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        scope: &'a Scope,
        _subject: &'a Proven,
        _edge: &'a Transition,
        _request: &'a Move,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            if scope.principal() == Some(MONITOR) {
                Ok(())
            } else {
                Err(Error::Forbidden)
            }
        })
    }
}
/// A request's failure: a lowercase code of at most 64 characters, as the
/// database checks it.
pub(crate) fn failure_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}
static VERIFIED: Verified = Verified;
static APPROVED: Approved = Approved;
static FAILED: Failed = Failed;

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/privacy",
            source: file!(),
            line: line!(),
        }
    };
}
const fn edge(
    from: &'static str,
    to: &'static str,
    label: &'static str,
    capability: &'static str,
    guard: Option<&'static str>,
    position: i32,
) -> Edge {
    Edge {
        from,
        to,
        label,
        capability: Some(capability),
        guard,
        action: None,
        position,
        active: true,
        sla_seconds: None,
        metadata: "{}",
    }
}
const fn status(code: &'static str, label: &'static str, position: i32) -> Status {
    Status {
        code,
        label,
        position,
        active: true,
        settings: "{}",
    }
}
inventory::submit! { Contribution::new(CONTRIBUTIONS, "base/privacy.request.subject", provenance!(),
&Flowing::Subject { key: SUBJECT, aliases: &[], adapter: &REQUESTS }) }
inventory::submit! { Contribution::new(CONTRIBUTIONS, "base/privacy.request.verified", provenance!(),
&Flowing::Guard { key: "privacy.request.verified", aliases: &[], adapter: &VERIFIED }) }
inventory::submit! { Contribution::new(CONTRIBUTIONS, "base/privacy.request.approved", provenance!(),
&Flowing::Guard { key: "privacy.request.approved", aliases: &[], adapter: &APPROVED }) }
inventory::submit! { Contribution::new(CONTRIBUTIONS, "base/privacy.request.failed", provenance!(),
&Flowing::Guard { key: "privacy.request.failed", aliases: &[], adapter: &FAILED }) }
inventory::submit! { Contribution::new(CONTRIBUTIONS, "base/privacy.request.flow", provenance!(),
&Flowing::Flow(Flow {
    code: FLOW, label: "Data-subject request", subject: SUBJECT, active: true,
    statuses: &[
        status("received", "Received", 0),
        status("verified", "Identity verified", 1),
        status("approved", "Approved", 2),
        status("running", "Running", 3),
        status("completed", "Completed", 4),
        status("refused", "Refused", 5),
        status("failed", "Failed", 6),
    ],
    edges: &[
        edge("received", "verified", "Verify identity", REQUEST_RECEIVE, Some("privacy.request.verified"), 0),
        edge("verified", "approved", "Approve", REQUEST_APPROVE, Some("privacy.request.approved"), 1),
        edge("approved", "running", "Run", REQUEST_APPROVE, None, 2),
        edge("running", "completed", "Complete", REQUEST_APPROVE, None, 3),
        edge("received", "refused", "Refuse", REQUEST_RECEIVE, None, 4),
        edge("verified", "refused", "Refuse", REQUEST_RECEIVE, None, 5),
        edge("running", "failed", "Mark failed", REQUEST_FAIL, Some("privacy.request.failed"), 6),
        edge("failed", "running", "Run again", REQUEST_APPROVE, None, 7),
    ],
})) }
// The flow reaches the database through the host's explicit seed command, not
// an operator's Workflow initialize.
inventory::submit! { Contribution::new(bilibi_module_registry::contributions::SEEDS, "base/privacy.request.flow.seed", provenance!(),
&bilibi_module_registry::contributions::Seed { version: "privacy-request-flow-v2",
    mode: bilibi_module_registry::contributions::SeedMode::Production,
    action: bilibi_module_registry::contributions::SeedAction::Service { service: bilibi_workflow::FLOW_SEEDS, operation: FLOW } }) }

impl Privacy {
    /// Records a request a person made. The person and the company are proven
    /// in the scope's tenant; the due date comes from `privacy.request.due_days`.
    pub async fn receive(
        &self,
        client: &mut Client,
        scope: &Scope,
        new: NewRequest,
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.request.receive"))
            .await?;
        let done = self.receive_in(&mut tx, scope, new).await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::receive`] in the caller's transaction (the agent contract).
    pub async fn receive_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        new: NewRequest,
    ) -> Result<RequestView> {
        let identifiers = identifiers(&new.identifiers)?;
        bilibi_authz::authorize_key(tx.sql(), scope, REQUEST_RECEIVE).await?;
        self.parties.person(tx.sql(), scope, new.person).await?;
        self.parties
            .organisation(tx.sql(), scope, new.company)
            .await?;
        let days = crate::portal::due_days(&self.settings, tx.sql(), scope).await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let impersonator = scope.impersonator().map(|operator| operator.user());
        let list = serde_json::to_value(&identifiers).map_err(|_| Error::Internal)?;
        let (kind, person, company) = (new.kind.as_str(), new.person.get(), new.company.get());
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = sql
                    .query_one(
                        "INSERT INTO base_privacy_requests(tenant_id,kind,person_id,identifiers,company_id,received_by,received_impersonator,due_at) \
                         VALUES($1,$2,$3,$4,$5,$6,$7,clock_timestamp()+make_interval(days => $8::int)) RETURNING id",
                        &[&tenant, &kind, &person, &list, &company, &user, &impersonator, &days],
                    )
                    .await?
                    .get(0);
                let created = load(sql, tenant, id, false).await?;
                let change = Change { kind: REQUEST_KIND.into(), id, old: json!({}), new: evidence(&created) };
                Ok((created, vec![change]))
            })
        })
        .await
    }

    /// What every mounted store holds about the request's subject, with each
    /// store's records that match only an email or phone listed one by one,
    /// for the operator to confirm when verifying.
    pub async fn locate(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
    ) -> Result<Vec<(String, String, Located)>> {
        let client = db.get_mut().await?;
        let request = locate_request(&**client, scope, id).await?;
        // Store reads may log authorization decisions; preserve those writes.
        let tx = client.transaction().await?;
        let found = self.locate_on(&tx, scope, &request).await?;
        tx.commit().await?;
        Ok(found)
    }
    pub(crate) async fn locate_request_on(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<Vec<(String, String, Located)>> {
        let request = locate_request(tx, scope, id).await?;
        self.locate_on(tx, scope, &request).await
    }
    /// Bound candidate matching on the caller's held transaction. The savepoint
    /// restores local timeouts and recovers failed reads; cancellation rolls
    /// back the caller's transaction, so session settings never leak to the pool.
    async fn locate_on(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        request: &RequestView,
    ) -> Result<Vec<(String, String, Located)>> {
        let previous: String = tx
            .query_one("SELECT current_setting('statement_timeout')", &[])
            .await?
            .get(0);
        tx.batch_execute("SAVEPOINT privacy_locate").await?;
        let found = async {
            tx.batch_execute(LOCATE_TIMEOUT).await?;
            self.locate_matches(tx, scope, request).await
        }
        .await;
        match found {
            Ok(found) => {
                // Keep the owners' decision logs while restoring the caller's bound.
                tx.query_one(
                    "SELECT set_config('statement_timeout',$1,true)",
                    &[&previous],
                )
                .await?;
                tx.batch_execute("RELEASE SAVEPOINT privacy_locate").await?;
                Ok(found)
            }
            Err(error) => {
                tx.batch_execute(
                    "ROLLBACK TO SAVEPOINT privacy_locate; RELEASE SAVEPOINT privacy_locate",
                )
                .await?;
                Err(error)
            }
        }
    }
    async fn locate_matches(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        request: &RequestView,
    ) -> Result<Vec<(String, String, Located)>> {
        let people = crate::people::people(tx, scope.tenant(), request).await?;
        let mut found = Vec::new();
        for (key, _, data) in self.stores.iter() {
            let mut located = data
                .handler
                .locate(tx, scope, &subject_for(request, &people, key))
                .await?;
            if located.candidates.len() > MAX_CANDIDATES {
                located.candidates.truncate(MAX_CANDIDATES);
                located.truncated = true;
            }
            found.push((key.to_owned(), data.label.to_owned(), located));
        }
        Ok(found)
    }

    /// `received → verified`, recording how the requester's identity was
    /// checked and which of the stores' identifier-only candidates the
    /// operator confirmed are the person's. A confirmation that is not a
    /// current candidate is `Invalid`; candidates not confirmed are left alone.
    pub async fn verify(
        &self,
        client: &mut Client,
        scope: &Scope,
        id: i64,
        expected_version: i64,
        verification: &str,
        confirm: &[ConfirmedRecord],
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.request.verify"))
            .await?;
        let done = self
            .verify_in(&mut tx, scope, id, expected_version, verification, confirm)
            .await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::verify`] in the caller's transaction (the agent contract).
    pub async fn verify_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
        verification: &str,
        confirm: &[ConfirmedRecord],
    ) -> Result<RequestView> {
        let note = text(verification)?;
        if confirm.len() > MAX_CANDIDATES * 4 {
            return Err(Error::Invalid);
        }
        let request = load(tx.sql(), scope.tenant(), id, false).await?;
        let mut confirm: Vec<ConfirmedRecord> = confirm.to_vec();
        confirm.sort();
        confirm.dedup();
        if !confirm.is_empty() {
            let located = self.locate_on(tx.sql(), scope, &request).await?;
            let listed = |c: &ConfirmedRecord| {
                located.iter().any(|(store, _, found)| {
                    *store == c.store
                        && found
                            .candidates
                            .iter()
                            .any(|candidate| candidate.kind == c.kind && candidate.id == c.id)
                })
            };
            if !confirm.iter().all(listed) {
                return Err(Error::Invalid);
            }
        }
        let request = Move {
            expected_version: Some(expected_version),
            input: json!({"verification": note}),
            ..Move::default()
        };
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "verified", request)
            .await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        for record in confirm {
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let row: i64 = sql
                        .query_one(
                            "INSERT INTO base_privacy_request_candidates(request_id,tenant_id,store,kind,record_id,confirmed_by) \
                             VALUES($1,$2,$3,$4,$5,$6) RETURNING id",
                            &[&id, &tenant, &record.store, &record.kind, &record.id, &user],
                        )
                        .await?
                        .get(0);
                    let change = Change {
                        kind: CANDIDATE_KIND.into(),
                        id: row,
                        old: json!({}),
                        new: json!({"request": id, "store": record.store, "kind": record.kind, "record": record.id}),
                    };
                    Ok(((), vec![change]))
                })
            })
            .await?;
        }
        load(tx.sql(), tenant, id, false).await
    }

    /// `verified → approved → running` for an access or portability request,
    /// then one job per mounted store: a person or their AI agent who can file
    /// under the request's company, never a system principal or a queued job.
    /// An erasure is refused here: it is sent for approval
    /// ([`Privacy::submit_erasure`]) and runs when Workflow approves it.
    pub async fn approve(
        &self,
        client: &mut Client,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.request.approve"))
            .await?;
        let done = self
            .approve_in(&mut tx, scope, id, expected_version)
            .await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::approve`] in the caller's transaction (the agent contract).
    pub async fn approve_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let subject = load(tx.sql(), scope.tenant(), id, false).await?;
        // Before any write and before any store runs.
        eligible(self, tx.sql(), scope, subject.company).await?;
        approvable(scope, &subject)?;
        self.run_in(tx, scope, id, expected_version).await
    }
    /// The erasure's approval case applying its final approval: Workflow has
    /// proved the approver, so this only starts the run.
    pub(crate) async fn run_erasure_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<RequestView> {
        let subject = load(tx.sql(), scope.tenant(), id, true).await?;
        // Waits for an access export of the person being published, and
        // makes any later one start again.
        let people = crate::people::people(tx.sql(), scope.tenant(), &subject).await?;
        person_guard(tx.sql(), scope.tenant(), &people, true).await?;
        self.run_in(tx, scope, id, subject.version).await
    }
    /// `approved`, the store rows and jobs, then `running`, in the caller's
    /// transaction.
    async fn run_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let subject = load(tx.sql(), scope.tenant(), id, true).await?;
        // Erasure may have cleared this request since the earlier read.
        approvable(scope, &subject)?;
        save_people(tx, scope.tenant(), &subject).await?;
        let approve = Move {
            expected_version: Some(expected_version),
            ..Move::default()
        };
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "approved", approve)
            .await?;
        // Rows and jobs first: the owner refuses `running` without them. The
        // jobs start after this transaction commits.
        self.start_stores(tx, scope, id).await?;
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "running", Move::default())
            .await?;
        load(tx.sql(), scope.tenant(), id, false).await
    }

    /// One store row and one job per mounted store.
    async fn start_stores(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<()> {
        let tenant = scope.tenant();
        for (key, _, _) in self.stores.iter() {
            add_store(tx, tenant, id, key).await?;
            let job = self
                .queue
                .enqueue_for(
                    tx,
                    scope,
                    crate::runner::STORE_WORKER,
                    json!({"request_id": id, "store": key}),
                )
                .await?;
            track_store_job(tx, tenant, id, key, job.id()).await?;
        }
        if self.stores.is_empty() {
            let job = self
                .queue
                .enqueue_for(
                    tx,
                    scope,
                    crate::runner::FINISH_WORKER,
                    json!({"request_id": id}),
                )
                .await?;
            track_finish_job(tx, tenant, id, job.id()).await?;
        }
        Ok(())
    }

    /// `failed → running`: asks again every store that has not answered (or,
    /// for an erasure, not finished), or finishes the request when all have.
    /// A person or their AI agent who may approve and can file under the
    /// request's company, never a system principal or a queued job; the jobs
    /// run as them. An erasure's approval stands: running it again carries
    /// out what was approved and decides nothing new.
    pub async fn run_again(
        &self,
        client: &mut Client,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.request.run_again"))
            .await?;
        let done = self
            .run_again_in(&mut tx, scope, id, expected_version)
            .await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::run_again`] in the caller's transaction (the agent contract).
    pub async fn run_again_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        if scope.principal().is_some() || scope.channel() == Channel::Job {
            return Err(Error::Forbidden);
        }
        let tenant = scope.tenant();
        let subject = load(tx.sql(), tenant, id, true).await?;
        eligible(self, tx.sql(), scope, subject.company).await?;
        if subject.kind == RequestKind::Erasure {
            // As at its first run: an access export of the person being
            // published finishes first, and any later one starts again.
            let people = crate::people::people(tx.sql(), tenant, &subject).await?;
            person_guard(tx.sql(), tenant, &people, true).await?;
        }
        // A store mounted since the request first ran is asked too: its row
        // goes in first, because `running` needs one per mounted store. A
        // row whose store is no longer mounted stays; its job answers it as
        // `unmounted`.
        let have: Vec<String> = tx
            .sql()
            .query(
                "SELECT store FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2",
                &[&tenant, &id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for (key, _, _) in self.stores.iter() {
            if !have.iter().any(|store| store == key) {
                add_store(tx, tenant, id, key).await?;
            }
        }
        let again = Move {
            expected_version: Some(expected_version),
            ..Move::default()
        };
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "running", again)
            .await?;
        let open: Vec<String> = tx
            .sql()
            .query(
                "SELECT store FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND (state='pending' OR NOT finished) ORDER BY store",
                &[&tenant, &id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for store in &open {
            let job = self
                .queue
                .enqueue_for(
                    tx,
                    scope,
                    crate::runner::STORE_WORKER,
                    json!({"request_id": id, "store": store}),
                )
                .await?;
            track_store_job(tx, tenant, id, store, job.id()).await?;
        }
        if open.is_empty() {
            let job = self
                .queue
                .enqueue_for(
                    tx,
                    scope,
                    crate::runner::FINISH_WORKER,
                    json!({"request_id": id}),
                )
                .await?;
            track_finish_job(tx, tenant, id, job.id()).await?;
        }
        load(tx.sql(), tenant, id, false).await
    }
    /// Queue's ending hook (`runner::JobEnded`), as the monitor principal:
    /// a store or finish job of a running request ended without finishing,
    /// so the request moves to `failed` with the job's code, and the store
    /// (if any) shows it. Nothing happens once the request is no longer
    /// running, is gone, the store had already answered and finished, or `job` is
    /// not the job the store (or the finish step) currently waits on.
    pub(crate) async fn job_ended_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        store: Option<&str>,
        job: i64,
        failure: &str,
    ) -> Result<()> {
        if scope.principal() != Some(MONITOR) || !failure_code(failure) {
            return Err(Error::Forbidden);
        }
        let tenant = scope.tenant();
        let request = match load(tx.sql(), tenant, id, true).await {
            Ok(request) => request,
            Err(Error::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        if request.status != "running" {
            return Ok(());
        }
        if store.is_none()
            && tx
                .sql()
                .query_opt(
                    "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2 AND finish_job_id=$3",
                    &[&tenant, &id, &job],
                )
                .await?
                .is_none()
        {
            return Ok(());
        }
        if let Some(store) = store {
            // A store that answered and finished owes nothing, and a job of
            // an earlier run is not the one the store waits on: whatever
            // ended, the request waits on another job, not this one.
            let Some(row) = tx
                .sql()
                .query_opt(
                    "SELECT id FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=$3 \
                     AND job_id=$4 AND (state='pending' OR NOT finished) FOR UPDATE",
                    &[&tenant, &id, &store, &job],
                )
                .await?
            else {
                return Ok(());
            };
            let (row, code, store): (i64, String, String) =
                (row.get(0), failure.to_owned(), store.to_owned());
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE base_privacy_request_stores SET last_error=$2 WHERE id=$1",
                        &[&row, &code],
                    )
                    .await?;
                    let change = Change {
                        kind: STORE_KIND.into(),
                        id: row,
                        old: json!({}),
                        new: json!({"request": id, "store": store, "failed": code}),
                    };
                    Ok(((), vec![change]))
                })
            })
            .await?;
        }
        let failed = Move {
            input: json!({"failure": failure}),
            ..Move::default()
        };
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "failed", failed)
            .await?;
        Ok(())
    }

    /// Sends a verified erasure for approval: a new round of Workflow's shared
    /// approval case `privacy.erasure`, linked to the last one once that was
    /// recalled or rejected. Whoever approves it starts the run.
    pub async fn submit_erasure(
        &self,
        client: &mut Client,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.erasure.submit"))
            .await?;
        let done = self
            .submit_erasure_in(&mut tx, scope, id, expected_version)
            .await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::submit_erasure`] in the caller's transaction (the agent contract).
    pub async fn submit_erasure_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
    ) -> Result<RequestView> {
        let tenant = scope.tenant();
        let before = load(tx.sql(), tenant, id, true).await?;
        if before.kind != RequestKind::Erasure
            || before.status != "verified"
            || before.approval_awaiting
            || before.version != expected_version
        {
            return Err(Error::Conflict);
        }
        // One round per version: a retry returns the same round.
        // Saved first, so the round shows and decides exactly this set.
        save_people(tx, tenant, &before).await?;
        let round = self
            .engine
            .submit_approval_in(
                tx,
                scope,
                crate::approval::ERASURE_CASE,
                id,
                &format!("privacy.erasure:{id}:v{}", before.version),
                before.approval_request,
            )
            .await?;
        let before = load(tx.sql(), tenant, id, false).await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE base_privacy_requests SET approval_request=$3,approval_awaiting=true WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id, &round],
                )
                .await?;
                let after = load(sql, tenant, id, false).await?;
                let change = Change {
                    kind: REQUEST_KIND.into(),
                    id,
                    old: evidence(&before),
                    new: evidence(&after),
                };
                Ok((after, vec![change]))
            })
        })
        .await
    }

    /// `received|verified → refused`, with the reason.
    pub async fn refuse(
        &self,
        client: &mut Client,
        scope: &Scope,
        id: i64,
        expected_version: i64,
        reason: &str,
    ) -> Result<RequestView> {
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.request.refuse"))
            .await?;
        let done = self
            .refuse_in(&mut tx, scope, id, expected_version, reason)
            .await?;
        tx.commit().await?;
        Ok(done)
    }
    /// [`Privacy::refuse`] in the caller's transaction (the agent contract).
    pub async fn refuse_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected_version: i64,
        reason: &str,
    ) -> Result<RequestView> {
        let reason = text(reason)?;
        let refuse = Move {
            expected_version: Some(expected_version),
            input: json!({"reason": reason}),
            ..Move::default()
        };
        self.engine
            .transition_in(tx, scope, SUBJECT, id, "refused", refuse)
            .await?;
        load(tx.sql(), scope.tenant(), id, false).await
    }

    /// One request with each store's answer and its confirmed records.
    pub async fn request(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        id: i64,
    ) -> Result<RequestView> {
        bilibi_authz::authorize_key(client, scope, REQUEST_VIEW).await?;
        let mut request = load(client, scope.tenant(), id, false).await?;
        let rows = client
            .query(
                &format!("SELECT store,state,result,attempts,last_error,to_char(answered_at AT TIME ZONE 'UTC',{TIME}),finished \
                 FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 ORDER BY store"),
                &[&scope.tenant(), &id],
            )
            .await?;
        request.stores = rows
            .iter()
            .map(|row| {
                let store: String = row.get(0);
                let label = self
                    .stores
                    .get(&store)
                    .map_or_else(|| store.clone(), |(_, data)| data.label.to_owned());
                StoreProgress {
                    store,
                    label,
                    state: row.get(1),
                    result: row.get(2),
                    attempts: row.get(3),
                    last_error: row.get(4),
                    answered_at: row.get(5),
                    finished: row.get(6),
                }
            })
            .collect();
        request.confirmed = confirmed(client, scope.tenant(), id).await?;
        Ok(request)
    }

    /// One page of the tenant's requests, newest first, counted and searched
    /// in SQL: `search` matches the person's name, a request or person ID, a
    /// kind or a status; `open` keeps only unfinished ones. Returns the page
    /// and the total.
    pub async fn requests(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        search: &str,
        open: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<RequestView>, i64)> {
        bilibi_authz::authorize_key(client, scope, REQUEST_VIEW).await?;
        let search = search.trim().to_lowercase();
        let number = search.parse::<i64>().ok();
        let named = self.named_people(client, scope, &search, open).await?;
        let filter = "tenant_id=$1 AND (NOT $2 OR status NOT IN ('completed','refused')) \
             AND ($3 = '' OR id=$4 OR person_id=$4 OR kind=$3 OR status=$3 OR person_id=ANY($5))";
        let total: i64 = client
            .query_one(
                &format!("SELECT count(*) FROM base_privacy_requests WHERE {filter}"),
                &[&scope.tenant(), &open, &search, &number, &named],
            )
            .await?
            .get(0);
        let rows = client
            .query(
                &format!(
                    "SELECT {} FROM base_privacy_requests WHERE {filter} ORDER BY id DESC OFFSET $6 LIMIT $7",
                    columns()
                ),
                &[&scope.tenant(), &open, &search, &number, &named, &offset.max(0), &limit.clamp(1, 500)],
            )
            .await?;
        Ok((rows.iter().map(view).collect::<Result<_>>()?, total))
    }

    /// The requesters whose name (or another attribute their directory
    /// provider searches, such as an email) contains `search`, asked of the
    /// principal directory about the most recent requesters only, up to its
    /// largest ceiling. A search the directory cannot run matches no name,
    /// and the ID, kind and status matches still apply.
    async fn named_people(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        search: &str,
        open: bool,
    ) -> Result<Vec<i64>> {
        if search.is_empty() {
            return Ok(Vec::new());
        }
        let candidates: Vec<PrincipalRef> = client
            .query(
                "SELECT person_id FROM base_privacy_requests \
                 WHERE tenant_id=$1 AND (NOT $2 OR status NOT IN ('completed','refused')) \
                 GROUP BY person_id ORDER BY max(id) DESC LIMIT $3",
                &[&scope.tenant(), &open, &(MAX_CEILING as i64)],
            )
            .await?
            .iter()
            .filter_map(|row| PrincipalRef::new(PrincipalKind::Person, row.get(0)).ok())
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        match self
            .directory
            .rank(
                client,
                scope,
                &candidates,
                &Query::default().search(search).ceiling(MAX_CEILING),
            )
            .await
        {
            Ok(ranked) => Ok(ranked
                .named
                .iter()
                .map(|named| named.principal.id())
                .collect()),
            Err(_) => Ok(Vec::new()),
        }
    }
}

/// How long one statement of a store's locate may run.
const LOCATE_TIMEOUT: &str = "SET LOCAL statement_timeout = '20s'";

async fn locate_request(
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
) -> Result<RequestView> {
    bilibi_authz::authorize_key(client, scope, REQUEST_VIEW).await?;
    let mut request = load(client, scope.tenant(), id, false).await?;
    request.confirmed = confirmed(client, scope.tenant(), id).await?;
    Ok(request)
}

/// The person's erasure guard: approving an erasure takes it exclusively;
/// access staging and publication take it shared, so they take turns. Every
/// contact record is locked, in ID order, so requests made on different
/// records of one person take turns too.
pub(crate) async fn person_guard(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    people: &People,
    exclusive: bool,
) -> Result<()> {
    let lock = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended('privacy-person-' || $1::bigint::text || '-' || $2::bigint::text, 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('privacy-person-' || $1::bigint::text || '-' || $2::bigint::text, 0))"
    };
    let mut ids = people.ids();
    ids.sort_unstable();
    for id in ids {
        sql.execute(lock, &[&tenant, &id]).await?;
    }
    Ok(())
}
/// The person's erasure generation (how many times their erasures have
/// started running, a failed one run again included, plus every store
/// erasure of their owed cleanups) and whether one is running now. The owner
/// path moves approved to running in one transaction, so a committed
/// `approved` erasure never ran a store; a `failed` one is not running, so it
/// holds back no access export.
pub(crate) async fn erasure_generation(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    people: &People,
) -> Result<(i64, bool)> {
    let row = sql
        .query_one(
            "SELECT coalesce(sum(runs),0)::bigint + (SELECT coalesce(sum(o.erasures),0)::bigint FROM base_privacy_resumptions o \
             JOIN base_privacy_requests r ON r.tenant_id=o.tenant_id AND r.id=o.request_id \
             WHERE o.tenant_id=$1 AND (r.person_id=ANY($2) OR r.people && $2)), \
             count(*) FILTER (WHERE status = 'running') > 0 \
             FROM base_privacy_requests WHERE tenant_id=$1 AND (person_id=ANY($2) OR people && $2) AND kind='erasure'",
            &[&tenant, &people.ids()],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

/// Clears the personal text of every request about the person in the tenant
/// once an erasure of that person completes (ADR 05: no erasure trail keeps
/// the erased values): the identifiers given, the identity note and a refusal
/// reason, in this request and every other, open or closed. Staged exports of
/// those requests are dropped. Rows are locked in ID order, so concurrent
/// completions for one person take turns. The caller deletes their export
/// artifacts first.
pub(crate) async fn forget_person(
    sql: &Transaction<'_>,
    tenant: i64,
    people: &People,
) -> Result<Vec<Change>> {
    let rows = sql
        .query(
            "SELECT id,jsonb_array_length(identifiers),verification IS NOT NULL,refused_reason IS NOT NULL \
             FROM base_privacy_requests WHERE tenant_id=$1 AND (person_id=ANY($2) OR people && $2) ORDER BY id FOR UPDATE",
            &[&tenant, &people.ids()],
        )
        .await?;
    let mut changes = Vec::new();
    for row in rows {
        let id: i64 = row.get(0);
        let (given, noted, refused): (i32, bool, bool) = (row.get(1), row.get(2), row.get(3));
        sql.execute(
            "UPDATE base_privacy_requests SET identifiers='[]',\
             verification=CASE WHEN verification IS NULL THEN NULL ELSE $3 END,\
             refused_reason=CASE WHEN refused_reason IS NULL THEN NULL ELSE $3 END,\
             erased_at=coalesce(erased_at,clock_timestamp()) WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &id, &ERASED],
        )
        .await?;
        changes.push(Change {
            kind: REQUEST_KIND.into(),
            id,
            old: json!({"identifiers": given, "verification": noted, "refused_reason": refused}),
            new: json!({"identifiers": 0, "verification": noted.then_some(ERASED), "refused_reason": refused.then_some(ERASED)}),
        });
        changes.extend(drop_staged(sql, tenant, id).await?);
    }
    Ok(changes)
}

/// One pending store row of a request.
async fn add_store(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    request: i64,
    store: &'static str,
) -> Result<()> {
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row: i64 = sql
                .query_one(
                    "INSERT INTO base_privacy_request_stores(request_id,tenant_id,store) VALUES($1,$2,$3) RETURNING id",
                    &[&request, &tenant, &store],
                )
                .await?
                .get(0);
            let change = Change {
                kind: STORE_KIND.into(),
                id: row,
                old: json!({}),
                new: json!({"request": request, "store": store, "state": "pending"}),
            };
            Ok(((), vec![change]))
        })
    })
    .await
}

/// Records the job a store row now waits on.
pub(crate) async fn track_store_job(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    request: i64,
    store: &str,
    job: i64,
) -> Result<()> {
    let store = store.to_owned();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row: i64 = sql
                .query_one(
                    "UPDATE base_privacy_request_stores SET job_id=$4 WHERE tenant_id=$1 AND request_id=$2 AND store=$3 RETURNING id",
                    &[&tenant, &request, &store, &job],
                )
                .await?
                .get(0);
            let change = Change {
                kind: STORE_KIND.into(),
                id: row,
                old: json!({}),
                new: json!({"request": request, "store": store, "job": job}),
            };
            Ok(((), vec![change]))
        })
    })
    .await
}

/// Records the finish job a request now waits on.
pub(crate) async fn track_finish_job(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    request: i64,
    job: i64,
) -> Result<()> {
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.query_one(
                "UPDATE base_privacy_requests SET finish_job_id=$3 WHERE tenant_id=$1 AND id=$2 RETURNING id",
                &[&tenant, &request, &job],
            )
            .await?;
            let change = Change {
                kind: REQUEST_KIND.into(),
                id: request,
                old: json!({}),
                new: json!({"finish_job": job}),
            };
            Ok(((), vec![change]))
        })
    })
    .await
}
