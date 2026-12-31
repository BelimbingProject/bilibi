//! The request jobs (ADR 05). Each runs as the approver who started it, through
//! `Execution::begin`, which re-proves that person and `privacy.request.approve`
//! on every attempt. One store job per mounted store answers that store with a
//! sealed grant for this request; once every store has answered or deferred,
//! the finish job bundles the export or writes the certificate and completes
//! the request. Every step is idempotent: a retried job finds its answer
//! recorded and moves on. Erasure holds the tenant's hold guard from before
//! its transaction until after it commits, so a hold placed meanwhile waits.
use crate::{
    documents,
    people::{merged_since_approval, people},
    requests::{self, RequestKind, RequestView, EXPORT_KIND, STORE_KIND, SUBJECT},
    Privacy, AUDIT_MINIMUM,
};
use bilibi_audit::Minimum;
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_personal_data::{
    Cause, Deferral, Erased, Erasure, HandlerFuture, Holds, Kept, KeptReason, KindAction, People,
    Progress,
};
use bilibi_queue::{
    Ended, Ending, EndingFuture, Execution, Handler, HandlerFuture as JobFuture, Outcome, State,
};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

pub const STORE_WORKER: &str = "base/privacy-request-store";
pub const FINISH_WORKER: &str = "base/privacy-request-finish";
/// The record kind a store's kept audit evidence is listed under.
const EVIDENCE_KIND: &str = "base/audit.evidence";
/// Cleanup a completed erasure still owes because a hold kept records.
pub(crate) const RESUMPTION_KIND: &str = "base/privacy.resumption";
/// One finish job per request at a time (with the request ID).
const FINISH_GUARD: i32 = 841_331;

pub(crate) fn store_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(o)
            if o.len() == 2
                && o.get("request_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
                && o.get("store")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty() && s.len() <= 255) =>
        {
            Ok(args)
        }
        _ => Err(Error::Invalid),
    }
}
pub(crate) fn finish_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(o)
            if o.len() == 1
                && o.get("request_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0) =>
        {
            Ok(args)
        }
        _ => Err(Error::Invalid),
    }
}

/// A short, stable code for the store or request row; never an error
/// message, which may quote personal data.
fn code(error: &Error) -> &'static str {
    match error {
        Error::Forbidden | Error::Unauthorized => "forbidden",
        Error::NotFound => "not_found",
        Error::Invalid => "invalid",
        error if error.is_conflict() => "conflict",
        Error::StepUpRequired { .. } => "step_up_required",
        _ => "store_failed",
    }
}

/// A store's answer as the request keeps it: counts, kinds, IDs and reasons,
/// never a personal value. `records` counts the records whose audit evidence
/// was cleared.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Answer {
    #[serde(default)]
    pub(crate) actions: Vec<KindAction>,
    #[serde(default)]
    pub(crate) kept: Vec<Kept>,
    #[serde(default)]
    pub(crate) deferral: Option<Deferral>,
    #[serde(default)]
    pub(crate) records: u64,
    /// Records matched only by an email or phone given that the operator did
    /// not confirm, so the store left them alone (#564).
    #[serde(default)]
    pub(crate) unconfirmed: i64,
}
impl Answer {
    fn add(&mut self, step: &Erased) {
        for action in &step.actions {
            match self
                .actions
                .iter_mut()
                .find(|a| a.kind == action.kind && a.action == action.action)
            {
                Some(known) => known.count += action.count,
                None => self.actions.push(action.clone()),
            }
        }
        // A retried step reports what it kept again; list each record once.
        for kept in &step.kept {
            if !self
                .kept
                .iter()
                .any(|k| k.kind == kept.kind && k.id == kept.id && k.reason == kept.reason)
            {
                self.kept.push(kept.clone());
            }
        }
        if step.deferral.is_some() {
            self.deferral = step.deferral.clone();
        }
        self.records += step.records.len() as u64;
    }
}

pub(crate) struct StoreJob {
    pub(crate) privacy: Arc<Privacy>,
}
impl Handler for StoreJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> JobFuture<'a> {
        Box::pin(async move {
            let (Some(id), Some(store)) = (
                args.get("request_id").and_then(Value::as_i64),
                args.get("store").and_then(Value::as_str),
            ) else {
                return Outcome::Cancel("invalid_request_reference");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("needs_approver");
            };
            // Boxed: a store's erase and an export nest deep futures.
            match Box::pin(answer(db, &self.privacy, execution, scope, id, store)).await {
                Ok(()) => Outcome::Completed,
                Err(Error::NotFound) if !request_exists(db, scope, id).await => {
                    Outcome::Cancel("request_unavailable")
                }
                Err(error) => {
                    // Shown on the request as late; the queue retries.
                    let _ = failed(db, execution, scope, id, store, code(&error)).await;
                    Outcome::Retry("store_failed")
                }
            }
        })
    }
}

/// Whether the request a job names is still there. Only its absence cancels
/// a job: a `NotFound` from a store or a file is a failure, recorded and
/// retried, so the request shows as late. A check that cannot run counts as
/// present.
async fn request_exists(db: &Db, scope: &Scope, id: i64) -> bool {
    let Ok(client) = db.get().await else {
        return true;
    };
    !matches!(
        client
            .query_opt(
                "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await,
        Ok(None)
    )
}

/// Records one failed attempt on the store row, in its own transaction.
async fn failed(
    db: &mut Db,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    store: &str,
    code: &'static str,
) -> Result<()> {
    let client = db.get_mut().await?;
    let mut tx = execution
        .begin(client, "privacy.request.store_failed")
        .await?;
    let tenant = scope.tenant();
    let store = store.to_owned();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row: i64 = sql
                .query_opt(
                    "UPDATE base_privacy_request_stores SET attempts=attempts+1,last_error=$4,last_attempt_at=clock_timestamp() \
                     WHERE tenant_id=$1 AND request_id=$2 AND store=$3 AND (state='pending' OR NOT finished) RETURNING id",
                    &[&tenant, &id, &store, &code],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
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
    tx.commit().await
}

impl Privacy {
    /// The tenant's legal minimum for audit evidence: the strictest company's
    /// `privacy.audit.legal_minimum_days`. Audit evidence names no company,
    /// so every row keeps the longest minimum any company of the tenant set.
    pub(crate) async fn evidence_minimum(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
    ) -> Result<Minimum> {
        let mut strictest = None;
        for (_, value) in self
            .settings
            .company_values(client, scope, AUDIT_MINIMUM)
            .await?
        {
            if value.is_null() {
                continue;
            }
            let days = value
                .as_i64()
                .and_then(|days| i32::try_from(days).ok())
                .ok_or(Error::Invalid)?;
            strictest = strictest.max(Some(days));
        }
        Minimum::new(strictest)
    }
}

/// Clears the audit evidence of every record a step erased, in the step's
/// transaction, and lists evidence kept for its legal minimum.
pub(crate) async fn clear_evidence(
    tx: &MutationTransaction<'_>,
    grant: &Erasure,
    step: &mut Erased,
    minimum: &Minimum,
) -> Result<()> {
    for record in &step.records {
        let cleared =
            bilibi_audit::erase_record(tx, grant, &record.kind, record.id, record.person, minimum)
                .await?;
        if cleared.kept > 0 {
            step.kept.push(Kept {
                kind: EVIDENCE_KIND.into(),
                id: format!("{} {}", record.kind, record.id),
                reason: KeptReason::LegalMinimum,
                until: cleared.kept_until,
                hold: None,
            });
        }
    }
    Ok(())
}

async fn answer(
    db: &mut Db,
    privacy: &Privacy,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    store: &str,
) -> Result<()> {
    let client = db.get_mut().await?;
    let mut request = requests::load(&**client, scope.tenant(), id, false).await?;
    if request.status != "running" {
        return Ok(());
    }
    request.confirmed = requests::confirmed(&**client, scope.tenant(), id).await?;
    let Some((key, data)) = privacy.stores.get(store) else {
        // The store's module is no longer mounted (#561): it cannot answer,
        // and waiting for it would strand the request.
        db.release();
        return unmounted(db, privacy, execution, scope, id, store).await;
    };
    let people = people(&**client, scope.tenant(), request.person).await?;
    let subject = requests::subject_for(&request, &people, key);
    let state = client
        .query_opt(
            "SELECT state,finished FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=$3",
            &[&scope.tenant(), &id, &key],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let (state, finished): (String, bool) = (state.get(0), state.get(1));
    // Counted before the store acts, while every match is still there.
    let left = if state == "pending" {
        unconfirmed(client, scope, data.handler, &subject).await?
    } else {
        0
    };
    match request.kind {
        RequestKind::Access | RequestKind::Portability => {
            if state != "pending" {
                return Ok(());
            }
            // Never read while an erasure of the person runs, and stage only
            // what was read in the generation still current (P1: no erased
            // value may come back through an export).
            let (generation, erasing) =
                requests::erasure_generation(&**client, scope.tenant(), &people).await?;
            if erasing {
                return Err(Error::Conflict);
            }
            let grant = privacy
                .issuer
                .disclosure(scope.tenant(), id, people.clone());
            let exported = data.handler.export(client, scope, &subject, &grant).await?;
            let mut tx = execution.begin(client, "privacy.request.export").await?;
            requests::person_guard(tx.sql(), scope.tenant(), &people, false).await?;
            if requests::erasure_generation(tx.sql(), scope.tenant(), &people).await?
                != (generation, false)
            {
                tx.rollback().await?;
                return Err(Error::Conflict);
            }
            let records = exported.records;
            let files = serde_json::to_value(&exported.files).map_err(|_| Error::Internal)?;
            let summary = json!({"files": exported.files.len(), "unconfirmed": left});
            let tenant = scope.tenant();
            let answered = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let Some(row) = sql
                            .query_opt(
                                "UPDATE base_privacy_request_stores SET state='answered',result=$4,answered_at=clock_timestamp(),finished=true \
                                 WHERE tenant_id=$1 AND request_id=$2 AND store=$3 AND state='pending' RETURNING id",
                                &[&tenant, &id, &key, &summary],
                            )
                            .await?
                        else {
                            return Err(Error::Conflict);
                        };
                        let staged: i64 = sql
                            .query_one(
                                "INSERT INTO base_privacy_request_exports(request_id,tenant_id,store,records,files,generation) VALUES($1,$2,$3,$4,$5,$6) RETURNING id",
                                &[&id, &tenant, &key, &records, &files, &generation],
                            )
                            .await?
                            .get(0);
                        // The staged change names the store, never the records.
                        let changes = vec![
                            Change { kind: STORE_KIND.into(), id: row.get(0), old: json!({"state": "pending"}), new: json!({"request": id, "store": key, "state": "answered", "result": summary}) },
                            Change { kind: EXPORT_KIND.into(), id: staged, old: json!({}), new: json!({"request": id, "store": key, "staged": true}) },
                        ];
                        Ok(((), changes))
                    })
                })
                .await;
            match answered {
                Ok(()) => {}
                // Answered by an earlier attempt that committed late.
                Err(Error::Conflict) => return Ok(()),
                Err(error) => return Err(error),
            }
            finish_when_done(privacy, &mut tx, execution, scope, id).await?;
            tx.commit().await
        }
        RequestKind::Erasure => {
            let grant =
                privacy
                    .issuer
                    .erasure(scope.tenant(), Cause::Request(id), Some(people.clone()));
            let minimum = privacy.evidence_minimum(&**db.get().await?, scope).await?;
            if state == "pending" {
                let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
                let client = hold_guard.client().await?;
                let mut tx = execution.begin(client, "privacy.request.erase").await?;
                let locked = tx
                    .sql()
                    .query_opt(
                        "SELECT state FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=$3 FOR UPDATE",
                        &[&scope.tenant(), &id, &key],
                    )
                    .await?
                    .ok_or(Error::NotFound)?
                    .get::<_, String>(0);
                if locked == "pending" {
                    let mut erased = data
                        .handler
                        .erase(&mut tx, scope, &subject, &grant, &holds)
                        .await?;
                    clear_evidence(&tx, &grant, &mut erased, &minimum).await?;
                    let mut answer = Answer {
                        unconfirmed: left,
                        ..Answer::default()
                    };
                    answer.add(&erased);
                    record_answer(&mut tx, scope, id, key, &answer, false).await?;
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                // Released only now: the erasure is committed.
                hold_guard.release().await?;
            } else if finished {
                return Ok(());
            }
            let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
            let progress = Steps {
                execution,
                scope,
                id,
                key,
                grant: &grant,
                minimum: &minimum,
            };
            data.handler
                .after_erase(hold_guard.db(), scope, &subject, &grant, &holds, &progress)
                .await?;
            hold_guard.release().await?;
            let mut tx = execution
                .begin(db.get_mut().await?, "privacy.request.erase_finished")
                .await?;
            let answer = stored_answer(&tx, scope, id, key).await?;
            record_answer(&mut tx, scope, id, key, &answer, true).await?;
            finish_when_done(privacy, &mut tx, execution, scope, id).await?;
            tx.commit().await
        }
    }
}

/// How many of the store's records matched only an email or phone given and
/// were not confirmed as the person's when the request was verified.
async fn unconfirmed(
    client: &mut tokio_postgres::Client,
    scope: &Scope,
    handler: &dyn bilibi_personal_data::Handler,
    subject: &bilibi_personal_data::Subject,
) -> Result<i64> {
    if subject.identifiers.is_empty() {
        return Ok(0);
    }
    let tx = client.transaction().await?;
    let located = handler.locate(&tx, scope, subject).await?;
    tx.commit().await?;
    let matched: i64 = located.kinds.iter().map(|k| k.by_identifier).sum();
    Ok((matched - subject.confirmed.len() as i64).max(0))
}

/// Answers a store whose module is no longer mounted as `unmounted`, in its
/// own transaction, then finishes the request if it was the last.
async fn unmounted(
    db: &mut Db,
    privacy: &Privacy,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    store: &str,
) -> Result<()> {
    let client = db.get_mut().await?;
    let mut tx = execution
        .begin(client, "privacy.request.store_unmounted")
        .await?;
    let tenant = scope.tenant();
    let Some(row) = tx
        .sql()
        .query_opt(
            "SELECT id FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=$3 \
             AND (state='pending' OR NOT finished) FOR UPDATE",
            &[&tenant, &id, &store],
        )
        .await?
    else {
        tx.rollback().await?;
        return Ok(());
    };
    let (row, store): (i64, String) = (row.get(0), store.to_owned());
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE base_privacy_request_stores SET state='unmounted',finished=true,result=coalesce(result,'{}'::jsonb),\
                 answered_at=coalesce(answered_at,clock_timestamp()),last_error=NULL WHERE id=$1",
                &[&row],
            )
            .await?;
            let change = Change {
                kind: STORE_KIND.into(),
                id: row,
                old: json!({}),
                new: json!({"request": id, "store": store, "state": "unmounted"}),
            };
            Ok(((), vec![change]))
        })
    })
    .await?;
    finish_when_done(privacy, &mut tx, execution, scope, id).await?;
    tx.commit().await
}

async fn stored_answer(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    key: &str,
) -> Result<Answer> {
    let current: Option<Value> = tx
        .sql()
        .query_one(
            "SELECT result FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND store=$3 FOR UPDATE",
            &[&scope.tenant(), &id, &key],
        )
        .await?
        .get(0);
    match current {
        Some(value) => serde_json::from_value(value).map_err(|_| Error::Internal),
        None => Ok(Answer::default()),
    }
}

/// `after_erase` steps, each saved in its own transaction as soon as the
/// handler reports it, so a retry still counts what earlier attempts did.
struct Steps<'a> {
    execution: &'a Execution,
    scope: &'a Scope,
    id: i64,
    key: &'static str,
    grant: &'a Erasure,
    minimum: &'a Minimum,
}
impl Progress for Steps<'_> {
    fn record<'a>(&'a self, db: &'a mut Db, mut step: Erased) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let mut tx = self
                .execution
                .begin(db.get_mut().await?, "privacy.request.erase_step")
                .await?;
            clear_evidence(&tx, self.grant, &mut step, self.minimum).await?;
            let mut answer = stored_answer(&tx, self.scope, self.id, self.key).await?;
            answer.add(&step);
            record_answer(&mut tx, self.scope, self.id, self.key, &answer, false).await?;
            tx.commit().await
        })
    }
}

/// Saves a store's erasure answer.
async fn record_answer(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    key: &'static str,
    answer: &Answer,
    finished: bool,
) -> Result<()> {
    let state = if answer.deferral.is_some() {
        "deferred"
    } else {
        "answered"
    };
    let result = serde_json::to_value(answer).map_err(|_| Error::Internal)?;
    let tenant = scope.tenant();
    let summary = json!({"request": id, "store": key, "state": state, "finished": finished});
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row: i64 = sql
                .query_one(
                    "UPDATE base_privacy_request_stores SET state=$4,result=$5,finished=$6,answered_at=coalesce(answered_at,clock_timestamp()) \
                     WHERE tenant_id=$1 AND request_id=$2 AND store=$3 RETURNING id",
                    &[&tenant, &id, &key, &state, &result, &finished],
                )
                .await?
                .get(0);
            Ok(((), vec![Change { kind: STORE_KIND.into(), id: row, old: json!({}), new: summary }]))
        })
    })
    .await
}

/// Once every store has answered (and erasures have finished), queue the finish job.
async fn finish_when_done(
    privacy: &Privacy,
    tx: &mut MutationTransaction<'_>,
    execution: &Execution,
    scope: &Scope,
    id: i64,
) -> Result<()> {
    // Store jobs run concurrently. Locking the request makes their answers
    // take turns, so the last one counts after every other has committed;
    // without it, stores answering together each see the others open and no
    // one queues the finish. NO KEY UPDATE, because staged exports already
    // hold a key-share lock on the request through their foreign key.
    tx.sql()
        .query_one(
            "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2 FOR NO KEY UPDATE",
            &[&scope.tenant(), &id],
        )
        .await?;
    let open: i64 = tx
        .sql()
        .query_one(
            "SELECT count(*) FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND (state='pending' OR NOT finished)",
            &[&scope.tenant(), &id],
        )
        .await?
        .get(0);
    if open == 0 {
        let job = privacy
            .queue
            .enqueue_next(
                tx,
                execution,
                scope,
                FINISH_WORKER,
                json!({"request_id": id}),
            )
            .await?;
        requests::track_finish_job(tx, scope.tenant(), id, job.id()).await?;
    }
    Ok(())
}

/// Queue's ending hook for both request workers (`bilibi_queue::ENDINGS`):
/// a store or finish job that ended without finishing (its approver refused,
/// out of attempts) moves its running request to `failed`, as the monitor
/// principal, so the request never waits for ever on a job that is gone.
pub(crate) struct JobEnded {
    pub(crate) privacy: Arc<Privacy>,
}
impl Ending for JobEnded {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            let Some(id) = job.args.get("request_id").and_then(Value::as_i64) else {
                return Ok(());
            };
            let store = match job.worker_id.as_str() {
                STORE_WORKER => job.args.get("store").and_then(Value::as_str),
                _ => None,
            };
            let state = match job.state {
                State::Discarded => "discarded",
                _ => "cancelled",
            };
            // `cancelled_actor_refused`, `discarded_store_failed`: how the job
            // ended and its code, within the request's 64-character code.
            let mut failure = format!("{state}_{}", job.failure_code.as_deref().unwrap_or("ended"));
            failure.truncate(64);
            self.privacy
                .job_ended_in(tx, scope, id, store, job.job_id, &failure)
                .await
        })
    }
}

pub(crate) struct FinishJob {
    pub(crate) privacy: Arc<Privacy>,
}
impl Handler for FinishJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> JobFuture<'a> {
        Box::pin(async move {
            let Some(id) = args.get("request_id").and_then(Value::as_i64) else {
                return Outcome::Cancel("invalid_request_reference");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("needs_approver");
            };
            // Boxed: the certificate's A4 render nests deep futures.
            match Box::pin(finish(db, &self.privacy, execution, scope, id)).await {
                Ok(Finish::Done) => Outcome::Completed,
                // Another finish holds the request, or its stores read again:
                // not a failure, so nothing is recorded and it is not late.
                Ok(Finish::Busy) => Outcome::Retry("finish_busy"),
                Err(Error::NotFound) if !request_exists(db, scope, id).await => {
                    Outcome::Cancel("request_unavailable")
                }
                Err(error) => {
                    // Shown on the request; the queue retries.
                    let code = finish_code(&error);
                    let _ = finish_failed(db, execution, scope, id, code).await;
                    Outcome::Retry(code)
                }
            }
        })
    }
}

/// Why a finish attempt failed, as the request's `finish_error` and the
/// job's failure code: a PDF engine the operator fixes in Settings is named.
fn finish_code(error: &Error) -> &'static str {
    match error {
        Error::Invalid => "export_too_large",
        Error::Refused(reason) if reason == documents::PDF_ENGINE_UNAVAILABLE => {
            documents::PDF_ENGINE_UNAVAILABLE
        }
        Error::Refused(reason) if reason == documents::PDF_RENDER_TIMED_OUT => {
            documents::PDF_RENDER_TIMED_OUT
        }
        Error::Internal | Error::Database(_) | Error::Pool(_) => "finish_failed",
        error => code(error),
    }
}

/// Records one failed finish attempt on the request, in its own transaction.
async fn finish_failed(
    db: &mut Db,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    code: &'static str,
) -> Result<()> {
    let client = db.get_mut().await?;
    let mut tx = execution
        .begin(client, "privacy.request.finish_failed")
        .await?;
    let tenant = scope.tenant();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let attempts: i32 = sql
                .query_opt(
                    "UPDATE base_privacy_requests SET finish_attempts=finish_attempts+1,finish_error=$3 \
                     WHERE tenant_id=$1 AND id=$2 AND status='running' RETURNING finish_attempts",
                    &[&tenant, &id, &code],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
            let change = Change {
                kind: requests::REQUEST_KIND.into(),
                id,
                old: json!({}),
                new: json!({"finish_failed": code, "finish_attempts": attempts}),
            };
            Ok(((), vec![change]))
        })
    })
    .await?;
    tx.commit().await
}

/// Holds the request's finish guard, a session lock on the job's own
/// connection. Dropping it without `release` closes that connection, which
/// ends the guard; the unit then takes a fresh one (ADR 38).
struct FinishGuard<'a>(&'a mut Db, i32, bool);
impl<'a> FinishGuard<'a> {
    async fn take(db: &'a mut Db, id: i64) -> Result<Self> {
        let key = (id % i64::from(i32::MAX)) as i32;
        db.mark_session_state();
        let taken: bool = db
            .get_mut()
            .await?
            .query_one("SELECT pg_try_advisory_lock($1,$2)", &[&FINISH_GUARD, &key])
            .await?
            .get(0);
        if !taken {
            db.discard();
            return Err(Error::Conflict);
        }
        Ok(Self(db, key, false))
    }

    fn db(&mut self) -> &mut Db {
        self.0
    }

    async fn client(&mut self) -> Result<&mut tokio_postgres::Client> {
        Ok(&mut **self.0.get_mut().await?)
    }

    async fn release(mut self) -> Result<()> {
        let key = self.1;
        let released: bool = self
            .client()
            .await?
            .query_one("SELECT pg_advisory_unlock($1,$2)", &[&FINISH_GUARD, &key])
            .await?
            .get(0);
        if !released {
            return Err(Error::Internal);
        }
        self.2 = true;
        // Unlocked; the connection still closes, as a marked one does.
        self.0.discard();
        Ok(())
    }
}
impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        if !self.2 {
            self.0.discard();
        }
    }
}

/// How a finish attempt ended without an error.
enum Finish {
    Done,
    /// Another finish holds the request, or a store is answering again.
    Busy,
}

enum AccessStep {
    Completed,
    Done,
    Busy,
    DiscardDone,
    DiscardBusy,
}

async fn finish_access_released(
    db: &mut Db,
    privacy: &Privacy,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    request: RequestView,
) -> Result<Finish> {
    let artifact = match request.export_artifact.clone() {
        Some(existing) => existing,
        None => Box::pin(documents::export(privacy, db, scope, &request)).await?,
    };
    let built_now = request.export_artifact.is_none();
    let outcome = match FinishGuard::take(db, id).await {
        Ok(mut guard) => {
            let client = guard.client().await?;
            let fresh = privacy.request(&*client, scope, id).await?;
            if fresh.status != "running" || (built_now && fresh.export_artifact.is_some()) {
                guard.release().await?;
                Ok(if built_now {
                    AccessStep::DiscardDone
                } else {
                    AccessStep::Done
                })
            } else if fresh.stores.iter().any(|s| s.state == "pending") {
                guard.release().await?;
                Ok(if built_now {
                    AccessStep::DiscardBusy
                } else {
                    AccessStep::Busy
                })
            } else {
                requests::eligible(privacy, &*client, scope, fresh.company).await?;
                let artifact_live = documents::live_exports(privacy, &*client, scope, &fresh)
                    .await?
                    .iter()
                    .any(|(_, export_id)| export_id == &artifact);
                let client = guard.client().await?;
                let mut tx = execution.begin(client, "privacy.request.complete").await?;
                // Publication takes turns with erasure approval: check once more under the
                // guard, and never publish what an erasure has overtaken.
                let people = people(tx.sql(), scope.tenant(), fresh.person).await?;
                requests::person_guard(tx.sql(), scope.tenant(), &people, false).await?;
                if !current_export(tx.sql(), scope, &fresh).await? {
                    tx.rollback().await?;
                    let restarted = async {
                        let client = guard.client().await?;
                        restart_export(privacy, client, execution, scope, &fresh).await
                    }
                    .await;
                    match restarted {
                        Ok(()) => {
                            guard.release().await?;
                            Ok(if built_now {
                                AccessStep::DiscardDone
                            } else {
                                AccessStep::Done
                            })
                        }
                        Err(error) => {
                            let _ = guard.release().await;
                            Err(error)
                        }
                    }
                } else if !artifact_live {
                    tx.rollback().await?;
                    guard.release().await?;
                    Ok(AccessStep::Busy)
                } else {
                    let step = async {
                        complete(&mut tx, scope, &fresh, &people, artifact.clone(), false).await?;
                        privacy
                            .engine
                            .transition_in(
                                &mut tx,
                                scope,
                                SUBJECT,
                                id,
                                "completed",
                                bilibi_workflow::Request::default(),
                            )
                            .await
                    }
                    .await;
                    match step {
                        Ok(_) => {
                            tx.commit().await?;
                            guard.release().await?;
                            Ok(AccessStep::Completed)
                        }
                        Err(error) => {
                            let _ = tx.rollback().await;
                            let _ = guard.release().await;
                            Err(error)
                        }
                    }
                }
            }
        }
        Err(Error::Conflict) => Ok(if built_now {
            AccessStep::DiscardBusy
        } else {
            AccessStep::Busy
        }),
        Err(error) => Err(error),
    };
    match outcome {
        Ok(AccessStep::Completed) => {
            let _ =
                documents::delete_unfiled_exports_except(privacy, db, scope, &request, &artifact)
                    .await;
            Ok(Finish::Done)
        }
        Ok(AccessStep::Done) => Ok(Finish::Done),
        Ok(AccessStep::Busy) => Ok(Finish::Busy),
        Ok(AccessStep::DiscardDone) => {
            documents::discard_export(privacy, db, scope, &request, &artifact).await?;
            Ok(Finish::Done)
        }
        Ok(AccessStep::DiscardBusy) => {
            documents::discard_export(privacy, db, scope, &request, &artifact).await?;
            Ok(Finish::Busy)
        }
        Err(error) => {
            if built_now {
                let _ = documents::discard_export(privacy, db, scope, &request, &artifact).await;
            }
            Err(error)
        }
    }
}

async fn finish(
    db: &mut Db,
    privacy: &Privacy,
    execution: &Execution,
    scope: &Scope,
    id: i64,
) -> Result<Finish> {
    let mut guard = match FinishGuard::take(db, id).await {
        Ok(guard) => guard,
        Err(Error::Conflict) => return Ok(Finish::Busy),
        Err(error) => return Err(error),
    };
    let client = guard.client().await?;
    let mut request = privacy.request(&*client, scope, id).await?;
    if request.status != "running" {
        guard.release().await?;
        return Ok(Finish::Done);
    }
    if request.stores.iter().any(|s| s.state == "pending") {
        guard.release().await?;
        return Ok(Finish::Busy);
    }
    requests::eligible(privacy, &*client, scope, request.company).await?;
    // Once for the whole finish: the certificate, the holds and what the
    // person's requests forget all speak of the same records.
    let people = people(&*client, scope.tenant(), request.person).await?;
    let mut prepared_certificate = None;
    let mut expected_hold = None;
    if request.kind == RequestKind::Erasure
        && request.certificate_artifact.is_none()
        && documents::unfiled_certificate(privacy, &*client, scope, &request)
            .await?
            .is_none()
    {
        let grant =
            privacy
                .issuer
                .erasure(scope.tenant(), Cause::Request(id), Some(people.clone()));
        let (holds, mut hold) = Holds::acquire(guard.db(), scope, &grant).await?;
        let client = hold.client().await?;
        let person_hold = holds.person_hold(&*client, &grant).await?;
        let snapshot = serde_json::to_value(&request).map_err(|_| Error::Internal)?;
        let (prepared, reference, _, facts) =
            documents::prepare_certificate(privacy, client, scope, &request).await?;
        hold.release().await?;
        guard.release().await?;
        let bytes = bilibi_artifacts::Artifacts::print_prepared(prepared)
            .await
            .map_err(documents::render_error)?;
        guard = match FinishGuard::take(db, id).await {
            Ok(guard) => guard,
            Err(Error::Conflict) => return Ok(Finish::Busy),
            Err(error) => return Err(error),
        };
        let client = guard.client().await?;
        let fresh = privacy.request(&*client, scope, id).await?;
        if fresh.status != "running" {
            guard.release().await?;
            return Ok(Finish::Done);
        }
        if serde_json::to_value(&fresh).map_err(|_| Error::Internal)? != snapshot {
            guard.release().await?;
            return Ok(Finish::Busy);
        }
        requests::eligible(privacy, &*client, scope, fresh.company).await?;
        request = fresh;
        expected_hold = Some(person_hold);
        prepared_certificate = Some((bytes, reference, facts));
    }
    let access = request.kind != RequestKind::Erasure;
    if access {
        let client = guard.client().await?;
        if !current_export(&*client, scope, &request).await? {
            // An erasure of the person was approved since the stores read: read again.
            restart_export(privacy, client, execution, scope, &request).await?;
            guard.release().await?;
            return Ok(Finish::Done);
        }
        guard.release().await?;
        return finish_access_released(db, privacy, execution, scope, id, request).await;
    }
    // A hold on the person keeps their earlier exports and what their
    // requests recorded; the owed cleanup forgets them once it is released.
    // The guard stays until the completion commits.
    let grant = privacy
        .issuer
        .erasure(scope.tenant(), Cause::Request(id), Some(people.clone()));
    let (holds, mut hold) = Holds::acquire(guard.db(), scope, &grant).await?;
    let current_hold = holds.person_hold(&**hold.db().get().await?, &grant).await?;
    if expected_hold.is_some_and(|expected| expected != current_hold) {
        hold.release().await?;
        guard.release().await?;
        return Ok(Finish::Busy);
    }
    let mut certificate_options = None;
    if let Some((_, _, facts)) = &prepared_certificate {
        let (_, _, options, current) =
            documents::prepare_certificate(privacy, hold.client().await?, scope, &request).await?;
        if &current != facts {
            hold.release().await?;
            guard.release().await?;
            return Ok(Finish::Busy);
        }
        certificate_options = Some(options);
    }
    let forget = current_hold.is_none();
    if forget {
        documents::delete_exports(privacy, hold.db(), scope, &grant, &people).await?;
    }
    let artifact = match &request.certificate_artifact {
        Some(id) => id.clone(),
        None => {
            match documents::unfiled_certificate(
                privacy,
                &**hold.db().get().await?,
                scope,
                &request,
            )
            .await?
            {
                Some(id) => id,
                None => {
                    let (Some((bytes, reference, _)), Some(options)) =
                        (prepared_certificate, certificate_options)
                    else {
                        hold.release().await?;
                        guard.release().await?;
                        return Ok(Finish::Busy);
                    };
                    Box::pin(documents::store_certificate(
                        privacy,
                        hold.db(),
                        scope,
                        &request,
                        reference,
                        options,
                        &bytes,
                    ))
                    .await?
                }
            }
        }
    };
    let mut tx = execution
        .begin(hold.client().await?, "privacy.request.complete")
        .await?;
    complete(&mut tx, scope, &request, &people, artifact, forget).await?;
    privacy
        .engine
        .transition_in(
            &mut tx,
            scope,
            SUBJECT,
            id,
            "completed",
            bilibi_workflow::Request::default(),
        )
        .await?;
    tx.commit().await?;
    hold.release().await?;
    guard.release().await?;
    Ok(Finish::Done)
}

/// Whether every store of the request has its staged export, each read in
/// the person's current erasure generation, with no erasure of the person
/// running. A staged export an erasure dropped counts as stale too: an
/// export is never published with a store missing. A store no longer
/// mounted stages nothing; the export names it.
async fn current_export(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    request: &RequestView,
) -> Result<bool> {
    let people = people(sql, scope.tenant(), request.person).await?;
    let (generation, erasing) = requests::erasure_generation(sql, scope.tenant(), &people).await?;
    let row = sql
        .query_one(
            "SELECT (SELECT count(*) FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND state<>'unmounted'), \
             (SELECT count(*) FROM base_privacy_request_exports WHERE tenant_id=$1 AND request_id=$2 AND generation=$3), \
             (SELECT count(*) FROM base_privacy_request_exports WHERE tenant_id=$1 AND request_id=$2)",
            &[&scope.tenant(), &request.id, &generation],
        )
        .await?;
    let (stores, current, staged): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
    Ok(!erasing && current == stores && staged == stores)
}

/// Drops the staged exports and asks every store again, in one transaction.
async fn restart_export(
    privacy: &Privacy,
    client: &mut tokio_postgres::Client,
    execution: &Execution,
    scope: &Scope,
    request: &RequestView,
) -> Result<()> {
    let mut tx = execution
        .begin(client, "privacy.request.export_restarted")
        .await?;
    let (tenant, id) = (scope.tenant(), request.id);
    let stores = tx.mutate(move |sql| {
        Box::pin(async move {
            let mut changes = requests::drop_staged(sql, tenant, id).await?;
            // A finish error belongs to the export being restarted.
            if let Some(row) = sql
                .query_opt(
                    "UPDATE base_privacy_requests r SET finish_error=NULL FROM (SELECT finish_error FROM base_privacy_requests \
                     WHERE tenant_id=$1 AND id=$2 AND finish_error IS NOT NULL FOR UPDATE) o WHERE r.tenant_id=$1 AND r.id=$2 RETURNING o.finish_error",
                    &[&tenant, &id],
                )
                .await?
            {
                changes.push(Change {
                    kind: requests::REQUEST_KIND.into(),
                    id,
                    old: json!({"finish_error": row.get::<_, String>(0)}),
                    new: json!({"finish_error": null}),
                });
            }
            let mut stores = Vec::new();
            for row in sql
                .query(
                    "UPDATE base_privacy_request_stores SET state='pending',result=NULL,answered_at=NULL,finished=false \
                     WHERE tenant_id=$1 AND request_id=$2 RETURNING id,store",
                    &[&tenant, &id],
                )
                .await?
            {
                let store: String = row.get(1);
                changes.push(Change {
                    kind: STORE_KIND.into(),
                    id: row.get(0),
                    old: json!({"state": "answered"}),
                    new: json!({"request": id, "store": store, "state": "pending", "restarted": "an erasure of the person ran since the store read"}),
                });
                stores.push(store);
            }
            Ok((stores, changes))
        })
    })
    .await?;
    // Every row the request has, mounted or not: each pending row needs its
    // job, or the request would wait for ever.
    for store in &stores {
        let job = privacy
            .queue
            .enqueue_next(
                &mut tx,
                execution,
                scope,
                STORE_WORKER,
                json!({"request_id": id, "store": store}),
            )
            .await?;
        requests::track_store_job(&mut tx, tenant, id, store, job.id()).await?;
    }
    tx.commit().await
}

/// Files the artifact on the request and drops its staged exports; for an
/// erasure, every request about the person forgets its personal text unless
/// `forget` is false (a hold on the person), which leaves the cleanup owed.
async fn complete(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    request: &RequestView,
    people: &People,
    artifact: String,
    forget: bool,
) -> Result<()> {
    let (tenant, id, person) = (scope.tenant(), request.id, request.person);
    let people = people.clone();
    let before = requests::evidence(request);
    let erasure = request.kind == RequestKind::Erasure;
    tx.mutate(move |sql| {
        Box::pin(async move {
            if erasure {
                sql.execute(
                    "UPDATE base_privacy_requests SET certificate_artifact=$3,finish_error=NULL WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id, &artifact],
                )
                .await?;
            } else {
                sql.execute(
                    "UPDATE base_privacy_requests SET export_artifact=$3,finish_error=NULL WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id, &artifact],
                )
                .await?;
            }
            let staged = requests::drop_staged(sql, tenant, id).await?;
            let after = requests::load(sql, tenant, id, false).await?;
            let mut changes = vec![Change {
                kind: requests::REQUEST_KIND.into(),
                id,
                old: before,
                new: requests::evidence(&after),
            }];
            changes.extend(staged);
            if erasure {
                if forget {
                    changes.extend(requests::forget_person(sql, tenant, &people).await?);
                    changes.extend(forget_exports(sql, tenant, &people).await?);
                }
                // A hold or a retention date kept records, or a store deferred:
                // the cleanup they owe is persisted and retried by the daily
                // retention run, from the earliest date one ends (at once
                // while a hold keeps one), until nothing is kept for those
                // reasons.
                if let Some(row) = sql
                    .query_opt(
                        &format!(
                            "INSERT INTO base_privacy_resumptions(tenant_id,request_id,person_id,not_before) \
                             SELECT $1,$2,$3,CASE WHEN bool_or(o.after IS NULL) THEN NULL ELSE min(o.after) END \
                             FROM (SELECT base_privacy_owed_after(s.result) AS after FROM base_privacy_request_stores s \
                               WHERE s.tenant_id=$1 AND s.request_id=$2 AND {OWING}) o HAVING count(*) > 0 OR NOT $4 \
                             ON CONFLICT (request_id) DO NOTHING RETURNING id"
                        ),
                        &[&tenant, &id, &person.get(), &forget],
                    )
                    .await?
                {
                    changes.push(Change {
                        kind: RESUMPTION_KIND.into(),
                        id: row.get(0),
                        old: json!({}),
                        new: json!({"request": id, "owed": true}),
                    });
                }
            }
            Ok(((), changes))
        })
    })
    .await
}

/// Drops every request's reference to a deleted export of the person, one
/// `Change` per request.
async fn forget_exports(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    people: &People,
) -> Result<Vec<Change>> {
    Ok(sql
        .query(
            "UPDATE base_privacy_requests SET export_artifact=NULL WHERE tenant_id=$1 AND person_id=ANY($2) AND export_artifact IS NOT NULL RETURNING id",
            &[&tenant, &people.ids()],
        )
        .await?
        .iter()
        .map(|row| Change {
            kind: requests::REQUEST_KIND.into(),
            id: row.get(0),
            old: json!({"export": true}),
            new: json!({"export": null}),
        })
        .collect())
}

/// A request store (`s`) whose erasure answer owes cleanup, in SQL; the same
/// rule as [`owes`].
const OWING: &str = "(s.state='deferred' OR EXISTS (SELECT 1 FROM jsonb_array_elements(coalesce(s.result->'kept','[]'::jsonb)) k \
                     WHERE k->>'reason' IN ('legal_hold','retained_until')))";

/// Whether an erasure's answer still owes cleanup: a record kept for a legal
/// hold or a retention date, or a store that deferred.
fn owes(answer: &Answer) -> bool {
    answer.deferral.is_some()
        || answer
            .kept
            .iter()
            .any(|k| matches!(k.reason, KeptReason::LegalHold | KeptReason::RetainedUntil))
}

/// Due owed cleanups per retention run, least recently run first, so held
/// ones never keep the rest from their turn.
const RESUME_BATCH: i64 = 200;

impl Privacy {
    /// Cleanup that completed erasures still owe because a legal hold or a
    /// retention date kept records, or a store deferred, once due: each store
    /// that kept or deferred erases the person again as the scheduler, under
    /// the original request's grant and the hold guard. Records still kept
    /// for those reasons stay owed, due again when the first of them ends (at
    /// the next run while a hold keeps one); once none are the cleanup is
    /// done. Runs whatever the class settings say. One failing cleanup is
    /// recorded on its row and the others still run; the run then reports
    /// failure.
    pub(crate) async fn resume_erasures(
        &self,
        db: &mut Db,
        scope: &Scope,
        minimum: &Minimum,
    ) -> Result<()> {
        let open: Vec<(i64, i64)> = db
            .get()
            .await?
            .query(
                "SELECT id,request_id FROM base_privacy_resumptions WHERE tenant_id=$1 AND done_at IS NULL \
                 AND (not_before IS NULL OR not_before <= clock_timestamp()) ORDER BY last_run_at NULLS FIRST,id LIMIT $2",
                &[&scope.tenant(), &RESUME_BATCH],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let mut failed = false;
        for (resumption, request) in open {
            let outcome = Box::pin(self.resume(db, scope, request, minimum)).await;
            let (result, owed) = match &outcome {
                Ok(Some(answer)) => (
                    serde_json::to_value(answer).map_err(|_| Error::Internal)?,
                    owes(answer),
                ),
                Ok(None) => (json!({"merged_since_approval": true}), true),
                Err(error) => {
                    failed = true;
                    (json!({"error": code(error)}), true)
                }
            };
            let mut tx = self
                .boundary
                .begin(
                    db.get_mut().await?,
                    scope.mutation_context("privacy.request.resume"),
                )
                .await?;
            let tenant = scope.tenant();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE base_privacy_resumptions SET runs=runs+1,last_run_at=clock_timestamp(),last_result=$3, \
                         not_before=base_privacy_owed_after($3), \
                         done_at=CASE WHEN $4 THEN NULL ELSE clock_timestamp() END WHERE tenant_id=$1 AND id=$2 AND done_at IS NULL",
                        &[&tenant, &resumption, &result, &owed],
                    )
                    .await?;
                    Ok(((), vec![Change {
                        kind: RESUMPTION_KIND.into(),
                        id: resumption,
                        old: json!({"owed": true}),
                        new: json!({"request": request, "owed": owed, "result": result}),
                    }]))
                })
            })
            .await?;
            tx.commit().await?;
        }
        if failed {
            Err(Error::Internal)
        } else {
            Ok(())
        }
    }

    /// One owed cleanup: every store that kept or deferred at the request, as
    /// then, keeping what is still held. The others answered in full and are
    /// not asked again. Returns what it did and kept, or `None`, erasing
    /// nothing, once a merge has taken the person past what was approved: a
    /// new request covers them.
    async fn resume(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        minimum: &Minimum,
    ) -> Result<Option<Answer>> {
        let tenant = scope.tenant();
        let (request, people, owing) = {
            let client = db.get().await?;
            let mut request = requests::load(&**client, tenant, id, false).await?;
            if request.kind != RequestKind::Erasure || request.status != "completed" {
                return Err(Error::Conflict);
            }
            request.confirmed = requests::confirmed(&**client, tenant, id).await?;
            let people = people(&**client, tenant, request.person).await?;
            if merged_since_approval(&**client, tenant, id, &people).await? {
                return Ok(None);
            }
            let owing: Vec<String> = client
                .query(
                    &format!(
                        "SELECT s.store FROM base_privacy_request_stores s WHERE s.tenant_id=$1 AND s.request_id=$2 AND {OWING}"
                    ),
                    &[&tenant, &id],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            (request, people, owing)
        };
        let grant = self
            .issuer
            .erasure(tenant, Cause::Request(id), Some(people.clone()));
        let answer = std::sync::Mutex::new(Answer::default());
        for (key, _, data) in self.stores.iter() {
            if !owing.iter().any(|store| store.as_str() == key) {
                continue;
            }
            let subject = requests::subject_for(&request, &people, key);
            let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
            let erased = async {
                let mut tx = self
                    .boundary
                    .begin(
                        hold_guard.client().await?,
                        scope.mutation_context("privacy.request.resume"),
                    )
                    .await?;
                requests::person_guard(tx.sql(), tenant, &people, true).await?;
                let mut erased = data
                    .handler
                    .erase(&mut tx, scope, &subject, &grant, &holds)
                    .await?;
                clear_evidence(&tx, &grant, &mut erased, minimum).await?;
                count_erasure(&mut tx, tenant, id).await?;
                tx.commit().await?;
                Ok::<_, Error>(erased)
            }
            .await;
            hold_guard.release().await?;
            let erased = erased?;
            answer.lock().map_err(|_| Error::Internal)?.add(&erased);
            let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
            let steps = Resumed {
                privacy: self,
                scope,
                grant: &grant,
                minimum,
                answer: &answer,
            };
            let cleaned = data
                .handler
                .after_erase(hold_guard.db(), scope, &subject, &grant, &holds, &steps)
                .await;
            hold_guard.release().await?;
            cleaned?;
        }
        // As at the request's completion: what an access request disclosed
        // or staged while records were kept goes too. The person's exports
        // are deleted and every request about them forgets its personal text
        // (a staged export is then read again), unless a hold on the person
        // still keeps them: the cleanup then stays owed.
        let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
        let cleanup = async {
            if let Some(hold) = holds
                .person_hold(&**hold_guard.db().get().await?, &grant)
                .await?
            {
                return Ok(Some(hold));
            }
            documents::delete_exports(self, hold_guard.db(), scope, &grant, &people).await?;
            let mut tx = self
                .boundary
                .begin(
                    hold_guard.client().await?,
                    scope.mutation_context("privacy.request.resume"),
                )
                .await?;
            requests::person_guard(tx.sql(), tenant, &people, true).await?;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = requests::forget_person(sql, tenant, &people).await?;
                    changes.extend(forget_exports(sql, tenant, &people).await?);
                    Ok(((), changes))
                })
            })
            .await?;
            tx.commit().await?;
            Ok::<_, Error>(None)
        }
        .await;
        hold_guard.release().await?;
        let mut answer = answer.into_inner().map_err(|_| Error::Internal)?;
        if let Some(hold) = cleanup? {
            answer
                .kept
                .push(Kept::held(requests::REQUEST_KIND, id, hold));
        }
        Ok(Some(answer))
    }
}

/// Counts one more owed-cleanup erasure of the request's person in that
/// erasure's own transaction, so the person's erasure generation moves with
/// it and an access read that spans it is read again.
async fn count_erasure(tx: &mut MutationTransaction<'_>, tenant: i64, request: i64) -> Result<()> {
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row: i64 = sql
                .query_one(
                    "UPDATE base_privacy_resumptions SET erasures=erasures+1 WHERE tenant_id=$1 AND request_id=$2 AND done_at IS NULL RETURNING id",
                    &[&tenant, &request],
                )
                .await?
                .get(0);
            let change = Change {
                kind: RESUMPTION_KIND.into(),
                id: row,
                old: json!({}),
                new: json!({"request": request, "erased": true}),
            };
            Ok(((), vec![change]))
        })
    })
    .await
}

/// `after_erase` steps of an owed cleanup, each committed as reported.
struct Resumed<'a> {
    privacy: &'a Privacy,
    scope: &'a Scope,
    grant: &'a Erasure,
    minimum: &'a Minimum,
    answer: &'a std::sync::Mutex<Answer>,
}
impl Progress for Resumed<'_> {
    fn record<'a>(&'a self, db: &'a mut Db, mut step: Erased) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let tx = self
                .privacy
                .boundary
                .begin(
                    db.get_mut().await?,
                    self.scope.mutation_context("privacy.request.resume"),
                )
                .await?;
            clear_evidence(&tx, self.grant, &mut step, self.minimum).await?;
            tx.commit().await?;
            self.answer.lock().map_err(|_| Error::Internal)?.add(&step);
            Ok(())
        })
    }
}
