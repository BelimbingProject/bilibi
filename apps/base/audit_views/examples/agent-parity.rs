//! Audit page and reviewed-write parity on a disposable migrated database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_authz::grants::{Direct, Grants};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Error;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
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
async fn page(
    contracts: &PageContracts,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    token: &str,
    service: &'static str,
    event: &'static str,
    key: &'static str,
    input: Value,
) -> Outcome<Value> {
    Ok(contracts
        .submit(
            db,
            &Call {
                scope,
                credential: token,
                service,
                event,
                contract: key,
            },
            input,
        )
        .await?)
}
async fn reviewed(
    plans: &Plans,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    authority: &AgentAuthority<'_>,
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
    db.get().await?.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,$1) ON CONFLICT(singleton) DO UPDATE SET tenant_id=excluded.tenant_id", &[&admin.tenant()]).await?;
    db.release();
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
        access: &access,
        claims,
    };
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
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
    let unchanged: bool = db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(m.is_retained,a.is_retained)
         FROM base_audit_actions a LEFT JOIN base_audit_action_metadata m
         ON m.partition_month=a.partition_month AND m.action_id=a.id
         WHERE a.tenant_id=$1 AND a.id=$2",
            &[&admin.tenant(), &ids[1]],
        )
        .await?
        .get(0);
    db.release();
    check(
        "release refuses the revoked capability and leaves retention set",
        matches!(denied_release, Err(bilibi_agent_api::Error::PlanRejected(results))
            if results[0]["error"]["code"] == "missing_capability")
            && unchanged,
    )?;
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.manage",
            None,
        )
        .await?;
    const REMOVE_PARTITION: &str = "base.audit_views.partition.remove";
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let settings = app
        .services
        .get::<bilibi_settings::Settings>("base/settings.store")?;
    let month = "2019-01-01";
    {
        let mut client = bilibi_walkthrough_fixture::checking().await?;
        client
            .execute(
                "SELECT base_audit_create_partition('actions',$1::text::date)",
                &[&month],
            )
            .await?;
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("walkthrough.partition.settings"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &admin,
                bilibi_settings::Target::Global,
                bilibi_audit_views::RETENTION_DAYS,
                json!(30),
            )
            .await?;
        tx.commit().await?;
    }
    let mixed = [
        PlannedOperation {
            key: RETAIN.into(),
            input: json!({"id":ids[1],"retained":false}),
        },
        PlannedOperation {
            key: REMOVE_PARTITION.into(),
            input: json!({"ledger":"actions","month":month,"reason":"Expired evidence month"}),
        },
    ];
    check(
        "mixed Audit plan is valid",
        plans.preview(&mut db, &authority, &mixed).await?["valid"] == true,
    )?;
    plans.commit(&mut db, &agent, &authority, &mixed).await?;
    let grouped_events: Vec<String> = db
        .get()
        .await?
        .query(
            "SELECT event FROM base_audit_actions WHERE tenant_id=$1 AND event=ANY($2) ORDER BY id",
            &[&admin.tenant(), &&[RETAIN, REMOVE_PARTITION][..]],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    db.release();
    check(
        "the stale retain click adds no history and both mixed writes keep their event",
        grouped_events == [RETAIN, RETAIN, RETAIN, REMOVE_PARTITION],
    )?;

    let denied_verify = [PlannedOperation {
        key: VERIFY.into(),
        input: json!({}),
    }];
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
        .set_direct(&mut db, &admin, admin.user(), "admin.audit.log.list", None)
        .await?;
    let first = page(
        &contracts,
        &mut db,
        &admin,
        &login.token,
        "base/audit_views.integrity",
        "verify",
        VERIFY,
        json!({}),
    )
    .await?;
    let first_id = first["result"]["id"]
        .as_i64()
        .ok_or("missing verification id")?;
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
    let second = reviewed(&plans, &mut db, &agent, &authority, VERIFY, json!({})).await?;
    let second_id = second["results"][0]["result"]["result"]["id"]
        .as_i64()
        .filter(|id| *id != first_id)
        .ok_or("missing new verification id")?;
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
    let events: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event=$2",
            &[&admin.tenant(), &VERIFY],
        )
        .await?
        .get(0);
    check(
        "page and reviewed verification record the same action",
        events == 2,
    )?;
    println!("Audit parity walkthrough complete.");
    Ok(())
}
