//! Walkthrough of the per-tenant AI Connect off switch (`agent_access.enabled`,
//! `admin.agent.tenant-switch.manage`, `core.agent.tenant_ai.switch_off`) against
//! a disposable migrated PostgreSQL database and the real `bilibi-web` router.
//!
//! Proves:
//! - Default On across two tenants (Tenant 1 and Tenant 2).
//! - Direct deny on `admin.agent.tenant-switch.manage` refuses switching off.
//! - Reviewed AI operation `core.agent.tenant_ai.switch_off` turns Tenant 1 off,
//!   cancelling pending reviews and 2FA confirmations in Tenant 1 while keeping
//!   connections unrevoked with their switches and permissions intact.
//! - Every AI door targeting Tenant 1 refuses with HTTP 403 `ai_tenant_off`:
//!   `/mcp`, `/api/v1`, `POST /api/v1/bulk-data/uploads`, `/ai/reviews/{id}`,
//!   `/ai/confirm/{id}`, and `core.agent.tenant.switch` from Tenant 2 into Tenant 1.
//! - Tenant 2 and a portable connection working in Tenant 2 are unaffected.
//! - Turning AI Connect back on is browser-only (refuses agent scope, no agent op)
//!   and restores existing connections' switches and permissions without reopening
//!   cancelled reviews or confirmations.
//! - Audit records who switched AI Connect off and on.
//!
//! Environment: BILIBI_DISPOSABLE_TENANT_AI_SWITCH_DEMO=yes and DATABASE_URL.
use bilibi_base::agent_api::ChatError;
use bilibi_core::agent::{
    AgentAccess, Decision, OAuthError, CLIENT_ID, MANAGE_TENANT_SWITCH, SWITCH_OFF_TENANT_AI,
    TENANT_AI_ENABLED,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};

fn internal(error: impl std::fmt::Display) -> Error {
    eprintln!("walkthrough error: {error}");
    Error::Internal
}

struct Run {
    failures: usize,
}

impl Run {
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
    resource: Option<&str>,
    mcp_resource: &str,
) -> std::result::Result<(i64, String), OAuthError> {
    let start = grants
        .start_device_for(db, CLIENT_ID, Some(label), resource, mcp_resource)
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
    Ok((id, tokens.access_token))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_TENANT_AI_SWITCH_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_TENANT_AI_SWITCH_DEMO=yes: this writes to the database it is given."
        );
        return Err(Error::Invalid);
    }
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

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let grants = app.services.get::<AgentAccess>("core/agent.grants")?;
    let sessions = app
        .services
        .get::<bilibi_base::session::Sessions>("base/session.sessions")?;
    let registry = app
        .services
        .get::<bilibi_base::agent_api::Registry>("base/agent_api.registry")?;
    let settings = app
        .services
        .get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let server_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(server_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    // Give user 1 (Tenant 1) and user 2 (Tenant 2) a shared portable identity,
    // plus Tenant Owner capability in Tenant 1.
    let session_t1_raw = "1111111111111111111111111111111a";
    let session_t1_id = bilibi_base::session::session_id(session_t1_raw);
    let session_t2_raw = "2222222222222222222222222222222b";
    let session_t2_id = bilibi_base::session::session_id(session_t2_raw);
    let session_staff_raw = "3333333333333333333333333333333c";
    let session_staff_id = bilibi_base::session::session_id(session_staff_raw);
    {
        let client = db.get().await?;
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
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING",
                &[&MANAGE_TENANT_SWITCH],
            )
            .await?;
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
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,3,'csrf-staff',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&session_staff_id],
            )
            .await?;
    }

    let browser_t1 = {
        let client = db.get().await?;
        sessions.check(&**client, session_t1_raw).await?
    };
    let browser_staff = {
        let client = db.get().await?;
        sessions.check(&**client, session_staff_raw).await?
    };

    // Connect three apps: API in Tenant 1, MCP in Tenant 1, and a portable app approved in Tenant 1 working in Tenant 2.
    let mcp_resource = format!("{origin}/mcp");
    let (api_conn, api_token) = connect_device(
        db,
        &grants,
        &browser_t1,
        "Walkthrough API",
        None,
        &mcp_resource,
    )
    .await
    .map_err(internal)?;
    let (mcp_conn, mcp_token) = connect_device(
        db,
        &grants,
        &browser_t1,
        "Walkthrough MCP",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await
    .map_err(internal)?;
    let (portable_conn, portable_token) = connect_device(
        db,
        &grants,
        &browser_t1,
        "Walkthrough Portable",
        None,
        &mcp_resource,
    )
    .await
    .map_err(internal)?;

    // Bind connections to the live portable session, raise api_conn to Save without asking
    // (to prove stored permission is preserved across off/on), and move portable_conn to Tenant 2.
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE core_agent_connections SET enabled_session_id=$1 WHERE id IN ($2,$3,$4)",
                &[&session_t1_id, &api_conn, &mcp_conn, &portable_conn],
            )
            .await?;
        client
            .execute(
                "UPDATE core_agent_connections SET permission_level='skip_review' WHERE id=$1",
                &[&api_conn],
            )
            .await?;
        client
            .execute(
                "UPDATE core_agent_connections SET acting_tenant_id=2, acting_user_id=5 WHERE id=$1",
                &[&portable_conn],
            )
            .await?;
    }

    // Create a pending review and pending 2FA confirmation in Tenant 1 AND in Tenant 2,
    // plus a review with a verified save, a finished (confirmed) confirmation, and an agent-cancelled
    // review with a custom reason in Tenant 1 to prove F7 and F8.
    let review_t1 = "11111111111111111111111111111111";
    let review_t2 = "22222222222222222222222222222222";
    let review_t1_saved = "33333333333333333333333333333333";
    let review_t1_agent_cancelled = "44444444444444444444444444444444";
    let confirm_t1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let confirm_t2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let confirm_t1_done = "cccccccccccccccccccccccccccccccc";
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,status,card,original_operations,committed_batches) VALUES($1,1,1,$2,sha256(convert_to($3,'UTF8')),'open','{}'::jsonb,'[]'::jsonb,'[]'::jsonb)",
                &[&review_t1, &api_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,status,card,original_operations,committed_batches) VALUES($1,2,5,$2,sha256(convert_to($3,'UTF8')),'open','{}'::jsonb,'[]'::jsonb,'[]'::jsonb)",
                &[&review_t2, &portable_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,status,verified_saved_receipt,outcome,ended_at,card,original_operations,committed_batches) VALUES($1,1,1,$2,sha256(convert_to($3,'UTF8')),'saved',true,'{}'::jsonb,now(),'{}'::jsonb,'[]'::jsonb,'[]'::jsonb)",
                &[&review_t1_saved, &api_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,status,outcome,ended_at,card,original_operations,committed_batches) VALUES($1,1,1,$2,sha256(convert_to($3,'UTF8')),'cancelled',jsonb_build_object('reason','Agent supplied spoofed reason'),now(),'{}'::jsonb,'[]'::jsonb,'[]'::jsonb)",
                &[&review_t1_agent_cancelled, &api_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,status,expires_at) VALUES($1,1,1,1,1,$2,1,1,sha256(convert_to($3,'UTF8')),'permission','core.agent.connection.permission','code_required','full','pending',now()+interval '10 minutes')",
                &[&confirm_t1, &api_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,status,expires_at) VALUES($1,2,5,2,5,$2,1,1,sha256(convert_to($3,'UTF8')),'permission','core.agent.connection.permission','code_required','full','pending',now()+interval '10 minutes')",
                &[&confirm_t2, &portable_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,status,expires_at,ended_at) VALUES($1,1,1,1,1,$2,1,1,sha256(convert_to($3,'UTF8')),'permission','core.agent.connection.permission','code_required','skip_review','confirmed',now()+interval '10 minutes',now())",
                &[&confirm_t1_done, &api_conn, &session_t1_id],
            )
            .await?;
    }

    // Also seed an unused single-use 2FA fresh proof for api_conn in Tenant 1
    // (must be cleared on shutoff) and one for portable_conn in Tenant 2 (must stay).
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_step_up_agent_windows(connection_id,tenant_id,user_id,fresh_operation,fresh_until) VALUES($1,1,1,'core.user.ownership.transfer',now()+interval '5 minutes'),($2,2,5,'core.user.ownership.transfer',now()+interval '5 minutes')",
                &[&api_conn, &portable_conn],
            )
            .await?;
    }

    let mut run = Run { failures: 0 };
    let api_auth = format!("Bearer {api_token}");
    let mcp_auth = format!("Bearer {mcp_token}");
    let portable_auth = format!("Bearer {portable_token}");
    let cookie_t1 = format!("__Host-bilibi_session={session_t1_raw}");
    let cookie_t2 = format!("__Host-bilibi_session={session_t2_raw}");
    let mcp_hello = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "hello", "arguments": {}}
    }))
    .map_err(internal)?;

    // 1. Default On baseline.
    let default_t1 = grants.tenant_ai_enabled(db, 1).await?;
    let default_t2 = grants.tenant_ai_enabled(db, 2).await?;
    run.check(
        "default setting is On in both tenants",
        default_t1 && default_t2,
        format!("tenant1={default_t1}, tenant2={default_t2}"),
    );
    let r = send_http(
        &addr,
        "GET",
        "/api/v1/hello",
        &[("Authorization", &api_auth)],
        &[],
    )
    .await?;
    run.check(
        "baseline /api/v1/hello succeeds in Tenant 1",
        r.status == 200 && r.json()["permission"] == "skip_review",
        format!("status={} permission={}", r.status, r.json()["permission"]),
    );
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_hello,
    )
    .await?;
    run.check(
        "baseline /mcp hello succeeds in Tenant 1",
        r.status == 200,
        format!("status={}", r.status),
    );
    let r = send_http(
        &addr,
        "GET",
        "/api/v1/hello",
        &[("Authorization", &portable_auth)],
        &[],
    )
    .await?;
    run.check(
        "baseline /api/v1/hello succeeds for portable connection in Tenant 2",
        r.status == 200,
        format!("status={}", r.status),
    );

    // 2. Direct deny wins on admin.agent.tenant-switch.manage.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,$1,false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
                &[&MANAGE_TENANT_SWITCH],
            )
            .await?;
    }
    let switch_off_plan = serde_json::to_vec(&json!({
        "operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}]
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &api_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_off_plan,
    )
    .await?;
    run.check(
        "direct deny on admin.agent.tenant-switch.manage refuses switch-off",
        r.status == 200 && r.json()["valid"] == false && r.body.contains("missing_capability"),
        format!("status={} results={}", r.status, r.json()["results"]),
    );
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=1 AND capability=$1",
                &[&MANAGE_TENANT_SWITCH],
            )
            .await?;
    }

    let (_staff_conn, staff_token) = connect_device(
        db,
        &grants,
        &browser_staff,
        "Walkthrough Staff",
        None,
        &mcp_resource,
    )
    .await
    .map_err(internal)?;
    let staff_auth = format!("Bearer {staff_token}");

    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &staff_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_off_plan,
    )
    .await?;
    run.check(
        "staff user lacking admin.agent.tenant-switch.manage gets missing_capability on switch-off plan",
        r.status == 200 && r.json()["valid"] == false && r.body.contains("missing_capability"),
        format!("status={} results={}", r.status, r.json()["results"]),
    );

    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,3,'admin.import.create',true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[],
        )
        .await
        .map_err(Error::from)?;
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/bulk-data/uploads?record_type=core.company.relationship_role.create",
        &[("Authorization", &staff_auth), ("Content-Type", "text/csv")],
        b"Code,Name,Inverse\r\nbulk_vendor,Vendor,Customer\r\n",
    )
    .await?;
    run.check(
        "raw upload without the record type's import capability gets 403 forbidden",
        r.status == 403 && r.json()["error"] == "forbidden",
        format!("status={} body={}", r.status, r.body),
    );

    // 2b. Ask-before-saving shutoff: lower the MCP connection to Ask before saving,
    // verify review_entries refuses x-plan-only, without_review is refused,
    // and reviewed plan + commit succeeds.
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='review' WHERE id=$1",
            &[&mcp_conn],
        )
        .await?;
    let review_entries_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "review_entries",
            "arguments": {"operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}]}
        }
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &review_entries_call,
    )
    .await?;
    run.check(
        "review_entries refuses x-plan-only core.agent.tenant_ai.switch_off",
        r.status == 200
            && r.json()["result"]["isError"] == true
            && r.body.contains("invalid_input"),
        format!("status={} body={}", r.status, r.body),
    );
    let mcp_plan_switch_off = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "plan",
            "arguments": {"operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}]}
        }
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_plan_switch_off,
    )
    .await?;
    run.check(
        "Ask-before-saving connection plans core.agent.tenant_ai.switch_off",
        r.status == 200 && r.json()["result"]["isError"] != true,
        format!("status={}", r.status),
    );
    let request_key = r.json()["result"]["structuredContent"]["request_key"].clone();
    let mcp_commit_without_review = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "commit",
            "arguments": {"request_key":request_key,
                "operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}],
                "without_review": true
            }
        }
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_commit_without_review,
    )
    .await?;
    run.check(
        "Ask-before-saving connection cannot commit switch_off with without_review=true",
        r.status == 200
            && r.json()["result"]["isError"] == true
            && r.body.contains("review_required"),
        format!("status={} body={}", r.status, r.body),
    );
    let mcp_commit_switch_off = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "commit",
            "arguments": {"request_key":request_key,"operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}]}
        }
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_commit_switch_off,
    )
    .await?;
    run.check(
        "Ask-before-saving connection commits reviewed core.agent.tenant_ai.switch_off",
        r.status == 200
            && r.json()["result"]["isError"] != true
            && r.body.contains("\"enabled\":false"),
        format!("status={} body={}", r.status, r.body),
    );
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_hello,
    )
    .await?;
    run.check(
        "Ask-before-saving connection gets 403 ai_tenant_off immediately after shutoff",
        r.status == 403 && r.json()["error"] == "ai_tenant_off",
        format!("status={} body={}", r.status, r.body),
    );
    // Re-enable in browser and re-seed Tenant 1 pending review, confirmation, and fresh 2FA proof
    // for the Save-without-asking shutoff + all-six-doors checks below.
    grants
        .enable_tenant_ai(db, &browser_t1)
        .await
        .map_err(internal)?;
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE base_agent_api_reviews SET status='open',outcome=NULL,ended_at=NULL WHERE id=$1",
                &[&review_t1],
            )
            .await?;
        client
            .execute(
                "UPDATE core_agent_confirmations SET status='pending',cancelled_by=NULL,ended_at=NULL WHERE id=$1",
                &[&confirm_t1],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_step_up_agent_windows(connection_id,tenant_id,user_id,fresh_operation,fresh_until) VALUES($1,1,1,'core.user.ownership.transfer',now()+interval '5 minutes') ON CONFLICT (tenant_id,user_id,connection_id) DO UPDATE SET fresh_operation=EXCLUDED.fresh_operation, fresh_until=EXCLUDED.fresh_until",
                &[&api_conn],
            )
            .await?;
    }

    // 3. Authorized AI app turns Tenant 1 off via reviewed core.agent.tenant_ai.switch_off.
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &api_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_off_plan,
    )
    .await?;
    run.check(
        "authorized AI plans core.agent.tenant_ai.switch_off",
        r.status == 200 && r.json()["valid"] == true,
        format!("status={} valid={}", r.status, r.json()["valid"]),
    );
    let switch_off_commit = serde_json::to_vec(&json!({"request_key":r.json()["request_key"],
        "operations": [{"key": SWITCH_OFF_TENANT_AI, "input": {}}],
        "without_review": true
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans/commit",
        &[
            ("Authorization", &api_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_off_commit,
    )
    .await?;
    let committed = r.json();
    let op_res = &committed["results"][0]["result"]["result"];
    run.check(
        "authorized AI commits core.agent.tenant_ai.switch_off",
        r.status == 200
            && op_res["enabled"] == false
            && op_res["cancelled_reviews"] == 1
            && op_res["cancelled_confirmations"] == 1,
        format!("status={} body={}", r.status, r.body),
    );

    // 4. Verify cancellations in Tenant 1, untouched Tenant 2, and unrevoked connections.
    {
        let client = db.get().await?;
        let rev1_status: String = client
            .query_one(
                "SELECT status FROM base_agent_api_reviews WHERE id=$1",
                &[&review_t1],
            )
            .await?
            .get(0);
        let rev2_status: String = client
            .query_one(
                "SELECT status FROM base_agent_api_reviews WHERE id=$1",
                &[&review_t2],
            )
            .await?
            .get(0);
        let conf1_status: String = client
            .query_one(
                "SELECT status FROM core_agent_confirmations WHERE id=$1",
                &[&confirm_t1],
            )
            .await?
            .get(0);
        let conf2_status: String = client
            .query_one(
                "SELECT status FROM core_agent_confirmations WHERE id=$1",
                &[&confirm_t2],
            )
            .await?
            .get(0);
        let conn_row = client
            .query_one(
                "SELECT revoked_at IS NULL, enabled_session_id IS NOT NULL, permission_level FROM core_agent_connections WHERE id=$1",
                &[&api_conn],
            )
            .await?;
        let not_revoked: bool = conn_row.get(0);
        let switch_kept: bool = conn_row.get(1);
        let perm_kept: String = conn_row.get(2);
        run.check(
            "Tenant 1 review & confirmation cancelled; Tenant 2 untouched",
            rev1_status == "cancelled"
                && conf1_status == "cancelled"
                && rev2_status == "open"
                && conf2_status == "pending",
            format!(
                "rev1={rev1_status} conf1={conf1_status} rev2={rev2_status} conf2={conf2_status}"
            ),
        );
        let fresh_t1: i64 = client
            .query_one(
                "SELECT count(*) FROM base_step_up_agent_windows WHERE connection_id=$1 AND fresh_operation IS NOT NULL",
                &[&api_conn],
            )
            .await?
            .get(0);
        let fresh_t2: i64 = client
            .query_one(
                "SELECT count(*) FROM base_step_up_agent_windows WHERE connection_id=$1 AND fresh_operation IS NOT NULL",
                &[&portable_conn],
            )
            .await?
            .get(0);
        run.check(
            "Tenant 1 single-use 2FA fresh proof cleared; Tenant 2 fresh proof kept",
            fresh_t1 == 0 && fresh_t2 == 1,
            format!("fresh_t1={fresh_t1} fresh_t2={fresh_t2}"),
        );
        run.check(
            "connection not revoked; switch and permission preserved",
            not_revoked && switch_kept && perm_kept == "skip_review",
            format!("not_revoked={not_revoked} switch_kept={switch_kept} permission={perm_kept}"),
        );
    }

    // 5. Verify EVERY door refuses Tenant 1 with 403 ai_tenant_off.
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_hello,
    )
    .await?;
    run.check(
        "door 1 (/mcp) refuses Tenant 1 with 403 ai_tenant_off",
        r.status == 403
            && r.json()["error"] == "ai_tenant_off"
            && r.body.to_ascii_lowercase().contains("administrator"),
        format!("status={} body={}", r.status, r.body),
    );

    let r = send_http(
        &addr,
        "GET",
        "/api/v1/hello",
        &[("Authorization", &api_auth)],
        &[],
    )
    .await?;
    run.check(
        "door 2 (/api/v1) refuses Tenant 1 with 403 ai_tenant_off",
        r.status == 403
            && r.json()["error"] == "ai_tenant_off"
            && r.body.to_ascii_lowercase().contains("administrator"),
        format!("status={} body={}", r.status, r.body),
    );

    let r = send_http(
        &addr,
        "POST",
        "/api/v1/bulk-data/uploads?record_type=company",
        &[("Authorization", &api_auth), ("Content-Type", "text/csv")],
        b"name,code\nTest Co,TEST\n",
    )
    .await?;
    run.check(
        "door 3 (raw Bulk Data upload) refuses Tenant 1 with 403 ai_tenant_off",
        r.status == 403 && r.json()["error"] == "ai_tenant_off",
        format!("status={} body={}", r.status, r.body),
    );

    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/reviews/{review_t1}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    let review_off_msg = "An administrator turned AI Connect off in this tenant. Ask your administrator to turn AI Connect back on.";
    run.check(
        "door 4 (/ai/reviews browser bridge) shows administrator-turned-off message without claiming nothing was done",
        r.status == 200
            && r.body.contains("AI Connect is off")
            && r.body.contains(review_off_msg)
            && !r.body.contains("Nothing was done.")
            && !r.body.contains("review-card"),
        format!(
            "status={} has_msg={}",
            r.status,
            r.body.contains(review_off_msg)
        ),
    );

    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/confirm/{confirm_t1}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    run.check(
        "door 5 (/ai/confirm) shows administrator-turned-off message",
        r.status == 200
            && r.body.contains(bilibi_base::agent_api::TENANT_OFF_MESSAGE)
            && !r.body.contains("ai-confirm-submit"),
        format!(
            "status={} has_msg={}",
            r.status,
            r.body.contains(bilibi_base::agent_api::TENANT_OFF_MESSAGE)
        ),
    );

    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/reviews/{review_t1_saved}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    run.check(
        "finished (saved) review keeps Review complete state while Tenant 1 is off",
        r.status == 200
            && r.body.contains("Review complete")
            && !r.body.contains("Nothing was done.")
            && !r.body.contains("AI Connect is off"),
        format!("status={}", r.status),
    );
    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/confirm/{confirm_t1_done}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    run.check(
        "finished (confirmed) confirmation keeps Permission raised state while Tenant 1 is off",
        r.status == 200
            && r.body.contains("Permission raised")
            && !r.body.contains("Nothing was done.")
            && !r.body.contains("AI Connect is off"),
        format!("status={}", r.status),
    );
    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/reviews/{review_t1_agent_cancelled}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    run.check(
        "agent-supplied cancellation reason is not shown on /ai/reviews",
        r.status == 200
            && r.body.contains("Review cancelled")
            && !r.body.contains("Agent supplied spoofed reason"),
        format!("status={}", r.status),
    );

    let switch_into_t1 = serde_json::to_vec(&json!({
        "operations": [{"key": "core.agent.tenant.switch", "input": {"tenant_id": 1}}]
    }))
    .map_err(internal)?;
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &portable_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_into_t1,
    )
    .await?;
    run.check(
        "door 6 (core.agent.tenant.switch into Tenant 1) refuses with 403 ai_tenant_off",
        r.status == 403 && r.json()["error"] == "ai_tenant_off",
        format!("status={} body={}", r.status, r.body),
    );

    // 5b. Follow-up review checks (#1166):
    // - Confirmation cancelled for another reason (cancelled_by IS NULL) stays Cancelled, not "AI Connect is off".
    // - GET /ai/confirm/{pending} shows "AI Connect is off" without mutating the row (no write on GET).
    // - Consent page (/oauth/device) shows the off notice while Tenant 1 is off.
    // - Raising permission via /settings/ai-connections while off is refused (lowering still works).
    // - Status-bar AI tag shows "AI · Off" / "Off in this tenant" when Tenant 1 is off,
    //   even while a portable connection works in enabled Tenant 2 (DESIGN.md).
    // - A chat message sent from Tenant 2 brings a portable connection stranded in an off tenant here.
    // - A second message once the connection works here moves nothing.
    {
        let client = db.get().await?;
        let manual_cancel_id = "dddddddddddddddddddddddddddddddd";
        let untouched_pending_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        client
            .execute(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,status,ended_at,expires_at) VALUES($1,1,1,1,1,$2,1,1,sha256(convert_to($3,'UTF8')),'permission','core.agent.permission.raise','code_required','full','cancelled',now(),now()+interval '10 minutes') ON CONFLICT (id) DO NOTHING",
                &[&manual_cancel_id, &api_conn, &session_t1_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,status,expires_at) VALUES($1,1,1,1,1,$2,1,1,sha256(convert_to($3,'UTF8')),'permission','core.agent.permission.raise','code_required','full','pending',now()+interval '10 minutes') ON CONFLICT (id) DO NOTHING",
                &[&untouched_pending_id, &api_conn, &session_t1_id],
            )
            .await?;

        let r = send_http(
            &addr,
            "GET",
            &format!("/ai/confirm/{manual_cancel_id}"),
            &[("Cookie", &cookie_t1)],
            &[],
        )
        .await?;
        run.check(
            "confirmation cancelled for another reason keeps Cancelled state while Tenant 1 is off",
            r.status == 200 && !r.body.contains("AI Connect is off"),
            format!("status={}", r.status),
        );

        let r = send_http(
            &addr,
            "GET",
            &format!("/ai/confirm/{untouched_pending_id}"),
            &[("Cookie", &cookie_t1)],
            &[],
        )
        .await?;
        let still_pending: String = db
            .get()
            .await?
            .query_one(
                "SELECT status FROM core_agent_confirmations WHERE id=$1",
                &[&untouched_pending_id],
            )
            .await?
            .get(0);
        run.check(
            "GET /ai/confirm on pending row while off shows off message without mutating DB",
            r.status == 200 && r.body.contains("AI Connect is off") && still_pending == "pending",
            format!("status={} db_status={still_pending}", r.status),
        );

        let r = send_http(
            &addr,
            "GET",
            "/oauth/device",
            &[("Cookie", &cookie_t1)],
            &[],
        )
        .await?;
        run.check(
            "device consent page shows off notice while Tenant 1 is off",
            r.status == 200
                && r.body.contains(
                    "AI Connect is off in this tenant, so this app cannot act until an administrator turns it on.",
                ),
            format!("status={}", r.status),
        );

        let r = send_http(
            &addr,
            "GET",
            "/settings/ai-connections",
            &[("Cookie", &cookie_t1)],
            &[],
        )
        .await?;
        run.check(
            "status-bar AI tag shows AI · Off in switched-off Tenant 1 even while a portable connection works in Tenant 2",
            r.status == 200
                && r.body.contains("id=\"app-ai-tag\"")
                && r.body.contains(">AI · Off<")
                && r.body.contains("Off in this tenant"),
            format!("status={}", r.status),
        );

        let browser_t2 = {
            let client = db.get().await?;
            sessions.check(&**client, session_t2_raw).await?
        };
        // Stranded portable connection homed in Tenant 2 (On) but working in Tenant 1 (Off)
        // comes back with the next AI Chat message sent from Tenant 2.
        let (stranded_conn, stranded_token) = connect_device(
            db,
            &grants,
            &browser_t2,
            "stranded-portable-agent",
            None,
            &mcp_resource,
        )
        .await
        .map_err(internal)?;
        let stranded_auth = format!("Bearer {stranded_token}");
        db.get()
            .await?
            .execute(
                "UPDATE core_agent_connections SET acting_tenant_id=1, acting_user_id=1, permission_level='skip_review' WHERE id=$1",
                &[&stranded_conn],
            )
            .await?;
        let r = send_http(
            &addr,
            "GET",
            "/api/v1/hello",
            &[("Authorization", &stranded_auth)],
            &[],
        )
        .await?;
        run.check(
            "portable connection stranded in off Tenant 1 is refused with 403 ai_tenant_off",
            r.status == 403 && r.json()["error"] == "ai_tenant_off",
            format!("status={} body={}", r.status, r.body),
        );
        let r = send_http(
            &addr,
            "POST",
            "/api/v1/plans",
            &[
                ("Authorization", &stranded_auth),
                ("Content-Type", "application/json"),
            ],
            &switch_off_plan,
        )
        .await?;
        run.check(
            "POST /api/v1/plans in switched-off Tenant 1 refuses with 403 ai_tenant_off",
            r.status == 403 && r.json()["error"] == "ai_tenant_off",
            format!("status={} body={}", r.status, r.body),
        );
        let agent_chat = grants
            .start_conversation(
                db,
                &browser_t2.clone().for_agent(
                    stranded_conn,
                    Some(&session_t2_id),
                    "walkthrough-chat-move".into(),
                    None,
                ),
                "@stranded-portable-agent hello",
            )
            .await;
        run.check(
            "an agent scope cannot send AI Chat to move a connection",
            matches!(agent_chat, Err(ChatError::Forbidden)),
            format!("result={agent_chat:?}"),
        );
        // The person needs AI Chat to send the message that brings it back.
        db.get()
            .await?
            .execute(
                "INSERT INTO principal_capabilities(tenant_id, user_id, capability, is_allowed) \
                 VALUES($1, $2, 'agent.chat.view', true) ON CONFLICT DO NOTHING",
                &[&browser_t2.tenant(), &browser_t2.user()],
            )
            .await?;
        let conversation = grants
            .start_conversation(db, &browser_t2, "@stranded-portable-agent hello")
            .await
            .map_err(|error| internal(format!("{error:?}")))?;
        let row = db
            .get()
            .await?
            .query_one(
                "SELECT acting_tenant_id, permission_level, enabled_session_id FROM core_agent_connections WHERE id=$1",
                &[&stranded_conn],
            )
            .await?;
        let acting_after: Option<i64> = row.get(0);
        let perm_after: String = row.get(1);
        let session_after: Option<String> = row.get(2);
        let r = send_http(
            &addr,
            "GET",
            "/api/v1/hello",
            &[("Authorization", &stranded_auth)],
            &[],
        )
        .await?;
        run.check(
            "a chat message from Tenant 2 clears acting_tenant_id, binds the current session, preserves permission, and restores access in Tenant 2",
            acting_after.is_none()
                && perm_after == "skip_review"
                && session_after.as_deref() == Some(session_t2_id.as_str())
                && r.status == 200
                && r.json()["tenant_id"] == browser_t2.tenant(),
            format!(
                "acting={acting_after:?} perm={perm_after} session_matches={} status={} body={}",
                session_after.as_deref() == Some(session_t2_id.as_str()),
                r.status,
                r.body
            ),
        );

        // A follow-up once the connection works here moves nothing.
        let switched = "SELECT switched_at FROM core_agent_connections WHERE id=$1";
        let before: Option<std::time::SystemTime> = db
            .get()
            .await?
            .query_one(switched, &[&stranded_conn])
            .await?
            .get(0);
        let again = grants
            .send_chat_message(
                db,
                &browser_t2,
                &conversation,
                "@stranded-portable-agent and again",
            )
            .await;
        let after: Option<std::time::SystemTime> = db
            .get()
            .await?
            .query_one(switched, &[&stranded_conn])
            .await?
            .get(0);
        run.check(
            "a second chat message to a connection already working here moves nothing",
            again.is_ok() && before.is_some() && before == after,
            format!("result={:?} before={before:?} after={after:?}", again.err()),
        );
    }

    // 6. Verify Tenant 2 and portable connection working in Tenant 2 are unaffected.
    let r = send_http(
        &addr,
        "GET",
        "/api/v1/hello",
        &[("Authorization", &portable_auth)],
        &[],
    )
    .await?;
    run.check(
        "portable connection working in Tenant 2 stays unaffected",
        r.status == 200,
        format!("status={}", r.status),
    );
    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/confirm/{confirm_t2}"),
        &[("Cookie", &cookie_t2)],
        &[],
    )
    .await?;
    run.check(
        "Tenant 2 /ai/confirm stays accessible while Tenant 1 is off",
        r.status == 200,
        format!("status={}", r.status),
    );

    // 7. Turning AI Connect back on is browser-only (refuses agent scope; no agent op).
    let has_enable_op = registry
        .operations
        .keys()
        .any(|key| key.contains("tenant_ai") && *key != SWITCH_OFF_TENANT_AI);
    run.check(
        "no agent operation exists to turn tenant AI Connect on",
        !has_enable_op && registry.operations.contains_key(SWITCH_OFF_TENANT_AI),
        format!("has_enable_op={has_enable_op}"),
    );
    let agent_scope = browser_t1.clone().for_agent(
        api_conn,
        Some(&session_t1_id),
        "walkthrough-enable".into(),
        None,
    );
    let agent_enable = grants.enable_tenant_ai(db, &agent_scope).await;
    run.check(
        "enable_tenant_ai refuses agent scope",
        matches!(agent_enable, Err(OAuthError::AccessDenied)),
        format!("result={agent_enable:?}"),
    );

    // Browser human admin turns Tenant 1 back on.
    let reenabled = grants
        .enable_tenant_ai(db, &browser_t1)
        .await
        .map_err(internal)?;
    run.check(
        "browser admin turns Tenant 1 AI Connect back on",
        reenabled && grants.tenant_ai_enabled(db, 1).await?,
        format!("changed={reenabled}"),
    );

    // 8. Verify restore and audit rows.
    let r = send_http(
        &addr,
        "GET",
        "/api/v1/hello",
        &[("Authorization", &api_auth)],
        &[],
    )
    .await?;
    run.check(
        "/api/v1/hello restored with preserved permission level",
        r.status == 200 && r.json()["permission"] == "skip_review",
        format!("status={} permission={}", r.status, r.json()["permission"]),
    );
    let r = send_http(
        &addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &mcp_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &mcp_hello,
    )
    .await?;
    run.check(
        "/mcp hello restored after turning Tenant 1 on",
        r.status == 200,
        format!("status={}", r.status),
    );
    let r = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &portable_auth),
            ("Content-Type", "application/json"),
        ],
        &switch_into_t1,
    )
    .await?;
    run.check(
        "core.agent.tenant.switch into Tenant 1 restored",
        r.status == 200 && r.json()["valid"] == true,
        format!("status={} valid={}", r.status, r.json()["valid"]),
    );

    // Audit recorded who switched AI Connect off and on.
    {
        let client = db.get().await?;
        let audit_rows = client
            .query(
                "SELECT actor_id, new_values->>'value' FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/settings' AND new_values->>'key'=$1 ORDER BY id ASC",
                &[&TENANT_AI_ENABLED],
            )
            .await?;
        let values: Vec<(i64, Option<String>)> = audit_rows
            .iter()
            .map(|row| (row.get::<_, i64>(0), row.get::<_, Option<String>>(1)))
            .collect();
        run.check(
            "Audit recorded actor for both off and on switches",
            values.iter().any(|row| row == &(1, Some("false".into())))
                && values.iter().any(|row| row == &(1, Some("true".into()))),
            format!("audit_rows={values:?}"),
        );
        // Cancelled review and confirmation remain cancelled after restore.
        let rev1_status: String = client
            .query_one(
                "SELECT status FROM base_agent_api_reviews WHERE id=$1",
                &[&review_t1],
            )
            .await?
            .get(0);
        let conf1_status: String = client
            .query_one(
                "SELECT status FROM core_agent_confirmations WHERE id=$1",
                &[&confirm_t1],
            )
            .await?
            .get(0);
        run.check(
            "cancelled review and confirmation stay cancelled after restore",
            rev1_status == "cancelled" && conf1_status == "cancelled",
            format!("rev1={rev1_status} conf1={conf1_status}"),
        );
    }
    let r = send_http(
        &addr,
        "GET",
        &format!("/ai/reviews/{review_t1}"),
        &[("Cookie", &cookie_t1)],
        &[],
    )
    .await?;
    run.check(
        "after restore, /ai/reviews shows stored tenant-switch cancellation reason without off banner",
        r.status == 200
            && r.body.contains("Review cancelled")
            && r.body
                .contains("An administrator turned AI Connect off in this tenant.")
            && !r.body.contains("Nothing was done.")
            && !r.body.contains("AI Connect is off"),
        format!("status={}", r.status),
    );

    // Lock-pairing check (#1166 item 1): holding lock_tenant_override_shared on
    // Tenant 1 blocks switch-off's lock_tenant_override until the shared lock
    // transaction commits.
    {
        db.release();
        let mut lock_unit = pool.open();
        let lock_client = lock_unit.get_mut().await?;
        let lock_tx = lock_client.transaction().await?;
        settings
            .lock_tenant_override_shared(&*lock_tx, 1, TENANT_AI_ENABLED)
            .await?;

        let pool_for_task = pool.clone();
        let grants_for_task = grants.clone();
        let scope_for_task = browser_t1.clone();
        let (acquired_tx, mut acquired_rx) = tokio::sync::oneshot::channel::<()>();
        let waiter = tokio::spawn(async move {
            let mut unit = pool_for_task.open();
            grants_for_task
                .enable_tenant_ai(&mut unit, &scope_for_task)
                .await
                .map_err(internal)?;
            let _ = acquired_tx.send(());
            Ok::<_, Error>(())
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let blocked_while_shared_held = acquired_rx.try_recv().is_err();
        lock_tx.commit().await?;
        let unblocked_after_release =
            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .is_ok_and(|res| res.is_ok_and(|inner| inner.is_ok()));
        run.check(
            "lock_tenant_override_shared blocks exclusive switch-off lock until in-flight transaction commits",
            blocked_while_shared_held && unblocked_after_release,
            format!("blocked={blocked_while_shared_held} unblocked={unblocked_after_release}"),
        );
    }

    if run.failures > 0 {
        eprintln!("Walkthrough failed with {} failure(s).", run.failures);
        return Err(Error::Invalid);
    }
    println!("All tenant AI Connect switch checks passed.");
    Ok(())
}
