//! Audit page and reviewed-write parity on a disposable migrated database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_authz::grants::{Direct, Grants};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Error;
use bilibi_tenancy::{ProofFuture, Scope};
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
    page(
        &contracts,
        &mut db,
        &admin,
        &login.token,
        "base/audit_views.pages",
        "toggle_retain",
        RETAIN,
        json!({"id":ids[0],"retained":true}),
    )
    .await?;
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
    plans.preview(&mut db, &authority, &denied).await?;
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "retention refuses a revoked permission after review",
        plans
            .commit(&mut db, &agent, &authority, &denied)
            .await
            .is_err(),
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
    reviewed(&plans, &mut db, &agent, &authority, VERIFY, json!({})).await?;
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
    db.release();
    grants
        .set_direct(
            &mut db,
            &admin,
            admin.user(),
            "admin.audit.log.list",
            Some(Direct::Deny),
        )
        .await?;
    let denied_verify = [PlannedOperation {
        key: VERIFY.into(),
        input: json!({}),
    }];
    check(
        "verification refuses a revoked permission",
        plans.preview(&mut db, &authority, &denied_verify).await?["valid"] == false,
    )?;
    println!("Audit parity walkthrough complete.");
    Ok(())
}
