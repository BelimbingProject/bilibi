//! Walkthrough of holding AI-queued background jobs when a tenant turns AI
//! Connect off (`agent_access.enabled`), and resuming or cancelling them in
//! the browser.
//!
//! Proves:
//! 1. Queue records `ai_connection_id` on AI-queued jobs (historical reference,
//!    no Core FK) and leaves it NULL on browser-queued jobs.
//! 2. Turning AI Connect off (`core.agent.tenant_ai.switch_off`) waits for
//!    in-flight AI write transactions (`AgentAccess::prove(lock = true)`),
//!    holds Hold-policy AI-started jobs (`available`, `scheduled`, `retryable`,
//!    later continuation slices queued via `Queue::enqueue_next`, and expired
//!    leases caught at claim time) with `hold_reason = 'ai_tenant_off'`, and
//!    cancels default Cancel-policy workers with `failure_code = 'ai_tenant_off'`
//!    in the same transaction, while running attempts finish their current slice
//!    and browser-queued and other-tenant AI jobs stay untouched.
//! 3. Turning AI Connect back on in the browser resumes nothing by itself, and
//!    an AI app cannot resume a held job.
//! 4. Bulk Data import (`/imports/{id}`) and update (`/updates/{id}`) pages
//!    show a held run as waiting because AI Connect was turned off. Once its
//!    starter's account is suspended, a colleague with a desk in the same
//!    company resumes or cancels it in the browser (#1179); a resume runs as
//!    the colleague and finishes cleanly through the real Queue executor.
//! 5. A browser resume takes the work over: a held multi-slice job resumed
//!    while AI Connect is still off loses `ai_connection_id`, so its next
//!    slice is available, not held.
//! 6. Audit (`base_audit_mutations`) records switch-off holds and cancels,
//!    continuation slices queued while AI Connect is off, and browser resumes,
//!    naming who resumed.
//! 7. Activity's ending hooks leave nothing waiting: the invitation job the
//!    switch-off cancels clears a never-emailed guest's `invited_at`, a
//!    cancelled second invitation keeps the one already emailed, and an ended
//!    guest reminder job is recorded on the activity as not sent.
//!
//! Pass `--serve` with `APP_ORIGIN` and `BIND_ADDR` to serve a disposable
//! instance with held AI-queued import and bulk-update runs for browser proof.
//!
//! Environment: BILIBI_DISPOSABLE_HOLD_AI_JOBS_DEMO=yes and DATABASE_URL.
use bilibi_activity::{Activities, InvitationGate, Patch, INVITATION_GATES};
use bilibi_base::agent_api::page::{Call, PageContracts};
use bilibi_base::bulk_data::{BulkData, RunState, UpdateState};
use bilibi_core::agent::{
    AgentAccess, Decision, OAuthError, CLIENT_ID, MANAGE_TENANT_SWITCH, SWITCH_OFF_TENANT_AI,
};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance, Service};
use bilibi_queue::{
    Config, Execution, Executor, Handler, HandlerBinding, HandlerFuture, HandlerService,
    OnAiTenantOff, Outcome, Queue, State, Worker, AI_TENANT_OFF_POLICIES, HANDLERS, WORKERS,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;
use tokio::{
    io::AsyncReadExt,
    io::AsyncWriteExt,
    net::TcpStream,
    sync::{watch, Notify},
};

const SLICE_MODULE: &str = "base/hold_ai_jobs_slice";
const SLICE_WORKER: &str = "base/hold-ai-jobs-slice";
const SLICE_SERVICE: &str = "base/hold_ai_jobs_slice.handler";
const INVITATION_MODULE: &str = "core/hold_ai_jobs_invitation";

static SLICE1_STARTED: OnceLock<Arc<Notify>> = OnceLock::new();
static SLICE1_PROCEED: OnceLock<Arc<Notify>> = OnceLock::new();
static SLICE2_JOB_ID: AtomicI64 = AtomicI64::new(0);
static SLICE2_RAN: AtomicBool = AtomicBool::new(false);
static SLICE3_JOB_ID: AtomicI64 = AtomicI64::new(0);
static SLICE3_RAN: AtomicBool = AtomicBool::new(false);
/// Whether `Queue::enqueue_for` refused the slice's job-channel scope.
static ENQUEUE_FOR_REFUSED: AtomicBool = AtomicBool::new(false);
static PAUSE_INVITATION: AtomicBool = AtomicBool::new(false);
static INVITATION_READY: Notify = Notify::const_new();
static INVITATION_PROCEED: Notify = Notify::const_new();

fn slice1_started() -> &'static Arc<Notify> {
    SLICE1_STARTED.get_or_init(|| Arc::new(Notify::new()))
}
fn slice1_proceed() -> &'static Arc<Notify> {
    SLICE1_PROCEED.get_or_init(|| Arc::new(Notify::new()))
}

struct SliceHandler {
    queue: Arc<Queue>,
}

impl Handler for SliceHandler {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let slice = args["slice"].as_i64().unwrap_or(0);
            if slice == 3 {
                SLICE3_RAN.store(true, Ordering::SeqCst);
                return Outcome::Completed;
            }
            if slice == 2 {
                SLICE2_RAN.store(true, Ordering::SeqCst);
            } else {
                slice1_started().notify_one();
                db.release();
                slice1_proceed().notified().await;
            }
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("missing_scope");
            };
            let Ok(client) = db.get_mut().await else {
                return Outcome::Retry("db_unavailable");
            };
            let Ok(mut tx) = execution
                .begin(client, "web.hold_ai_jobs.slice_continue")
                .await
            else {
                return Outcome::Retry("tx_unavailable");
            };
            // A job-channel scope may not start a new job: the next slice
            // goes through enqueue_next so its AI marker carries.
            let refused = matches!(
                self.queue
                    .enqueue_for(&mut tx, scope, SLICE_WORKER, json!({"slice": slice + 1}))
                    .await,
                Err(Error::Refused(_))
            );
            ENQUEUE_FOR_REFUSED.store(refused, Ordering::SeqCst);
            if !refused {
                return Outcome::Cancel("enqueue_for_not_refused");
            }
            let Ok(next) = self
                .queue
                .enqueue_next(
                    &mut tx,
                    execution,
                    scope,
                    SLICE_WORKER,
                    json!({"slice": slice + 1}),
                )
                .await
            else {
                return Outcome::Retry("enqueue_failed");
            };
            if tx.commit().await.is_err() {
                return Outcome::Retry("commit_failed");
            }
            let next_id = if slice == 2 {
                &SLICE3_JOB_ID
            } else {
                &SLICE2_JOB_ID
            };
            next_id.store(next.id(), Ordering::SeqCst);
            Outcome::Completed
        })
    }
}

fn slice_args(args: Value) -> Result<Value> {
    if args["slice"].as_i64().is_some_and(|n| (1..=3).contains(&n)) {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}

inventory::submit! {
    Module {
        id: SLICE_MODULE,
        layer: Layer::Base,
        dependencies: &["base/queue", "base/database"],
        migrations: &[],
        services: &[Service {
            id: SLICE_SERVICE,
            factory: |services| {
                let queue = services.get::<Queue>(bilibi_queue::SERVICE)?;
                Ok(Arc::new(HandlerService(Arc::new(SliceHandler { queue }))))
            },
        }],
    }
}
inventory::submit! {
    Module {
        id: INVITATION_MODULE,
        layer: Layer::Core,
        dependencies: &["core/activity"],
        migrations: &[],
        services: &[],
    }
}
inventory::submit! {
    Contribution::new(
        INVITATION_GATES,
        "walkthrough.pause_invitation",
        Provenance { module: INVITATION_MODULE, source: file!(), line: line!() },
        &InvitationGate {
            may_ask: |_, _| Box::pin(async { Ok(true) }),
            allow: |_, _, invitee, _| Box::pin(async move {
                if invitee.email == "guest@example.test" && PAUSE_INVITATION.swap(false, Ordering::SeqCst) {
                    INVITATION_READY.notify_one();
                    tokio::time::timeout(Duration::from_secs(10), INVITATION_PROCEED.notified())
                        .await
                        .map_err(internal)?;
                }
                Ok(true)
            }),
        },
    )
}
inventory::submit! {
    Contribution::new(
        WORKERS,
        SLICE_WORKER,
        Provenance { module: SLICE_MODULE, source: file!(), line: line!() },
        &Worker {
            max_attempts: 3,
            validate: slice_args,
        },
    )
}
inventory::submit! {
    Contribution::new(
        AI_TENANT_OFF_POLICIES,
        SLICE_WORKER,
        Provenance { module: SLICE_MODULE, source: file!(), line: line!() },
        &OnAiTenantOff::Hold,
    )
}
inventory::submit! {
    Contribution::new(
        HANDLERS,
        SLICE_WORKER,
        Provenance { module: SLICE_MODULE, source: file!(), line: line!() },
        &HandlerBinding {
            service: SLICE_SERVICE,
            capability: "admin.import.create",
        },
    )
}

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
        "request_key":plan.json()["request_key"],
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
    let queue = app.services.get::<Queue>(bilibi_queue::SERVICE)?;
    let mutations = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;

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
    // The starter's colleague (#1179): Alex Admin, with a desk in company 1.
    let colleague_raw = "cccc3333333333333333333333333333";
    let colleague_id = bilibi_base::session::session_id(colleague_raw);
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
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE users SET identity_id=$1, person_id=100, last_desk_id=100 WHERE tenant_id=2 AND id=5",
                &[&identity_id],
            )
            .await?;
        client
            .batch_execute(
                "INSERT INTO persons(id,tenant_id,name,kind,code) VALUES(101,1,'Alex Admin','human','alex_admin') ON CONFLICT (id) DO NOTHING; INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1) ON CONFLICT DO NOTHING; UPDATE users SET person_id=101, last_desk_id=1 WHERE tenant_id=1 AND id=4",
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
            "admin.export.view",
            "admin.person.export",
            "admin.bulk-update.view",
            "admin.person.list",
            "admin.person.view",
            "admin.person.update",
            "admin.person.bulk-update",
            "products.manage",
            "products.view",
            "core.activity.view",
            "core.activity.manage",
        ] {
            client
                .execute(
                    "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1),(1,4,$1) ON CONFLICT DO NOTHING",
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
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,4,'csrf-t1-colleague',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&colleague_id],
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
    let colleague = {
        let client = db.get().await?;
        sessions.check(&**client, colleague_raw).await?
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

    // Queue an AI fast-load import that we simulate as retryable (attempt = 1, attempted_at set)
    // before shutoff to prove B1(b): retryable AI jobs are held too.
    let (_, c_retry) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": "ai-retryable.json",
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [["HOLD-RETRY-1", "Retryable Item", "goods", "pcs"]]
        }),
    )
    .await?;
    let import_retryable_id = op_result(&c_retry)["id"].as_i64().unwrap_or(0);

    // Queue an AI bulk export (OnAiTenantOff::Cancel) to prove B3: non-hold workers are
    // cancelled with failure_code = ai_tenant_off instead of getting stuck in held.
    let (p_exp, c_exp) = api_plan_and_commit(
        &addr,
        &token_t1,
        "base.bulk_data.export.start",
        json!({
            "record_type": "core/person.contacts",
            "columns": ["name", "code"],
            "filter": "{}"
        }),
    )
    .await?;
    checks.check(
        "AI bulk export (Cancel policy) queued",
        p_exp.status == 200 && c_exp.status == 200,
        format!("plan={} commit={}", p_exp.status, c_exp.status),
    );
    let export_cancel_id = op_result(&c_exp)["id"].as_i64().unwrap_or(0);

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
                company: None,
            },
            b"{\"code\":\"BROWSER-1\",\"name\":\"Browser Item 1\",\"kind\":\"goods\",\"base_unit\":\"pcs\"}\n",
            None,
        )
        .await?
        .map_err(|msg| internal(format!("browser upload_raw: {msg}")))?
        .id;

    // An AI app schedules a meeting with an email guest and sends the invites
    // (Cancel policy), so the switch-off cancels the invitation job.
    let meeting_start = "2099-01-05T10:00:00Z";
    let (_, c_meeting) = api_plan_and_commit(
        &addr,
        &token_t1,
        "core.activity.create",
        json!({"tags": ["meeting"], "title": "AI invitation meeting", "starts_at": meeting_start, "ends_at": "2099-01-05T11:00:00Z"}),
    )
    .await?;
    let meeting_id: i64 = db
        .get()
        .await?
        .query_opt(
            "SELECT id FROM core_activities WHERE tenant_id=1 AND subject='AI invitation meeting'",
            &[],
        )
        .await?
        .ok_or_else(|| internal(format!("create: {}", c_meeting.body)))?
        .get(0);
    api_plan_and_commit(
        &addr,
        &token_t1,
        "core.activity.add_guest",
        json!({"id": meeting_id, "guest": {"email": "guest@example.test"}}),
    )
    .await?;
    let (p_invites, c_invites) = api_plan_and_commit(
        &addr,
        &token_t1,
        "core.activity.send_invites",
        json!({"id": meeting_id}),
    )
    .await?;
    let planned = &p_invites.json()["results"][0]["preview"]["result"];
    let queued = op_result(&c_invites);
    checks.check(
        "An invitation plan and queue entry do not claim an email was sent",
        planned["email_planned"] == 1
            && planned.get("email_queued").is_none()
            && planned.get("emailed").is_none()
            && queued["email_queued"] == 1
            && queued.get("emailed").is_none()
            && queued["guests"][0]["invited_at"].is_string()
            && queued["guests"][0]["invite_sent_at"].is_null(),
        format!("plan={} commit={}", p_invites.status, c_invites.status),
    );
    let job_invites: i64 = db
        .get()
        .await?
        .query_opt(
            "SELECT id FROM base_queue_jobs WHERE tenant_id=1 AND worker_id='core/activity-invites'",
            &[],
        )
        .await?
        .ok_or_else(|| internal(format!("send_invites: {}", c_invites.body)))?
        .get(0);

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
    let job_import_retryable: i64 = bulk
        .run(&**db.get().await?, &browser_t1, import_retryable_id)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_export_cancel: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT job_id FROM base_bulk_data_exports WHERE tenant_id=1 AND id=$1",
            &[&export_cancel_id],
        )
        .await?
        .get(0);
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

    // N2: Verify base.bulk_data.update.resume is not offered to AI connections.
    let ops_reply = send_http(
        &addr,
        "GET",
        "/api/v1/search?q=bulk_data.update",
        &[("Authorization", &format!("Bearer {token_t1}"))],
        b"",
    )
    .await?;
    let desc_reply = send_http(
        &addr,
        "GET",
        "/api/v1/operations/base.bulk_data.update.resume",
        &[("Authorization", &format!("Bearer {token_t1}"))],
        b"",
    )
    .await?;
    checks.check(
        "N2: base.bulk_data.update.resume is absent from AI search and describe",
        ops_reply.status == 200
            && !ops_reply.body.contains("base.bulk_data.update.resume")
            && desc_reply.status == 404,
        format!("search={} describe={}", ops_reply.status, desc_reply.status),
    );

    // Enqueue slice 1 of our AI-started walkthrough slice worker so the real executor
    // is actively executing it when AI Connect turns off (B1a).
    let ai_scope_t1 = browser_t1.clone().for_agent(
        conn_t1,
        Some(session_t1_id.as_str()),
        "walkthrough-slice".into(),
        None,
    );
    let job_slice1 = {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(client, ai_scope_t1.mutation_context("walkthrough.slice1"))
            .await?;
        let j = queue
            .enqueue_for(&mut tx, &ai_scope_t1, SLICE_WORKER, json!({"slice": 1}))
            .await?;
        tx.commit().await?;
        j.id()
    };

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

        // Mark job_import_retryable as retryable with attempt=1, attempted_at set (B1b).
        client
            .execute(
                "UPDATE base_queue_jobs SET state='retryable', attempt=1, attempted_at=clock_timestamp(), available_at=clock_timestamp()+interval '10 minutes' WHERE id=$1",
                &[&job_import_retryable],
            )
            .await?;
        // Keep the 4 browser-testable held jobs + export scheduled 10 minutes out briefly
        // so starting the executor to claim slice 1 does not run them before switch-off.
        client
            .execute(
                "UPDATE base_queue_jobs SET state='scheduled', available_at=clock_timestamp()+interval '10 minutes' WHERE id = ANY($1)",
                &[&vec![job_import_resume, job_import_cancel, job_update_resume, job_update_cancel, job_export_cancel, job_import_t2, job_invites]],
            )
            .await?;
    }

    // Start the real Queue executor now so slice 1 is genuinely executing when switch-off runs.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let executor = Executor::from_services(
        &app.services,
        &pool,
        Config {
            concurrency: 1,
            poll_interval: Duration::from_millis(100),
            ..Config::default()
        },
    )
    .map_err(|e| internal(format!("executor: {e:?}")))?;
    let exec_handle = tokio::spawn(async move {
        let _ = executor.run(shutdown_rx).await;
    });

    // Wait for slice 1 to be actively executing inside the real executor.
    tokio::time::timeout(Duration::from_secs(10), slice1_started().notified())
        .await
        .map_err(|_| internal("slice 1 did not start"))?;

    // B2: Open a concurrent AI write transaction on its own task (ADR 38) through
    // AgentAccess::prove(lock = true) with NO job inserted before switch-off starts
    // (so Queue's own hold lock is not held yet). Switch-off must wait on the
    // Settings shared lock acquired by prove(lock = true), then hold the job once
    // the in-flight transaction inserts it and commits.
    let inflight_ready = Arc::new(Notify::new());
    let inflight_commit = Arc::new(Notify::new());
    let inflight_ready_bg = inflight_ready.clone();
    let inflight_commit_bg = inflight_commit.clone();
    let pool_bg = pool.clone();
    let mutations_bg = mutations.clone();
    let grants_bg = grants.clone();
    let token_inflight = token_t1.clone();
    let ai_scope_bg = ai_scope_t1.clone();
    let queue_bg = queue.clone();
    let inflight_task = tokio::spawn(async move {
        let mut inflight_db = pool_bg.open();
        let claims = grants_bg
            .authenticate(&inflight_db, &token_inflight, None)
            .await
            .map_err(|e| internal(format!("inflight authenticate: {e:?}")))?;
        let inflight_client = inflight_db.get_mut().await?;
        let mut inflight_tx = mutations_bg
            .begin(
                inflight_client,
                ai_scope_bg.mutation_context("walkthrough.inflight_ai"),
            )
            .await?;
        let proved_scope = grants_bg
            .prove(
                inflight_tx.sql(),
                &claims,
                true,
                "walkthrough-inflight-b2",
                None,
            )
            .await
            .map_err(|e| internal(format!("inflight prove: {e:?}")))?;
        inflight_ready_bg.notify_one();
        inflight_commit_bg.notified().await;
        let job_id = queue_bg
            .enqueue_for(
                &mut inflight_tx,
                &proved_scope,
                SLICE_WORKER,
                json!({"slice": 3}),
            )
            .await?
            .id();
        inflight_tx.commit().await?;
        Ok::<i64, Error>(job_id)
    });
    tokio::time::timeout(Duration::from_secs(10), inflight_ready.notified())
        .await
        .map_err(|_| internal("inflight tx did not acquire shared lock via prove(lock=true)"))?;

    // 2. Turn Tenant 1 AI Connect off concurrently while inflight_tx holds the shared lock.
    // Poll pg_stat_activity until the switch-off backend actually waits on the advisory lock
    // (never a fixed sleep, which would pass on a slow runner even without prove's lock).
    let addr_bg = addr.clone();
    let token_bg = token_t1.clone();
    let switch_task = tokio::spawn(async move {
        api_plan_and_commit(&addr_bg, &token_bg, SWITCH_OFF_TENANT_AI, json!({})).await
    });
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut waited_for_inflight = false;
    while tokio::time::Instant::now() < wait_deadline {
        if switch_task.is_finished() {
            break;
        }
        let waiting: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND wait_event_type = 'Lock' AND wait_event = 'advisory'",
                &[],
            )
            .await?
            .get(0);
        if waiting > 0 && !switch_task.is_finished() {
            waited_for_inflight = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    inflight_commit.notify_one();
    let job_inflight_tx = inflight_task
        .await
        .map_err(|e| internal(format!("inflight task: {e}")))??;
    let (sp, sc) = switch_task
        .await
        .map_err(|e| internal(format!("switch task: {e}")))??;
    let held_count = op_result(&sc)["held_jobs"].as_u64().unwrap_or(999);
    let cancelled_count = op_result(&sc)["cancelled_jobs"].as_u64().unwrap_or(999);
    checks.check(
        "B2 & B3: Switch-off waits for in-flight AI tx, holds 6 Hold-policy jobs (incl. retryable & in-flight) and cancels 2 Cancel-policy jobs",
        waited_for_inflight
            && sp.status == 200
            && sc.status == 200
            && held_count == 6
            && cancelled_count == 2,
        format!(
            "waited={waited_for_inflight} plan={} commit={} held_jobs={held_count} cancelled_jobs={cancelled_count}",
            sp.status, sc.status
        ),
    );

    {
        let client = db.get().await?;
        let s_imp_res = bilibi_queue::lookup(&**client, 1, job_import_resume).await?;
        let s_imp_can = bilibi_queue::lookup(&**client, 1, job_import_cancel).await?;
        let s_upd_res = bilibi_queue::lookup(&**client, 1, job_update_resume).await?;
        let s_upd_can = bilibi_queue::lookup(&**client, 1, job_update_cancel).await?;
        let s_retry = bilibi_queue::lookup(&**client, 1, job_import_retryable).await?;
        let s_inflight = bilibi_queue::lookup(&**client, 1, job_inflight_tx).await?;
        let s_export = bilibi_queue::lookup(&**client, 1, job_export_cancel).await?;
        let s_slice1 = bilibi_queue::lookup(&**client, 1, job_slice1).await?;
        let s_t2 = bilibi_queue::lookup(&**client, 2, job_import_t2).await?;
        checks.check(
            "Hold-policy AI jobs (including retryable B1b and in-flight B2) are held with ai_tenant_off",
            s_imp_res.state == State::Held
                && s_imp_res.hold_reason.as_deref() == Some("ai_tenant_off")
                && s_imp_can.state == State::Held
                && s_upd_res.state == State::Held
                && s_upd_res.hold_reason.as_deref() == Some("ai_tenant_off")
                && s_upd_can.state == State::Held
                && s_retry.state == State::Held
                && s_retry.hold_reason.as_deref() == Some("ai_tenant_off")
                && s_inflight.state == State::Held
                && s_inflight.hold_reason.as_deref() == Some("ai_tenant_off"),
            format!(
                "imp_res={:?} retry={:?} inflight={:?}",
                s_imp_res.state, s_retry.state, s_inflight.state
            ),
        );
        checks.check(
            "B3: Cancel-policy AI export is cancelled with failure_code=ai_tenant_off",
            s_export.state == State::Cancelled
                && s_export.failure_code.as_deref() == Some("ai_tenant_off"),
            format!("export={:?}({:?})", s_export.state, s_export.failure_code),
        );
        checks.check(
            "Running AI slice 1 and Tenant 2 AI job are untouched by Tenant 1 switch-off",
            s_slice1.state == State::Executing && s_t2.state == State::Scheduled,
            format!("slice1={:?} t2={:?}", s_slice1.state, s_t2.state),
        );
    }

    // The ending hooks, told by the executor's endings loop.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let uninvited = loop {
        let uninvited: bool = db
            .get()
            .await?
            .query_one(
                "SELECT invited_at IS NULL FROM core_activity_guests WHERE tenant_id=1 AND activity_id=$1 AND guest_email='guest@example.test'",
                &[&meeting_id],
            )
            .await?
            .get(0);
        if uninvited || tokio::time::Instant::now() >= deadline {
            break uninvited;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    checks.check(
        "The cancelled invitation job leaves no guest waiting for an email",
        uninvited,
        format!("job={job_invites} invited_at_cleared={uninvited}"),
    );

    // A reminder job is never AI-started, so end one as its starter would,
    // for a guest who was sent the invitation.
    db.get()
        .await?
        .execute(
            "UPDATE core_activity_guests SET invite_sent_at=now(), invite_sent_for_at=now() WHERE tenant_id=1 AND activity_id=$1",
            &[&meeting_id],
        )
        .await?;
    {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(client, browser_t1.mutation_context("walkthrough.reminder"))
            .await?;
        let job = queue
            .enqueue_for(
                &mut tx,
                &browser_t1,
                "core/activity-guest-reminders",
                json!({"activity_id": meeting_id, "at": meeting_start, "minutes": 15}),
            )
            .await?
            .id();
        bilibi_queue::cancel_for(&mut tx, &browser_t1, job).await?;
        tx.commit().await?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let not_sent = loop {
        let not_sent: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='core.activity.activity' AND auditable_id=$1 AND new_values->>'guest_reminder'='not_sent'",
                &[&meeting_id.to_string()],
            )
            .await?
            .get(0);
        if not_sent > 0 || tokio::time::Instant::now() >= deadline {
            break not_sent;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    checks.check(
        "The cancelled guest reminder job is recorded on the activity as not sent",
        not_sent == 1,
        format!("audit_rows={not_sent}"),
    );

    // B1(a): Let running slice 1 finish and call Queue::enqueue_next for slice 2 while AI is off.
    // Slice 2 must preserve ai_connection_id and land directly in held (never run while AI is off).
    slice1_proceed().notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let job_slice2 = loop {
        let id = SLICE2_JOB_ID.load(Ordering::SeqCst);
        if id > 0 {
            break id;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(internal("slice 1 did not enqueue slice 2"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let client = db.get().await?;
        let s_slice2 = bilibi_queue::lookup(&**client, 1, job_slice2).await?;
        let slice2_conn: Option<i64> = client
            .query_one(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id=$1",
                &[&job_slice2],
            )
            .await?
            .get(0);
        checks.check(
            "B1(a): Continuation slice queued after switch-off keeps ai_connection_id and is immediately held",
            slice2_conn == Some(conn_t1)
                && s_slice2.state == State::Held
                && s_slice2.hold_reason.as_deref() == Some("ai_tenant_off")
                && !SLICE2_RAN.load(Ordering::SeqCst),
            format!(
                "slice2_id={job_slice2} conn={slice2_conn:?} state={:?} reason={:?} ran={}",
                s_slice2.state,
                s_slice2.hold_reason,
                SLICE2_RAN.load(Ordering::SeqCst)
            ),
        );

        // B1(b) expired-lease claim-time hold: now that slice 1 has released the
        // executor slot while AI Connect is still off, set a Hold-policy AI job to
        // executing with an expired lease. The real Executor's claim loop must reap
        // and immediately hold it without incrementing attempt or running it.
        client
            .execute(
                "UPDATE base_queue_jobs
                 SET state = 'executing',
                     attempt = 1,
                     attempted_at = clock_timestamp(),
                     held_at = NULL,
                     hold_reason = NULL,
                     lease_token = 'expired-lease-token',
                     lease_expires_at = clock_timestamp() - interval '1 minute'
                 WHERE id = $1",
                &[&job_import_retryable],
            )
            .await?;
    }
    let exp_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let s_expired = loop {
        let status = bilibi_queue::lookup(&**db.get().await?, 1, job_import_retryable).await?;
        if status.state == State::Held || tokio::time::Instant::now() >= exp_deadline {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    checks.check(
        "B1(b): Expired lease of AI job while AI Connect is off is held by claim without running",
        s_expired.state == State::Held
            && s_expired.hold_reason.as_deref() == Some("ai_tenant_off")
            && s_expired.attempt == 1,
        format!(
            "state={:?} reason={:?} attempt={}",
            s_expired.state, s_expired.hold_reason, s_expired.attempt
        ),
    );

    // C2: The starter resumes held slice 2 in the browser while AI Connect is
    // still off. A browser resume takes the work over: slice 2 runs, and the
    // slice 3 it queues is no longer AI work, so it is available, not held.
    {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(
                client,
                browser_t1.mutation_context("walkthrough.resume_slice2"),
            )
            .await?;
        bilibi_queue::resume_for(&mut tx, &browser_t1, job_slice2).await?;
        tx.commit().await?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let job_slice3 = loop {
        let id = SLICE3_JOB_ID.load(Ordering::SeqCst);
        if id > 0 {
            break id;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(internal("resumed slice 2 did not enqueue slice 3"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let mut s_slice3 = bilibi_queue::lookup(&**db.get().await?, 1, job_slice3).await?;
    let first_slice3_state = s_slice3.state;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while s_slice3.state != State::Completed
        && s_slice3.state != State::Held
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        s_slice3 = bilibi_queue::lookup(&**db.get().await?, 1, job_slice3).await?;
    }
    {
        let client = db.get().await?;
        let conns: Vec<Option<i64>> = client
            .query(
                "SELECT ai_connection_id FROM base_queue_jobs WHERE id = ANY($1) ORDER BY id",
                &[&vec![job_slice2, job_slice3]],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let audit_conn: Option<i64> = client
            .query_opt(
                "SELECT (old_values->>'ai_connection_id')::bigint FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/queue.job' AND auditable_id=$1 AND old_values->>'state'='held' AND new_values->>'state'='available'",
                &[&job_slice2.to_string()],
            )
            .await?
            .and_then(|row| row.get(0));
        checks.check(
            "C2: Browser resume of a held slice while AI Connect is off clears ai_connection_id; its next slice is available, not held, and runs",
            SLICE2_RAN.load(Ordering::SeqCst)
                && conns == vec![None, None]
                && first_slice3_state != State::Held
                && s_slice3.state == State::Completed
                && s_slice3.hold_reason.is_none()
                && SLICE3_RAN.load(Ordering::SeqCst)
                && audit_conn == Some(conn_t1),
            format!(
                "slice3_id={job_slice3} first_state={first_slice3_state:?} state={:?} reason={:?} conns={conns:?} slice3_ran={} audit_old_conn={audit_conn:?}",
                s_slice3.state,
                s_slice3.hold_reason,
                SLICE3_RAN.load(Ordering::SeqCst)
            ),
        );
        checks.check(
            "Queue::enqueue_for refuses a job-channel scope; the slice continues with enqueue_next",
            ENQUEUE_FOR_REFUSED.load(Ordering::SeqCst),
            format!("refused={}", ENQUEUE_FOR_REFUSED.load(Ordering::SeqCst)),
        );
    }

    let browser_final = wait_for_import_done(db, &bulk, &browser_t1, import_browser_id).await?;
    checks.check(
        "Executor completes browser-queued import while leaving held jobs untouched",
        browser_final == RunState::Completed,
        format!("browser={browser_final:?}"),
    );

    // A second invitation that ends unsent must not erase the first, which the
    // guest was emailed: invite, move the meeting, invite again and cancel.
    let activities = app.services.get::<Activities>(bilibi_activity::SERVICE)?;
    let mut resend_tx = mutations
        .begin(
            db.get_mut().await?,
            browser_t1.mutation_context("walkthrough.reinvite"),
        )
        .await?;
    // Give the first send its own task and unit while the resend transaction
    // is open, just as two independent requests would have.
    let send_pool = pool.clone();
    let send_mutations = mutations.clone();
    let send_activities = activities.clone();
    let send_scope = browser_t1.clone();
    tokio::spawn(async move {
        let mut send_db = send_pool.open();
        let mut tx = send_mutations
            .begin(
                send_db.get_mut().await?,
                send_scope.mutation_context("walkthrough.invite"),
            )
            .await?;
        send_activities
            .send_invites(
                &mut tx,
                &send_scope,
                meeting_id,
                &bilibi_activity::SendInvitesInput::default(),
            )
            .await
            .map_err(internal)?;
        tx.commit().await
    })
    .await
    .map_err(internal)??;
    let guest_state = "SELECT invited_at::text, invite_sent_at::text, COALESCE(invite_sent_for_at = invited_at, false) FROM core_activity_guests WHERE tenant_id=1 AND activity_id=$1 AND guest_email='guest@example.test'";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (first_request, first_sent): (String, String) = loop {
        let row = resend_tx
            .sql()
            .query_one(guest_state, &[&meeting_id])
            .await?;
        if row.get(2) {
            break (row.get(0), row.get(1));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(internal("the first invitation was not emailed"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    {
        let version: i64 = resend_tx
            .sql()
            .query_one(
                "SELECT version FROM core_activities WHERE tenant_id=1 AND id=$1",
                &[&meeting_id],
            )
            .await?
            .get(0);
        let moved = Patch {
            starts_at: Some("2099-01-06T10:00:00Z".parse().map_err(internal)?),
            ends_at: Some("2099-01-06T11:00:00Z".parse().map_err(internal)?),
            ..Patch::default()
        };
        activities
            .update(&mut resend_tx, &browser_t1, meeting_id, version, &moved)
            .await
            .map_err(internal)?;
        let resend = activities
            .send_invites(
                &mut resend_tx,
                &browser_t1,
                meeting_id,
                &bilibi_activity::SendInvitesInput::default(),
            )
            .await
            .map_err(internal)?;
        let guest = resend
            .guests
            .iter()
            .find(|guest| guest.email.as_deref() == Some("guest@example.test"))
            .ok_or(Error::Internal)?;
        checks.check(
            "A resend transaction started before acceptance records a new request after that send",
            matches!(
                (guest.invited_at, guest.invite_sent_at),
                (Some(requested), Some(sent)) if requested > sent
            ),
            format!(
                "requested={:?} previous send={:?}",
                guest.invited_at, guest.invite_sent_at
            ),
        );
        let job: i64 = resend_tx
            .sql()
            .query_one(
                "SELECT max(id) FROM base_queue_jobs WHERE tenant_id=1 AND worker_id='core/activity-invites'",
                &[],
            )
            .await?
            .get(0);
        bilibi_queue::cancel_for(&mut resend_tx, &browser_t1, job).await?;
        resend_tx.commit().await?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (invited, sent) = loop {
        let row = db
            .get()
            .await?
            .query_one(guest_state, &[&meeting_id])
            .await?;
        let state: (Option<String>, Option<String>) = (row.get(0), row.get(1));
        if state.0.as_ref() == Some(&first_request) || tokio::time::Instant::now() >= deadline {
            break state;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let activity_page = send_http(
        &addr,
        "GET",
        &format!("/activities/{meeting_id}"),
        &[("Cookie", &format!("__Host-bilibi_session={session_t1_raw}"))],
        b"",
    )
    .await?;
    checks.check(
        "A cancelled second invitation keeps the one already emailed, with nothing pending",
        invited.as_ref() == Some(&first_request)
            && sent.as_ref() == Some(&first_sent)
            && activity_page.status == 200
            && activity_page.body.contains("Invitation email sent")
            && !activity_page.body.contains("Invitation email unconfirmed"),
        format!(
            "invited_at={invited:?} invite_sent_at={sent:?} first_sent={first_sent} page={}",
            activity_page.status
        ),
    );

    let mailer = app
        .services
        .get::<bilibi_base::mail::Mailer>(bilibi_base::mail::SERVICE)?;
    let mailbox = mailer.dev_mailbox();
    let existing_mail: std::collections::HashSet<_> = mailbox
        .map(|mailbox| mailbox.entries())
        .transpose()
        .map_err(internal)?
        .into_iter()
        .flatten()
        .map(|entry| entry.id)
        .collect();
    PAUSE_INVITATION.store(true, Ordering::SeqCst);
    let mut requests = Vec::new();
    for delay in [false, true] {
        let mut tx = mutations
            .begin(
                db.get_mut().await?,
                browser_t1.mutation_context("walkthrough.invite"),
            )
            .await?;
        let invitation = activities
            .send_invites(
                &mut tx,
                &browser_t1,
                meeting_id,
                &bilibi_activity::SendInvitesInput::default(),
            )
            .await
            .map_err(internal)?;
        let request = invitation
            .guests
            .iter()
            .find(|guest| guest.email.as_deref() == Some("guest@example.test"))
            .and_then(|guest| guest.invited_at)
            .ok_or(Error::Internal)?;
        let send_id = invitation.send_id.ok_or(Error::Internal)?;
        let job: i64 = tx.sql().query_one(
            "SELECT id FROM base_queue_jobs WHERE tenant_id=1 AND worker_id='core/activity-invites' AND (args->>'send_id')::bigint=$1",
            &[&send_id],
        ).await?.get(0);
        if delay {
            tx.sql().execute(
                "UPDATE base_queue_jobs SET available_at=clock_timestamp()+interval '10 minutes' WHERE id=$1 AND tenant_id=1",
                &[&job],
            ).await?;
        }
        tx.commit().await?;
        requests.push((request, job));
        if !delay {
            tokio::time::timeout(Duration::from_secs(10), INVITATION_READY.notified())
                .await
                .map_err(|_| internal("the overlapping first invitation did not reach the gate"))?;
        }
    }
    INVITATION_PROCEED.notify_one();
    let (earlier, earlier_job) = requests[0];
    let (later, later_job) = requests[1];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let state: String = db
            .get()
            .await?
            .query_one(
                "SELECT state FROM base_queue_jobs WHERE tenant_id=1 AND id=$1",
                &[&earlier_job],
            )
            .await?
            .get(0);
        if state == "completed" {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(internal(format!(
                "the overlapping first invitation ended in {state}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if let Some(mailbox) = mailbox {
        let mut accepted = false;
        for entry in mailbox.entries().map_err(internal)? {
            if !existing_mail.contains(&entry.id)
                && mailbox
                    .read(&entry.id)
                    .map_err(internal)?
                    .contains("To: guest@example.test")
            {
                accepted = true;
                break;
            }
        }
        checks.check(
            "The transport accepted the earlier invitation",
            accepted,
            earlier,
        );
    }
    let guests = activities.guests(db, &browser_t1, meeting_id).await?;
    let guest = guests
        .iter()
        .find(|guest| guest.email.as_deref() == Some("guest@example.test"))
        .ok_or(Error::Internal)?;
    let acceptance = guest.invite_sent_at;
    checks.check(
        "An accepted earlier invitation leaves the newer request pending",
        guest.invited_at == Some(later)
            && guest.invite_sent_for_at == Some(earlier)
            && acceptance.is_some_and(|sent| sent >= later),
        format!("guest={guest:?}"),
    );
    let mut tx = mutations
        .begin(
            db.get_mut().await?,
            browser_t1.mutation_context("walkthrough.cancel_invite"),
        )
        .await?;
    bilibi_queue::cancel_for(&mut tx, &browser_t1, later_job).await?;
    tx.commit().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let guests = activities.guests(db, &browser_t1, meeting_id).await?;
        let guest = guests
            .iter()
            .find(|guest| guest.email.as_deref() == Some("guest@example.test"))
            .ok_or(Error::Internal)?;
        if guest.invited_at == Some(earlier) || tokio::time::Instant::now() >= deadline {
            checks.check(
                "Cancelling the newer request preserves the earlier acceptance",
                guest.invited_at == Some(earlier)
                    && guest.invite_sent_for_at == Some(earlier)
                    && acceptance.is_some()
                    && guest.invite_sent_at == acceptance,
                format!("guest={guest:?}"),
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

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
        "Import run page shows Held badge, AI Connect off explanation, Resume and Stop import",
        import_page.status == 200
            && import_page.body.contains("Held")
            && import_page
                .body
                .contains("waiting because AI Connect was turned off")
            && import_page.body.contains("import-resume")
            && import_page.body.contains("Stop import"),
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
            && (ai_res_upd.status == 400
                || ai_res_upd.status == 403
                || ai_res_upd.status == 404
                || ai_res_upd.json()["valid"] == false),
        format!(
            "import_resume={}({}) update_resume={}({})",
            ai_res_imp.status,
            ai_res_imp.json()["valid"],
            ai_res_upd.status,
            ai_res_upd.json()["valid"]
        ),
    );

    // 6. The starter leaves (#1179): their account is suspended, and a
    // colleague with a desk in the same company resumes held import #1 and
    // cancels held import #2 in the browser.
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='suspended' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    contracts
        .submit(
            db,
            &Call {
                scope: &colleague,
                credential: colleague_raw,
                service: "base/bulk_data.pages",
                event: "resume",
                contract: "base.bulk_data.import.resume",
            },
            json!({"run_id": import_resume_id, "version": imp_ver}),
        )
        .await
        .map_err(|e| internal(format!("resume import: {e:?}")))?;
    let resumed_import_state =
        wait_for_import_done(db, &bulk, &colleague, import_resume_id).await?;
    let resumed_import = bulk
        .run(&**db.get().await?, &colleague, import_resume_id)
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
        .run(&**db.get().await?, &colleague, import_cancel_id)
        .await?
        .version;
    contracts
        .submit(
            db,
            &Call {
                scope: &colleague,
                credential: colleague_raw,
                service: "base/bulk_data.pages",
                event: "cancel",
                contract: "base.bulk_data.import.cancel",
            },
            json!({"run_id": import_cancel_id, "version": cancel_imp_ver}),
        )
        .await
        .map_err(|e| internal(format!("cancel import: {e:?}")))?;
    let cancelled_import = bulk
        .run(&**db.get().await?, &colleague, import_cancel_id)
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

    // 7. The colleague resumes held bulk update #1 (Pending::HumanOnly) and cancels held bulk update #2.
    bulk.resume_update_in_browser(db, &colleague, update_resume_id, upd_ver)
        .await
        .map_err(|e| internal(format!("resume update: {e:?}")))?;
    let resumed_update_state =
        wait_for_update_done(db, &bulk, &colleague, update_resume_id).await?;
    checks.check(
        "Resumed bulk update completes",
        resumed_update_state == UpdateState::Completed,
        format!("state={resumed_update_state:?}"),
    );

    {
        // Someone else continuing a held run cancels the starter's held job and
        // queues a new one that runs as them, and Audit names them.
        let client = db.get().await?;
        let import_actor: Option<i64> = client
            .query_one(
                "SELECT j.actor_id FROM base_bulk_data_runs r JOIN base_queue_jobs j ON j.tenant_id=r.tenant_id AND j.id=r.job_id WHERE r.tenant_id=1 AND r.id=$1",
                &[&import_resume_id],
            )
            .await?
            .get(0);
        let update_actor: Option<i64> = client
            .query_one(
                "SELECT j.actor_id FROM base_bulk_data_updates u JOIN base_queue_jobs j ON j.tenant_id=u.tenant_id AND j.id=u.job_id WHERE u.tenant_id=1 AND u.id=$1",
                &[&update_resume_id],
            )
            .await?
            .get(0);
        let held_import = bilibi_queue::lookup(&**client, 1, job_import_resume).await?;
        let held_update = bilibi_queue::lookup(&**client, 1, job_update_resume).await?;
        let resumers: Vec<Option<i64>> = client
            .query(
                "SELECT actor_id FROM base_audit_mutations WHERE tenant_id=1 AND ((auditable_type='base/bulk_data.run' AND auditable_id=$1 AND old_values->>'version'=$3) OR (auditable_type='base/bulk_data.update' AND auditable_id=$2 AND old_values->>'held'='true' AND new_values->>'held'='false'))",
                &[
                    &import_resume_id.to_string(),
                    &update_resume_id.to_string(),
                    &imp_ver.to_string(),
                ],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        checks.check(
            "#1179: a colleague's resume of a suspended starter's held import and update runs as the colleague, cancels the held jobs, and Audit names the colleague",
            import_actor == Some(4)
                && update_actor == Some(4)
                && held_import.state == State::Cancelled
                && held_update.state == State::Cancelled
                && resumers.len() == 2
                && resumers.iter().all(|actor| *actor == Some(4)),
            format!(
                "import_actor={import_actor:?} update_actor={update_actor:?} held_import={:?} held_update={:?} resumers={resumers:?}",
                held_import.state, held_update.state
            ),
        );
    }

    let cancel_upd_ver = bulk
        .update(&**db.get().await?, &colleague, update_cancel_id)
        .await?
        .version;
    contracts
        .submit(
            db,
            &Call {
                scope: &colleague,
                credential: colleague_raw,
                service: "base/bulk_data.pages",
                event: "cancel_update",
                contract: "base.bulk_data.update.cancel",
            },
            json!({"update_id": update_cancel_id, "version": cancel_upd_ver}),
        )
        .await
        .map_err(|e| internal(format!("cancel update: {e:?}")))?;
    let cancelled_update = bulk
        .update(&**db.get().await?, &colleague, update_cancel_id)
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

    // 8. Audit records each hold (6 from switch-off + 1 continuation slice = 7),
    // each AI-off cancel (1), and each resume of a held job (slice 2 = 1; the
    // colleague's resumes queue new jobs instead).
    {
        let client = db.get().await?;
        let held_audit_count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/queue.job' AND new_values->>'state'='held' AND new_values->>'hold_reason'='ai_tenant_off'",
                &[],
            )
            .await?
            .get(0);
        let cancelled_audit_count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/queue.job' AND new_values->>'state'='cancelled' AND new_values->>'failure_code'='ai_tenant_off'",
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
            "Audit records switch-off and off-slice holds (7), AI-off cancels (2) and resumes (1)",
            held_audit_count == 7 && cancelled_audit_count == 2 && resumed_audit_count == 1,
            format!("held_mutations={held_audit_count} cancelled_mutations={cancelled_audit_count} resumed_mutations={resumed_audit_count}"),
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
