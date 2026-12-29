//! Walkthrough of what happens to the background jobs an AI bot started when
//! its owner disconnects (revokes) it or switches it off.
//!
//! Proves:
//! 1. Revoking a connection in the browser holds its Hold-policy jobs
//!    (`available`, `scheduled`, `retryable`) with
//!    `hold_reason = 'ai_connection_revoked'` and cancels its default
//!    Cancel-policy jobs with that `failure_code`, in the revoke's own audited
//!    write and in every tenant the connection worked in. Another connection's
//!    jobs and browser-queued jobs are untouched.
//! 2. A slice that was running at the revoke finishes, and the next slice it
//!    queues through `Queue::enqueue_next` is inserted `held`, never run.
//! 3. A job that becomes claimable again past the revoke (a retry or a reaped
//!    lease) is held or cancelled where the queue claims it, not run.
//! 4. Bulk Data import and update pages say the run waits because the AI bot
//!    that started it was disconnected, or switched off.
//! 5. A person takes the work over in the browser: a resumed held job and a
//!    retried cancelled job lose `ai_connection_id` and run to the end.
//! 6. Switching a connection off does the same with `ai_connection_off`,
//!    through both doors (the page operation and `set_enabled`). Switching it
//!    back on clears the marker and resumes nothing; a job it queues while off
//!    is stopped at insert.
//! 7. Migration `core-agent-033-jobs-of-ended-connections` records the marker
//!    for connections ended earlier and leaves a replaced connection alone.
//!
//! Pass `--serve` with `APP_ORIGIN` and `BIND_ADDR` to serve a disposable
//! instance with runs held by a disconnect and by a switch-off, and one live
//! connection, for browser proof.
//!
//! Environment: BILIBI_DISPOSABLE_REVOKE_AI_JOBS_DEMO=yes and DATABASE_URL.
use bilibi_base::agent_api::page::{Call, PageContracts};
use bilibi_base::bulk_data::BulkData;
use bilibi_core::agent::{AgentAccess, Decision, OAuthError, CLIENT_ID, SWITCH_OFF_CONNECTION};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance, Service};
use bilibi_queue::{
    Config, Execution, Executor, Handler, HandlerBinding, HandlerFuture, HandlerService,
    OnAiTenantOff, Outcome, Queue, Worker, AI_TENANT_OFF_POLICIES, HANDLERS, WORKERS,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{watch, Notify},
};

const MODULE: &str = "base/revoke_ai_jobs";
/// Three slices, each queuing the next: the owner shows `held` (Hold policy).
const SLICE_WORKER: &str = "base/revoke-ai-jobs-slice";
const SLICE_SERVICE: &str = "base/revoke_ai_jobs.slice";
/// One step, no policy contributed: the default (Cancel) applies.
const ONCE_WORKER: &str = "base/revoke-ai-jobs-once";
const ONCE_SERVICE: &str = "base/revoke_ai_jobs.once";
const REVOKED: &str = "ai_connection_revoked";
const OFF: &str = "ai_connection_off";

/// Every `(chain, slice)` the slice worker ran, and `(0, tag)` for each once job.
static RAN: Mutex<Vec<(i64, i64)>> = Mutex::new(Vec::new());
static GATE_STARTED: Notify = Notify::const_new();
static GATE_PROCEED: Notify = Notify::const_new();

fn ran(chain: i64, slice: i64) -> bool {
    RAN.lock().is_ok_and(|ran| ran.contains(&(chain, slice)))
}
fn record(chain: i64, slice: i64) {
    if let Ok(mut ran) = RAN.lock() {
        ran.push((chain, slice));
    }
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
            let chain = args["chain"].as_i64().unwrap_or(0);
            let slice = args["slice"].as_i64().unwrap_or(0);
            if args["gate"] == true {
                GATE_STARTED.notify_one();
                db.release();
                GATE_PROCEED.notified().await;
            }
            record(chain, slice);
            if slice >= 3 {
                return Outcome::Completed;
            }
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("missing_scope");
            };
            let Ok(client) = db.get_mut().await else {
                return Outcome::Retry("db_unavailable");
            };
            let Ok(mut tx) = execution
                .begin(client, "web.revoke_ai_jobs.next_slice")
                .await
            else {
                return Outcome::Retry("tx_unavailable");
            };
            if self
                .queue
                .enqueue_next(
                    &mut tx,
                    execution,
                    scope,
                    SLICE_WORKER,
                    json!({"chain": chain, "slice": slice + 1}),
                )
                .await
                .is_err()
            {
                return Outcome::Retry("enqueue_failed");
            }
            if tx.commit().await.is_err() {
                return Outcome::Retry("commit_failed");
            }
            Outcome::Completed
        })
    }
}
struct OnceHandler;
impl Handler for OnceHandler {
    fn perform<'a>(
        &'a self,
        _db: &'a mut Db,
        _execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            record(0, args["tag"].as_i64().unwrap_or(0));
            Outcome::Completed
        })
    }
}

fn slice_args(args: Value) -> Result<Value> {
    let within = |key: &str, max: i64| args[key].as_i64().is_some_and(|n| (1..=max).contains(&n));
    if within("chain", 9) && within("slice", 3) {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}
fn once_args(args: Value) -> Result<Value> {
    if args["tag"].as_i64().is_some_and(|n| (1..=99).contains(&n)) {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Base,
        dependencies: &["base/queue", "base/database"],
        migrations: &[],
        services: &[
            Service {
                id: SLICE_SERVICE,
                factory: |services| {
                    let queue = services.get::<Queue>(bilibi_queue::SERVICE)?;
                    Ok(Arc::new(HandlerService(Arc::new(SliceHandler { queue }))))
                },
            },
            Service {
                id: ONCE_SERVICE,
                factory: |_| Ok(Arc::new(HandlerService(Arc::new(OnceHandler)))),
            },
        ],
    }
}
inventory::submit! { Contribution::new(WORKERS, SLICE_WORKER, provenance!(), &Worker { max_attempts: 3, validate: slice_args }) }
inventory::submit! { Contribution::new(AI_TENANT_OFF_POLICIES, SLICE_WORKER, provenance!(), &OnAiTenantOff::Hold) }
inventory::submit! { Contribution::new(HANDLERS, SLICE_WORKER, provenance!(), &HandlerBinding { service: SLICE_SERVICE, capability: "admin.import.create" }) }
inventory::submit! { Contribution::new(WORKERS, ONCE_WORKER, provenance!(), &Worker { max_attempts: 3, validate: once_args }) }
inventory::submit! { Contribution::new(HANDLERS, ONCE_WORKER, provenance!(), &HandlerBinding { service: ONCE_SERVICE, capability: "admin.import.create" }) }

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
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    Ok(HttpReply {
        status,
        body: if chunked {
            decode_chunked(body)
        } else {
            body.to_owned()
        },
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

/// Approves one AI bot for `actor` and returns its connection and access token.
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
    let client = db.get().await.map_err(Error::from)?;
    client
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await
        .map_err(Error::from)?;
    let tokens = grants.exchange(db, CLIENT_ID, &start.device_code).await?;
    let client = db.get().await.map_err(Error::from)?;
    let id: i64 = client
        .query_one(
            "SELECT max(id) FROM core_agent_connections WHERE agent_id=$1",
            &[&label],
        )
        .await
        .map_err(Error::from)?
        .get(0);
    // Save without asking, so the bot queues imports and updates directly.
    client
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review' WHERE id=$1",
            &[&id],
        )
        .await
        .map_err(Error::from)?;
    Ok((id, tokens.access_token))
}

/// One AI write through `/api/v1`, saved without a review; its result.
async fn api_write(addr: &str, access: &str, operation: &str, input: Value) -> Result<Value> {
    let authorization = format!("Bearer {access}");
    let headers = [
        ("Authorization", authorization.as_str()),
        ("Content-Type", "application/json"),
    ];
    let operations = json!([{"key": operation, "input": input}]);
    let plan = send_http(
        addr,
        "POST",
        "/api/v1/plans",
        &headers,
        &serde_json::to_vec(&json!({"operations": operations})).map_err(internal)?,
    )
    .await?;
    if plan.status != 200 || plan.json()["valid"] != true {
        return Err(internal(format!(
            "plan {operation}: {} {}",
            plan.status, plan.body
        )));
    }
    let commit = send_http(
        addr,
        "POST",
        "/api/v1/plans/commit",
        &headers,
        &serde_json::to_vec(&json!({
            "request_key": plan.json()["request_key"],
            "operations": operations,
            "without_review": true,
        }))
        .map_err(internal)?,
    )
    .await?;
    if commit.status != 200 {
        return Err(internal(format!(
            "commit {operation}: {} {}",
            commit.status, commit.body
        )));
    }
    Ok(commit.json()["results"][0]["result"]["result"].clone())
}

async fn load_products(addr: &str, access: &str, code: &str) -> Result<i64> {
    let run = api_write(
        addr,
        access,
        "base.bulk_data.import.load",
        json!({
            "record_type": "core.product.create",
            "file_name": format!("{code}.json"),
            "columns": ["code", "name", "kind", "base_unit"],
            "rows": [[code, format!("{code} item"), "goods", "pcs"]]
        }),
    )
    .await?;
    run["id"].as_i64().ok_or(Error::Internal)
}

/// A job's state, hold reason, failure code and AI connection.
struct Job {
    state: String,
    hold_reason: Option<String>,
    failure_code: Option<String>,
    connection: Option<i64>,
}
impl Job {
    fn held_for(&self, reason: &str) -> bool {
        self.state == "held" && self.hold_reason.as_deref() == Some(reason)
    }
    fn cancelled_for(&self, reason: &str) -> bool {
        self.state == "cancelled" && self.failure_code.as_deref() == Some(reason)
    }
}
impl std::fmt::Display for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}/{}",
            self.state,
            self.hold_reason.as_deref().unwrap_or("-"),
            self.failure_code.as_deref().unwrap_or("-")
        )
    }
}
async fn job(db: &Db, id: i64) -> Result<Job> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT state,hold_reason,failure_code,ai_connection_id FROM base_queue_jobs WHERE id=$1",
            &[&id],
        )
        .await?;
    Ok(Job {
        state: row.get(0),
        hold_reason: row.get(1),
        failure_code: row.get(2),
        connection: row.get(3),
    })
}
/// Waits up to ten seconds for the job to reach one of `states`.
async fn settled(db: &Db, id: i64, states: &[&str]) -> Result<Job> {
    for _ in 0..200 {
        let now = job(db, id).await?;
        if states.contains(&now.state.as_str()) {
            return Ok(now);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    job(db, id).await
}
/// The slice of `chain` that Queue holds as its own job, once it exists.
async fn slice_job(db: &Db, chain: i64, slice: i64) -> Result<i64> {
    for _ in 0..200 {
        let found = db
            .get()
            .await?
            .query_opt(
                "SELECT id FROM base_queue_jobs WHERE worker_id=$1 AND (args->>'chain')::bigint=$2 AND (args->>'slice')::bigint=$3 ORDER BY id DESC LIMIT 1",
                &[&SLICE_WORKER, &chain, &slice],
            )
            .await?;
        if let Some(row) = found {
            return Ok(row.get(0));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(internal(format!(
        "chain {chain} slice {slice} was never queued"
    )))
}
async fn enqueue(
    db: &mut Db,
    mutations: &MutationBoundary,
    queue: &Queue,
    scope: &Scope,
    worker: &str,
    args: Value,
) -> Result<i64> {
    let client = db.get_mut().await?;
    let mut tx = mutations
        .begin(client, scope.mutation_context("walkthrough.enqueue"))
        .await?;
    let job = queue.enqueue_for(&mut tx, scope, worker, args).await?;
    tx.commit().await?;
    Ok(job.id())
}
/// Keeps jobs out of the executor's reach until the walkthrough releases them.
async fn park(db: &Db, ids: &[i64]) -> Result<()> {
    db.get()
        .await?
        .execute(
            "UPDATE base_queue_jobs SET state='scheduled', available_at=clock_timestamp()+interval '10 minutes' WHERE id=ANY($1) AND state='available'",
            &[&ids],
        )
        .await?;
    Ok(())
}
async fn release(db: &Db, ids: &[i64]) -> Result<()> {
    db.get()
        .await?
        .execute(
            "UPDATE base_queue_jobs SET state='available', available_at=clock_timestamp() WHERE id=ANY($1) AND state='scheduled'",
            &[&ids],
        )
        .await?;
    Ok(())
}
async fn marker(db: &Db, connection: i64) -> Result<Option<String>> {
    Ok(db
        .get()
        .await?
        .query_opt(
            "SELECT hold_reason FROM base_queue_ai_connection_holds WHERE ai_connection_id=$1",
            &[&connection],
        )
        .await?
        .map(|row| row.get(0)))
}
async fn page(addr: &str, cookie: &str, path: &str) -> Result<HttpReply> {
    send_http(addr, "GET", path, &[("Cookie", cookie)], b"").await
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_REVOKE_AI_JOBS_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_REVOKE_AI_JOBS_DEMO=yes: this writes to the database it is given."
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
        std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:4198".into())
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

    // A browser session in tenant 1 (user 1) and, for the same person, in
    // tenant 2 (user 5), with what the bulk and walkthrough workers need.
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
            .batch_execute(
                "INSERT INTO persons(id,tenant_id,name,kind,code) VALUES(100,2,'Tenant Two Admin','human','tenant_two_admin') ON CONFLICT (id) DO NOTHING; INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100) ON CONFLICT DO NOTHING",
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
                    "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1),(2,$2,$1) ON CONFLICT DO NOTHING",
                    &[&cap, &t2_role],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,'csrf-t1',now()+interval '24 hours','portable'),($2,2,5,'csrf-t2',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&session_t1_id, &session_t2_id],
            )
            .await?;
    }
    let browser = {
        let client = db.get().await?;
        sessions.check(&**client, session_t1_raw).await?
    };
    let browser_t2 = {
        let client = db.get().await?;
        sessions.check(&**client, session_t2_raw).await?
    };
    let cookie = format!("__Host-bilibi_session={session_t1_raw}");
    let mcp_resource = format!("{origin}/mcp");
    // Three bots of the same person: A is disconnected, B stays, C is switched off.
    let mut bots = Vec::new();
    for label in ["bot-a", "bot-b", "bot-c"] {
        bots.push(
            connect_device(db, &grants, &browser, label, &mcp_resource)
                .await
                .map_err(|e| internal(format!("connect {label}: {e:?}")))?,
        );
    }
    let [(conn_a, access_a), (conn_b, _), (conn_c, access_c)] =
        <[(i64, String); 3]>::try_from(bots).map_err(|_| Error::Internal)?;
    let as_bot = |scope: &Scope, connection: i64| {
        scope.clone().for_agent(
            connection,
            Some(session_t1_id.as_str()),
            "revoke-ai-jobs".into(),
            None,
        )
    };
    let (bot_a, bot_b, bot_c) = (
        as_bot(&browser, conn_a),
        as_bot(&browser, conn_b),
        as_bot(&browser, conn_c),
    );
    // Bot A at work in the person's other tenant.
    let bot_a_t2 = as_bot(&browser_t2, conn_a);

    let mut checks = Checks { failures: 0 };

    // Bot A queues an import and a bulk update (both Hold) through the API.
    let import_a = load_products(&addr, &access_a, "REVOKED-1").await?;
    let update_a = api_write(
        &addr,
        &access_a,
        "base.bulk_data.update.start",
        json!({"record_type": "core/person.contacts", "field": "kind", "value": "human", "filter": "{}"}),
    )
    .await?["id"]
        .as_i64()
        .ok_or(Error::Internal)?;
    let import_c = load_products(&addr, &access_c, "SWITCHED-1").await?;
    let job_import_a = bulk
        .run(&**db.get().await?, &browser, import_a)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_update_a = bulk
        .update(&**db.get().await?, &browser, update_a)
        .await?
        .job_id
        .ok_or(Error::Internal)?;
    let job_import_c = bulk
        .run(&**db.get().await?, &browser, import_c)
        .await?
        .job_id
        .ok_or(Error::Internal)?;

    // The walkthrough's own workers: chains of slices (Hold) and once jobs (Cancel).
    let chain2 = enqueue(
        db,
        &mutations,
        &queue,
        &bot_a,
        SLICE_WORKER,
        json!({"chain": 2, "slice": 1}),
    )
    .await?;
    let retrying = enqueue(
        db,
        &mutations,
        &queue,
        &bot_a,
        SLICE_WORKER,
        json!({"chain": 4, "slice": 3}),
    )
    .await?;
    let once_a = enqueue(
        db,
        &mutations,
        &queue,
        &bot_a,
        ONCE_WORKER,
        json!({"tag": 1}),
    )
    .await?;
    let once_a_t2 = enqueue(
        db,
        &mutations,
        &queue,
        &bot_a_t2,
        ONCE_WORKER,
        json!({"tag": 2}),
    )
    .await?;
    let chain3_b = enqueue(
        db,
        &mutations,
        &queue,
        &bot_b,
        SLICE_WORKER,
        json!({"chain": 3, "slice": 1}),
    )
    .await?;
    let once_browser = enqueue(
        db,
        &mutations,
        &queue,
        &browser,
        ONCE_WORKER,
        json!({"tag": 3}),
    )
    .await?;
    let chain5_c = enqueue(
        db,
        &mutations,
        &queue,
        &bot_c,
        SLICE_WORKER,
        json!({"chain": 5, "slice": 1}),
    )
    .await?;
    let once_c = enqueue(
        db,
        &mutations,
        &queue,
        &bot_c,
        ONCE_WORKER,
        json!({"tag": 4}),
    )
    .await?;
    park(
        db,
        &[
            job_import_a,
            job_update_a,
            job_import_c,
            chain2,
            retrying,
            once_a,
            once_a_t2,
            chain3_b,
            once_browser,
            chain5_c,
            once_c,
        ],
    )
    .await?;
    // One of bot A's jobs already failed once and waits for its retry.
    db.get()
        .await?
        .execute(
            "UPDATE base_queue_jobs SET state='retryable', attempt=1, attempted_at=clock_timestamp() WHERE id=$1",
            &[&retrying],
        )
        .await?;
    // Chain 1 is running its first slice when bot A is disconnected.
    let chain1 = enqueue(
        db,
        &mutations,
        &queue,
        &bot_a,
        SLICE_WORKER,
        json!({"chain": 1, "slice": 1, "gate": true}),
    )
    .await?;
    checks.check(
        "Queue records which bot queued each job, and none for a browser job",
        job(db, job_import_a).await?.connection == Some(conn_a)
            && job(db, once_a_t2).await?.connection == Some(conn_a)
            && job(db, chain3_b).await?.connection == Some(conn_b)
            && job(db, job_import_c).await?.connection == Some(conn_c)
            && job(db, once_browser).await?.connection.is_none(),
        format!("a={conn_a} b={conn_b} c={conn_c}"),
    );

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
    tokio::time::timeout(Duration::from_secs(10), GATE_STARTED.notified())
        .await
        .map_err(|_| internal("chain 1 slice 1 did not start"))?;

    // 1. The person disconnects bot A in the browser.
    grants
        .revoke(db, &browser, conn_a)
        .await
        .map_err(|e| internal(format!("revoke bot A: {e:?}")))?;
    {
        let (import, update, slice, retry) = (
            job(db, job_import_a).await?,
            job(db, job_update_a).await?,
            job(db, chain2).await?,
            job(db, retrying).await?,
        );
        checks.check(
            "Disconnecting a bot holds its waiting and retrying Hold-policy jobs",
            [&import, &update, &slice, &retry]
                .iter()
                .all(|job| job.held_for(REVOKED)),
            format!("import={import} update={update} slice={slice} retry={retry}"),
        );
        let (once, other_tenant) = (job(db, once_a).await?, job(db, once_a_t2).await?);
        checks.check(
            "It cancels its Cancel-policy jobs, in the other tenant it worked in too",
            once.cancelled_for(REVOKED) && other_tenant.cancelled_for(REVOKED),
            format!("tenant 1={once} tenant 2={other_tenant}"),
        );
        let (b, c, own, running) = (
            job(db, chain3_b).await?,
            job(db, job_import_c).await?,
            job(db, once_browser).await?,
            job(db, chain1).await?,
        );
        checks.check(
            "Other bots' jobs, browser jobs and the slice already running are untouched",
            b.state == "scheduled"
                && c.state == "scheduled"
                && own.state == "scheduled"
                && running.state == "executing",
            format!("bot B={b} bot C={c} browser={own} running={running}"),
        );
        let (a, b, c) = (
            marker(db, conn_a).await?,
            marker(db, conn_b).await?,
            marker(db, conn_c).await?,
        );
        checks.check(
            "Queue keeps a marker for the disconnected bot alone",
            a.as_deref() == Some(REVOKED) && b.is_none() && c.is_none(),
            format!("a={a:?} b={b:?} c={c:?}"),
        );
        let stopped: Vec<String> = [
            job_import_a,
            job_update_a,
            chain2,
            retrying,
            once_a,
            once_a_t2,
        ]
        .iter()
        .map(i64::to_string)
        .collect();
        let audited: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_audit_mutations m WHERE m.auditable_type='base/queue.job' AND m.auditable_id=ANY($1) AND m.actor_type='user' AND m.actor_id=1 AND $2 IN (m.new_values->>'hold_reason', m.new_values->>'failure_code') AND (m.new_values->>'ai_connection_id')::bigint=$3 AND m.trace_id IS NOT DISTINCT FROM (SELECT c.trace_id FROM base_audit_mutations c WHERE c.auditable_type LIKE '%agent_connection' AND c.auditable_id=$4 AND c.new_values->>'revoked'='true' ORDER BY c.id DESC LIMIT 1)",
                &[&stopped, &REVOKED, &conn_a, &conn_a.to_string()],
            )
            .await?
            .get(0);
        checks.check(
            "Audit names the person for each stopped job, in the disconnect's own write",
            audited == 6,
            format!("{audited} of 6"),
        );
        let refused = send_http(
            &addr,
            "GET",
            "/api/v1/search?q=product",
            &[("Authorization", &format!("Bearer {access_a}"))],
            b"",
        )
        .await?;
        checks.check(
            "The disconnected bot's own requests are refused",
            refused.status == 401,
            format!("status={}", refused.status),
        );
    }

    // 2. The running slice finishes; its next slice is held, never run.
    GATE_PROCEED.notify_one();
    let chain1_slice2 = slice_job(db, 1, 2).await?;
    settled(db, chain1, &["completed"]).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let (first, next) = (job(db, chain1).await?, job(db, chain1_slice2).await?);
        let audited: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='base/queue.job' AND auditable_id=$1 AND new_values->>'state'='held' AND new_values->>'hold_reason'=$2",
                &[&chain1_slice2.to_string(), &REVOKED],
            )
            .await?
            .get(0);
        checks.check(
            "The slice running at the disconnect finishes and its next slice is queued held",
            first.state == "completed"
                && ran(1, 1)
                && next.held_for(REVOKED)
                && next.connection == Some(conn_a)
                && !ran(1, 2)
                && audited == 1,
            format!("slice 1={first} slice 2={next} audited={audited}"),
        );
    }

    // 3. A job that becomes claimable again past the marker (a reaped lease or
    // a retry beside the disconnect) is stopped where the queue claims it.
    db.get()
        .await?
        .batch_execute(&format!(
            "UPDATE base_queue_jobs SET state='retryable', held_at=NULL, hold_reason=NULL, available_at=clock_timestamp() WHERE id={chain2}; UPDATE base_queue_jobs SET state='available', cancelled_at=NULL, failure_code=NULL, available_at=clock_timestamp() WHERE id={once_a}"
        ))
        .await?;
    {
        let (slice, once) = (
            settled(db, chain2, &["held", "completed"]).await?,
            settled(db, once_a, &["cancelled", "completed"]).await?,
        );
        checks.check(
            "A job claimable again past the marker is held or cancelled at the claim, not run",
            slice.held_for(REVOKED) && once.cancelled_for(REVOKED) && !ran(2, 1) && !ran(0, 1),
            format!("slice={slice} once={once}"),
        );
    }

    // 4. The person switches bot C off, through the page's operation.
    contracts
        .submit(
            db,
            &Call {
                scope: &browser,
                credential: session_t1_raw,
                service: "core/agent.pages",
                event: "switch_off",
                contract: SWITCH_OFF_CONNECTION,
            },
            json!({"id": conn_c}),
        )
        .await
        .map_err(|e| internal(format!("switch bot C off: {e:?}")))?;
    {
        let (import, slice, once, b) = (
            job(db, job_import_c).await?,
            job(db, chain5_c).await?,
            job(db, once_c).await?,
            job(db, chain3_b).await?,
        );
        let mark = marker(db, conn_c).await?;
        checks.check(
            "Switching a bot off holds and cancels its jobs the same way, with its own reason",
            import.held_for(OFF)
                && slice.held_for(OFF)
                && once.cancelled_for(OFF)
                && mark.as_deref() == Some(OFF)
                && b.state == "scheduled",
            format!("import={import} slice={slice} once={once} marker={mark:?} bot B={b}"),
        );
    }

    // 5. The run pages say why each run waits.
    {
        let (import, update, switched) = (
            page(&addr, &cookie, &format!("/imports/{import_a}")).await?,
            page(&addr, &cookie, &format!("/updates/{update_a}")).await?,
            page(&addr, &cookie, &format!("/imports/{import_c}")).await?,
        );
        let disconnected = "waiting because the AI bot that started it was disconnected";
        checks.check(
            "Import and update pages say the run waits because its AI bot was disconnected",
            import.status == 200
                && import.body.contains("Held")
                && import.body.contains(disconnected)
                && import.body.contains("import-resume")
                && update.status == 200
                && update.body.contains("Held")
                && update.body.contains(disconnected)
                && update.body.contains("bulk-update-resume"),
            format!("import={} update={}", import.status, update.status),
        );
        checks.check(
            "An import held by a switch-off says its AI bot was switched off",
            switched.status == 200
                && switched
                    .body
                    .contains("waiting because the AI bot that started it was switched off")
                && !switched.body.contains("AI Connect was turned off"),
            format!("status={}", switched.status),
        );
    }

    if serve {
        println!("SERVING {origin}");
        println!("SESSION_COOKIE {cookie}");
        println!("IMPORT_DISCONNECTED_URL {origin}/imports/{import_a}");
        println!("UPDATE_DISCONNECTED_URL {origin}/updates/{update_a}");
        println!("IMPORT_SWITCHED_OFF_URL {origin}/imports/{import_c}");
        println!("CONNECTIONS_URL {origin}/settings/ai-connections");
        tokio::signal::ctrl_c().await.map_err(internal)?;
        let _ = shutdown_tx.send(true);
        let _ = exec_handle.await;
        return Ok(());
    }

    // 6. The person takes the work over in the browser.
    {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(client, browser.mutation_context("walkthrough.take_over"))
            .await?;
        bilibi_queue::resume_for(&mut tx, &browser, chain1_slice2).await?;
        bilibi_queue::retry_for(&mut tx, &browser, once_a).await?;
        tx.commit().await?;
    }
    {
        let resumed = settled(db, chain1_slice2, &["completed"]).await?;
        let chain1_slice3 = slice_job(db, 1, 3).await?;
        let last = settled(db, chain1_slice3, &["completed", "held"]).await?;
        let retried = settled(db, once_a, &["completed", "cancelled"]).await?;
        checks.check(
            "A resumed held slice is the person's work: it and its next slice run to the end",
            resumed.state == "completed"
                && resumed.connection.is_none()
                && last.state == "completed"
                && last.connection.is_none()
                && ran(1, 2)
                && ran(1, 3),
            format!("slice 2={resumed} slice 3={last}"),
        );
        checks.check(
            "A cancelled job the person retries is theirs too: it runs instead of being cancelled again",
            retried.state == "completed" && retried.connection.is_none() && ran(0, 1),
            format!("retried={retried}"),
        );
    }

    // Bot B was never touched: its chain and the browser's job run to the end.
    release(db, &[chain3_b, once_browser]).await?;
    {
        let own = settled(db, once_browser, &["completed"]).await?;
        let last = settled(db, slice_job(db, 3, 3).await?, &["completed"]).await?;
        checks.check(
            "The live bot's chain and the browser's job run to the end",
            own.state == "completed"
                && last.state == "completed"
                && last.connection == Some(conn_b),
            format!("browser={own} bot B slice 3={last}"),
        );
    }

    // 7. Switching bot C back on clears the marker and resumes nothing.
    grants
        .set_enabled(db, &browser, conn_c, true)
        .await
        .map_err(|e| internal(format!("switch bot C on: {e:?}")))?;
    let once_c_on = enqueue(
        db,
        &mutations,
        &queue,
        &bot_c,
        ONCE_WORKER,
        json!({"tag": 5}),
    )
    .await?;
    {
        let (mark, import, slice) = (
            marker(db, conn_c).await?,
            job(db, job_import_c).await?,
            job(db, chain5_c).await?,
        );
        let fresh = settled(db, once_c_on, &["completed", "cancelled"]).await?;
        checks.check(
            "Switching the bot back on clears its marker, leaves held jobs held, and its new job runs",
            mark.is_none()
                && import.held_for(OFF)
                && slice.held_for(OFF)
                && fresh.state == "completed"
                && ran(0, 5),
            format!("marker={mark:?} import={import} slice={slice} new={fresh}"),
        );
    }
    // Off again through the other door; a job queued while off stops at insert.
    grants
        .set_enabled(db, &browser, conn_c, false)
        .await
        .map_err(|e| internal(format!("switch bot C off again: {e:?}")))?;
    let once_c_off = enqueue(
        db,
        &mutations,
        &queue,
        &bot_c,
        ONCE_WORKER,
        json!({"tag": 6}),
    )
    .await?;
    let chain6_c = enqueue(
        db,
        &mutations,
        &queue,
        &bot_c,
        SLICE_WORKER,
        json!({"chain": 6, "slice": 1}),
    )
    .await?;
    {
        let (mark, once, slice) = (
            marker(db, conn_c).await?,
            job(db, once_c_off).await?,
            job(db, chain6_c).await?,
        );
        checks.check(
            "Switched off from the status panel too, a job queued while off is stopped at insert",
            mark.as_deref() == Some(OFF) && once.cancelled_for(OFF) && slice.held_for(OFF),
            format!("marker={mark:?} once={once} slice={slice}"),
        );
    }
    grants
        .revoke(db, &browser, conn_c)
        .await
        .map_err(|e| internal(format!("revoke bot C: {e:?}")))?;
    {
        let mark = marker(db, conn_c).await?;
        checks.check(
            "Disconnecting a switched-off bot makes its marker permanent",
            mark.as_deref() == Some(REVOKED),
            format!("marker={mark:?}"),
        );
    }

    // 8. The upgrade records markers for connections ended before it.
    {
        let client = db.get().await?;
        client
            .batch_execute(&format!(
                "DELETE FROM base_queue_ai_connection_holds; UPDATE core_agent_connections SET revoked_at=now(), end_reason='replaced', enabled_session_id=NULL WHERE id={conn_b}; UPDATE core_agent_connections SET revoked_at=NULL, end_reason=NULL WHERE id={conn_c}"
            ))
            .await?;
        client
            .batch_execute(include_str!(
                "../../core/agent/migrations/033-jobs-of-ended-connections.sql"
            ))
            .await?;
        let (a, b, c) = (
            marker(db, conn_a).await?,
            marker(db, conn_b).await?,
            marker(db, conn_c).await?,
        );
        checks.check(
            "The upgrade marks earlier disconnected and switched-off bots, not a replaced one",
            a.as_deref() == Some(REVOKED) && b.is_none() && c.as_deref() == Some(OFF),
            format!("disconnected={a:?} replaced={b:?} switched off={c:?}"),
        );
    }

    let _ = shutdown_tx.send(true);
    let _ = exec_handle.await;
    if checks.failures > 0 {
        eprintln!("{} walkthrough check(s) failed.", checks.failures);
        return Err(Error::Internal);
    }
    println!("All revoke-ai-jobs walkthrough checks passed.");
    Ok(())
}
