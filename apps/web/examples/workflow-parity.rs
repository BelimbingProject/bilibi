//! Disposable proof that the reference page and AI Connect share Workflow actions.
#[path = "../../base/workflow/examples/reference/mod.rs"]
#[expect(
    dead_code,
    reason = "the reference owner is shared by several walkthroughs"
)]
mod reference;
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_workflow::Engine;
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Failure = Box<dyn std::error::Error>;
struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for Agent<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "Workflow parity", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => bilibi_database::Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}
#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_DISPOSABLE_WORKFLOW_DEMO").as_deref() != Ok("yes") {
        return Err("Use a disposable database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db: &mut Db = &mut unit;
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost".into());
    let app = bilibi_web::App::new(&pool, &origin)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    println!("Signing in fixture admin");
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let engine = app.services.get::<Engine>("base/workflow.engine")?;
    println!("Initializing reference workflow");
    engine.initialize(db, &scope).await?;
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO workflow_reference_records(id,tenant_id) VALUES(1,1),(2,1),(3,1)",
            &[],
        )
        .await?;
    if std::env::var("BILIBI_WORKFLOW_PARITY_SERVE").as_deref() == Ok("yes") {
        let listener = tokio::net::TcpListener::bind(std::env::var("BIND_ADDR")?).await?;
        println!("Workflow reference listening at {origin}/workflow/reference/1");
        db.release();
        axum::serve(listener, bilibi_web::staff_router(app)).await?;
        return Ok(());
    }
    println!("Opening reference page");
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/workflow.pages")?;
    let path = HashMap::from([("id".into(), "1".into())]);
    let mut page = pages
        .0
        .mount(PageRequest {
            db,
            operation: "reference",
            scope: Some(&scope),
            path: &path,
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("page missing")?;
    let html = page
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    let key = html
        .split("name=\"idempotency_key\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("action key missing")?;
    let event = json!({"type":"execute","action":"reference.acknowledge","idempotency_key":key});
    let result = page
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&event),
        })
        .await?;
    if !result.html.contains("Action completed.") {
        return Err("browser action failed".into());
    }
    println!("Connecting AI");
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, CLIENT_ID, "Workflow parity")
        .await?;
    access
        .decide(db, &scope, &device.user_code, Decision::Approve)
        .await?;
    tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let agent_scope = access.seal(db, &claims, "Workflow parity", None).await?;
    let agent = Agent {
        access: &access,
        claims,
    };
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    println!("Reading AI actions");
    let offered = registry
        .read(
            db,
            &agent_scope,
            "base.workflow.reference.actions",
            &json!({"id":2}),
        )
        .await?;
    if offered["result"]["subject_version"] != 0 {
        return Err("AI read failed".into());
    }
    let op = [PlannedOperation {
        key: "base.workflow.reference.execute".into(),
        input: json!({"id":2,"request":{"action_key":"reference.acknowledge","idempotency_key":"workflow-parity-ai","expected_subject_version":0}}),
    }];
    println!("Previewing AI action");
    let preview = plans.preview(db, &agent, &op).await?;
    if preview["valid"] != true {
        return Err(format!("AI preview failed: {preview}").into());
    }
    println!("Committing AI action");
    plans.commit(db, &agent_scope, &agent, &op).await?;
    println!("Previewing retry");
    let replay = plans.preview(db, &agent, &op).await?;
    if replay["valid"] != true {
        return Err(format!("retry preview failed: {replay}").into());
    }
    println!("Committing retry");
    plans.commit(db, &agent_scope, &agent, &op).await?;
    let client = db.get().await?;
    let rows = client.query("SELECT id,version,action_count FROM workflow_reference_records WHERE tenant_id=1 AND id IN (1,2) ORDER BY id", &[]).await?;
    if rows.len() != 2
        || rows
            .iter()
            .any(|r| r.get::<_, i64>(1) != 1 || r.get::<_, i32>(2) != 1)
    {
        return Err("results differ".into());
    }
    let count:i64 = client.query_one("SELECT count(*) FROM base_workflow_human_action_requests WHERE tenant_id=1 AND subject_id IN (1,2) AND completed_at IS NOT NULL", &[]).await?.get(0);
    if count != 2 {
        return Err("request history differs".into());
    }
    let audit = client.query("SELECT auditable_id,old_values,new_values FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='reference.human_action' AND auditable_id IN ('1','2') ORDER BY auditable_id", &[]).await?;
    if audit.len() != 2
        || audit[0].get::<_, serde_json::Value>(1) != audit[1].get::<_, serde_json::Value>(1)
        || audit[0].get::<_, serde_json::Value>(2) != audit[1].get::<_, serde_json::Value>(2)
    {
        return Err("audit history differs".into());
    }
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,'companies.update',false,'all')", &[&scope.tenant(),&scope.user()]).await?;
    let denied = [PlannedOperation {
        key: "base.workflow.reference.execute".into(),
        input: json!({"id":3,"request":{"action_key":"reference.acknowledge","idempotency_key":"workflow-parity-denied","expected_subject_version":0}}),
    }];
    if plans.preview(db, &agent, &denied).await?["valid"] != false {
        return Err("permission refusal failed".into());
    }
    println!("PASS browser and AI actions, request history, retry and permission refusal");
    Ok(())
}
