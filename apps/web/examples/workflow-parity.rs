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
use bilibi_workflow::{AvailableActions, Engine, RunCommand, StartOptions};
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
async fn discover_actions(
    registry: &Registry,
    db: &mut Db,
    scope: &Scope,
    record: i64,
) -> Result<AvailableActions, Failure> {
    let answer = registry
        .read(
            db,
            scope,
            "base.workflow.reference.actions",
            &json!({"id":record}),
        )
        .await?;
    Ok(serde_json::from_value(answer["result"].clone())?)
}

async fn submit_page_action(
    pages: &PageService<Scope, bilibi_database::Error>,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    record_id: i64,
    action_key: &str,
    work_item_id: Option<i64>,
) -> Result<(), Failure> {
    let path = HashMap::from([("id".into(), record_id.to_string())]);
    let query = HashMap::new();
    let html = pages
        .0
        .render(PageRequest {
            db,
            operation: "reference",
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .html;
    let action = format!("name=\"action\" value=\"{action_key}\"");
    let work = work_item_id.map(|id| format!("name=\"work_item_id\" value=\"{id}\""));
    let key = html
        .split("<form ")
        .filter_map(|form| form.split_once("</form>").map(|(form, _)| form))
        .find(|form| form.contains(&action) && work.as_ref().is_none_or(|work| form.contains(work)))
        .and_then(|form| form.split_once("name=\"idempotency_key\" value=\""))
        .and_then(|(_, key)| key.split('"').next())
        .ok_or("action key missing")?;
    let event = json!({"type":"execute","action":action_key,"idempotency_key":key,"work_item_id":work_item_id});
    let submissions = if work_item_id.is_some() { 2 } else { 1 };
    for _ in 0..submissions {
        let mut page = pages
            .0
            .mount(PageRequest {
                db,
                operation: "reference",
                scope: Some(scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("page missing")?;
        let result = page
            .update(LiveRequest {
                db,
                scope,
                credential,
                input: LiveInput::Event(&event),
            })
            .await?;
        if !result.html.contains("Action completed.")
            || result.html.contains("id=\"workflow-reference-failure\"")
        {
            return Err("browser action or its retry failed".into());
        }
    }
    Ok(())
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
            "INSERT INTO workflow_reference_records(id,tenant_id) VALUES(1,1),(2,1),(3,1),(4,1),(5,1),(6,1),(7,1)",
            &[],
        )
        .await?;
    println!("Opening reference page");
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/workflow.pages")?;
    submit_page_action(
        &pages,
        db,
        &scope,
        &login.token,
        1,
        "reference.acknowledge",
        None,
    )
    .await?;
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
    let offered = discover_actions(&registry, db, &agent_scope, 2).await?;
    let [acknowledge] = offered.actions.as_slice() else {
        return Err("a record without due review work should offer only Acknowledge".into());
    };
    if offered.subject_version != 0
        || acknowledge.key != "reference.acknowledge"
        || acknowledge.process_run_id.is_some()
        || acknowledge.work_item_id.is_some()
        || acknowledge.work_version.is_some()
        || acknowledge.executor_key.is_some()
    {
        return Err("AI discovery should offer Acknowledge without a work binding".into());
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
    let recall = PlannedOperation {
        key: "extensions.workflow_reference.approval.recall".into(),
        input: json!({"request":1,"version":1,"reason":"Withdraw this approval request"}),
    };
    let email_preference = PlannedOperation {
        key: "base.workflow.approvals.email_preference.set".into(),
        input: json!({"mode":"off"}),
    };
    let mut other_record = op[0].clone();
    other_record.input["id"] = json!(3);
    other_record.input["request"]["idempotency_key"] = json!("workflow-parity-other-record");
    for mixed in [
        vec![op[0].clone(), recall.clone()],
        vec![recall, op[0].clone()],
        vec![op[0].clone(), other_record, email_preference],
    ] {
        let preview = plans.preview(db, &agent, &mixed).await;
        let commit = plans.commit(db, &agent_scope, &agent, &mixed).await;
        for outcome in [preview, commit] {
            if !matches!(outcome, Err(bilibi_agent_api::Error::InvalidInput(fields))
                if fields.get("operations").is_some_and(|messages|
                    messages.iter().any(|message| message.contains("in separate plans"))))
            {
                return Err(
                    "reference writes should require a separate plan from all other writes".into(),
                );
            }
        }
    }
    let duplicate = [op[0].clone(), op[0].clone()];
    let duplicate_preview = plans.preview(db, &agent, &duplicate).await?;
    let replay_notice = json!({"record":2,"replay":true});
    if duplicate_preview["valid"] != true
        || duplicate_preview["results"][1]["preview"]["result"] != replay_notice
    {
        return Err("a repeated intent in one plan should preview as a replay".into());
    }
    let mut different = op[0].clone();
    different.input["request"]["idempotency_key"] = json!("workflow-parity-distinct");
    if plans
        .preview(db, &agent, &[op[0].clone(), different])
        .await?["valid"]
        != false
    {
        return Err("two changes reviewed against one subject version should conflict".into());
    }
    println!("Committing AI action");
    plans.commit(db, &agent_scope, &agent, &op).await?;
    let client = db.get().await?;
    let actions = client
        .query(
            "SELECT actor_id, payload->>'agent_connection', event FROM base_audit_actions
             WHERE tenant_id=$1 AND event IN ('base.workflow.reference.execute','base.agent_api.write')
             ORDER BY id",
            &[&scope.tenant()],
        )
        .await?;
    if actions.len() != 2
        || actions.iter().any(|row| {
            row.get::<_, i64>(0) != scope.user()
                || row.get::<_, String>(2) != "base.workflow.reference.execute"
        })
        || actions[0].get::<_, Option<String>>(1).is_some()
        || actions[1].get::<_, Option<String>>(1) != Some(agent.claims.connection.to_string())
    {
        return Err("Workflow action history or channel attribution differs".into());
    }
    println!("Previewing retry");
    let replay = plans.preview(db, &agent, &op).await?;
    if replay["valid"] != true || replay["results"][0]["preview"]["result"] != replay_notice {
        return Err(format!("retry preview failed: {replay}").into());
    }
    println!("Committing retry");
    let receipt = plans.commit(db, &agent_scope, &agent, &op).await?;
    let result = &receipt["results"][0]["result"]["result"];
    if result["replayed"] != true || result["output"]["action_count"] != 1 {
        return Err("commit should return the saved Acknowledge result".into());
    }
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
    let audit = client
        .query(
            "SELECT auditable_id,event,old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='reference.human_action'
               AND auditable_id IN ('1','2') ORDER BY auditable_id",
            &[&scope.tenant()],
        )
        .await?;
    if audit.len() != 2
        || audit.iter().zip(["1", "2"]).any(|(row, id)| {
            row.get::<_, String>(0) != id
                || row.get::<_, String>(1) != "updated"
                || row.get::<_, serde_json::Value>(2) != json!({"version":0})
                || row.get::<_, serde_json::Value>(3) != json!({"version":1,"action_count":1})
        })
    {
        return Err("audit history should show one increment for each record".into());
    }
    let run = engine
        .start_run(
            db,
            &scope,
            "reference.human",
            "reference.record",
            3,
            StartOptions::new("workflow-parity-review"),
        )
        .await?;
    let offered = discover_actions(&registry, db, &agent_scope, 3).await?;
    let review = offered
        .actions
        .iter()
        .find(|action| action.key == "reference.review.submit")
        .ok_or("work-bound review action missing")?;
    let stale = [PlannedOperation {
        key: op[0].key.clone(),
        input: json!({"id":3,"request":{
            "action_key":review.key,
            "idempotency_key":"workflow-parity-stale",
            "expected_subject_version":offered.subject_version,
            "process_run_id":run.id,
            "work_item_id":review.work_item_id,
            "expected_work_version":review.work_version
        }}),
    }];
    if plans.preview(db, &agent, &stale).await?["valid"] != true {
        return Err("available review should preview successfully".into());
    }
    engine
        .update_run(
            db,
            &scope,
            run.id,
            RunCommand::Waive {
                step_key: "review".into(),
                reason: "Review is no longer required".into(),
                outcome: "waived".into(),
            },
        )
        .await?;
    let refused = plans.preview(db, &agent, &stale).await?;
    if refused["results"][0]["error"]["reason"] != "record_changed" {
        return Err("waived work should be refused as stale".into());
    }

    for record_id in [4, 5] {
        let run = engine
            .start_run(
                db,
                &scope,
                "reference.human",
                "reference.record",
                record_id,
                StartOptions::new(format!("workflow-parity-review-{record_id}")),
            )
            .await?;
        let offered = discover_actions(&registry, db, &agent_scope, record_id).await?;
        let review = offered
            .actions
            .iter()
            .find(|action| action.key == "reference.review.submit")
            .ok_or("work-bound review action missing")?;
        let before = engine.get_run(db, &scope, run.id).await?;
        let item = before
            .work_items
            .iter()
            .find(|item| item.step_key == "review" && item.status == "available")
            .ok_or("fixture should start with an available review item")?;
        if review.process_run_id != Some(run.id)
            || review.work_item_id != Some(item.id)
            || review.work_version != Some(item.version)
        {
            return Err(
                "AI discovery should bind Submit review to the due item and its version".into(),
            );
        }
        let item_id = item.id;
        if record_id == 4 {
            submit_page_action(
                &pages,
                db,
                &scope,
                &login.token,
                record_id,
                &review.key,
                Some(item_id),
            )
            .await?;
        } else {
            let completion = [PlannedOperation {
                key: op[0].key.clone(),
                input: json!({"id":record_id,"request":{
                    "action_key":review.key,
                    "idempotency_key":"workflow-parity-ai-review",
                    "expected_subject_version":offered.subject_version,
                    "process_run_id":run.id,
                    "work_item_id":item_id,
                    "expected_work_version":review.work_version
                }}),
            }];
            if plans.preview(db, &agent, &completion).await?["valid"] != true {
                return Err("available AI review should preview successfully".into());
            }
            plans.commit(db, &agent_scope, &agent, &completion).await?;
            plans.commit(db, &agent_scope, &agent, &completion).await?;
        }
        let state = engine.get_run(db, &scope, run.id).await?;
        if !state
            .work_items
            .iter()
            .any(|item| item.id == item_id && item.status == "completed")
        {
            return Err("submitted review item should complete".into());
        }
        let events = engine.run_events(db, &scope, run.id, None, 20).await?;
        let completions: Vec<_> = events
            .entries
            .iter()
            .filter(|event| event.kind == "work.completed" && event.work_item_id == Some(item_id))
            .collect();
        let requests = db
            .get()
            .await?
            .query(
                "SELECT id FROM base_workflow_human_action_requests
             WHERE tenant_id=$1 AND subject_id=$2 AND process_run_id=$3
               AND work_item_id=$4 AND completed_at IS NOT NULL",
                &[&scope.tenant(), &record_id, &run.id, &item_id],
            )
            .await?;
        if completions.len() != 1 || requests.len() != 1 {
            return Err("review should produce one completion and one saved request".into());
        }
        let request_id: i64 = requests[0].get(0);
        let expected = json!({
            "action_key":"reference.review.submit","request_id":request_id,
            "actor_type":"user","actor_id":scope.user(),"source":"human_action"
        });
        if completions[0]
            .payload
            .as_ref()
            .map(|payload| &payload["human_action"])
            != Some(&expected)
        {
            return Err("review event should identify its saved request and actor".into());
        }
    }

    let audit_start: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(max(id),0) FROM base_audit_actions WHERE tenant_id=$1",
            &[&scope.tenant()],
        )
        .await?
        .get(0);
    let batch = [7, 6].map(|id| PlannedOperation {
        key: op[0].key.clone(),
        input: json!({"id":id,"request":{
            "action_key":"reference.acknowledge",
            "idempotency_key":format!("workflow-parity-batch-{id}"),
            "expected_subject_version":0
        }}),
    });
    plans.commit(db, &agent_scope, &agent, &batch).await?;
    let audit_batch = db.get().await?.query(
        "SELECT actor_id, payload->>'agent_connection', event FROM base_audit_actions
         WHERE tenant_id=$1 AND id>$2 AND event IN ('base.workflow.reference.execute','base.agent_api.write')",
        &[&scope.tenant(), &audit_start],
    ).await?;
    if audit_batch.len() != 2
        || audit_batch.iter().any(|row| {
            row.get::<_, i64>(0) != scope.user()
                || row.get::<_, Option<String>>(1) != Some(agent.claims.connection.to_string())
                || row.get::<_, String>(2) != "base.workflow.reference.execute"
        })
    {
        return Err(
            "a two-step batch should capture exactly two attributed Workflow actions".into(),
        );
    }

    let client = db.get().await?;
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,'companies.update',false,'all')", &[&scope.tenant(),&scope.user()]).await?;
    let denied = [PlannedOperation {
        key: "base.workflow.reference.execute".into(),
        input: json!({"id":3,"request":{"action_key":"reference.acknowledge","idempotency_key":"workflow-parity-denied","expected_subject_version":0}}),
    }];
    if plans.preview(db, &agent, &denied).await?["valid"] != false {
        return Err("permission refusal failed".into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE principal_capabilities SET capability='companies.view'
         WHERE tenant_id=$1 AND user_id=$2 AND capability='companies.update' AND NOT is_allowed",
            &[&scope.tenant(), &scope.user()],
        )
        .await?;
    // The reference owner is also readable with its own company capability.
    db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,'reference.approval.view',false,'all')", &[&scope.tenant(),&scope.user()]).await?;
    let unreadable = plans.preview(db, &agent, &op).await?;
    if unreadable["results"][0]["error"]["code"] != "missing_capability"
        || plans.commit(db, &agent_scope, &agent, &op).await.is_ok()
    {
        return Err("replay should refuse after owner read access is revoked".into());
    }
    println!("PASS browser and AI actions, request history, retry and permission refusal");
    Ok(())
}
