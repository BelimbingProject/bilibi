//! Checks that exit 1 when a delivery, maintenance, bell or View as bound is
//! broken.
//! Each runs real transactions on the disposable specimen database after
//! `init`; `proof-bell` also needs `approval-init`.
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, Scope};
use bilibi_workflow::{ClaimOptions, Engine, Request, StartOptions};
use std::time::{Duration, Instant};

pub(crate) mod optional;

fn check(holds: bool, what: &str) -> Result<()> {
    println!("{} {what}", if holds { "ok  " } else { "FAIL" });
    if holds {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}
async fn count(db: &Db, sql: &str) -> Result<i64> {
    Ok(db.get().await?.query_one(sql, &[]).await?.get(0))
}

/// The immediate delivery job must not complete over an undelivered event.
/// Record `id` is approved, its event is left leased as by an attempt whose
/// process died, and the real Queue executor runs the job: it has to stay
/// retryable while the lease lasts and deliver once the lease has run out.
pub async fn delivery(
    pool: &bilibi_database_pool::Pool,
    db: &mut Db,
    services: &Services,
    engine: &Engine,
    scope: &Scope,
    id: i64,
) -> Result<()> {
    let client = db.get().await?;
    client
        .execute(
            "UPDATE workflow_reference_listener_gate SET fail_second=false,wait_seconds=0 WHERE singleton",
            &[],
        )
        .await?;
    let request = Request {
        expected_version: Some(0),
        ..Request::default()
    };
    let history = engine
        .transition(db, scope, "ReferenceRecord", id, "approved", request)
        .await?
        .id;
    db.get().await?.execute("UPDATE base_workflow_transition_outbox SET attempts=attempts+1,lease_token='dead-attempt',lease_expires_at=clock_timestamp()+interval '5 minutes' WHERE history_id=$1", &[&history]).await?;
    let job: i64 = db.get().await?.query_one("SELECT id FROM base_queue_jobs WHERE worker_id='base/workflow-transition-delivery' AND (args->>'history_id')::bigint=$1", &[&history]).await?.get(0);
    let config = bilibi_queue::Config {
        concurrency: 2,
        poll_interval: Duration::from_millis(100),
        lease_seconds: 30,
        max_runtime: Duration::from_secs(60),
    };
    let executor = bilibi_queue::Executor::from_services(services, pool, config)?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor.run(stopped));
    let reader = &**db.get().await?;
    let client = reader;
    let wait_for = move |wanted: &'static str, seconds: u64| async move {
        let started = Instant::now();
        loop {
            let row = reader
                .query_one(
                    "SELECT state,failure_code FROM base_queue_jobs WHERE id=$1",
                    &[&job],
                )
                .await?;
            let (state, code): (String, Option<String>) = (row.get(0), row.get(1));
            if state == wanted
                || state == "completed"
                || started.elapsed() > Duration::from_secs(seconds)
            {
                return Ok::<_, Error>((state, code));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let delivered =
        "SELECT delivered_at IS NOT NULL FROM base_workflow_transition_outbox WHERE history_id=$1";
    let leased = async {
        let (state, code) = wait_for("retryable", 30).await?;
        check(
            state == "retryable" && code.as_deref() == Some("transition_delivery_deferred"),
            &format!("job {job} over a leased event: state={state} code={code:?}"),
        )?;
        let done: bool = client.query_one(delivered, &[&history]).await?.get(0);
        check(!done, "the leased event is still undelivered")?;
        // The dead attempt's lease runs out; the retried job now delivers.
        client.execute("UPDATE base_workflow_transition_outbox SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE history_id=$1", &[&history]).await?;
        let (state, code) = wait_for("completed", 60).await?;
        check(
            state == "completed",
            &format!("job {job} after the lease ran out: state={state} code={code:?}"),
        )?;
        let done: bool = client.query_one(delivered, &[&history]).await?.get(0);
        check(done, "the event is delivered")
    }
    .await;
    let _ = stop.send(true);
    running.await.map_err(|_| Error::Internal)??;
    leased
}

/// Reference record `id`'s status and version, its history facts, and every
/// transition outbox row and delivery job.
async fn written(db: &Db, id: i64) -> Result<(String, i64, i64, i64, i64)> {
    let row = db.get().await?.query_one(
        "SELECT r.status,r.version,\
         (SELECT count(*) FROM base_workflow_status_history h JOIN base_workflow_bindings b ON b.id=h.binding_id WHERE b.tenant_id=1 AND b.subject_type='reference.record' AND b.subject_id=r.id),\
         (SELECT count(*) FROM base_workflow_transition_outbox),\
         (SELECT count(*) FROM base_queue_jobs WHERE worker_id='base/workflow-transition-delivery') \
         FROM workflow_reference_records r WHERE r.tenant_id=1 AND r.id=$1",
        &[&id],
    ).await?;
    Ok((row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
}

/// A transition while viewing as someone else (Administration › View as) is
/// refused up front with its stable reason, in the preview and in the
/// transition, and writes nothing: no status, history, outbox row or delivery
/// job. The same person's own transition of record `id` then goes through.
pub async fn viewing_as(
    db: &mut Db,
    engine: &Engine,
    viewing: &Scope,
    own: &Scope,
    id: i64,
) -> Result<()> {
    const REASON: &str = "Not while viewing as someone else.";
    let refused =
        |error: Option<&Error>| matches!(error, Some(Error::Refused(why)) if why == REASON);
    check(
        viewing.impersonator().is_some() && own.impersonator().is_none(),
        "the first scope views as the account, the second is the account's own",
    )?;
    db.get()
        .await?
        .execute(
            "INSERT INTO workflow_reference_records(id,tenant_id) VALUES($1,1) ON CONFLICT DO NOTHING",
            &[&id],
        )
        .await?;
    let before = written(db, id).await?;
    let preview = engine.preview_transition(viewing);
    check(
        refused(preview.as_ref().err()),
        &format!("the transition preview while viewing as: {preview:?}"),
    )?;
    let request = || Request {
        expected_version: Some(before.1),
        ..Request::default()
    };
    let moved = engine
        .transition(db, viewing, "ReferenceRecord", id, "approved", request())
        .await;
    check(
        refused(moved.as_ref().err()),
        &format!(
            "the transition while viewing as: {:?}",
            moved.as_ref().map(|fact| fact.id)
        ),
    )?;
    let after = written(db, id).await?;
    check(
        after == before,
        &format!("nothing written while viewing as: before={before:?} after={after:?}"),
    )?;
    check(
        engine.preview_transition(own).is_ok(),
        "the transition preview of the account's own session",
    )?;
    let fact = engine
        .transition(db, own, "ReferenceRecord", id, "approved", request())
        .await?;
    let after = written(db, id).await?;
    check(
        fact.status == "approved"
            && after.0 == "approved"
            && after.1 == before.1 + 1
            && after.2 == before.2 + 1
            && after.3 == before.3 + 1
            && after.4 == before.4 + 1,
        &format!(
            "the account's own transition: history={} after={after:?}",
            fact.id
        ),
    )
}

/// A maintenance pass leaves no Audit row for a run it did not change,
/// records a repair, and visits a bounded number of running runs, continuing
/// where the previous pass stopped.
pub async fn maintenance(db: &mut Db, engine: &Engine, scope: &Scope) -> Result<()> {
    const AUDITED: &str =
        "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='workflow.process_maintenance'";
    const RUNNING: &str =
        "SELECT id FROM base_workflow_process_runs WHERE status='running' ORDER BY id";
    let mut started = Vec::new();
    for record in [18_i64, 19, 20] {
        let run = engine
            .start_run(
                db,
                scope,
                "reference.worker",
                "ReferenceRecord",
                record,
                StartOptions::new(format!("proof:maintenance:{record}")),
            )
            .await?;
        started.push(run.id);
    }
    let before = count(db, AUDITED).await?;
    for _ in 0..2 {
        let summary = engine.maintain_workflows(db, scope, 100, 30).await?;
        check(
            summary.reconciled >= started.len(),
            &format!(
                "a pass visited the running runs: reconciled={} skipped={}",
                summary.reconciled, summary.skipped
            ),
        )?;
    }
    let idle = count(db, AUDITED).await?;
    check(
        idle == before,
        &format!(
            "two passes over unchanged runs wrote {} audit rows",
            idle - before
        ),
    )?;
    // A worker claims a step and dies: maintenance requeues it and says so.
    let claimed = engine
        .claim_work(
            db,
            scope,
            "proof-worker",
            ClaimOptions {
                lease_seconds: 1,
                definition_key: Some("reference.worker".into()),
                run_ids: Some(vec![started[0]]),
                executor_keys: None,
            },
        )
        .await?
        .ok_or(Error::NotFound)?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    engine.maintain_workflows(db, scope, 100, 30).await?;
    let repaired = count(db, AUDITED).await?;
    check(
        repaired == idle + 1,
        &format!(
            "a pass that requeued one expired lease wrote {} audit row",
            repaired - idle
        ),
    )?;
    let status: String = db
        .get()
        .await?
        .query_one(
            "SELECT status FROM base_workflow_process_work_items WHERE id=$1",
            &[&claimed.work_item.id],
        )
        .await?
        .get(0);
    check(
        status != "leased",
        &format!("the expired step is {status} again"),
    )?;
    // One run per pass: each pass continues after the last one and the lap
    // starts again from the first running run.
    let client = db.get().await?;
    let running: Vec<i64> = client
        .query(RUNNING, &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    client
        .execute(
            "UPDATE base_workflow_process_maintenance SET last_run=0",
            &[],
        )
        .await?;
    let mut visited = Vec::new();
    for _ in 0..=running.len() {
        let summary = engine.maintain_workflows(db, scope, 1, 30).await?;
        check(
            summary.reconciled + summary.skipped == 1,
            &format!(
                "a pass bounded to one run visited {}",
                summary.reconciled + summary.skipped
            ),
        )?;
        let place: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT last_run FROM base_workflow_process_maintenance",
                &[],
            )
            .await?
            .get(0);
        visited.push(place);
    }
    let mut lap = running.clone();
    lap.push(running[0]);
    check(
        visited == lap,
        &format!("passes visited {visited:?} of running runs {running:?}"),
    )
}

struct ProofAuthority(Scope);
impl bilibi_base::agent_api::plans::PlanAuthority for ProofAuthority {
    fn verify<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_base::agent_api::plans::PlanIdentity> {
        let scope = self.0.clone();
        Box::pin(async move {
            Ok(bilibi_base::agent_api::plans::PlanIdentity {
                scope,
                credential_binding: "walkthrough-proof".into(),
            })
        })
    }
}

/// One bell render reads one bounded page of approvals: with twelve waiting
/// for this reader it counts twelve and lists five.
pub async fn bell(db: &mut Db, services: &Services, engine: &Engine, scope: &Scope) -> Result<()> {
    let indexes = count(db, "SELECT count(*) FROM pg_indexes WHERE indexname IN ('base_workflow_approval_requests_run','base_workflow_approval_events_request','base_workflow_approval_delegations_delegate','base_workflow_process_runs_running')").await?;
    check(indexes == 4, &format!("{indexes} of 4 indexes exist"))?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let client = db.get_mut().await?;
    // The fixture's manager prepared every reference record (`approval-init`).
    let preparer = authentication
        .authenticate_session(&**client, scope.tenant(), 1, None, None, String::new())
        .await?;
    client.execute("UPDATE workflow_reference_approval_facts SET currency='USD',resource_type='Travel' WHERE tenant_id=1 AND record_id=14", &[]).await?;
    db.release();
    publish(db, &boundary, engine, scope, true).await?;
    let client = db.get_mut().await?;
    for record in 3_i64..=14 {
        let mut tx = boundary
            .begin(
                client,
                preparer.mutation_context("reference.approval.submitted"),
            )
            .await?;
        engine
            .submit_approval_in(
                &mut tx,
                &preparer,
                super::APPROVAL_CASE.key,
                record,
                &format!("reference:{record}:1"),
                None,
            )
            .await?;
        tx.commit().await?;
    }
    // A partial vote must leave only the other seat open, and only for another person.
    let id = client.query_one(
        "UPDATE base_workflow_approval_requests
         SET activated_at='2024-02-28 23:59:59.120000+00', submitted_at='2024-02-28 23:59:59.120000+00'
         WHERE tenant_id=$1 AND subject_id=14 AND case_key='reference.approval' RETURNING id",
        &[&scope.tenant()],
    ).await?.get(0);
    db.release();
    let item = engine.approval_detail(db, &preparer, id).await?;
    let mut vote = bilibi_workflow::ActionRequest::new(
        "reference.approval.decide",
        "bell:first-vote",
        item.subject_version,
    );
    vote.payload = serde_json::json!({
        "request": id, "version": item.request.version, "routing_version": item.request.routing_version,
        "stage": "review", "seat": "reviewer", "approve": true, "reason": "Checked", "input": {}
    });
    engine
        .execute_action(db, &preparer, "reference.record", 14, vote)
        .await?;
    let overdue = engine
        .my_approvals(
            db,
            scope,
            &bilibi_workflow::ApprovalQuery {
                limit: 100,
                overdue: true,
                ..Default::default()
            },
        )
        .await?;
    check(
        overdue.entries.len() == 1
            && overdue.entries[0].request.id == id
            && overdue.entries[0].seats == ["second"]
            && overdue.entries[0].due_at.as_deref() == Some("2024-02-29T23:59:59.120000Z"),
        "only the remaining seat is overdue with the exact UTC deadline",
    )?;
    let waiting = engine
        .my_approvals(
            db,
            scope,
            &bilibi_workflow::ApprovalQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await?
        .entries
        .len();
    check(
        waiting == 12,
        &format!("{waiting} approvals wait for this reader"),
    )?;
    let notifications =
        services.get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?;
    let mut query = bilibi_workflow::ApprovalQuery {
        limit: 5,
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    for expected in [5, 5, 2] {
        let page = engine.my_approvals(db, scope, &query).await?;
        check(
            page.entries.len() == expected
                && page.entries.iter().all(|item| seen.insert(item.request.id)),
            "approval pages advance without repeating a request",
        )?;
        query.after = page.next_cursor;
    }
    check(
        query.after.is_none(),
        "the last approval page finishes the scan",
    )?;
    let lists = notifications
        .todos(db, scope, Default::default())
        .await?
        .lists;
    let list = lists
        .iter()
        .find(|list| list.see_all.as_deref() == Some("/workflow/approvals"))
        .ok_or(Error::NotFound)?;
    check(
        list.count == 12 && !list.more && list.items.len() == 5,
        &format!(
            "the bell counts {}{} and lists {}",
            list.count,
            if list.more { "+" } else { "" },
            list.items.len()
        ),
    )?;
    check(
        list.totals["MYR"].to_string() == "137500.00"
            && list.totals["USD"].to_string() == "12500.00",
        "totals cover the whole list and keep currencies separate",
    )?;
    let own = notifications
        .todos(db, &preparer, Default::default())
        .await?;
    check(
        own.lists
            .iter()
            .any(|group| group.key == "base.workflow.approvals" && group.count == 11),
        "the preparer sees their other requests but cannot vote twice",
    )?;
    let first = list.items.first().ok_or(Error::NotFound)?;
    check(
        first.title == "Ada Manager · Travel"
            && first.amount.as_ref().is_some_and(|amount| {
                amount.currency == "USD" && amount.value.to_string() == "12500.00"
            }),
        "the live bell names the requester and shows the owner description and amount",
    )?;
    let step = first.next.as_ref().ok_or(Error::NotFound)?;
    check(
        first.due_at.is_some() && step.operation == "extensions.workflow_reference.approval.decide",
        "the request carries its deadline and owner decision",
    )?;
    let registry = services.get::<bilibi_base::agent_api::Registry>("base/agent_api.registry")?;
    let filter = serde_json::json!({"company_id":1,"role":"decide"});
    let answer = registry
        .read(db, scope, "core.user.todo.list", &filter)
        .await
        .map_err(|_| Error::Internal)?;
    let group = &answer["result"]["lists"][0];
    let task = &group["items"][0];
    check(
        group["key"] == list.key
            && group["count"] == 12
            && group["totals"]["USD"] == "12500.00"
            && task["overdue"] == true
            && task["path"] == first.url
            && task["record"]["id"] == "14"
            && task["next"]["operation"] == step.operation,
        "both reads rank the late decision first",
    )?;
    let closed = bilibi_notifications::TodoQuery {
        counts_only: true,
        ..Default::default()
    };
    let badge = notifications.todos(db, scope, closed).await?;
    check(
        badge.count == 12 && !badge.more,
        "the closed bell counts every eligible request",
    )?;
    let notice: String = db
        .get()
        .await?
        .query_one(
            "SELECT body FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND url=$3 LIMIT 1",
            &[&scope.tenant(), &scope.user(), &first.url],
        )
        .await?
        .get(0);
    check(
        notice == "Review your waiting approvals.",
        "the notification body is unchanged",
    )?;
    db.get().await?.execute("UPDATE base_workflow_approval_requests SET submitted_at=now()-interval '3 days' WHERE tenant_id=1 AND subject_id=13 AND case_key='reference.approval'", &[]).await?;
    db.release();
    let recent = bilibi_notifications::TodoQuery {
        since: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1)),
        ..Default::default()
    };
    check(
        notifications.todos(db, scope, recent).await?.count == 11,
        "since follows the current stage, not the submission",
    )?;
    let plans = services.get::<bilibi_base::agent_api::plans::Plans>("base/agent_api.plans")?;
    plans
        .submit(
            db,
            scope,
            &ProofAuthority(scope.clone()),
            &bilibi_base::agent_api::plans::PlannedOperation {
                key: step.operation.into(),
                input: task["next"]["input"].clone(),
            },
        )
        .await
        .map_err(|_| Error::Internal)?;
    // A rolled-back payment leaves only the approval in the requester's bell.
    let mut payment = boundary
        .begin(
            db.get_mut().await?,
            scope.mutation_context("reference.payment"),
        )
        .await?;
    engine
        .notify_requester_paid_in(
            &mut payment,
            scope,
            preparer.user(),
            "Reference request 14",
            "/workflow/reference/14",
        )
        .await?;
    payment.rollback().await?;
    requester_notice(db, &preparer, 14, "Approved").await?;
    let after = notifications.todos(db, scope, Default::default()).await?;
    let answer = registry
        .read(db, scope, "core.user.todo.list", &filter)
        .await
        .map_err(|_| Error::Internal)?;
    check(
        answer["result"]["count"] == 11
            && answer["result"]["lists"][0]["totals"].get("USD").is_none(),
        "the agent read drops the decided amount",
    )?;
    check(
        after.lists.iter().any(|group| {
            group.key == list.key
                && group.count == 11
                && group.items.iter().all(|item| item.url != first.url)
        }),
        "deciding the proposed operation removes the request",
    )?;
    publish(db, &boundary, engine, scope, false).await?;
    let own = notifications
        .todos(db, &preparer, Default::default())
        .await?;
    check(
        !own.lists
            .iter()
            .any(|group| group.key == "base.workflow.approvals"),
        "the preparer has no decision once policy withdraws it",
    )?;
    reviews(db, &notifications, scope).await
}

async fn publish(
    db: &mut Db,
    boundary: &MutationBoundary,
    engine: &Engine,
    scope: &Scope,
    allow_preparer: bool,
) -> Result<()> {
    let (expected, _) = engine
        .approval_policy(db, scope, super::APPROVAL_CASE.key, 1)
        .await?;
    let mut policy = super::default_approval_policy(&super::APPROVAL_CASE);
    policy.allow_preparer = allow_preparer;
    if allow_preparer {
        let mut second = policy.stages[0].seats[0].clone();
        second.key = "second".into();
        second.label = "Second reviewer".into();
        second.reminder_hours = Some(48);
        policy.stages[0].seats.push(second);
    }
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, scope.mutation_context("reference.approval.policy"))
        .await?;
    engine
        .publish_approval_policy_in(
            &mut tx,
            scope,
            bilibi_workflow::ApprovalPolicyChange {
                case: super::APPROVAL_CASE.key,
                company: 1,
                expected: Some(expected),
                policy,
                reason: "Reference self-decision proof",
            },
        )
        .await?;
    tx.commit().await?;
    db.release();
    Ok(())
}

/// Reviews from another AI connection stay listed, newest first, without a
/// next step.
async fn reviews(
    db: &mut Db,
    notifications: &bilibi_notifications::NotificationBoundary,
    scope: &Scope,
) -> Result<()> {
    let agent = |connection, session| {
        scope.clone().for_agent(
            connection,
            Some(session),
            format!("proof-{connection}"),
            None,
        )
    };
    let (origin, other) = (agent(1, "first"), agent(2, "second"));
    let session = origin
        .agent()
        .and_then(|agent| agent.browser_session_fingerprint())
        .ok_or(Error::Forbidden)?;
    for age in 1_i32..=7 {
        db.get().await?.execute("INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,created_at) VALUES(lpad($3::int::text,32,'0'),$1,$2,1,$4,'{}','[]',now()-make_interval(days=>$3::int))", &[&scope.tenant(), &scope.user(), &age, &session]).await?;
    }
    db.release();
    for (caller, follows) in [(&origin, true), (&other, false)] {
        let read = notifications.todos(db, caller, Default::default()).await?;
        let list = read
            .lists
            .iter()
            .find(|list| list.key == "base.agent_api.reviews")
            .ok_or(Error::NotFound)?;
        check(
            list.count == 7
                && list.items[0].record_id.ends_with('1')
                && list.items[4].record_id.ends_with('5')
                && list.items.iter().all(|item| item.next.is_some() == follows),
            "every connection sees the newest reviews; only the first may follow them",
        )?;
    }
    Ok(())
}

async fn requester_notice(db: &Db, requester: &Scope, id: i64, outcome: &str) -> Result<()> {
    let url = format!("/workflow/reference/{id}");
    let rows = db
        .get()
        .await?
        .query(
            "SELECT title,body FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND url=$3",
            &[&requester.tenant(), &requester.user(), &url],
        )
        .await?;
    check(
        rows.len() == 1
            && rows[0].get::<_, String>(0) == format!("{outcome} · Reference request {id}")
            && rows[0].get::<_, String>(1).is_empty(),
        "one decision links the requester to the record without copying private details",
    )
}

/// Approval email notifications respect tenant mail config, notification
/// preferences and every existing approval guard (authenticated identity,
/// self-approval refusal, required rejection reason, and audit trail).
pub async fn email(
    pool: &bilibi_database_pool::Pool,
    db: &mut Db,
    services: &Services,
    engine: &Engine,
    scope: &Scope,
) -> Result<()> {
    // Each approval email is a queued job.
    let config = bilibi_queue::Config {
        concurrency: 2,
        poll_interval: Duration::from_millis(100),
        ..bilibi_queue::Config::default()
    };
    let executor = bilibi_queue::Executor::from_services(services, pool, config)?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor.run(stopped));
    let proven = email_delivery(db, services, engine, scope).await;
    let _ = stop.send(true);
    running.await.map_err(|_| Error::Internal)??;
    proven
}

async fn email_delivery(
    db: &mut Db,
    services: &Services,
    engine: &Engine,
    scope: &Scope,
) -> Result<()> {
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let settings = services.get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let mailer = services.get::<bilibi_mail::Mailer>(bilibi_mail::SERVICE)?;
    let registry = services.get::<bilibi_base::agent_api::Registry>("base/agent_api.registry")?;
    let plans = services.get::<bilibi_base::agent_api::plans::Plans>("base/agent_api.plans")?;
    let contracts = services.get::<bilibi_base::agent_api::page::PageContracts>(
        bilibi_base::agent_api::page::SERVICE,
    )?;
    let Some(mailbox) = mailer.dev_mailbox() else {
        return Err(Error::refused(
            "proof-email expects the development mailbox (unset MAIL_HOST)",
        ));
    };
    let origin = std::env::var("APP_ORIGIN")
        .unwrap_or_else(|_| "http://localhost:3000".into())
        .trim_end_matches('/')
        .to_owned();
    let existing = || -> std::collections::BTreeSet<String> {
        mailbox
            .entries()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.id)
            .collect()
    };

    // Development instance role allows dev-mailbox delivery; default setting is off.
    let preparer = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                scope.mutation_context("reference.approval.email_setup"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                scope,
                bilibi_base::settings::Target::Global,
                "instance.role",
                serde_json::json!("development"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                scope,
                bilibi_base::settings::Target::Tenant,
                bilibi_mail::SENDER_NAME,
                serde_json::json!("Workflow Proof"),
            )
            .await?;
        tx.commit().await?;
        let client = db.get().await?;
        authentication
            .authenticate_session(&**client, scope.tenant(), 1, None, None, String::new())
            .await?
    };
    db.release();

    // 1. Default off: submitting record 15 sends no email.
    let before_off = existing();
    let req_off = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                preparer.mutation_context("reference.approval.submitted"),
            )
            .await?;
        let req_id = engine
            .submit_approval_in(
                &mut tx,
                &preparer,
                super::APPROVAL_CASE.key,
                15,
                "reference:15:email-off",
                None,
            )
            .await?;
        tx.commit().await?;
        req_id
    };
    db.release();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after_off = existing();
    let off_new = after_off.difference(&before_off).count();
    check(
        off_new == 0,
        &format!("default-off sent {off_new} emails for request {req_off}"),
    )?;

    // Close the subject without advancing its approval, then discard the fixture change.
    {
        let client = db.get_mut().await?;
        let sql = client.transaction().await?;
        let history = engine
            .approval_history_on(&sql, &preparer, req_off, 0, 50)
            .await?;
        check(
            history.can_recall,
            "the preparer can recall the open request",
        )?;
        sql.execute(
            "UPDATE workflow_reference_approval_facts SET closed=true WHERE tenant_id=$1 AND record_id=$2",
            &[&preparer.tenant(), &history.request.subject_id],
        ).await?;
        let drifted = engine
            .approval_history_on(&sql, &preparer, req_off, 0, 50)
            .await?;
        check(
            drifted.request.state == "awaiting" && !drifted.can_recall,
            "the preparer can read history but cannot recall a closed subject",
        )?;
        sql.rollback().await?;
    }
    db.release();

    // 2. Enable tenant approval emails and verify Agent API read reports effective=true.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                scope.mutation_context("reference.approval.email_enable"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                scope,
                bilibi_base::settings::Target::Tenant,
                bilibi_workflow::EMAIL_NOTIFICATIONS,
                serde_json::json!(true),
            )
            .await?;
        tx.commit().await?;
    }
    db.release();
    let pref = registry
        .read(
            db,
            scope,
            "base.workflow.approvals.email_preference.read",
            &serde_json::json!({}),
        )
        .await
        .map_err(|_| Error::Internal)?;
    check(
        pref["result"]["mode"] == "default"
            && pref["result"]["effective"] == true
            && pref["result"]["workspace_default"] == true,
        &format!("agent preference read reports {pref}"),
    )?;

    // 3. Submit record 16: assigned approver receives email with direct signed-in link.
    let before_on = existing();
    let req_on = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                preparer.mutation_context("reference.approval.submitted"),
            )
            .await?;
        let req_id = engine
            .submit_approval_in(
                &mut tx,
                &preparer,
                super::APPROVAL_CASE.key,
                16,
                "reference:16:email-on",
                None,
            )
            .await?;
        tx.commit().await?;
        req_id
    };
    db.release();
    let expected_link = format!("{origin}/workflow/approvals/{req_on}");
    let started = Instant::now();
    let mut matched = None;
    while started.elapsed() < Duration::from_secs(5) {
        for entry in mailbox.entries().unwrap_or_default() {
            if before_on.contains(&entry.id) {
                continue;
            }
            if let Ok(raw) = mailbox.read(&entry.id) {
                if raw.contains(&expected_link) {
                    if let Ok(parsed) =
                        bilibi_mail::parse(raw.as_bytes(), &bilibi_mail::ParseLimits::default())
                    {
                        if parsed
                            .to
                            .iter()
                            .any(|addr| addr.email.eq_ignore_ascii_case(&scope.email))
                        {
                            matched = Some(parsed);
                            break;
                        }
                    }
                }
            }
        }
        if matched.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let parsed = matched.ok_or(Error::NotFound)?;
    let from_matches = parsed
        .from
        .iter()
        .any(|addr| addr.name.as_deref() == Some("Workflow Proof"));
    let to_approver = parsed
        .to
        .iter()
        .any(|addr| addr.email.eq_ignore_ascii_case(&scope.email));
    let preparer_emailed = mailbox
        .entries()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !before_on.contains(&entry.id))
        .any(|entry| {
            mailbox.read(&entry.id).is_ok_and(|raw| {
                raw.contains(&expected_link)
                    && bilibi_mail::parse(raw.as_bytes(), &bilibi_mail::ParseLimits::default())
                        .is_ok_and(|mail| {
                            mail.to
                                .iter()
                                .any(|addr| addr.email.eq_ignore_ascii_case(&preparer.email))
                        })
            })
        });
    let not_to_preparer = !preparer_emailed;
    let plain = parsed.text.as_deref().unwrap_or_default();
    let html = parsed.html.as_deref().unwrap_or_default();
    check(
        from_matches
            && to_approver
            && not_to_preparer
            && parsed
                .subject
                .as_deref()
                .is_some_and(|subject| subject.starts_with("Approval needed:"))
            && plain.contains(&expected_link)
            && html.contains(&expected_link),
        &format!(
            "emailed approver with tenant sender and direct link {expected_link} (from={from_matches} to={to_approver} not_preparer={not_to_preparer})"
        ),
    )?;

    // An approver whose role is bound to the request's company, while their
    // last desk is in another, is still emailed.
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,7,1) ON CONFLICT DO NOTHING;
                 DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=7;
                 INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,7,1,1);
                 INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'reference.approval.view');
                 INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,7,'admin.company.tenant-wide.manage',true),(1,7,'companies.update',true);
                 UPDATE users SET last_desk_id=(SELECT id FROM user_desks WHERE tenant_id=1 AND user_id=7 AND company_id=2) WHERE tenant_id=1 AND id=7",
            )
            .await?;
    }
    db.release();
    let before_bound = existing();
    let req_bound = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                preparer.mutation_context("reference.approval.submitted"),
            )
            .await?;
        let req_id = engine
            .submit_approval_in(
                &mut tx,
                &preparer,
                super::APPROVAL_CASE.key,
                18,
                "reference:18:company-bound",
                None,
            )
            .await?;
        tx.commit().await?;
        req_id
    };
    db.release();
    let bound_link = format!("{origin}/workflow/approvals/{req_bound}");
    let started = Instant::now();
    let mut bound_mailed = false;
    while !bound_mailed && started.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        bound_mailed = mailbox
            .entries()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| !before_bound.contains(&entry.id))
            .any(|entry| {
                mailbox.read(&entry.id).is_ok_and(|raw| {
                    bilibi_mail::parse(raw.as_bytes(), &bilibi_mail::ParseLimits::default())
                        .is_ok_and(|mail| {
                            raw.contains(&bound_link)
                                && mail
                                    .to
                                    .iter()
                                    .any(|addr| addr.email == "contractor@example.test")
                        })
                })
            });
    }
    check(
        bound_mailed,
        &format!("an approver bound to the request's company is emailed for {req_bound}"),
    )?;

    // 4. Per-account opt-out through the page/agent contract suppresses email for record 17.
    let permit = contracts.permit("base/workflow.approval-pages", "email_preference");
    check(
        matches!(
            permit,
            bilibi_database::page_write::Permit::Contracts(ref keys)
                if keys.as_slice() == ["base.workflow.approvals.email_preference.set"]
        ),
        "approval page declares email_preference write contract",
    )?;
    let updated = plans
        .submit(
            db,
            scope,
            &ProofAuthority(scope.clone()),
            &bilibi_base::agent_api::plans::PlannedOperation {
                key: "base.workflow.approvals.email_preference.set".into(),
                input: serde_json::json!({"mode": "off"}),
            },
        )
        .await
        .map_err(|_| Error::Internal)?;
    check(
        updated["result"]["mode"] == "off" && updated["result"]["effective"] == false,
        &format!("per-account opt-out saved: {updated}"),
    )?;
    // Impersonator cannot change another person's email preference.
    let impersonated = {
        let client = db.get().await?;
        authentication
            .authenticate_session(
                &**client,
                scope.tenant(),
                scope.user(),
                Some(1),
                None,
                String::new(),
            )
            .await?
    };
    db.release();
    let imp_denied = plans
        .submit(
            db,
            &impersonated,
            &ProofAuthority(impersonated.clone()),
            &bilibi_base::agent_api::plans::PlannedOperation {
                key: "base.workflow.approvals.email_preference.set".into(),
                input: serde_json::json!({"mode": "on"}),
            },
        )
        .await
        .is_err();
    check(
        imp_denied,
        "impersonator cannot change personal email preference",
    )?;

    let before_opt_out = existing();
    let req_opt_out = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                preparer.mutation_context("reference.approval.submitted"),
            )
            .await?;
        let req_id = engine
            .submit_approval_in(
                &mut tx,
                &preparer,
                super::APPROVAL_CASE.key,
                17,
                "reference:17:email-opt-out",
                None,
            )
            .await?;
        tx.commit().await?;
        req_id
    };
    db.release();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let opt_out_link = format!("{origin}/workflow/approvals/{req_opt_out}");
    let opt_out_mailed = mailbox
        .entries()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !before_opt_out.contains(&entry.id))
        .any(|entry| {
            mailbox.read(&entry.id).is_ok_and(|content| {
                content.contains(&opt_out_link)
                    && bilibi_mail::parse(content.as_bytes(), &bilibi_mail::ParseLimits::default())
                        .is_ok_and(|mail| {
                            mail.to
                                .iter()
                                .any(|addr| addr.email.eq_ignore_ascii_case(&scope.email))
                        })
            })
        });
    check(
        !opt_out_mailed,
        &format!("per-account opt-out suppressed email for request {req_opt_out}"),
    )?;
    // Restore default preference.
    plans
        .submit(
            db,
            scope,
            &ProofAuthority(scope.clone()),
            &bilibi_base::agent_api::plans::PlannedOperation {
                key: "base.workflow.approvals.email_preference.set".into(),
                input: serde_json::json!({"mode": "default"}),
            },
        )
        .await
        .map_err(|_| Error::Internal)?;

    // 5. Verify existing guards still hold when acting on the emailed request.
    let detail = engine.approval_detail(db, scope, req_on).await?;
    let seat = detail.seats.first().cloned().ok_or(Error::NotFound)?;
    let stage = detail.request.stages[detail.request.stage_index]
        .key
        .clone();
    // Self-approval refusal: preparer cannot decide.
    let mut self_vote = bilibi_workflow::ActionRequest::new(
        "reference.approval.decide",
        format!("email-self:{req_on}"),
        detail.subject_version,
    );
    self_vote.payload = serde_json::json!({
        "request": req_on,
        "version": detail.request.version,
        "stage": stage,
        "seat": seat,
        "routing_version": detail.request.routing_version,
        "approve": true,
        "reason": "Self approval attempt",
        "input": {}
    });
    let self_refused = matches!(
        engine
            .execute_action(db, &preparer, "reference.record", 16, self_vote)
            .await,
        Err(Error::Forbidden)
    );
    check(self_refused, "preparer self-approval is refused")?;

    // Required rejection reason: blank reason is refused.
    let mut blank_reject = bilibi_workflow::ActionRequest::new(
        "reference.approval.decide",
        format!("email-blank-reject:{req_on}"),
        detail.subject_version,
    );
    blank_reject.payload = serde_json::json!({
        "request": req_on,
        "version": detail.request.version,
        "stage": stage,
        "seat": seat,
        "routing_version": detail.request.routing_version,
        "approve": false,
        "reason": "   ",
        "input": {}
    });
    let blank_refused = matches!(
        engine
            .execute_action(db, scope, "reference.record", 16, blank_reject)
            .await,
        Err(Error::Invalid)
    );
    check(blank_refused, "blank rejection reason is refused")?;

    // Valid rejection with reason succeeds and records audit trail.
    let mut reject = bilibi_workflow::ActionRequest::new(
        "reference.approval.decide",
        format!("email-reject:{req_on}"),
        detail.subject_version,
    );
    reject.payload = serde_json::json!({
        "request": req_on,
        "version": detail.request.version,
        "stage": stage,
        "seat": seat,
        "routing_version": detail.request.routing_version,
        "approve": false,
        "reason": "Missing supporting quote",
        "input": {}
    });
    engine
        .execute_action(db, scope, "reference.record", 16, reject.clone())
        .await?;
    let replay = engine
        .execute_action(db, scope, "reference.record", 16, reject)
        .await?;
    check(
        replay.replayed,
        "repeating the rejection replays the decision",
    )?;
    requester_notice(db, &preparer, 16, "Rejected").await?;
    let history = engine.approval_history(db, scope, req_on, 0, 50).await?;
    check(
        history.request.state == "rejected"
            && history.events.iter().any(|event| {
                event["event"] == "decision" && event["detail"]["state"] == "rejected"
            }),
        &format!("emailed request {req_on} rejected with reason and recorded in history"),
    )?;
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                scope.mutation_context("reference.approval.email_cleanup"),
            )
            .await?;
        settings
            .delete(
                &mut tx,
                scope,
                bilibi_base::settings::Target::Tenant,
                bilibi_workflow::EMAIL_NOTIFICATIONS,
            )
            .await?;
        tx.commit().await?;
    }
    db.release();
    Ok(())
}
