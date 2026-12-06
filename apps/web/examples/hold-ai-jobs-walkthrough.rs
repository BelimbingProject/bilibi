//! Walkthrough of holding AI-queued background jobs when a tenant turns AI
//! Connect off (`agent_access.enabled`), and resuming or cancelling them in
//! the browser.
//!
//! Proves:
//! 1. Queue records `ai_connection_id` on AI-queued jobs (historical reference,
//!    no Core FK) and leaves it NULL on browser-queued jobs.
//! 2. Turning AI Connect off (`core.agent.tenant_ai.switch_off`) moves that
//!    tenant's not-yet-started AI-queued jobs to `held` (`hold_reason =
//!    'ai_tenant_off'`) in the same transaction, while an already-running
//!    (`executing`) AI job, browser-queued jobs, and other tenants' AI jobs are
//!    untouched.
//! 3. Turning AI Connect back on in the browser resumes nothing by itself, and
//!    an AI app cannot resume a held job.
//! 4. Bulk Data import (`/imports/{id}`) and update (`/updates/{id}`) pages
//!    show a held run as waiting because AI Connect was turned off and let its
//!    starter resume or cancel it in the browser; resumed runs finish cleanly
//!    through the real Queue executor.
//! 5. Audit (`base_audit_mutations`) records each hold and each resume.
//!
//! Pass `--serve` with `APP_ORIGIN` and `BIND_ADDR` to serve a disposable
//! instance with held AI-queued import and bulk-update runs for browser proof.
//!
//! Environment: BILIBI_DISPOSABLE_HOLD_AI_JOBS_DEMO=yes and DATABASE_URL.
use bilibi_base::agent_api::page::{Call, PageContracts};
use bilibi_base::bulk_data::{BulkData, RunState, UpdateState};
use bilibi_core::agent::{
    AgentAccess, Decision, OAuthError, CLIENT_ID, MANAGE_TENANT_SWITCH, SWITCH_OFF_TENANT_AI,
};
use bilibi_database::{Db, Error, Result};
use bilibi_queue::{Config, Executor, State};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::time::Duration;
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream, sync::watch};

fn internal(error: impl std::fmt::Display) -> Error {
    eprintln!("walkthrough error: {error}");
    Error::Internal
}

struct Checks {
    failures: usize,
}

impl Checks {
    fn check(&mut self, label: &str, ok: bool, detail: impl std::fmt::Display) {
        if ok {
            println!("OK   {label}: {detail}");
        } else {
            eprintln!("FAIL {label}: {detail}");
            self.failures += 1;
        }
    }
}

struct HttpReply {
    status: u16,
    body: String,
}

impl HttpReply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

async fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpReply> {
    let mut stream = TcpStream::connect(addr).await.map_err(internal)?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.map_err(internal)?;
    if !body.is_empty() {
        stream.write_all(body).await.map_err(internal)?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.map_err(internal)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let decoded_body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body)
    } else {
        body.to_owned()
    };
    Ok(HttpReply {
        status,
        body: decoded_body,
    })
}

fn decode_chunked(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((len_line, rest)) = input.split_once("\r\n") {
        let len = usize::from_str_radix(len_line.trim(), 16).unwrap_or(0);
        if len == 0 || rest.len() < len {
            break;
        }
        out.push_str(&rest[..len]);
        input = rest[len..].strip_prefix("\r\n").unwrap_or("");
    }
    out
}

async fn connect_device(
    db: &mut Db,
    grants: &AgentAccess,
    actor: &Scope,
    label: &str,
    mcp_resource: &str,
) -> std::result::Result<(i64, String), OAuthError> {
    let start = grants
        .start_device_for(db, CLIENT_ID, Some(label), None, mcp_resource)
        .await?;
    grants
        .decide(db, actor, &start.user_code, Decision::Approve)
        .await?;
    db.get()
        .await
        .map_err(Error::from)?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await
        .map_err(Error::from)?;
    let tokens = grants.exchange(db, CLIENT_ID, &start.device_code).await?;
    let id: i64 = db
        .get()
        .await
        .map_err(Error::from)?
        .query_one(
            "SELECT max(id) FROM core_agent_connections WHERE agent_id=$1",
            &[&label],
        )
        .await
        .map_err(Error::from)?
        .get(0);
    // Raise permission to skip_review in the disposable DB so the AI app can
    // queue fast-load imports and bulk updates directly through /api/v1.
    db.get()
        .await
        .map_err(Error::from)?
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review' WHERE id=$1",
            &[&id],
        )
        .await
        .map_err(Error::from)?;
    Ok((id, tokens.access_token))
}

async fn api_plan_and_commit(
    addr: &str,
    bearer: &str,
    operation: &str,
    input: Value,
) -> Result<(HttpReply, HttpReply)> {
    let auth = format!("Bearer {bearer}");
    let plan_body = serde_json::to_vec(&json!({
        "operations": [{"key": operation, "input": input}],
    }))
    .map_err(internal)?;
    let plan = send_http(
        addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &plan_body,
    )
    .await?;
    if plan.status != 200 || plan.json()["valid"] != true {
        return Ok((
            plan,
            HttpReply {
                status: 0,
                body: String::new(),
            },
        ));
    }
    let commit_body = serde_json::to_vec(&json!({
        "operations": [{"key": operation, "input": input}],
        "without_review": true,
    }))
    .map_err(internal)?;
    let commit = send_http(
        addr,
        "POST",
        "/api/v1/plans/commit",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &commit_body,
    )
    .await?;
    Ok((plan, commit))
}

fn op_result(reply: &HttpReply) -> Value {
    reply.json()["results"][0]["result"]["result"].clone()
}

async fn wait_for_import_done(
    db: &Db,
    bulk: &BulkData,
    scope: &Scope,
    run_id: i64,
) -> Result<RunState> {
    for _ in 0..100 {
        let run = bulk.run(&**db.get().await?, scope, run_id).await?;
        if !run.state.working() {
            return Ok(run.state);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(bulk.run(&**db.get().await?, scope, run_id).await?.state)
}

async fn wait_for_update_done(
    db: &Db,
    bulk: &BulkData,
    scope: &Scope,
    update_id: i64,
) -> Result<UpdateState> {
    for _ in 0..100 {
        let run = bulk.update(&**db.get().await?, scope, update_id).await?;
        if !run.state.working() {
            return Ok(run.state);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(bulk
        .update(&**db.get().await?, scope, update_id)
        .await?
        .state)
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_HOLD_AI_JOBS_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_HOLD_AI_JOBS_DEMO=yes: this writes to the database it is given."
        );
        return Err(Error::Invalid);
    }
    let serve = std::env::args().any(|arg| arg == "--serve");
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let bind_addr = if serve {
        std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:4197".into())
    } else {
        "127.0.0.1:0".into()
    };
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let origin = if serve {
        std::env::var("APP_ORIGIN").unwrap_or_else(|_| format!("http://{addr}"))
    } else {
        format!("http://{addr}")
    };
    let app = bilibi_web::App::new(&pool, &origin)?;
    let grants = app.services.get::<AgentAccess>("core/agent.grants")?;
    let sessions = app
        .services
        .get::<bilibi_base::session::Sessions>("base/session.sessions")?;
    let bulk = app
        .services
        .get::<BulkData>(bilibi_base::bulk_data::SERVICE)?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_base::agent_api::page::SERVICE)?;

    let server_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(server_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    // Provision browser sessions and capabilities for Tenant 1 (user 1) and Tenant 2 (user 5).
    let session_t1_raw = "aaaa1111111111111111111111111111";
    let session_t1_id = bilibi_base::session::session_id(session_t1_raw);
    let session_t2_raw = "bbbb2222222222222222222222222222";
    let session_t2_id = bilibi_base::session::session_id(session_t2_raw);
    {
        let root = std::env::current_dir()
            .map_err(internal)?
            .join("data/artifacts");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .map_err(internal)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .map_err(internal)?;
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[&json!(root)],
            )
            .await?;
        let identity_id: i64 = client
            .query_one(
                "SELECT identity_id FROM users WHERE tenant_id=1 AND id=1",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO persons(id,tenant_id,name,kind,code) VALUES(100,2,'Tenant Two Admin','human','tenant_two_admin') ON CONFLICT (id) DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,100,100) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE users SET identity_id=$1, person_id=100, last_desk_id=100 WHERE tenant_id=2 AND id=5",
                &[&identity_id],
            )
            .await?;
        let t2_role: i64 = client
            .query_one(
                "SELECT role_id FROM principal_roles WHERE tenant_id=2 AND user_id=5 LIMIT 1",
                &[],
            )
            .await?
            .get(0);
        for cap in [
            MANAGE_TENANT_SWITCH,
            "admin.import.view",
            "admin.import.create",
            "admin.bulk-update.view",
            "admin.person.list",
            "admin.person.view",
            "admin.person.update",
            "admin.person.bulk-update",
            "products.manage",
            "products.view",
        ] {
            client
                .execute(
                    "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING",
                    &[&cap],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,$1,$2) ON CONFLICT DO NOTHING",
                    &[&t2_role, &cap],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,'csrf-t1',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,2,5,'csrf-t2',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&session_t2_id],
            )
            .await?;
    }

    let browser_t1 = {
        let client = db.get().await?;
        sessions.check(&**client, session_t1_raw).await?
    };
    let browser_t2 = {
        let client = db.get().await?;
        sessions.check(&**client, session_t2_raw).await?
    };
    let mcp_resource = format!("{origin}/mcp");
    let (conn_t1, token_t1) = connect_device(db, &grants, &browser_t1, "ai-t1", &mcp_resource)
        .await
        .map_err(|e| internal(format!("connect_device t1: {e:?}")))?;
    let (conn_t2, token_t2) = connect_device(db, &grants, &browser_t2, "ai-t2", &mcp_resource)
        .await
        .map_err(|e| internal(format!("connect_device t2: {e:?}")))?;

    let mut checks = Checks { failures: 0 };

    // 1. Queue fast-load imports and bulk updates via AI (executor not started yet so jobs stay available).
    let (p1, c1) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": "ai-products-resume.json",
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [
                ["HOLD-RES-1", "Held Resume Item 1", "goods", "pcs"],
                ["HOLD-RES-2", "Held Resume Item 2", "service", "hour"]
            ]
        }),
    )
    .await?;
    checks.check(
        "AI fast-load import #1 queued",
        p1.status == 200 && c1.status == 200,
        format!("plan={} commit={} body={}", p1.status, c1.status, c1.body),
    );
    let import_resume_id = op_result(&c1)["id"].as_i64().unwrap_or(0);

    let (p2, c2) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": "ai-products-cancel.json",
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [["HOLD-CAN-1", "Held Cancel Item 1", "goods", "pcs"]]
        }),
    )
    .await?;
    checks.check(
        "AI fast-load import #2 queued",
        p2.status == 200 && c2.status == 200,
        format!("plan={} commit={}", p2.status, c2.status),
    );
    let import_cancel_id = op_result(&c2)["id"].as_i64().unwrap_or(0);

    let (p3, c3) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.update.start",
        json!({
            "record_type": "core/person.contacts",
            "field": "kind",
            "value": "human",
            "filter": "{}"
        }),
    )
    .await?;
    checks.check(
        "AI bulk update #1 queued",
        p3.status == 200 && c3.status == 200,
        format!("plan={} commit={} body={}", p3.status, c3.status, c3.body),
    );
    let update_resume_id = op_result(&c3)["id"].as_i64().unwrap_or(0);

    let (p4, c4) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.update.start",
        json!({
            "record_type": "core/person.contacts",
            "field": "kind",
            "value": "human",
            "filter": "{}"
        }),
    )
    .await?;
    checks.check(
        "AI bulk update #2 queued",
        p4.status == 200 && c4.status == 200,
        format!("plan={} commit={}", p4.status, c4.status),
    );
    let update_cancel_id = op_result(&c4)["id"].as_i64().unwrap_or(0);

    // Queue an AI fast-load import that we simulate as already executing (started before shutoff).
    let (_, c_exec) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": "ai-already-running.json",
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [["HOLD-RUN-1", "Already Running Item", "goods", "pcs"]]
        }),
    )
    .await?;
    let import_running_id = op_result(&c_exec)["id"].as_i64().unwrap_or(0);

    // Queue a Tenant 2 AI fast-load import (must be unaffected by Tenant 1 shutoff).
    let (_, c_t2) = api_plan_and_commit(
        &addr,
        &token_t2,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": "t2-ai-import.json",
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [["T2-ITEM-1", "Tenant 2 Item", "goods", "pcs"]]
        }),
    )
    .await?;
    let import_t2_id = op_result(&c_t2)["id"].as_i64().unwrap_or(0);

    // Queue a browser-originated import in Tenant 1 (must have ai_connection_id IS NULL and stay available).
    let import_browser_id = bulk
        .upload_raw(
            db,
            &browser_t1,
            bilibi_base::bulk_data::UploadOptions {
                record_type: "core.product.create",
                format: bilibi_base::bulk_data::Format::Jsonl,
                file_name: "browser-import.jsonl",
                start_immediately: true,
                dry_run: false,
                duplicates: Some(bilibi_base::bulk_data::Policy::Skip),
                source_key: None,
            },
            b"{\"code\":\"BROWSER-1\",\"name\":\"Browser Item 1\",\"kind\":\"goods\",\"base_unit\":\"pcs\"}\n",
            None,
        )
        .await?
        .map_err(|msg| internal(format!("browser upload_raw: {msg}")))?
        .id;

    // Inspect recorded ai_connection_id values before shutoff.
    let job_import_resume: i64 = bulk
        .run(&**db.get().await?, &browser_t1, import_resume_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_import_cancel: i64 = bulk
        .run(&**db.get().await?, &browser_t1, import_cancel_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_update_resume: i64 = bulk
        .update(&**db.get().await?, &browser_t1, update_resume_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_update_cancel: i64 = bulk
        .update(&**db.get().await?, &browser_t1, update_cancel_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_import_running: i64 = bulk
        .run(&**db.get().await?, &browser_t1, import_running_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_import_browser: i64 = bulk
        .run(&**db.get().await?, &browser_t1, import_browser_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_import_t2: i64 = bulk
        .run(&**db.get().await?, &browser_t2, import_t2_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;

    {
        let client = db.get().await?;
        let ai_conn_import: Option<i64> = client
            .query_one(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id=$1",
                &[&job_import_resume],
            )
            .await?
            .get(0);
        let ai_conn_update: Option<i64> = client
            .query_one(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id=$1",
                &[&job_update_resume],
            )
            .await?
            .get(0);
        let ai_conn_browser: Option<i64> = client
            .query_one(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id=$1",
                &[&job_import_browser],
            )
            .await?
            .get(0);
        let ai_conn_t2: Option<i64> = client
            .query_one(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id=$1",
                &[&job_import_t2],
            )
            .await?
            .get(0);
        checks.check(
            "Queue records ai_connection_id on AI-queued jobs and NULL on browser jobs",
            ai_conn_import == Some(conn_t1)
                && ai_conn_update == Some(conn_t1)
                && ai_conn_browser.is_none()
                && ai_conn_t2 == Some(conn_t2),
            format!(
                "import={ai_conn_import:?} update={ai_conn_update:?} browser={ai_conn_browser:?} t2={ai_conn_t2:?}"
            ),
        );

        // Mark job_import_running as already executing (in-flight when shutoff happens).
        client
            .execute(
                "UPDATE base_queue_jobs SET state='executing', attempt=1, attempted_at=clock_timestamp(), lease_token='in-flight-token', lease_expires_at=clock_timestamp()+interval '5 minutes' WHERE id=$1",
                &[&job_import_running],
            )
            .await?;
    }

    // 2. Turn Tenant 1 AI Connect off through the reviewed operation.
    let (sp, sc) = api_plan_and_commit(&addr, &token_t1, SWITCH_OFF_TENANT_AI, json!({})).await?;
    let held_count = op_result(&sc)["held_jobs"].as_u64().unwrap_or(999);
    checks.check(
        "Tenant switch off holds the 4 not-yet-started AI jobs in the same transaction",
        sp.status == 200 && sc.status == 200 && held_count == 4,
        format!(
            "plan={} commit={} held_jobs={held_count}",
            sp.status, sc.status
        ),
    );

    {
        let client = db.get().await?;
        let s_imp_res = bilibi_queue::lookup(&**client, 1, job_import_resume).await?;
        let s_imp_can = bilibi_queue::lookup(&**client, 1, job_import_cancel).await?;
        let s_upd_res = bilibi_queue::lookup(&**client, 1, job_update_resume).await?;
        let s_upd_can = bilibi_queue::lookup(&**client, 1, job_update_cancel).await?;
        let s_running = bilibi_queue::lookup(&**client, 1, job_import_running).await?;
        let s_browser = bilibi_queue::lookup(&**client, 1, job_import_browser).await?;
        let s_t2 = bilibi_queue::lookup(&**client, 2, job_import_t2).await?;
        checks.check(
            "Not-yet-started Tenant 1 AI jobs are held with ai_tenant_off",
            s_imp_res.state == State::Held
                && s_imp_res.hold_reason.as_deref() == Some("ai_tenant_off")
                && s_imp_can.state == State::Held
                && s_upd_res.state == State::Held
                && s_upd_res.hold_reason.as_deref() == Some("ai_tenant_off")
                && s_upd_can.state == State::Held,
            format!(
                "imp_res={:?}({:?}) imp_can={:?} upd_res={:?}({:?}) upd_can={:?}",
                s_imp_res.state,
                s_imp_res.hold_reason,
                s_imp_can.state,
                s_upd_res.state,
                s_upd_res.hold_reason,
                s_upd_can.state
            ),
        );
        checks.check(
            "Running AI job, browser job, and Tenant 2 AI job are untouched",
            s_running.state == State::Executing
                && s_browser.state == State::Available
                && s_t2.state == State::Available,
            format!(
                "running={:?} browser={:?} t2={:?}",
                s_running.state, s_browser.state, s_t2.state
            ),
        );
    }

    // Release the simulated in-flight lease back to retryable so it finishes when executor runs
    // (or complete it via normal executor rules; here we restore it to available with attempt=1
    // so the executor finishes it cleanly).
    {
        db.get()
            .await?
            .execute(
                "UPDATE base_queue_jobs SET state='retryable', lease_token=NULL, lease_expires_at=NULL, available_at=clock_timestamp() WHERE id=$1",
                &[&job_import_running],
            )
            .await?;
    }

    // Start the real Queue executor now: it must run browser_import and import_running to completion
    // while leaving all 4 held jobs untouched in `held`.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let executor = Executor::from_services(
        &app.services,
        &pool,
        Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(100),
            ..Config::default()
        },
    )
    .map_err(|e| internal(format!("executor: {e:?}")))?;
    let exec_handle = tokio::spawn(async move {
        let _ = executor.run(shutdown_rx).await;
    });

    let browser_final = wait_for_import_done(db, &bulk, &browser_t1, import_browser_id).await?;
    let running_final = wait_for_import_done(db, &bulk, &browser_t1, import_running_id).await?;
    checks.check(
        "Executor completes browser-queued and already-started jobs while leaving held jobs untouched",
        browser_final == RunState::Completed && running_final == RunState::Completed,
        format!("browser={browser_final:?} already_started={running_final:?}"),
    );

    if serve {
        println!("SERVING {origin}");
        println!("SESSION_COOKIE __Host-bilibi_session={session_t1_raw}");
        println!("IMPORT_RESUME_URL {origin}/imports/{import_resume_id}");
        println!("IMPORT_CANCEL_URL {origin}/imports/{import_cancel_id}");
        println!("UPDATE_RESUME_URL {origin}/updates/{update_resume_id}");
        println!("UPDATE_CANCEL_URL {origin}/updates/{update_cancel_id}");
        tokio::signal::ctrl_c().await.map_err(internal)?;
        let _ = shutdown_tx.send(true);
        let _ = exec_handle.await;
        return Ok(());
    }

    // 3. Verify Bulk Data pages report held state and controls while AI Connect is off.
    let cookie = format!("__Host-bilibi_session={session_t1_raw}");
    let import_page = send_http(
        &addr,
        "GET",
        &format!("/imports/{import_resume_id}"),
        &[("Cookie", &cookie)],
        b"",
    )
    .await?;
    checks.check(
        "Import run page shows Held badge, AI Connect off explanation, Resume and Cancel",
        import_page.status == 200
            && import_page.body.contains("Held")
            && import_page
                .body
                .contains("waiting because AI Connect was turned off")
            && import_page.body.contains("import-resume")
            && import_page.body.contains("import-cancel"),
        format!("status={}", import_page.status),
    );

    let update_page = send_http(
        &addr,
        "GET",
        &format!("/updates/{update_resume_id}"),
        &[("Cookie", &cookie)],
        b"",
    )
    .await?;
    checks.check(
        "Bulk update page shows Held badge, AI Connect off explanation, Resume and Cancel",
        update_page.status == 200
            && update_page.body.contains("Held")
            && update_page
                .body
                .contains("waiting because AI Connect was turned off")
            && update_page.body.contains("bulk-update-resume")
            && update_page.body.contains("bulk-update-stop"),
        format!("status={}", update_page.status),
    );

    // 4. Turn AI Connect back ON in the browser: held jobs must remain held!
    grants
        .enable_tenant_ai(db, &browser_t1)
        .await
        .map_err(|e| internal(format!("enable_tenant_ai: {e:?}")))?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let client = db.get().await?;
        let s_imp = bilibi_queue::lookup(&**client, 1, job_import_resume).await?;
        let s_upd = bilibi_queue::lookup(&**client, 1, job_update_resume).await?;
        checks.check(
            "Turning AI Connect back on resumes nothing by itself",
            s_imp.state == State::Held && s_upd.state == State::Held,
            format!("import={:?} update={:?}", s_imp.state, s_upd.state),
        );
    }

    // 5. Even with AI Connect back on, an AI app cannot resume a held import or bulk update.
    let imp_ver = bulk
        .run(&**db.get().await?, &browser_t1, import_resume_id)
        .await?
        .version;
    let (ai_res_imp, _) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.import.resume",
        json!({"run_id": import_resume_id, "version": imp_ver}),
    )
    .await?;
    let upd_ver = bulk
        .update(&**db.get().await?, &browser_t1, update_resume_id)
        .await?
        .version;
    let (ai_res_upd, _) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.update.resume",
        json!({"update_id": update_resume_id, "version": upd_ver}),
    )
    .await?;
    checks.check(
        "AI app cannot resume held import or held bulk update",
        (ai_res_imp.status == 403 || ai_res_imp.json()["valid"] == false)
            && (ai_res_upd.status == 403 || ai_res_upd.json()["valid"] == false),
        format!(
            "import_resume={}({}) update_resume={}({})",
            ai_res_imp.status,
            ai_res_imp.json()["valid"],
            ai_res_upd.status,
            ai_res_upd.json()["valid"]
        ),
    );

    // 6. Browser starter resumes held import #1 and cancels held import #2.
    contracts
        .submit(
            db,
            &Call {
                scope: &browser_t1,
                credential: session_t1_raw,
                service: "base/bulk_data.pages",
                event: "resume",
                contract: "base.bulk_data.import.resume",
            },
            json!({"run_id": import_resume_id, "version": imp_ver}),
        )
        .await
        .map_err(|e| internal(format!("resume import: {e:?}")))?;
    let resumed_import_state =
        wait_for_import_done(db, &bulk, &browser_t1, import_resume_id).await?;
    let resumed_import = bulk
        .run(&**db.get().await?, &browser_t1, import_resume_id)
        .await?;
    checks.check(
        "Resumed fast-load import completes and creates both products",
        resumed_import_state == RunState::Completed && resumed_import.run.create == 2,
        format!(
            "state={resumed_import_state:?} created={}",
            resumed_import.run.create
        ),
    );

    let cancel_imp_ver = bulk
        .run(&**db.get().await?, &browser_t1, import_cancel_id)
        .await?
        .version;
    contracts
        .submit(
            db,
            &Call {
                scope: &browser_t1,
                credential: session_t1_raw,
                service: "base/bulk_data.pages",
                event: "cancel",
                contract: "base.bulk_data.import.cancel",
            },
            json!({"run_id": import_cancel_id, "version": cancel_imp_ver}),
        )
        .await
        .map_err(|e| internal(format!("cancel import: {e:?}")))?;
    let cancelled_import = bulk
        .run(&**db.get().await?, &browser_t1, import_cancel_id)
        .await?;
    let cancelled_import_job =
        bilibi_queue::lookup(&**db.get().await?, 1, job_import_cancel).await?;
    checks.check(
        "Cancelling a held import cancels both the run and its held queue job",
        cancelled_import.state == RunState::Cancelled
            && cancelled_import_job.state == State::Cancelled,
        format!(
            "run={:?} job={:?}",
            cancelled_import.state, cancelled_import_job.state
        ),
    );

    // 7. Browser starter resumes held bulk update #1 and cancels held bulk update #2.
    contracts
        .submit(
            db,
            &Call {
                scope: &browser_t1,
                credential: session_t1_raw,
                service: "base/bulk_data.pages",
                event: "resume_update",
                contract: "base.bulk_data.update.resume",
            },
            json!({"update_id": update_resume_id, "version": upd_ver}),
        )
        .await
        .map_err(|e| internal(format!("resume update: {e:?}")))?;
    let resumed_update_state =
        wait_for_update_done(db, &bulk, &browser_t1, update_resume_id).await?;
    checks.check(
        "Resumed bulk update completes",
        resumed_update_state == UpdateState::Completed,
        format!("state={resumed_update_state:?}"),
    );

    let cancel_upd_ver = bulk
        .update(&**db.get().await?, &browser_t1, update_cancel_id)
        .await?
        .version;
    contracts
        .submit(
            db,
            &Call {
                scope: &browser_t1,
                credential: session_t1_raw,
                service: "base/bulk_data.pages",
                event: "cancel_update",
                contract: "base.bulk_data.update.cancel",
            },
            json!({"update_id": update_cancel_id, "version": cancel_upd_ver}),
        )
        .await
        .map_err(|e| internal(format!("cancel update: {e:?}")))?;
    let cancelled_update = bulk
        .update(&**db.get().await?, &browser_t1, update_cancel_id)
        .await?;
    let cancelled_update_job =
        bilibi_queue::lookup(&**db.get().await?, 1, job_update_cancel).await?;
    checks.check(
        "Cancelling a held bulk update cancels both the update and its held queue job",
        cancelled_update.state == UpdateState::Cancelled
            && cancelled_update_job.state == State::Cancelled,
        format!(
            "update={:?} job={:?}",
            cancelled_update.state, cancelled_update_job.state
        ),
    );

    // 8. Audit records each hold and each resume.
    {
        let client = db.get().await?;
        let held_audit_count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/queue.job' AND new_values->>'state'='held' AND new_values->>'hold_reason'='ai_tenant_off'",
                &[],
            )
            .await?
            .get(0);
        let resumed_audit_count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/queue.job' AND old_values->>'state'='held' AND new_values->>'state'='available'",
                &[],
            )
            .await?
            .get(0);
        checks.check(
            "Audit records every hold (4) and every resume (2)",
            held_audit_count == 4 && resumed_audit_count == 2,
            format!("held_mutations={held_audit_count} resumed_mutations={resumed_audit_count}"),
        );
    }

    let _ = shutdown_tx.send(true);
    let _ = exec_handle.await;

    if checks.failures > 0 {
        eprintln!("{} walkthrough check(s) failed.", checks.failures);
        return Err(Error::Internal);
    }
    println!("All hold-ai-jobs walkthrough checks passed.");
    Ok(())
}
