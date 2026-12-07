//! Running-system walkthrough of AI Connect Phase 2 staff-to-AI chat (ADR 40)
//! with two scripted apps over `/mcp` and `/api/v1` against a disposable
//! migrated PostgreSQL database.
//!
//! Proves: connection handles, `@handle` addressing, no-`@` follow-up to last
//! replier, `chat_next` PostgreSQL LISTEN/NOTIFY wait holding no pooled DB
//! connection, at-least-once redelivery with stable IDs and ack, `chat_reply`,
//! refusals (wrong app, wrong conversation, undelivered message, `tenant_moved`
//! on chat + `/api/v1` + `/mcp`, impersonation, queue depth), all shutoffs
//! (switch off, revoke, tenant AI Connect off via real contract, browser
//! session end), audit/exchange redaction, legal-hold-respecting 90-day
//! retention, and personal-data erasure.
use bilibi_agent::{
    AgentAccess, Decision, CHAT_MAX_QUEUED, CHAT_REPLIES_PER_MINUTE, CLIENT_ID,
    SWITCH_OFF_TENANT_AI,
};
use bilibi_agent_api::{
    page::{Call, PageContracts},
    ChatError, CHAT_MESSAGE_ID_HEADER,
};
use bilibi_base::{
    personal_data::Identifier,
    privacy::{
        ConfirmedRecord, HoldTarget, NewRequest, Privacy, RequestKind, ERASURE_CASE,
        ERASURE_DECIDE, SERVICE as PRIVACY_SERVICE, SUBJECT as PRIVACY_SUBJECT,
    },
    queue::{Config as QueueConfig, Executor},
    workflow::{ActionRequest, ApprovalPolicyChange, Engine, SERVICE as WORKFLOW_SERVICE},
};
use bilibi_database::page_write::{self, Event as PageWriteEvent, Permit as PageWritePermit};
use bilibi_database_pool::Pool;
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, Scope};
use bilibi_web::App;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn ensure(cond: bool, msg: &str) {
    if !cond {
        eprintln!("FAIL: {msg}");
        std::process::exit(1);
    }
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
    body: &Value,
    extra_headers: &[(&str, &str)],
) -> (u16, Value) {
    let mut req = client
        .post(url)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for &(k, v) in extra_headers {
        req = req.header(k, v);
    }
    let resp = req
        .body(serde_json::to_vec(body).expect("encode json"))
        .send()
        .await
        .expect("HTTP POST failed");
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, Value) {
    let mut req = client
        .get(url)
        .header("authorization", format!("Bearer {bearer}"))
        .header("accept", "application/json");
    for &(k, v) in extra_headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.expect("HTTP GET failed");
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn mcp_call(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    tool: &str,
    arguments: Value,
) -> (u16, Value) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
        }
    });
    post_json(client, &format!("{base}/mcp"), bearer, &payload, &[]).await
}

async fn connect_device_app(
    access: &AgentAccess,
    pool: &Pool,
    scope: &Scope,
    name: &str,
    resource: Option<&str>,
    mcp_resource: &str,
) -> (i64, String) {
    let mut db = pool.open();
    let started = access
        .start_device_for(&db, CLIENT_ID, Some(name), resource, mcp_resource)
        .await
        .expect("start_device");
    access
        .decide(&mut db, scope, &started.user_code, Decision::Approve)
        .await
        .expect("decide");
    let tokens = access
        .exchange(&mut db, CLIENT_ID, &started.device_code)
        .await
        .expect("exchange");
    let claims = access
        .authenticate(&db, &tokens.access_token, resource)
        .await
        .expect("authenticate");
    (claims.connection, tokens.access_token)
}

#[tokio::main]
async fn main() {
    ensure(
        std::env::var("BILIBI_DISPOSABLE_AGENT_CHAT_DEMO").as_deref() == Ok("yes"),
        "Set BILIBI_DISPOSABLE_AGENT_CHAT_DEMO=yes against a disposable database.",
    );
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL required");
    let pool = bilibi_database_pool::pool(&database_url).expect("connect pool");

    // Start an ephemeral local HTTP server for real /mcp and /api/v1 calls.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let origin = format!("http://{addr}");
    let app = App::new(&pool, &origin).expect("boot App");
    let router = bilibi_web::staff_router(app.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let access: std::sync::Arc<AgentAccess> =
        app.services.get("core/agent.grants").expect("grants");
    let authentication: std::sync::Arc<Authentication> = app
        .services
        .get("base/tenancy.authentication")
        .expect("authentication");
    let settings: std::sync::Arc<Settings> =
        app.services.get("base/settings.store").expect("settings");
    let sessions: std::sync::Arc<bilibi_session::Sessions> =
        app.services.get("base/session.sessions").expect("sessions");
    let mutations: std::sync::Arc<bilibi_database::MutationBoundary> = app
        .services
        .get("base/database.mutations")
        .expect("mutations");
    let page_contracts: std::sync::Arc<PageContracts> = app
        .services
        .get("base/agent_api.pages")
        .expect("page_contracts");
    let privacy: std::sync::Arc<Privacy> = app.services.get(PRIVACY_SERVICE).expect("privacy");
    let workflow: std::sync::Arc<Engine> = app.services.get(WORKFLOW_SERVICE).expect("workflow");

    // Seed two tenants, portable staff admin, second approver, company, person, and live browser session.
    let mut db = pool.open();
    let (
        tenant_a,
        tenant_b,
        user_a,
        _user_b,
        company_a,
        person_id,
        session_id,
        scope_a,
        scope_a2,
        impersonated_a,
    ) = {
        let client = db.get().await.expect("db");
        let tenant_a: i64 = client
            .query_one(
                "INSERT INTO tenants(slug, name, status) VALUES('chat-a', 'Chat Tenant A', 'active') RETURNING id",
                &[],
            )
            .await
            .expect("tenant A")
            .get(0);
        let tenant_b: i64 = client
            .query_one(
                "INSERT INTO tenants(slug, name, status) VALUES('chat-b', 'Chat Tenant B', 'active') RETURNING id",
                &[],
            )
            .await
            .expect("tenant B")
            .get(0);
        let company_a: i64 = client
            .query_one(
                "INSERT INTO companies(tenant_id, name, status) VALUES($1, 'Chat Co A', 'active') RETURNING id",
                &[&tenant_a],
            )
            .await
            .expect("company A")
            .get(0);
        let person_raw: i64 = client
            .query_one(
                "INSERT INTO persons(tenant_id, given_name, family_name, display_name) \
                 VALUES($1, 'Erase', 'Subject', 'Erase Subject') RETURNING id",
                &[&tenant_a],
            )
            .await
            .expect("person")
            .get(0);
        let identity_id: i64 = client
            .query_one(
                "INSERT INTO user_identities(email) VALUES('chat-staff@example.test') RETURNING id",
                &[],
            )
            .await
            .expect("identity")
            .get(0);
        let user_a: i64 = client
            .query_one(
                "INSERT INTO users(tenant_id, identity_id, email, name, kind, status) \
                 VALUES($1, $2, 'chat-staff@example.test', 'Chat Staff', 'staff', 'active') RETURNING id",
                &[&tenant_a, &identity_id],
            )
            .await
            .expect("user A")
            .get(0);
        let user_a2: i64 = client
            .query_one(
                "INSERT INTO users(tenant_id, email, name, kind, status) \
                 VALUES($1, 'chat-approver@example.test', 'Chat Approver', 'staff', 'active') RETURNING id",
                &[&tenant_a],
            )
            .await
            .expect("user A2")
            .get(0);
        let user_b: i64 = client
            .query_one(
                "INSERT INTO users(tenant_id, identity_id, email, name, kind, status) \
                 VALUES($1, $2, 'chat-staff@example.test', 'Chat Staff', 'staff', 'active') RETURNING id",
                &[&tenant_b, &identity_id],
            )
            .await
            .expect("user B")
            .get(0);
        let role_a: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id, code, name, grant_all) \
                 VALUES($1, 'tenant_owner', 'Tenant Owner', true) RETURNING id",
                &[&tenant_a],
            )
            .await
            .expect("role A")
            .get(0);
        for uid in [user_a, user_a2] {
            client
                .execute(
                    "INSERT INTO user_roles(tenant_id, user_id, role_id) VALUES($1, $2, $3)",
                    &[&tenant_a, &uid, &role_a],
                )
                .await
                .expect("user_role");
            client
                .execute(
                    "INSERT INTO user_companies(tenant_id, user_id, company_id) VALUES($1, $2, $3)",
                    &[&tenant_a, &uid, &company_a],
                )
                .await
                .expect("user_company");
        }
        let session_token = "walkthrough-chat-session-token-001";
        let session_id = bilibi_session::session_id(session_token);
        client
            .execute(
                "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                 VALUES($1, $2, $3, 'walkthrough', now() + interval '1 hour', 'portable')",
                &[&session_id, &tenant_a, &user_a],
            )
            .await
            .expect("session");
        let session2_id = bilibi_session::session_id("walkthrough-chat-session-token-002");
        client
            .execute(
                "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                 VALUES($1, $2, $3, 'walkthrough2', now() + interval '1 hour', 'portable')",
                &[&session2_id, &tenant_a, &user_a2],
            )
            .await
            .expect("session2");
        use sha2::Digest as _;
        let session_hash = sha2::Sha256::digest(session_id.as_bytes());
        let session2_hash = sha2::Sha256::digest(session2_id.as_bytes());
        let scope_a = authentication
            .authenticate_browser_session(
                &**client,
                tenant_a,
                user_a,
                None,
                None,
                bilibi_tenancy::BrowserSessionEvidence::new("walkthrough".into(), &session_hash),
            )
            .await
            .expect("auth scope_a");
        let scope_a2 = authentication
            .authenticate_browser_session(
                &**client,
                tenant_a,
                user_a2,
                None,
                None,
                bilibi_tenancy::BrowserSessionEvidence::new("walkthrough2".into(), &session2_hash),
            )
            .await
            .expect("auth scope_a2");
        let impersonated_a = authentication
            .authenticate_browser_session(
                &**client,
                tenant_a,
                user_a,
                Some(user_a),
                None,
                bilibi_tenancy::BrowserSessionEvidence::new("walkthrough".into(), &session_hash),
            )
            .await
            .expect("auth impersonated_a");
        (
            tenant_a,
            tenant_b,
            user_a,
            user_b,
            company_a,
            PersonId::new(person_raw).expect("person id"),
            session_id,
            scope_a,
            scope_a2,
            impersonated_a,
        )
    };
    let _ = user_a;

    let mcp_resource = format!("{origin}/mcp");
    let (conn1, token1) = connect_device_app(
        &access,
        &pool,
        &scope_a,
        "Laptop Claude",
        None,
        &mcp_resource,
    )
    .await;
    let (conn2, token2) = connect_device_app(
        &access,
        &pool,
        &scope_a,
        "Codex Cloud",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;

    // 1. Handles generated + editable; duplicate refused.
    let apps = access
        .addressable_chat_apps(&db, &scope_a)
        .await
        .expect("addressable");
    ensure(apps.len() == 2, "expected 2 addressable apps");
    ensure(
        apps.iter()
            .any(|a| a.connection_id == conn1 && a.handle == "laptop-claude"),
        "expected laptop-claude handle",
    );
    ensure(
        apps.iter()
            .any(|a| a.connection_id == conn2 && a.handle == "codex-cloud"),
        "expected codex-cloud handle",
    );
    access
        .rename_handle(&mut db, &scope_a, conn1, Some("laptop-claude"), "claude-1")
        .await
        .expect("rename handle");
    let dup = access
        .rename_handle(&mut db, &scope_a, conn2, Some("codex-cloud"), "claude-1")
        .await;
    ensure(
        matches!(dup, Err(bilibi_agent::OAuthError::HandleTaken)),
        "duplicate handle must be refused with HandleTaken",
    );
    println!("OK 1: handles generated, edited to @claude-1, duplicate refused");

    // 2. Create conversation & verify impersonation cannot send.
    let conv_id = access
        .create_conversation(&mut db, &scope_a, "Walkthrough chat")
        .await
        .expect("create_conversation");
    let conv2_id = access
        .create_conversation(&mut db, &scope_a, "Other conversation")
        .await
        .expect("create_conversation 2");

    let imp_res = access
        .send_chat_message(&mut db, &impersonated_a, &conv_id, "@claude-1 hi")
        .await;
    ensure(
        matches!(imp_res, Err(ChatError::Forbidden)),
        "impersonating session must be refused",
    );
    println!("OK 2: impersonating session refused");

    // 3. Addressing, redelivery, ack (Read), refusals, and reply (Replied).
    let secret_phrase = "TOP-SECRET-CHAT-BODY-9911";
    let msg1 = access
        .send_chat_message(
            &mut db,
            &scope_a,
            &conv_id,
            &format!("@claude-1 check {secret_phrase}"),
        )
        .await
        .expect("send msg1");
    ensure(msg1.status == "queued", "msg1 should start queued");

    let http = reqwest::Client::new();
    // Unaddressed app (@codex-cloud) gets nothing.
    let (st, res2) = mcp_call(
        &http,
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0}),
    )
    .await;
    ensure(st == 200, "codex chat_next 200");
    ensure(
        res2.pointer("/result/structuredContent/messages")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        "unaddressed app must receive no messages",
    );

    // Addressed app (@claude-1) collects via /api/v1/chat/next -> Delivered.
    let (st, res1) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/next"),
        &token1,
        &json!({"wait_seconds": 0}),
        &[],
    )
    .await;
    ensure(st == 200, "claude chat_next 200");
    let msgs = res1["messages"].as_array().expect("messages array");
    ensure(
        msgs.len() == 1 && msgs[0]["message_id"] == msg1.id,
        "msg1 delivered",
    );
    ensure(
        msgs[0]["delivery_count"] == 1 && msgs[0]["redelivered"] == false,
        "first delivery",
    );

    // Redelivery without ack returns same stable message_id with delivery_count=2.
    let (st, redeliv) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/next"),
        &token1,
        &json!({"wait_seconds": 0}),
        &[],
    )
    .await;
    ensure(st == 200, "redelivery 200");
    let msgs2 = redeliv["messages"].as_array().expect("messages array");
    ensure(
        msgs2.len() == 1
            && msgs2[0]["message_id"] == msg1.id
            && msgs2[0]["delivery_count"] == 2
            && msgs2[0]["redelivered"] == true,
        "at-least-once redelivery with stable id",
    );

    // Ack moves status to Read and clears delivery queue.
    let (st, acked) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/next"),
        &token1,
        &json!({"wait_seconds": 0, "ack": [msg1.id]}),
        &[],
    )
    .await;
    ensure(
        st == 200 && acked["messages"].as_array().is_some_and(Vec::is_empty),
        "acked",
    );
    let (_, thread) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("get_conversation");
    ensure(thread[0].status == "read", "msg1 status should be read");

    // Wrong app cannot reply to msg1.
    let (_, wrong_app) = mcp_call(
        &http,
        &origin,
        &token2,
        "chat_reply",
        json!({"message_id": msg1.id, "text": "hijack"}),
    )
    .await;
    ensure(
        wrong_app.pointer("/result/isError") == Some(&json!(true)),
        "other app reply must be refused",
    );

    // Wrong conversation_id refused.
    let (st, wrong_conv) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/reply"),
        &token1,
        &json!({"message_id": msg1.id, "conversation_id": conv2_id, "text": "wrong conv"}),
        &[],
    )
    .await;
    ensure(
        st == 400 && wrong_conv["error"] == "wrong_conversation",
        "wrong conversation_id must be refused",
    );

    // Valid reply -> Replied.
    let reply_secret = "TOP-SECRET-REPLY-BODY-8822";
    let (st, rep) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/reply"),
        &token1,
        &json!({"message_id": msg1.id, "conversation_id": conv_id, "text": reply_secret}),
        &[],
    )
    .await;
    ensure(st == 200 && rep["status"] == "replied", "reply succeeded");
    println!("OK 3: addressing, redelivery, ack (Read), refusals, and reply (Replied)");

    // 4. Follow-up with no '@' routes to @claude-1 (last replied).
    let followup = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "Follow-up without mention")
        .await
        .expect("send followup");
    ensure(
        followup.connection_id == conn1,
        "no-@ follow-up must route to last replier",
    );
    let (st, fu_res) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/next"),
        &token1,
        &json!({"wait_seconds": 0}),
        &[],
    )
    .await;
    ensure(
        st == 200 && fu_res["messages"][0]["message_id"] == followup.id,
        "last replier collected follow-up",
    );
    println!("OK 4: follow-up without @ routed to last replier");

    // 5. Long-poll wait on PostgreSQL LISTEN/NOTIFY holds NO pooled DB connection and wakes immediately.
    db.release();
    pool.resize(1);
    let http_wait = http.clone();
    let origin_wait = origin.clone();
    let token2_wait = token2.clone();
    let started_wait = Instant::now();
    let waiter = tokio::spawn(async move {
        mcp_call(
            &http_wait,
            &origin_wait,
            &token2_wait,
            "chat_next",
            json!({"wait_seconds": 15}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(350)).await;
    let pool_status = pool.status();
    ensure(
        pool_status.available == 1,
        "waiting chat_next must not hold a pooled database connection",
    );
    let msg_notify = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@codex-cloud wake via notify")
        .await
        .expect("send notify msg on 1-connection pool while chat_next waits");
    db.release();
    let (st, wake_res) = waiter.await.expect("waiter join");
    let elapsed = started_wait.elapsed();
    pool.resize(16);
    ensure(
        st == 200
            && elapsed < Duration::from_secs(5)
            && wake_res.pointer("/result/structuredContent/messages/0/message_id")
                == Some(&json!(msg_notify.id)),
        "LISTEN/NOTIFY must wake chat_next before timeout",
    );
    println!(
        "OK 5: chat_next held no pooled DB connection and woke in {} ms via PostgreSQL NOTIFY",
        elapsed.as_millis()
    );

    // 6. Undelivered reply refused; tenant_moved enforced on chat_reply, chat_next ack, /api/v1 header, and /mcp chat_message_id.
    let msg_undeliv = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@codex-cloud undelivered")
        .await
        .expect("send undelivered");
    let (_, undeliv_rep) = mcp_call(
        &http,
        &origin,
        &token2,
        "chat_reply",
        json!({"message_id": msg_undeliv.id, "text": "too early"}),
    )
    .await;
    ensure(
        undeliv_rep.pointer("/result/isError") == Some(&json!(true))
            && undeliv_rep.pointer("/result/structuredContent/error")
                == Some(&json!("undelivered_message")),
        "reply to undelivered message must be refused",
    );

    // Verify MCP tools/list exposes chat_message_id on non-chat tools.
    let (st, tools_list) = post_json(
        &http,
        &format!("{origin}/mcp"),
        &token2,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
        &[],
    )
    .await;
    ensure(st == 200, "tools/list 200");
    let hello_has_chat_id = tools_list
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .and_then(|tools| tools.iter().find(|t| t["name"] == "hello"))
        .and_then(|t| t.pointer("/inputSchema/properties/chat_message_id"))
        .is_some();
    ensure(
        hello_has_chat_id,
        "MCP tool schema must declare chat_message_id",
    );

    // Queue a message to conn1 before switching tenants via real core.agent.tenant.switch,
    // and assert the tenant-move hook marks it Not delivered and enforces tenant_moved.
    let msg_before_move = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@claude-1 before tenant move")
        .await
        .expect("send before tenant move");
    let switch_to_b = json!({
        "operations": [{"key": "core.agent.tenant.switch", "input": {"tenant_id": tenant_b}}]
    });
    let (st, plan_b) = post_json(
        &http,
        &format!("{origin}/api/v1/plans"),
        &token1,
        &switch_to_b,
        &[],
    )
    .await;
    ensure(
        st == 200 && plan_b["valid"] == true,
        "plan switch conn1 to tenant B",
    );
    let (st, commit_b) = post_json(
        &http,
        &format!("{origin}/api/v1/plans/commit"),
        &token1,
        &switch_to_b,
        &[],
    )
    .await;
    ensure(
        st == 200 && commit_b.get("error").is_none(),
        "commit switch conn1 to tenant B",
    );
    let (_, thread_moved) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("thread after tenant move");
    let moved_msg = thread_moved
        .iter()
        .find(|m| m.id == msg_before_move.id)
        .expect("msg_before_move");
    ensure(
        moved_msg.status == "not_delivered" && moved_msg.failure_reason.is_some(),
        "moving connection to another tenant must mark queued message Not delivered",
    );
    let (st, moved_rep) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/reply"),
        &token1,
        &json!({"message_id": msg1.id, "text": "after move"}),
        &[],
    )
    .await;
    ensure(
        st == 409 && moved_rep["error"] == "tenant_moved",
        "chat_reply after tenant move must return 409 tenant_moved",
    );
    let (st, moved_ack) = post_json(
        &http,
        &format!("{origin}/api/v1/chat/next"),
        &token1,
        &json!({"wait_seconds": 0, "ack": [msg1.id]}),
        &[],
    )
    .await;
    ensure(
        st == 409 && moved_ack["error"] == "tenant_moved",
        "chat_next ack after tenant move must return 409 tenant_moved",
    );
    let (st, moved_hello) = get_json(
        &http,
        &format!("{origin}/api/v1/hello"),
        &token1,
        &[(CHAT_MESSAGE_ID_HEADER, &msg1.id)],
    )
    .await;
    ensure(
        st == 409 && moved_hello["error"] == "tenant_moved",
        "later /api/v1 call carrying message_id must return 409 tenant_moved",
    );

    // Move conn2 to tenant B via real MCP core.agent.tenant.switch and verify chat_message_id gets tenant_moved.
    let (st, mcp_plan_b) = mcp_call(&http, &origin, &token2, "plan", switch_to_b.clone()).await;
    ensure(
        st == 200 && mcp_plan_b.pointer("/result/isError") != Some(&json!(true)),
        "MCP plan switch conn2 to tenant B",
    );
    let (st, mcp_commit_b) = mcp_call(&http, &origin, &token2, "commit", switch_to_b).await;
    ensure(
        st == 200 && mcp_commit_b.pointer("/result/isError") != Some(&json!(true)),
        "MCP commit switch conn2 to tenant B",
    );
    let (_, moved_mcp) = mcp_call(
        &http,
        &origin,
        &token2,
        "hello",
        json!({"chat_message_id": msg_notify.id}),
    )
    .await;
    ensure(
        moved_mcp.pointer("/result/isError") == Some(&json!(true))
            && moved_mcp.pointer("/result/structuredContent/error") == Some(&json!("tenant_moved")),
        "MCP tool call carrying chat_message_id after tenant move must return tenant_moved",
    );
    let switch_to_a = json!({
        "operations": [{"key": "core.agent.tenant.switch", "input": {"tenant_id": tenant_a}}]
    });
    let (st, mcp_plan_a) = mcp_call(&http, &origin, &token2, "plan", switch_to_a.clone()).await;
    ensure(
        st == 200 && mcp_plan_a.pointer("/result/isError") != Some(&json!(true)),
        "MCP plan switch conn2 back to tenant A",
    );
    let (st, mcp_commit_a) = mcp_call(&http, &origin, &token2, "commit", switch_to_a).await;
    ensure(
        st == 200 && mcp_commit_a.pointer("/result/isError") != Some(&json!(true)),
        "MCP commit switch conn2 back to tenant A",
    );
    println!("OK 6: undelivered reply refused, real tenant switch marked queued Not delivered, and tenant_moved enforced across /api/v1 and /mcp");

    // 7. Per-app shutoff ends waiting call and marks queued message Not delivered.
    access
        .set_enabled(&mut db, &scope_a, conn2, false)
        .await
        .expect("switch off conn2");
    let (_, thread) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("thread after switch off");
    let failed_msg = thread
        .iter()
        .find(|m| m.id == msg_undeliv.id)
        .expect("msg_undeliv");
    ensure(
        failed_msg.status == "not_delivered" && failed_msg.failure_reason.is_some(),
        "switching app off must mark queued messages Not delivered with reason",
    );

    access
        .set_enabled(&mut db, &scope_a, conn2, true)
        .await
        .expect("switch on conn2");
    let http_off = http.clone();
    let origin_off = origin.clone();
    let token2_off = token2.clone();
    let t_off = Instant::now();
    let waiter_off = tokio::spawn(async move {
        mcp_call(
            &http_off,
            &origin_off,
            &token2_off,
            "chat_next",
            json!({"wait_seconds": 20}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    access
        .set_enabled(&mut db, &scope_a, conn2, false)
        .await
        .expect("switch off while waiting");
    let (_, off_res) = waiter_off.await.expect("waiter_off");
    ensure(
        t_off.elapsed() < Duration::from_secs(5)
            && off_res.pointer("/result/structuredContent/error")
                == Some(&json!("ai_switched_off")),
        "switching app off must end waiting chat_next immediately",
    );
    println!("OK 7: per-app shutoff ended waiting call and marked queued messages Not delivered");

    // 8. Revoke ends waiting call and marks queued message Not delivered.
    let (conn3, token3) = connect_device_app(
        &access,
        &pool,
        &scope_a,
        "Revoke Waiter",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;
    let (conn4, _token4) = connect_device_app(
        &access,
        &pool,
        &scope_a,
        "Revoke Queued",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;
    let msg_revoke = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@revoke-queued before revoke")
        .await
        .expect("send before revoke");
    let http_rev = http.clone();
    let origin_rev = origin.clone();
    let token3_rev = token3.clone();
    let t_rev = Instant::now();
    let waiter_rev = tokio::spawn(async move {
        mcp_call(
            &http_rev,
            &origin_rev,
            &token3_rev,
            "chat_next",
            json!({"wait_seconds": 20}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    access
        .revoke(&mut db, &scope_a, conn3)
        .await
        .expect("revoke waiter conn");
    access
        .revoke(&mut db, &scope_a, conn4)
        .await
        .expect("revoke queued conn");
    let (st_rev, _) = waiter_rev.await.expect("waiter_rev");
    ensure(
        t_rev.elapsed() < Duration::from_secs(5) && st_rev == 401,
        "revoking connection must end waiting chat_next immediately with 401",
    );
    let (_, thread_rev) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("thread after revoke");
    let rev_msg = thread_rev
        .iter()
        .find(|m| m.id == msg_revoke.id)
        .expect("msg_revoke");
    ensure(
        rev_msg.status == "not_delivered" && rev_msg.failure_reason.is_some(),
        "revoking connection must mark queued message Not delivered",
    );
    println!("OK 8: revoke ended waiting call and marked queued message Not delivered");

    // 9. Real tenant AI Connect off contract works with NOTHING queued (waking waiter) AND with queued messages; queue depth cap + browser session end.
    access
        .set_enabled(&mut db, &scope_a, conn2, true)
        .await
        .expect("switch on conn2 for tenant off");
    // 9a. Turn tenant AI Connect off while ZERO chat messages are queued (normal case): must succeed and wake waiting chat_next.
    let http_toff_empty = http.clone();
    let origin_toff_empty = origin.clone();
    let token2_toff_empty = token2.clone();
    let t_toff_empty = Instant::now();
    let waiter_toff_empty = tokio::spawn(async move {
        mcp_call(
            &http_toff_empty,
            &origin_toff_empty,
            &token2_toff_empty,
            "chat_next",
            json!({"wait_seconds": 20}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    page_write::during(
        PageWriteEvent {
            service: "core/agent.pages",
            name: "confirm_tenant_ai_off".into(),
            permit: PageWritePermit::Contracts(vec![SWITCH_OFF_TENANT_AI]),
        },
        page_contracts.submit(
            &mut db,
            &Call {
                scope: &scope_a,
                credential: &session_id,
                service: "core/agent.pages",
                event: "confirm_tenant_ai_off",
                contract: SWITCH_OFF_TENANT_AI,
            },
            json!({}),
        ),
    )
    .await
    .expect("real core.agent.tenant_ai.switch_off with empty chat queue");
    let (_, toff_empty_res) = waiter_toff_empty.await.expect("waiter_toff_empty");
    ensure(
        t_toff_empty.elapsed() < Duration::from_secs(5)
            && toff_empty_res.pointer("/result/structuredContent/error")
                == Some(&json!("ai_tenant_off")),
        "tenant AI Connect off with empty queue must still end waiting chat_next immediately",
    );
    access
        .enable_tenant_ai(&mut db, &scope_a)
        .await
        .expect("re-enable tenant AI after empty-queue off");

    // 9b. Turn tenant AI Connect off while a message is queued -> marks queued message Not delivered and wakes waiter.
    let (conn5, _token5) = connect_device_app(
        &access,
        &pool,
        &scope_a,
        "Tenant Off Queued",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;
    let msg_toff = access
        .send_chat_message(
            &mut db,
            &scope_a,
            &conv_id,
            "@tenant-off-queued before tenant off",
        )
        .await
        .expect("send before tenant off");
    let http_toff = http.clone();
    let origin_toff = origin.clone();
    let token2_toff = token2.clone();
    let t_toff = Instant::now();
    let waiter_toff = tokio::spawn(async move {
        mcp_call(
            &http_toff,
            &origin_toff,
            &token2_toff,
            "chat_next",
            json!({"wait_seconds": 20}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    page_write::during(
        PageWriteEvent {
            service: "core/agent.pages",
            name: "confirm_tenant_ai_off".into(),
            permit: PageWritePermit::Contracts(vec![SWITCH_OFF_TENANT_AI]),
        },
        page_contracts.submit(
            &mut db,
            &Call {
                scope: &scope_a,
                credential: &session_id,
                service: "core/agent.pages",
                event: "confirm_tenant_ai_off",
                contract: SWITCH_OFF_TENANT_AI,
            },
            json!({}),
        ),
    )
    .await
    .expect("real core.agent.tenant_ai.switch_off");
    let (_, toff_res) = waiter_toff.await.expect("waiter_toff");
    ensure(
        t_toff.elapsed() < Duration::from_secs(5)
            && toff_res.pointer("/result/structuredContent/error") == Some(&json!("ai_tenant_off")),
        "tenant AI Connect off must end waiting chat_next immediately",
    );
    let (_, thread_toff) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("thread after tenant off");
    let toff_msg = thread_toff
        .iter()
        .find(|m| m.id == msg_toff.id)
        .expect("msg_toff");
    ensure(
        toff_msg.status == "not_delivered" && toff_msg.failure_reason.is_some(),
        "tenant AI Connect off must mark queued messages Not delivered",
    );

    // Re-enable tenant AI Connect via the real browser-only method.
    access
        .enable_tenant_ai(&mut db, &scope_a)
        .await
        .expect("enable_tenant_ai");
    {
        let c = db.get_mut().await.expect("db");
        let mut tx = mutations
            .begin(c, scope_a.mutation_context("walkthrough.chat_limits"))
            .await
            .expect("tx");
        settings
            .put(&mut tx, &scope_a, Target::Tenant, CHAT_MAX_QUEUED, json!(1))
            .await
            .expect("set max queued");
        settings
            .put(
                &mut tx,
                &scope_a,
                Target::Tenant,
                CHAT_REPLIES_PER_MINUTE,
                json!(1),
            )
            .await
            .expect("set replies per minute");
        tx.commit().await.expect("commit");
    }
    let q1 = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@tenant-off-queued slot 1")
        .await
        .expect("slot 1");
    let q2 = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@tenant-off-queued slot 2")
        .await;
    ensure(
        matches!(q2, Err(ChatError::Refusal(ref r)) if r.code == "queue_full"),
        "queue depth setting must cap queued messages",
    );
    let _ = conn5;

    // Seed two messages for privacy erase & hold tests before ending session.
    {
        let c = db.get_mut().await.expect("db");
        let mut tx = mutations
            .begin(c, scope_a.mutation_context("walkthrough.restore_queue_cap"))
            .await
            .expect("tx");
        settings
            .put(
                &mut tx,
                &scope_a,
                Target::Tenant,
                CHAT_MAX_QUEUED,
                json!(50),
            )
            .await
            .expect("restore max queued");
        tx.commit().await.expect("commit");
    }
    let erase_email = "erase-subject@example.test";
    let msg_erase = access
        .send_chat_message(
            &mut db,
            &scope_a,
            &conv_id,
            &format!("@codex-cloud contact {erase_email} unheld"),
        )
        .await
        .expect("send msg_erase");
    let msg_held = access
        .send_chat_message(
            &mut db,
            &scope_a,
            &conv_id,
            &format!("@codex-cloud contact {erase_email} held"),
        )
        .await
        .expect("send msg_held");
    // Deliver and ack both so conn2 has an empty queue for the session-end wait check.
    let (st, _) = mcp_call(
        &http,
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "limit": 10}),
    )
    .await;
    ensure(st == 200, "deliver privacy msgs");
    let (st, _) = mcp_call(
        &http,
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "ack": [msg_erase.id, msg_held.id]}),
    )
    .await;
    ensure(st == 200, "ack privacy msgs");

    // End browser session -> waiting chat_next ends immediately AND q1 becomes Not delivered.
    let http_sess = http.clone();
    let origin_sess = origin.clone();
    let token2_sess = token2.clone();
    let t_sess = Instant::now();
    let waiter_sess = tokio::spawn(async move {
        mcp_call(
            &http_sess,
            &origin_sess,
            &token2_sess,
            "chat_next",
            json!({"wait_seconds": 20}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let c = db.get_mut().await.expect("db");
        let mut tx = mutations
            .begin(c, scope_a.mutation_context("walkthrough.session_end"))
            .await
            .expect("tx");
        let _ = sessions
            .terminate_own(&mut tx, &scope_a, &session_id, Some(&session_id))
            .await;
        tx.commit().await.expect("commit");
    }
    let (_, sess_res) = waiter_sess.await.expect("waiter_sess");
    ensure(
        t_sess.elapsed() < Duration::from_secs(5)
            && sess_res.pointer("/result/structuredContent/error")
                == Some(&json!("ai_switched_off")),
        "ending browser session must end waiting chat_next immediately",
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, thread_sess) = access
        .get_conversation(&mut db, &scope_a, &conv_id)
        .await
        .expect("thread after session end");
    let q1_after = thread_sess.iter().find(|m| m.id == q1.id).expect("q1");
    ensure(
        q1_after.status == "not_delivered",
        "ending browser session must mark queued message Not delivered",
    );
    println!("OK 9: real tenant shutoff, queue depth cap, and browser session end verified");

    // 10. Text absent from audit/exchange logs; legal hold protects from 90-day retention AND personal-data erasure.
    let (held_seq, erase_seq): (i64, i64) = {
        let c = db.get().await.expect("db");
        let audit_hits: i64 = c
            .query_one(
                "SELECT count(*) FROM base_audit_mutations \
                 WHERE old_value::text LIKE $1 OR new_value::text LIKE $1 \
                    OR old_value::text LIKE $2 OR new_value::text LIKE $2",
                &[&format!("%{secret_phrase}%"), &format!("%{reply_secret}%")],
            )
            .await
            .expect("audit check")
            .get(0);
        ensure(
            audit_hits == 0,
            "chat message text must never appear in audit",
        );
        let exchange_hits: i64 = c
            .query_one(
                "SELECT count(*) FROM base_integration_exchanges \
                 WHERE targets::text LIKE $1 OR targets::text LIKE $2",
                &[&format!("%{secret_phrase}%"), &format!("%{reply_secret}%")],
            )
            .await
            .expect("exchange check")
            .get(0);
        ensure(
            exchange_hits == 0,
            "chat message text must never appear in exchange log",
        );
        let held_seq: i64 = c
            .query_one(
                "SELECT seq FROM core_agent_chat_messages WHERE id=$1",
                &[&msg_held.id],
            )
            .await
            .expect("held_seq")
            .get(0);
        let erase_seq: i64 = c
            .query_one(
                "SELECT seq FROM core_agent_chat_messages WHERE id=$1",
                &[&msg_erase.id],
            )
            .await
            .expect("erase_seq")
            .get(0);
        // Backdate both unheld msg1 and held msg_held by 95 days.
        c.execute(
            "UPDATE core_agent_chat_messages SET created_at = now() - interval '95 days' WHERE id IN ($1, $2)",
            &[&msg1.id, &msg_held.id],
        )
        .await
        .expect("backdate messages");
        (held_seq, erase_seq)
    };

    // Place a legal hold on msg_held.
    {
        let c = db.get_mut().await.expect("db");
        privacy
            .place_hold(
                c,
                &scope_a,
                HoldTarget::Record {
                    kind: "core/agent.chat_message".into(),
                    id: held_seq,
                },
                "Walkthrough legal hold on chat message",
            )
            .await
            .expect("place_hold");
    }

    // Retention deletes unheld >90d msg1 and skips legally held msg_held.
    let deleted = access
        .prune_chat_messages(&mut db, &scope_a)
        .await
        .expect("prune_chat_messages");
    ensure(
        deleted == 1,
        "retention must delete only the unheld expired message",
    );
    {
        let c = db.get().await.expect("db");
        let held_still_present: bool = c
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM core_agent_chat_messages WHERE seq=$1)",
                &[&held_seq],
            )
            .await
            .expect("held exists")
            .get(0);
        ensure(
            held_still_present,
            "retention must not delete a legally held chat message",
        );
    }

    // Run a real personal-data erasure request: erases msg_erase, keeps legally held msg_held.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let executor =
        Executor::from_services(&app.services, &pool, QueueConfig::default()).expect("executor");
    let workers = tokio::spawn(executor.run(stop_rx));
    {
        let expected = match workflow
            .approval_policy(&mut db, &scope_a, ERASURE_CASE, company_a)
            .await
        {
            Ok((id, _)) => Some(id),
            Err(bilibi_database::Error::NotFound) => None,
            Err(err) => panic!("approval_policy: {err}"),
        };
        let c = db.get_mut().await.expect("db");
        let mut tx = mutations
            .begin(c, scope_a.mutation_context("walkthrough.erasure_rules"))
            .await
            .expect("tx");
        workflow
            .publish_approval_policy_in(
                &mut tx,
                &scope_a,
                ApprovalPolicyChange {
                    case: ERASURE_CASE,
                    company: company_a,
                    expected,
                    policy: bilibi_base::privacy::erasure_rules(),
                    reason: "Walkthrough erasure rules",
                },
            )
            .await
            .expect("publish_approval_policy");
        tx.commit().await.expect("commit");
    }
    let req = {
        let c = db.get_mut().await.expect("db");
        privacy
            .receive(
                c,
                &scope_a,
                NewRequest {
                    kind: RequestKind::Erasure,
                    person: person_id,
                    identifiers: vec![Identifier::Email(erase_email.into())],
                    company: OrganisationId::new(company_a).expect("company id"),
                },
            )
            .await
            .expect("receive erasure")
    };
    let located = privacy
        .locate(&mut db, &scope_a, req.id)
        .await
        .expect("locate");
    let chat_candidates = located
        .iter()
        .find(|(store, _, _)| *store == "core/agent.chat")
        .map(|(_, _, loc)| loc.candidates.len())
        .unwrap_or(0);
    ensure(
        chat_candidates >= 2,
        "core/agent.chat locate must find both candidate messages",
    );
    let verified = {
        let c = db.get_mut().await.expect("db");
        privacy
            .verify(
                c,
                &scope_a,
                req.id,
                req.version,
                "Walkthrough verification",
                &[
                    ConfirmedRecord {
                        store: "core/agent.chat".into(),
                        kind: "core/agent.chat_message".into(),
                        id: erase_seq.to_string(),
                    },
                    ConfirmedRecord {
                        store: "core/agent.chat".into(),
                        kind: "core/agent.chat_message".into(),
                        id: held_seq.to_string(),
                    },
                ],
            )
            .await
            .expect("verify erasure")
    };
    let sent = {
        let c = db.get_mut().await.expect("db");
        privacy
            .submit_erasure(c, &scope_a, verified.id, verified.version)
            .await
            .expect("submit_erasure")
    };
    let round = sent.approval_request.expect("approval_request");
    let detail = workflow
        .approval_detail(&mut db, &scope_a2, round)
        .await
        .expect("approval_detail");
    let stage = detail
        .request
        .stages
        .get(detail.request.stage_index)
        .expect("stage");
    let seat = stage.seats.first().expect("seat");
    let mut vote_action = ActionRequest::new(
        ERASURE_DECIDE,
        format!("walkthrough:{round}:{}", detail.request.version),
        detail.subject_version,
    );
    vote_action.payload = json!({
        "request": round,
        "version": detail.request.version,
        "stage": stage.key,
        "seat": seat.key,
        "routing_version": detail.request.routing_version,
        "approve": true,
        "reason": "Walkthrough erasure approval",
        "input": {},
    });
    workflow
        .execute_action(&mut db, &scope_a2, PRIVACY_SUBJECT, sent.id, vote_action)
        .await
        .expect("approve erasure");

    let mut erased_ok = false;
    for _ in 0..80 {
        let c = db.get().await.expect("db");
        let row = c
            .query_one(
                "SELECT body, erased_at IS NOT NULL FROM core_agent_chat_messages WHERE seq=$1",
                &[&erase_seq],
            )
            .await
            .expect("check erased");
        let body: String = row.get(0);
        let erased: bool = row.get(1);
        if erased && body == "[erased]" {
            let held_row = c
                .query_one(
                    "SELECT body, erased_at IS NOT NULL FROM core_agent_chat_messages WHERE seq=$1",
                    &[&held_seq],
                )
                .await
                .expect("check held");
            let held_body: String = held_row.get(0);
            let held_erased: bool = held_row.get(1);
            ensure(
                !held_erased && held_body.contains(erase_email),
                "erasure must keep legally held chat message intact",
            );
            erased_ok = true;
            break;
        }
        let _ = c;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let _ = stop_tx.send(true);
    let _ = workers.await;
    ensure(
        erased_ok,
        "personal-data erasure must redact unheld chat message and keep held one",
    );
    println!("OK 10: text absent from audit/exchange, held message survived retention & erasure, unheld message erased");

    server.abort();
    println!("ALL AI CHAT WALKTHROUGH CHECKS PASSED");
}
