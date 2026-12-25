//! Audit page and reviewed-write parity on a disposable migrated database.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::grants::{Direct, Grants};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Error;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
#[derive(Clone)]
struct AgentAuthority {
    access: Arc<AgentAccess>,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "audit-parity", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}
fn check(label: &str, condition: bool) -> Outcome {
    println!("{label}: {}", if condition { "ok" } else { "FAILED" });
    if condition {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}
async fn reviewed(
    plans: &Plans,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    authority: &AgentAuthority,
    key: &str,
    input: Value,
) -> Outcome<Value> {
    let ops = [PlannedOperation {
        key: key.into(),
        input,
    }];
    plans.preview(db, authority, &ops).await?;
    Ok(plans.commit(db, scope, authority, &ops).await?)
}
async fn check_verification_job(
    db: &mut bilibi_database::Db,
    scope: &Scope,
    id: i64,
    label: &str,
) -> Outcome {
    let jobs = db
        .get()
        .await?
        .query(
            "SELECT actor_kind, actor_id, state FROM base_queue_jobs
         WHERE tenant_id=$1 AND worker_id='base/audit-views-verify' AND args=$2",
            &[&scope.tenant(), &json!({"verification":id})],
        )
        .await?;
    db.release();
    check(
        label,
        jobs.len() == 1
            && jobs[0].get::<_, &str>(0) == "user"
            && jobs[0].get::<_, i64>(1) == scope.user()
            && jobs[0].get::<_, &str>(2) == "available",
    )
}
const NO_PERMISSION: &str = "You do not have permission to verify the audit log.";
const IMPERSONATING: &str = "A verification cannot be started while acting as someone else.";
async fn retained(db: &bilibi_database::Db, scope: &Scope, id: i64) -> Outcome<bool> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(m.is_retained,a.is_retained)
         FROM base_audit_actions a LEFT JOIN base_audit_action_metadata m
         ON m.partition_month=a.partition_month AND m.action_id=a.id
         WHERE a.tenant_id=$1 AND a.id=$2",
            &[&scope.tenant(), &id],
        )
        .await?
        .get(0))
}
/// Two actions of this tenant that nothing has retained, newest first.
async fn unretained(db: &bilibi_database::Db, scope: &Scope) -> Outcome<Vec<i64>> {
    let ids: Vec<i64> = db
        .get()
        .await?
        .query(
            "SELECT a.id FROM base_audit_actions a LEFT JOIN base_audit_action_metadata m
         ON m.partition_month=a.partition_month AND m.action_id=a.id
         WHERE a.tenant_id=$1 AND NOT COALESCE(m.is_retained,a.is_retained)
         ORDER BY a.id DESC LIMIT 2",
            &[&scope.tenant()],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if ids.len() == 2 {
        Ok(ids)
    } else {
        Err("two unretained audit actions are needed".into())
    }
}
async fn verify_click(
    page: &mut Box<dyn bilibi_ui::page::LiveState<Scope, Error>>,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    credential: &str,
) -> Outcome<String> {
    Ok(page
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(&json!({"type":"verify"})),
        })
        .await?
        .html)
}
/// Waits until `count` sessions other than `blocker` wait on a lock.
async fn lock_waits(db: &bilibi_database::Db, blocker: i32, count: i64) -> Outcome {
    for _ in 0..200 {
        let waiting: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
             WHERE datname=current_database() AND wait_event_type='Lock' AND pid<>$1",
                &[&blocker],
            )
            .await?
            .get(0);
        if waiting >= count {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err("the plans never waited on the held actions".into())
}
type Committed = Result<Value, bilibi_agent_api::Error>;
/// Commits two plans at once while another transaction holds `held`: the
/// first plan waits on it, then the second, and only then is it released, so
/// both plans take their locks together. Each holder is its own task, as each
/// opens its own unit of work.
async fn race(
    pool: &bilibi_database_pool::Pool,
    db: &bilibi_database::Db,
    plans: &Arc<Plans>,
    (scope, authority): (&Scope, &AgentAuthority),
    held: &[i64],
    [first, second]: [Vec<PlannedOperation>; 2],
) -> Outcome<(Committed, Committed)> {
    let (locked, pid) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let (mut blocker, tenant, held) = (pool.open(), scope.tenant(), held.to_vec());
    let holder = tokio::spawn(async move {
        let client = blocker.get_mut().await?;
        let pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = client.transaction().await?;
        hold.query(
            "SELECT 1 FROM base_audit_actions WHERE tenant_id=$1 AND id=ANY($2) FOR UPDATE",
            &[&tenant, &held],
        )
        .await?;
        let _ = locked.send(pid);
        let _ = released.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let commit = |operations: Vec<PlannedOperation>| {
        let (mut unit, plans, scope, authority) =
            (pool.open(), plans.clone(), scope.clone(), authority.clone());
        tokio::spawn(async move {
            plans
                .commit(&mut unit, &scope, &authority, &operations)
                .await
        })
    };
    let pid = pid.await?;
    let first = commit(first);
    lock_waits(db, pid, 1).await?;
    let second = commit(second);
    lock_waits(db, pid, 2).await?;
    let _ = release.send(());
    holder.await??;
    Ok((first.await?, second.await?))
}
/// Refused because the other plan changed the same records first, not
/// aborted by a deadlock.
fn stale(result: &Committed) -> bool {
    let refused = matches!(
        result,
        Err(bilibi_agent_api::Error::Backend(Error::Conflict))
    );
    if !refused {
        println!("  refused with {result:?}");
    }
    refused
}
#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_AUDIT_FIXTURE").as_deref() != Ok("yes") {
        return Err(
            "Use a disposable migrated database and set BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    let app = bilibi_web::App::new(&pool, "https://ai-parity-c.localhost")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(&mut db).await?;
    let login = app
        .user
        .login(
            &mut db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(&db, &login.token).await?;
    let restorer_login = app
        .user
        .login(&mut db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let restorer = app.security.guard(&db, &restorer_login.token).await?;
    let operator = bilibi_tenancy::platform_operator(&**db.get().await?).await?;
    db.release();
    check(
        "the installed fixture makes admin's tenant the platform operator",
        operator.is_some_and(|tenant| tenant.id == admin.tenant() && tenant.is_platform_operator),
    )?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(&db, CLIENT_ID, "Audit parity walkthrough")
        .await?;
    access
        .decide(&mut db, &admin, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    db.release();
    let tokens = access
        .exchange(&mut db, CLIENT_ID, &device.device_code)
        .await?;
    let claims = access.authenticate(&db, &tokens.access_token, None).await?;
    let agent = access.seal(&mut db, &claims, "audit-parity", None).await?;
    let authority = AgentAuthority {
        access: access.clone(),
        claims,
    };
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    const RETAIN: &str = "base.audit_views.action.retention";
    const VERIFY: &str = "base.audit_views.integrity.verify";
    let ids: Vec<i64> = db.get().await?.query("SELECT id FROM base_audit_actions WHERE tenant_id=$1 AND NOT is_retained ORDER BY id DESC LIMIT 2", &[&admin.tenant()]).await?.iter().map(|row| row.get(0)).collect();
    db.release();
    check("two audit actions available", ids.len() == 2)?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/audit_views.pages")?;
    let mut actions = pages
        .0
        .mount(PageRequest {
            db: &mut db,
            operation: "actions",
            scope: Some(&admin),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing Audit actions page")?;
    actions
        .update(LiveRequest {
            db: &mut db,
            scope: &admin,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    actions
        .update(LiveRequest {
            db: &mut db,
            scope: &admin,
            credential: &login.token,
            input: LiveInput::Params(&[("result".into(), "retained".into())].into()),
        })
        .await?;
    let click = json!({"type":"toggle_retain","id":ids[0].to_string(),"retained":"true"});
    for _ in 0..2 {
        actions
            .update(LiveRequest {
                db: &mut db,
                scope: &admin,
                credential: &login.token,
                input: LiveInput::Event(&click),
            })
            .await?;
    }
    check(
        "a click and its stale replay leave the action retained",
        retained(&db, &admin, ids[0]).await?,
    )?;
    reviewed(
        &plans,
        &mut db,
        &agent,
        &authority,
        RETAIN,
        json!({"id":ids[1],"retained":true}),
    )
    .await?;
    let changes = db.get().await?.query("SELECT old_values,new_values FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='audit_action_retention' AND auditable_id::bigint=ANY($2) ORDER BY id", &[&admin.tenant(), &ids]).await?;
    check(
        "page and reviewed retention have the same history",
        changes.len() == 2
            && changes.iter().all(|row| {
                row.get::<_, Value>(0) == json!({"is_retained":false})
                    && row.get::<_, Value>(1) == json!({"is_retained":true})
            }),
    )?;
    let events: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event=$2",
            &[&admin.tenant(), &RETAIN],
        )
        .await?
        .get(0);
    check(
        "page and reviewed retention record the same action",
        events == 2,
    )?;
    db.release();
    let denied = [PlannedOperation {
        key: RETAIN.into(),
        input: json!({"id":ids[1],"retained":false}),
    }];
    check(
        "release is valid before permission is revoked",
        plans.preview(&mut db, &authority, &denied).await?["valid"] == true,
    )?;
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.manage",
            Some(Direct::Deny),
        )
        .await?;
    let denied_release = plans.commit(&mut db, &agent, &authority, &denied).await;
    let unchanged = retained(&db, &admin, ids[1]).await?;
    check(
        "release refuses the revoked capability and leaves retention set",
        matches!(denied_release, Err(bilibi_agent_api::Error::PlanRejected(results))
            if results[0]["error"]["code"] == "missing_capability")
            && unchanged,
    )?;
    grants
        .set_direct(
            &mut db,
            &restorer,
            admin.user(),
            "admin.audit.log.manage",
            None,
        )
        .await?;
    const REMOVE_PARTITION: &str = "base.audit_views.partition.remove";
    let partition = PlannedOperation {
        key: REMOVE_PARTITION.into(),
        input: json!({"ledger":"actions","month":"2019-01-01","reason":"Expired evidence month"}),
    };
    let other_owner = PlannedOperation {
        key: "core.company.relationship_role.create".into(),
        input: json!({"code":"audit_walkthrough","name":"Agent","inverse_name":"Principal"}),
    };
    let denied_verify = [PlannedOperation {
        key: VERIFY.into(),
        input: json!({}),
    }];
    for (restricted, other) in [
        (&partition, &denied[0]),
        (&partition, &denied_verify[0]),
        (&partition, &other_owner),
        (&denied[0], &other_owner),
        (&denied_verify[0], &other_owner),
    ] {
        for operations in [
            [restricted.clone(), other.clone()],
            [other.clone(), restricted.clone()],
        ] {
            for result in [
                plans.preview(&mut db, &authority, &operations).await,
                plans.commit(&mut db, &agent, &authority, &operations).await,
            ] {
                check(
                    &format!(
                        "{} and {} require separate plans",
                        restricted.key, other.key
                    ),
                    matches!(result, Err(bilibi_agent_api::Error::InvalidInput(fields))
                    if fields.get("operations").is_some_and(|messages| messages.iter().any(
                        |message| message.contains(&restricted.key) && message.contains("separate plan")
                    ))),
                )?;
            }
        }
    }
    let preview = plans.preview(&mut db, &authority, &[partition]).await?;
    check(
        "standalone partition removal needs no desk (ADR 19): its owner answers, refusing without a retention period",
        preview["valid"] == false
            && preview["results"][0]["error"]["code"] == "invalid_input"
            && preview["results"][0]["error"]["message"].is_string()
            && preview["results"][0]["next"].is_string(),
    )?;

    check(
        "verification is valid before permission is revoked",
        plans.preview(&mut db, &authority, &denied_verify).await?["valid"] == true,
    )?;
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.list",
            Some(Direct::Deny),
        )
        .await?;
    let refused = plans.preview(&mut db, &authority, &denied_verify).await?;
    let denied_start = plans
        .commit(&mut db, &agent, &authority, &denied_verify)
        .await;
    let unchanged: bool = db
        .get()
        .await?
        .query_one(
            "SELECT NOT EXISTS (SELECT FROM base_audit_verifications WHERE tenant_id=$1)
            AND NOT EXISTS (SELECT FROM base_queue_jobs
                            WHERE tenant_id=$1 AND worker_id='base/audit-views-verify')",
            &[&admin.tenant()],
        )
        .await?
        .get(0);
    db.release();
    check(
        "verification refuses the revoked capability and creates neither a run nor a job",
        refused["valid"] == false
            && refused["results"][0]["error"]["code"] == "missing_capability"
            && matches!(denied_start, Err(bilibi_agent_api::Error::PlanRejected(results))
                if results[0]["error"]["code"] == "missing_capability")
            && unchanged,
    )?;
    grants
        .set_direct(
            &mut db,
            &restorer,
            admin.user(),
            "admin.audit.log.list",
            None,
        )
        .await?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/audit_views.integrity")?;
    let mut integrity = pages
        .0
        .mount(PageRequest {
            db: &mut db,
            operation: "integrity",
            scope: Some(&admin),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing Audit integrity page")?;
    integrity
        .update(LiveRequest {
            db: &mut db,
            scope: &admin,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"verify"})),
        })
        .await?;
    let first = bilibi_audit::latest_verification(&**db.get().await?)
        .await?
        .ok_or("Verify click did not create a run")?;
    check(
        "Verify click starts a run for the operator",
        first.running() && first.requested_by == admin.user(),
    )?;
    let first_id = first.id;
    check_verification_job(
        &mut db,
        &admin,
        first_id,
        "page queues verification for its requesting operator",
    )
    .await?;
    let who =
        bilibi_audit::Attribution::from_context(&admin.mutation_context("audit.chain.verify"))?;
    {
        let client = db.get_mut().await?;
        while bilibi_audit::advance_verification(client, first_id, &who)
            .await?
            .running()
        {}
    }
    db.release();
    let audit_plan = [denied[0].clone(), denied_verify[0].clone()];
    check(
        "retention and verification can be reviewed together",
        plans.preview(&mut db, &authority, &audit_plan).await?["valid"] == true,
    )?;
    let second = plans
        .commit(&mut db, &agent, &authority, &audit_plan)
        .await?;
    let second_id = second["results"][1]["result"]["result"]["id"]
        .as_i64()
        .filter(|id| *id != first_id)
        .ok_or("missing new verification id")?;
    check(
        "the combined plan releases the action",
        !retained(&db, &admin, ids[1]).await?,
    )?;
    let owned = db.get().await?.query_opt("SELECT tenant_id,requested_by FROM base_audit_verifications WHERE id=$1 AND state='running'", &[&second_id]).await?;
    db.release();
    check(
        "the combined plan's verification is owned by its requesting operator",
        owned.is_some_and(|row| {
            row.get::<_, i64>(0) == agent.tenant() && row.get::<_, i64>(1) == agent.user()
        }),
    )?;
    check_verification_job(
        &mut db,
        &agent,
        second_id,
        "reviewed write queues verification for its requesting operator",
    )
    .await?;
    let count: i64 = db.get().await?.query_one("SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='base/audit.verification' AND new_values->>'state'='running'", &[&admin.tenant()]).await?.get(0);
    check(
        "page and reviewed verification each record a start",
        count == 2,
    )?;
    let events: Vec<String> = db
        .get()
        .await?
        .query(
            "SELECT event FROM base_audit_actions WHERE tenant_id=$1 AND event=ANY($2) ORDER BY id",
            &[&admin.tenant(), &&[RETAIN, VERIFY][..]],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    check(
        "the page and the combined Audit plan record each operation's event",
        events == [RETAIN, RETAIN, VERIFY, RETAIN, VERIFY],
    )?;
    let running = plans.preview(&mut db, &authority, &denied_verify).await?;
    check(
        "a verification start is refused in review while one is running",
        running["valid"] == false
            && running["results"][0]["error"]
                == json!({"code":"rejected","reason":"record_changed"}),
    )?;
    check(
        "Verify click while a verification runs says it is already running",
        verify_click(&mut integrity, &mut db, &admin, &login.token)
            .await?
            .contains("A verification is already running."),
    )?;
    {
        let client = db.get_mut().await?;
        while bilibi_audit::advance_verification(client, second_id, &who)
            .await?
            .running()
        {}
    }
    db.release();
    let twice = plans
        .preview(
            &mut db,
            &authority,
            &[denied_verify[0].clone(), denied_verify[0].clone()],
        )
        .await?;
    check(
        "a plan that starts two verifications is refused in review",
        twice["valid"] == false
            && twice["results"][0]["valid"] == true
            && twice["results"][1]["error"]["code"] == "invalid_input",
    )?;
    let repeat = PlannedOperation {
        key: RETAIN.into(),
        input: json!({"id":ids[1],"retained":true}),
    };
    let repeated = plans
        .preview(&mut db, &authority, &[repeat.clone(), repeat])
        .await?;
    check(
        "a plan that changes one action's retention twice is refused in review",
        repeated["valid"] == false
            && repeated["results"][0]["valid"] == true
            && repeated["results"][1]["error"]["code"] == "invalid_input",
    )?;
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.list",
            Some(Direct::Deny),
        )
        .await?;
    let refused = verify_click(&mut integrity, &mut db, &admin, &login.token).await?;
    grants
        .set_direct(
            &mut db,
            &restorer,
            admin.user(),
            "admin.audit.log.list",
            None,
        )
        .await?;
    check(
        "Verify click without permission says so, not impersonation",
        refused.contains(NO_PERMISSION) && !refused.contains(IMPERSONATING),
    )?;
    let fresh = unretained(&db, &admin).await?;
    let (low, high) = (fresh[0].min(fresh[1]), fresh[0].max(fresh[1]));
    let retain = |id: i64| PlannedOperation {
        key: RETAIN.into(),
        input: json!({"id":id,"retained":true}),
    };
    let (first, second) = race(
        &pool,
        &db,
        &plans,
        (&agent, &authority),
        &[low, high],
        [
            vec![retain(low), retain(high)],
            vec![retain(high), retain(low)],
        ],
    )
    .await?;
    check(
        "plans retaining the same actions in opposite orders do not deadlock",
        first.is_ok() && stale(&second),
    )?;
    check(
        "the plan that committed retained both actions",
        retained(&db, &admin, low).await? && retained(&db, &admin, high).await?,
    )?;
    let action = unretained(&db, &admin).await?[0];
    let (first, second) = race(
        &pool,
        &db,
        &plans,
        (&agent, &authority),
        &[action],
        [
            vec![retain(action), denied_verify[0].clone()],
            vec![denied_verify[0].clone(), retain(action)],
        ],
    )
    .await?;
    check(
        "plans combining retention and verification in opposite orders do not deadlock",
        first.is_ok() && stale(&second),
    )?;
    let viewer = app
        .user
        .login(
            &mut db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer = app.security.guard(&db, &viewer.token).await?.user();
    app.user
        .impersonate(
            &mut db,
            &login.token,
            &login.csrf,
            viewer,
            &bilibi_audit::RequestInfo::default(),
        )
        .await?;
    let impersonated = app.security.guard(&db, &login.token).await?;
    check(
        "the operator is acting as someone else",
        impersonated.impersonator().is_some(),
    )?;
    let refused = verify_click(&mut integrity, &mut db, &impersonated, &login.token).await?;
    check(
        "Verify click while acting as someone else says so",
        refused.contains(IMPERSONATING) && !refused.contains(NO_PERMISSION),
    )?;
    println!("Audit parity walkthrough complete.");
    Ok(())
}
