//! Disposable-database walkthrough for `base/schedule_agent` and `base/authz_agent`
//! automation access over MCP (`read`, `plan`, `commit`) and `PageContracts`.
//! Never prints credentials or 2FA codes.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_base::{authz::grants::Grants, step_up::StepUp};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SCHEDULE_TASK: &str = "base/schedule.occurrence-retention";
const EACH_TENANT_TASK: &str = "core/activity.reminders";

struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "schedule-agent-walkthrough", None)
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

struct Connector<'a> {
    scope: &'a Scope,
    authority: &'a dyn PlanAuthority,
    registry: &'a Registry,
    plans: &'a Plans,
    step_up: &'a StepUp,
    reviews: &'a Reviews,
}
impl Connector<'_> {
    async fn raw_call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let result = mcp::dispatch(
            db,
            self.registry,
            self.plans,
            Some(Session {
                scope: self.scope,
                authority: self.authority,
                step_up: self.step_up,
                reviews: self.reviews,
                chat: None,
            }),
            &message,
        )
        .await;
        let Outcome::Reply(reply) = result else {
            return Err(format!("{name} did not return an MCP reply").into());
        };
        Ok(reply)
    }
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let reply = self.raw_call(db, name, arguments).await?;
        if reply["result"]["isError"] != false {
            return Err(format!("{name} refused: {}", reply["result"]["structuredContent"]).into());
        }
        Ok(reply["result"]["structuredContent"].clone())
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let answer = self
            .call(db, "read", json!({ "key": key, "input": input }))
            .await
            .map_err(|error| format!("{key}: {error}"))?;
        Ok(answer["result"].clone())
    }
    async fn plan(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "plan", json!({ "operations": operations }))
            .await
    }
    async fn commit(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "commit", json!({ "operations": operations }))
            .await
    }
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let ops = json!([{ "key": key, "input": input }]);
        let preview = self.plan(db, &ops).await?;
        if preview["valid"] != true {
            return Err(format!("{key} preview refused: {}", preview["results"]).into());
        }
        self.commit(db, &ops).await
    }
}

async fn connect_agent(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
    name: &str,
) -> Result<(Scope, Arc<AgentAccess>, AgentClaims)> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access.start_device(db, CLIENT_ID, name).await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let scope = access.seal(db, &claims, name, None).await?;
    Ok((scope, access, claims))
}

fn find_task<'a>(tasks: &'a Value, key: &str) -> Result<&'a Value> {
    tasks["tasks"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["key"] == key))
        .ok_or_else(|| format!("missing task {key}").into())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_SCHEDULE_AGENT_DEMO").as_deref() != Ok("yes") {
        return Err(
            "set BILIBI_DISPOSABLE_SCHEDULE_AGENT_DEMO=yes and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    {
        // Give user 5 (tenant 2 manager) a person + desk and tenant schedule/system-principal
        // capabilities for the tenant-admin part of this walkthrough.
        let client = db.get().await?;
        let person2: i64 = client
            .query_one(
                "INSERT INTO persons(tenant_id,code,name,kind) VALUES(2,'other_manager','Other Manager','human') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "UPDATE users SET person_id=$1 WHERE tenant_id=2 AND id=5",
                &[&person2],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,$1,100) ON CONFLICT DO NOTHING",
                &[&person2],
            )
            .await?;
        for cap in [
            bilibi_base::schedule::TENANT_VIEW,
            bilibi_base::schedule::TENANT_RUN,
            bilibi_base::schedule::TENANT_WORK,
            "admin.authz.system-principal.list",
            "admin.authz.system-principal.grant",
            "admin.authz.system-principal.revoke",
        ] {
            client
                .execute(
                    "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,true) \
                     ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
                    &[&cap],
                )
                .await?;
        }
    }

    let app = bilibi_web::App::new(&pool, "http://localhost:35582")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_base::step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;

    let (op_scope, op_access, op_claims) =
        connect_agent(db, &app, "ai@agent.my", "Schedule agent walkthrough").await?;
    let op_auth = AgentAuthority {
        access: &op_access,
        claims: op_claims,
    };
    let op = Connector {
        scope: &op_scope,
        authority: &op_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    println!("== 1. Operator reads (even before ai@agent.my holds a desk)");
    let tasks = op
        .read(db, bilibi_schedule_agent::TASK_LIST, json!({}))
        .await?;
    let initial = find_task(&tasks, SCHEDULE_TASK)?.clone();
    let initial_retention = op
        .read(db, bilibi_schedule_agent::RETENTION_READ, json!({}))
        .await?;
    let initial_runs = op
        .read(
            db,
            bilibi_schedule_agent::RUN_LIST,
            json!({ "page_size": 25 }),
        )
        .await?;
    println!(
        "found {} tasks; retention={} days; initial_runs_total={}",
        tasks["tasks"].as_array().map_or(0, Vec::len),
        initial_retention["days"],
        initial_runs["total"]
    );

    println!("== 2. Operator enable + stale fingerprint refusal");
    let missing = op
        .plan(
            db,
            &json!([{ "key": bilibi_schedule_agent::TASK_ENABLE, "input": { "key": SCHEDULE_TASK } }]),
        )
        .await?;
    assert_eq!(missing["valid"], false);
    let stale = op
        .plan(
            db,
            &json!([{
                "key": bilibi_schedule_agent::TASK_ENABLE,
                "input": { "key": SCHEDULE_TASK, "fingerprint": "0000" }
            }]),
        )
        .await?;
    assert_eq!(stale["valid"], false);
    assert_eq!(stale["results"][0]["error"]["reason"], "record_changed");
    assert_eq!(
        stale["results"][0]["error"]["current_revision"],
        initial["fingerprint"]
    );
    op.write(
        db,
        bilibi_schedule_agent::TASK_ENABLE,
        json!({ "key": SCHEDULE_TASK, "fingerprint": initial["fingerprint"] }),
    )
    .await?;

    println!(
        "== 3. Set time (Asia/Kuala_Lumpur) + stale version & invalid input refusals + reset time"
    );
    let bad_time = op
        .plan(
            db,
            &json!([{
                "key": bilibi_schedule_agent::TASK_SET_TIME,
                "input": {
                    "key": SCHEDULE_TASK,
                    "version": initial["timing_version"],
                    "time": "25:99",
                    "timezone": "Asia/Kuala_Lumpur"
                }
            }]),
        )
        .await?;
    assert_eq!(bad_time["valid"], false);
    op.write(
        db,
        bilibi_schedule_agent::TASK_SET_TIME,
        json!({
            "key": SCHEDULE_TASK,
            "version": initial["timing_version"],
            "time": "09:30",
            "timezone": "Asia/Kuala_Lumpur"
        }),
    )
    .await?;
    let stale_version = op
        .plan(
            db,
            &json!([{
                "key": bilibi_schedule_agent::TASK_SET_TIME,
                "input": {
                    "key": SCHEDULE_TASK,
                    "version": initial["timing_version"],
                    "time": "10:15",
                    "timezone": "Asia/Kuala_Lumpur"
                }
            }]),
        )
        .await?;
    assert_eq!(stale_version["valid"], false);
    assert_eq!(
        stale_version["results"][0]["error"]["reason"],
        "record_changed"
    );
    let updated_tasks = op
        .read(db, bilibi_schedule_agent::TASK_LIST, json!({}))
        .await?;
    let updated = find_task(&updated_tasks, SCHEDULE_TASK)?.clone();
    assert_eq!(
        stale_version["results"][0]["error"]["current_revision"],
        updated["timing_version"]
    );
    assert_eq!(updated["time_overridden"], true);
    assert_eq!(updated["timezone"], "Asia/Kuala_Lumpur");
    assert_eq!(updated["expression"], "30 9 * * *");
    op.write(
        db,
        bilibi_schedule_agent::TASK_RESET_TIME,
        json!({ "key": SCHEDULE_TASK, "version": updated["timing_version"] }),
    )
    .await?;

    println!("== 4. Pause (and idempotent repeat), refused run_now, resume, run_now, disable");
    let pause1 = op
        .write(
            db,
            bilibi_schedule_agent::TASK_PAUSE,
            json!({ "key": SCHEDULE_TASK }),
        )
        .await?;
    assert_eq!(pause1["results"][0]["result"]["result"]["changed"], true);
    let pause2 = op
        .write(
            db,
            bilibi_schedule_agent::TASK_PAUSE,
            json!({ "key": SCHEDULE_TASK }),
        )
        .await?;
    assert_eq!(pause2["results"][0]["result"]["result"]["changed"], false);
    let paused_run = op
        .plan(
            db,
            &json!([{
                "key": bilibi_schedule_agent::TASK_RUN_NOW,
                "input": { "key": SCHEDULE_TASK }
            }]),
        )
        .await?;
    assert_eq!(paused_run["valid"], false);
    op.write(
        db,
        bilibi_schedule_agent::TASK_RESUME,
        json!({ "key": SCHEDULE_TASK }),
    )
    .await?;
    let ran = op
        .write(
            db,
            bilibi_schedule_agent::TASK_RUN_NOW,
            json!({ "key": SCHEDULE_TASK }),
        )
        .await?;
    let job_id = ran["results"][0]["result"]["result"]["job_id"]
        .as_i64()
        .ok_or("missing job_id")?;
    println!("queued operator manual job_id={job_id}");
    op.write(
        db,
        bilibi_schedule_agent::TASK_DISABLE,
        json!({ "key": SCHEDULE_TASK }),
    )
    .await?;

    println!("== 5. Retention set via MCP and PageContracts");
    op.write(
        db,
        bilibi_schedule_agent::RETENTION_SET,
        json!({ "days": 45 }),
    )
    .await?;
    assert_eq!(
        op.read(db, bilibi_schedule_agent::RETENTION_READ, json!({}))
            .await?["days"],
        45
    );
    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin_scope = app.security.guard(db, &admin_login.token).await?;
    pages
        .submit(
            db,
            &Call {
                scope: &admin_scope,
                credential: &admin_login.token,
                service: "base/schedule_agent.pages",
                event: "save_retention",
                contract: bilibi_schedule_agent::RETENTION_SET,
            },
            json!({ "days": 90 }),
        )
        .await?;
    assert_eq!(
        op.read(db, bilibi_schedule_agent::RETENTION_READ, json!({}))
            .await?["days"],
        90
    );

    println!("== 6. Operator automation access & step-up enforcement in Staging");
    op.write(
        db,
        "base.authz_agent.automation_consent.set",
        json!({ "kind": "schedule", "granted": true }),
    )
    .await?;
    let principals = op
        .read(db, "base.authz_agent.system_principal.list", json!({}))
        .await?;
    let tenant_list_rule = principals["entries"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|r| {
                r["principal"] == "scheduler" && r["capability"] == "admin.tenancy.tenant.list"
            })
        })
        .and_then(|r| r["rule"].as_str())
        .ok_or("missing scheduler admin.tenancy.tenant.list entry")?
        .to_owned();
    op.write(
        db,
        "base.authz_agent.system_principal.set",
        json!({
            "principal": "scheduler",
            "capability": "admin.tenancy.tenant.list",
            "rule": "allow",
            "expected_rule": tenant_list_rule,
        }),
    )
    .await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "staging").await?;
    let step_up_reply = op
        .raw_call(
            db,
            "commit",
            json!({
                "operations": [{
                    "key": "base.authz_agent.automation_consent.set",
                    "input": { "kind": "schedule", "granted": false }
                }]
            }),
        )
        .await?;
    assert_eq!(step_up_reply["result"]["isError"], true);
    assert_eq!(
        step_up_reply["result"]["structuredContent"]["error"],
        "step_up_required"
    );
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    println!("== 7. Tenant admin (tenant 2) reads, consent, and tenant_task.run_now");
    let each = find_task(&tasks, EACH_TENANT_TASK)?.clone();
    op.write(
        db,
        bilibi_schedule_agent::TASK_ENABLE,
        json!({ "key": EACH_TENANT_TASK, "fingerprint": each["fingerprint"] }),
    )
    .await?;
    let (t2_scope, t2_access, t2_claims) = connect_agent(
        db,
        &app,
        "manager@other.example.test",
        "Tenant 2 schedule walkthrough",
    )
    .await?;
    let t2_auth = AgentAuthority {
        access: &t2_access,
        claims: t2_claims,
    };
    let t2 = Connector {
        scope: &t2_scope,
        authority: &t2_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };
    t2.write(
        db,
        "base.authz_agent.automation_consent.set",
        json!({ "kind": "schedule", "granted": true }),
    )
    .await?;
    let t2_tasks = t2
        .read(db, bilibi_schedule_agent::TENANT_TASK_LIST, json!({}))
        .await?;
    let t2_each = find_task(&t2_tasks, EACH_TENANT_TASK)?;
    assert_eq!(t2_each["tenants"]["granted"], true);
    assert!(t2_tasks["tasks"]
        .as_array()
        .is_some_and(|rows| rows.iter().all(|row| row["reach"] == "each_tenant")));
    let t2_ran = t2
        .write(
            db,
            bilibi_schedule_agent::TENANT_TASK_RUN_NOW,
            json!({ "key": EACH_TENANT_TASK }),
        )
        .await?;
    println!(
        "queued tenant-2 manual job_id={}",
        t2_ran["results"][0]["result"]["result"]["job_id"]
    );
    let t2_runs = t2
        .read(db, bilibi_schedule_agent::TENANT_RUN_LIST, json!({}))
        .await?;
    println!("tenant 2 run list total={}", t2_runs["total"]);

    // Operator tenant is refused on tenant_task.run_now; tenant 2 is refused on operator operations.
    let op_tenant_run = op
        .plan(
            db,
            &json!([{
                "key": bilibi_schedule_agent::TENANT_TASK_RUN_NOW,
                "input": { "key": EACH_TENANT_TASK }
            }]),
        )
        .await?;
    assert_eq!(op_tenant_run["valid"], false);
    let t2_forbidden = t2
        .raw_call(
            db,
            "read",
            json!({ "key": bilibi_schedule_agent::TASK_LIST, "input": {} }),
        )
        .await?;
    assert_eq!(t2_forbidden["result"]["isError"], true);

    println!("== 8. Audit mutation evidence");
    let rows = db
        .get()
        .await?
        .query(
            "SELECT tenant_id,actor_type,actor_id,auditable_type,new_values::text \
             FROM base_audit_mutations \
             WHERE auditable_type LIKE 'base/schedule.%' OR auditable_type='authz.system_principal' OR auditable_type='setting' \
             ORDER BY id",
            &[],
        )
        .await?;
    for row in rows {
        println!(
            "  audit tenant={} actor={}:{} type={} new={}",
            row.get::<_, i64>(0),
            row.get::<_, String>(1),
            row.get::<_, i64>(2),
            row.get::<_, String>(3),
            row.get::<_, String>(4),
        );
    }
    Ok(())
}
