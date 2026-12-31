//! Running-system walkthrough of AI Connect Phase 2 staff-to-AI chat (ADR 40)
//! with two scripted apps over `/mcp` and `/api/v1` against a disposable
//! migrated PostgreSQL database.
//!
//! Proves: connection handles, `@handle` addressing, no-`@` follow-up to last
//! replier, `chat_next` PostgreSQL LISTEN/NOTIFY wait holding no pooled DB
//! connection, at-least-once redelivery with stable IDs and ack, `chat_reply`,
//! refusals (wrong app, wrong conversation, undelivered message, `tenant_moved`
//! on chat + `/api/v1` + `/mcp`, impersonation, queue depth, reply rate limit),
//! all shutoffs (switch off, revoke, tenant AI Connect off via real contract,
//! browser session end), audit/exchange redaction, legal-hold-respecting 90-day
//! retention, personal-data export, and personal-data erasure. It also proves
//! that a live connection with no handle gets one from its app name
//! (migration 026), and that a portable bot working in another of the
//! person's tenants is reached from AI Chat with no manual switch: sending
//! moves it here and immediately ends queued messages in the old tenant, a
//! waiting `chat_next` answers `tenant_changed`, and `chat_next` and MCP
//! answers name the tenant (`tenant_id`, `tenant_name`).
use bilibi_agent::{
    AgentAccess, Decision, OAuthError, CHAT_MAX_CONVERSATIONS, CHAT_MAX_QUEUED,
    CHAT_REPLIES_PER_MINUTE, CLIENT_ID, SWITCH_OFF_TENANT_AI,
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
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, Scope};
use bilibi_web::App;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn totp_code(key: &str, step: u64) -> String {
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for ch in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let val = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(ch.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let mut k = [0u8; 64];
    if secret.len() > 64 {
        k[..20].copy_from_slice(&sha1_digest(&secret));
    } else {
        k[..secret.len()].copy_from_slice(&secret);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(72);
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(&step.to_be_bytes());
    let inner_hash = sha1_digest(&inner);
    let mut outer = Vec::with_capacity(84);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    let mac = sha1_digest(&outer);
    let offset = (mac[19] & 0x0f) as usize;
    let bin = ((u32::from(mac[offset] & 0x7f)) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

fn ensure(cond: bool, msg: &str) {
    if !cond {
        eprintln!("FAIL: {msg}");
        std::process::exit(1);
    }
}

fn decode_chunked(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((size_hex, rest)) = input.split_once("\r\n") {
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let take = size.min(rest.len());
        out.push_str(&rest[..take]);
        input = rest.get(take + 2..).unwrap_or("");
    }
    out
}

async fn send_http(
    method: &str,
    url: &str,
    bearer: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rest = url.strip_prefix("http://").expect("http:// url");
    let (addr, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = format!("/{path}");
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {bearer}\r\n"
    );
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Accept: application/json, text/event-stream\r\n");
    for &(k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.expect("write head");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    let text = String::from_utf8_lossy(&raw);
    let (head, body_str) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let decoded = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body_str)
    } else {
        body_str.to_owned()
    };
    let json = serde_json::from_str::<Value>(&decoded).unwrap_or(Value::Null);
    (status, json)
}

async fn get_html(url: &str, cookie: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rest = url.strip_prefix("http://").expect("http:// url");
    let (addr, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = format!("/{path}");
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Cookie: {cookie}\r\nAccept: text/html\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write head");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    let text = String::from_utf8_lossy(&raw);
    let (head, body_str) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let decoded = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body_str)
    } else {
        body_str.to_owned()
    };
    (status, decoded)
}

async fn post_json(
    url: &str,
    bearer: &str,
    body: &Value,
    extra_headers: &[(&str, &str)],
) -> (u16, Value) {
    let bytes = serde_json::to_vec(body).expect("encode json");
    send_http("POST", url, bearer, &bytes, extra_headers).await
}

async fn get_json(url: &str, bearer: &str, extra_headers: &[(&str, &str)]) -> (u16, Value) {
    send_http("GET", url, bearer, &[], extra_headers).await
}

async fn planned_commit(base: &str, bearer: &str, mut args: Value) -> (u16, Value) {
    let (_, plan) = mcp_call(
        base,
        bearer,
        "plan",
        json!({"operations":args["operations"]}),
    )
    .await;
    args["request_key"] = plan["result"]["structuredContent"]["request_key"].clone();
    mcp_call(base, bearer, "commit", args).await
}

/// Saves chat delivery for one of the person's connections as the Chat
/// delivery dialog on AI Connect does.
async fn person_sets_chat_push(
    contracts: &PageContracts,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    credential: &str,
    input: Value,
) -> Value {
    page_write::during(
        PageWriteEvent {
            service: "core/agent.pages",
            name: "save_chat_push".into(),
            permit: PageWritePermit::Contracts(vec![bilibi_agent::SET_CHAT_PUSH]),
        },
        contracts.submit(
            db,
            &Call {
                scope,
                credential,
                service: "core/agent.pages",
                event: "save_chat_push",
                contract: bilibi_agent::SET_CHAT_PUSH,
            },
            input,
        ),
    )
    .await
    .expect("person saves chat delivery")
}

async fn mcp_call(base: &str, bearer: &str, tool: &str, arguments: Value) -> (u16, Value) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
        }
    });
    post_json(&format!("{base}/mcp"), bearer, &payload, &[]).await
}

async fn put_tenant_setting(
    db: &mut bilibi_database::Db,
    mutations: &bilibi_database::MutationBoundary,
    settings: &Settings,
    scope: &Scope,
    key: &str,
    value: Value,
) {
    let c = db.get_mut().await.expect("db");
    let mut tx = mutations
        .begin(c, scope.mutation_context("walkthrough.chat_settings"))
        .await
        .expect("tx");
    settings
        .put(&mut tx, scope, Target::Tenant, key, value)
        .await
        .expect("put tenant setting");
    tx.commit().await.expect("commit");
}

/// Where a connection works now, and its holder browser session.
async fn working_tenant(db: &bilibi_database::Db, id: i64) -> (i64, Option<String>) {
    let row = db
        .get()
        .await
        .expect("db")
        .query_one(
            "SELECT COALESCE(acting_tenant_id, tenant_id), enabled_session_id FROM core_agent_connections WHERE id=$1",
            &[&id],
        )
        .await
        .expect("working tenant");
    (row.get(0), row.get(1))
}

async fn connect_device_app(
    access: &AgentAccess,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    name: &str,
    resource: Option<&str>,
    mcp_resource: &str,
) -> (i64, String) {
    let started = access
        .start_device_for(db, CLIENT_ID, Some(name), resource, mcp_resource)
        .await
        .expect("start_device");
    access
        .decide(db, scope, &started.user_code, Decision::Approve)
        .await
        .expect("decide");
    let tokens = access
        .exchange(db, CLIENT_ID, &started.device_code)
        .await
        .expect("exchange");
    let claims = access
        .authenticate(db, &tokens.access_token, resource)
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

    // Install the disposable walkthrough fixture (Tenant 1 + Tenant 2, companies, persons, roles)
    // and add a portable membership in Tenant 2 for admin (user 4, identity 4).
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db)
        .await
        .expect("install walkthrough fixture");
    bilibi_walkthrough_fixture::set_instance_role(&db, "development")
        .await
        .expect("set instance role");
    let (
        tenant_a,
        tenant_b,
        user_a,
        _user_b,
        company_a,
        person_id,
        session_token,
        session_id,
        scope_a,
        scope_a2,
        impersonated_a,
    ) = {
        let client = db.get().await.expect("db");
        let tenant_a: i64 = 1;
        let tenant_b: i64 = 2;
        let company_a: i64 = 1;
        let user_a: i64 = 1; // Ada Manager (person 1, desk in company 1, identity 1)
        let user_a2: i64 = 4; // Alex Admin (second approver in Tenant 1)
        let person_raw: i64 = client
            .query_one(
                "SELECT id FROM persons WHERE tenant_id=$1 AND id<>1 ORDER BY id LIMIT 1",
                &[&tenant_a],
            )
            .await
            .expect("person")
            .get(0);
        // Link Tenant 2's manager account (user 5) to identity 1 with its desk so user_a is portable across Tenant 1 & 2.
        client
            .execute(
                "INSERT INTO persons(id, tenant_id, name, kind, code) OVERRIDING SYSTEM VALUE VALUES(100, $1, 'Ada Manager', 'human', 'ADA-B') ON CONFLICT DO NOTHING",
                &[&tenant_b],
            )
            .await
            .expect("person 100 in tenant B");
        client
            .execute(
                "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES($1, 5, 100) ON CONFLICT DO NOTHING",
                &[&tenant_b],
            )
            .await
            .expect("desk 100 in tenant B");
        client
            .execute(
                "UPDATE users SET identity_id=1, person_id=100, last_desk_id=100 WHERE tenant_id=$1 AND id=5",
                &[&tenant_b],
            )
            .await
            .expect("link portable membership in tenant B");
        let user_b: i64 = 5;
        // Ensure both user_a and user_a2 have a desk in company 1 and grant_all role in Tenant 1.
        let admin_role: i64 = client
            .query_one(
                "SELECT id FROM roles WHERE tenant_id=$1 AND grant_all=true ORDER BY id LIMIT 1",
                &[&tenant_a],
            )
            .await
            .expect("admin role")
            .get(0);
        for uid in [user_a, user_a2] {
            client
                .execute(
                    "INSERT INTO principal_roles(tenant_id, user_id, role_id) \
                     VALUES($1, $2, $3) ON CONFLICT DO NOTHING",
                    &[&tenant_a, &uid, &admin_role],
                )
                .await
                .expect("principal_role");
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
        let session2_token = "walkthrough-chat-session-token-002";
        let session2_id = bilibi_session::session_id(session2_token);
        client
            .execute(
                "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                 VALUES($1, $2, $3, 'walkthrough2', now() + interval '1 hour', 'portable')",
                &[&session2_id, &tenant_a, &user_a2],
            )
            .await
            .expect("session2");
        use sha2::Digest as _;
        let session_hash = sha2::Sha256::digest(session_token.as_bytes());
        let session2_hash = sha2::Sha256::digest(session2_token.as_bytes());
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
                Some(user_a2),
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
            session_token,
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
        &mut db,
        &scope_a,
        "Laptop Claude",
        None,
        &mcp_resource,
    )
    .await;
    let (conn2, token2) = connect_device_app(
        &access,
        &mut db,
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

    // 2. Start conversations from their first message & verify impersonation cannot send.
    let conv2_id = access
        .start_conversation(&mut db, &scope_a, "@codex-cloud Other conversation")
        .await
        .expect("start_conversation 2");
    let (_, other, _) = access
        .get_conversation(&mut db, &scope_a, &conv2_id, None)
        .await
        .expect("other thread");
    let (st, _) = mcp_call(&origin, &token2, "chat_next", json!({"wait_seconds": 0})).await;
    ensure(st == 200, "deliver the other conversation's message");
    let (st, _) = mcp_call(
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "ack": [other[0].id]}),
    )
    .await;
    ensure(st == 200, "ack the other conversation's message");
    let secret_phrase = "TOP-SECRET-CHAT-BODY-9911";
    let conv_id = access
        .start_conversation(
            &mut db,
            &scope_a,
            &format!("@claude-1 check {secret_phrase}"),
        )
        .await
        .expect("start_conversation");
    let (_, mut opening, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
        .await
        .expect("opening thread");
    let msg1 = opening.remove(0);

    let imp_list = access
        .list_conversations(&db, &impersonated_a, "", 25, 0)
        .await;
    ensure(
        matches!(imp_list, Err(OAuthError::AccessDenied)),
        "impersonating session must not list chats",
    );
    let imp_get = access
        .get_conversation(&mut db, &impersonated_a, &conv_id, None)
        .await;
    ensure(
        matches!(imp_get, Err(OAuthError::AccessDenied)),
        "impersonating session must not read chats",
    );
    let imp_res = access
        .send_chat_message(&mut db, &impersonated_a, &conv_id, "@claude-1 hi")
        .await;
    ensure(
        matches!(imp_res, Err(ChatError::Forbidden)),
        "impersonating session must be refused",
    );
    println!("OK 2: impersonating session refused on list, read, and send");

    // 3. Addressing, redelivery, ack (Read), refusals, and reply (Replied).
    ensure(msg1.status == "queued", "msg1 should start queued");
    // Unaddressed app (@codex-cloud) gets nothing.
    let (st, res2) = mcp_call(&origin, &token2, "chat_next", json!({"wait_seconds": 0})).await;
    ensure(st == 200, "codex chat_next 200");
    ensure(
        res2.pointer("/result/structuredContent/messages")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        "unaddressed app must receive no messages",
    );

    // Addressed app (@claude-1) collects via /api/v1/chat/next -> Delivered.
    let (st, res1) = post_json(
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
        msgs[0].get("conversation_title").is_none(),
        "an app must not receive the conversation title",
    );
    ensure(
        msgs[0]["delivery_count"] == 1 && msgs[0]["redelivered"] == false,
        "first delivery",
    );

    // An unanswered delivery becomes visible to both the app and the person.
    db.get().await.expect("db").execute(
        "UPDATE core_agent_chat_messages SET delivered_at=now()-interval '2 minutes' WHERE id=$1",
        &[&msg1.id],
    ).await.expect("age delivery");
    let (_, waiting) = mcp_call(
        &origin,
        &token1,
        "read",
        json!({"key": bilibi_agent::LIST_CONNECTIONS, "input": {}}),
    )
    .await;
    ensure(
        waiting["result"]["structuredContent"]["chat_waiting"] == 1,
        "unanswered delivery nudges the app",
    );
    let apps = access
        .addressable_chat_apps(&db, &scope_a)
        .await
        .expect("addressable apps");
    ensure(
        apps.iter()
            .any(|app| app.connection_id == conn1 && app.overdue == 1),
        "unanswered delivery appears to the person",
    );

    // Redelivery without ack returns same stable message_id with delivery_count=2.
    let (st, redeliv) = post_json(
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
    let (_, thread, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
        .await
        .expect("get_conversation");
    ensure(thread[0].status == "read", "msg1 status should be read");

    // Wrong app cannot reply to msg1.
    let (_, wrong_app) = mcp_call(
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
        &format!("{origin}/api/v1/chat/reply"),
        &token1,
        &json!({"message_id": msg1.id, "conversation_id": conv_id, "text": reply_secret}),
        &[],
    )
    .await;
    ensure(st == 200 && rep["status"] == "replied", "reply succeeded");
    // Per-message reply cap (max 5 replies per staff message -> 6th refused with 409 reply_limit).
    for extra in 2..=5 {
        let (st, _) = post_json(
            &format!("{origin}/api/v1/chat/reply"),
            &token1,
            &json!({"message_id": msg1.id, "conversation_id": conv_id, "text": format!("reply {extra}")}),
            &[],
        )
        .await;
        ensure(
            st == 200,
            &format!("reply {extra} within per-message limit"),
        );
    }
    let (st, capped) = post_json(
        &format!("{origin}/api/v1/chat/reply"),
        &token1,
        &json!({"message_id": msg1.id, "conversation_id": conv_id, "text": "reply 6 over limit"}),
        &[],
    )
    .await;
    ensure(
        st == 409 && capped["error"] == "reply_limit",
        "6th reply to one message must be refused with 409 reply_limit",
    );
    println!("OK 3: addressing, redelivery, ack (Read), refusals, reply (Replied), and per-message reply limit");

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
    let origin_wait = origin.clone();
    let token2_wait = token2.clone();
    let started_wait = Instant::now();
    let waiter = tokio::spawn(async move {
        mcp_call(
            &origin_wait,
            &token2_wait,
            "chat_next",
            json!({"wait_seconds": 15}),
        )
        .await
    });
    // Wait until chat_next has entered its LISTEN/NOTIFY wait and released its pooled connection.
    let mut idle = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = pool.status();
        if st.size == st.available {
            idle = true;
            break;
        }
    }
    ensure(
        idle,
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
    // Ack msg_notify so conn2's queue is clean for later wait checks.
    let (st, _) = mcp_call(
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "ack": [msg_notify.id]}),
    )
    .await;
    ensure(st == 200, "ack msg_notify");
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
        &format!("{origin}/api/v1/plans"),
        &token1,
        &switch_to_b,
        &[],
    )
    .await;
    ensure(
        st == 200 && plan_b["valid"] == true,
        &format!("plan switch conn1 to tenant B: status={st} body={plan_b}"),
    );
    let (st, commit_b) = post_json(
        &format!("{origin}/api/v1/plans/commit"),
        &token1,
        &json!({"operations":switch_to_b["operations"],"request_key":plan_b["request_key"]}),
        &[],
    )
    .await;
    ensure(
        st == 200 && commit_b.get("error").is_none(),
        &format!("commit switch conn1 to tenant B: status={st} body={commit_b}"),
    );
    let (st, again_b) = post_json(
        &format!("{origin}/api/v1/plans/commit"),
        &token1,
        &json!({"operations":switch_to_b["operations"],"request_key":plan_b["request_key"]}),
        &[],
    )
    .await;
    let saved_in = |answer: &Value, tenant: i64, company: i64| {
        answer["replayed"] == true
            && answer["tenant_id"] == tenant
            && answer["work_company_id"] == company
            && answer.get("tenant_name").is_none()
    };
    ensure(
        st == 200 && again_b == json!({"replayed": true}),
        "HTTP confirms the save after the connection switches tenants",
    );
    let (st, recheck_b) = post_json(
        &format!("{origin}/api/v1/plans"),
        &token1,
        &json!({"operations":switch_to_b["operations"],"request_key":plan_b["request_key"]}),
        &[],
    )
    .await;
    ensure(
        st == 200 && recheck_b == json!({"committed":{"replayed":true}}),
        "HTTP recheck confirms the save without naming a workplace",
    );
    let company =
        json!([{"key":"core.company.create","input":{"name":"Second Company","code":"Second"}}]);
    let (st, plan_company) = post_json(
        &format!("{origin}/api/v1/plans"),
        &token1,
        &json!({"operations":company}),
        &[],
    )
    .await;
    ensure(
        st == 200 && plan_company["valid"] == true && plan_company["work_company_id"].is_i64(),
        &format!("plan in the sole company: status={st} body={plan_company}"),
    );
    let company_commit = json!({"operations":company,"request_key":plan_company["request_key"]});
    let (st, first_company) = post_json(
        &format!("{origin}/api/v1/plans/commit"),
        &token1,
        &company_commit,
        &[],
    )
    .await;
    ensure(
        st == 200 && first_company.get("error").is_none(),
        &format!("create the second company: status={st} body={first_company}"),
    );
    let (st, again_company) = post_json(
        &format!("{origin}/api/v1/plans/commit"),
        &token1,
        &company_commit,
        &[],
    )
    .await;
    let count: i64 = db
        .get()
        .await
        .expect("db")
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND name='Second Company'",
            &[&tenant_b],
        )
        .await
        .expect("count companies")
        .get(0);
    ensure(
        st == 200 && saved_in(&again_company, tenant_b, 100) && count == 1,
        "a repeat after the company count changed confirms one company",
    );
    println!("OK: receipts name the workplace of saves in the working tenant");
    let (_, thread_moved, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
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
    let rename = json!([{"key":"core.agent.connection.rename","input":{"label":"First desk"}}]);
    let (_, planned) = mcp_call(&origin, &token2, "plan", json!({"operations":rename})).await;
    let key = &planned["result"]["structuredContent"]["request_key"];
    ensure(
        key.is_string() && planned["result"]["structuredContent"]["valid"] == true,
        "plan the connection name",
    );
    let rename_request = json!({"operations":rename,"request_key":key});
    let (_, renamed) = mcp_call(&origin, &token2, "commit", rename_request.clone()).await;
    ensure(
        renamed["result"]["isError"] == false,
        "save the connection name with one staff message queued",
    );
    let (_, rename_receipt) = mcp_call(&origin, &token2, "commit", rename_request).await;
    ensure(
        rename_receipt["result"]["structuredContent"]["replayed"] == true
            && rename_receipt["result"]["structuredContent"]["chat_waiting"] == 1
            && rename_receipt["result"]["content"]
                .as_array()
                .is_some_and(|lines| lines.iter().any(|line| line["text"] == "chat waiting: 1")),
        "an MCP receipt signals the queued staff message in structured and text output",
    );
    let rename = json!([{"key":"core.agent.connection.rename","input":{"label":"Second desk"}}]);
    let (_, planned) = mcp_call(&origin, &token2, "plan", json!({"operations":rename})).await;
    let key = &planned["result"]["structuredContent"]["request_key"];
    ensure(
        key.is_string() && planned["result"]["structuredContent"]["valid"] == true,
        "plan another connection name before switching tenants",
    );
    let (st, mcp_plan_b) = mcp_call(&origin, &token2, "plan", switch_to_b.clone()).await;
    ensure(
        st == 200 && mcp_plan_b.pointer("/result/isError") != Some(&json!(true)),
        "MCP plan switch conn2 to tenant B",
    );
    let (st, mcp_commit_b) = mcp_call(&origin, &token2, "commit", json!({"operations":switch_to_b["operations"],"request_key":mcp_plan_b["result"]["structuredContent"]["request_key"]})).await;
    ensure(
        st == 200 && mcp_commit_b.pointer("/result/isError") != Some(&json!(true)),
        "MCP commit switch conn2 to tenant B",
    );
    let (_, repeated) = mcp_call(&origin, &token2, "commit", json!({"operations":switch_to_b["operations"],"request_key":mcp_plan_b["result"]["structuredContent"]["request_key"]})).await;
    let switches: i64 = db.get().await.expect("db").query_one(
        "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event='user.tenant.switched'",
        &[&tenant_b],
    ).await.expect("count switches").get(0);
    ensure(
        repeated["result"]["structuredContent"] == json!({"replayed":true}) && switches == 2,
        "MCP confirms the earlier save with one switch per connection",
    );
    let (_, moved_write) = mcp_call(
        &origin,
        &token2,
        "commit",
        json!({"operations":rename,"request_key":key}),
    )
    .await;
    ensure(
        moved_write["result"]["isError"] == true
            && moved_write["result"]["structuredContent"]["fields"]["request_key"].is_array(),
        "plan belongs to the selected tenant",
    );
    let (_, moved_mcp) = mcp_call(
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
    let (st, mcp_plan_a) = mcp_call(&origin, &token2, "plan", switch_to_a.clone()).await;
    ensure(
        st == 200 && mcp_plan_a.pointer("/result/isError") != Some(&json!(true)),
        "MCP plan switch conn2 back to tenant A",
    );
    let (st, mcp_commit_a) = mcp_call(&origin, &token2, "commit", json!({"operations":switch_to_a["operations"],"request_key":mcp_plan_a["result"]["structuredContent"]["request_key"]})).await;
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
    let (_, thread, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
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
    let origin_off = origin.clone();
    let token2_off = token2.clone();
    let t_off = Instant::now();
    let waiter_off = tokio::spawn(async move {
        mcp_call(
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
        &mut db,
        &scope_a,
        "Revoke Waiter",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;
    let (conn4, _token4) = connect_device_app(
        &access,
        &mut db,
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
    let origin_rev = origin.clone();
    let token3_rev = token3.clone();
    let t_rev = Instant::now();
    let waiter_rev = tokio::spawn(async move {
        mcp_call(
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
    let (_, thread_rev, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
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
    let origin_toff_empty = origin.clone();
    let token2_toff_empty = token2.clone();
    let t_toff_empty = Instant::now();
    let waiter_toff_empty = tokio::spawn(async move {
        mcp_call(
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
                credential: session_token,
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
        &mut db,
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
    let origin_toff = origin.clone();
    let token2_toff = token2.clone();
    let t_toff = Instant::now();
    let waiter_toff = tokio::spawn(async move {
        mcp_call(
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
                credential: session_token,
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
    let (_, thread_toff, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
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
    let titled_id = access
        .start_conversation(
            &mut db,
            &scope_a,
            &format!("@codex-cloud: write to {erase_email} first"),
        )
        .await
        .expect("start a conversation naming the subject");
    let (titled_detail, titled_msgs, _) = access
        .get_conversation(&mut db, &scope_a, &titled_id, None)
        .await
        .expect("titled thread");
    ensure(
        titled_detail.title == format!("write to {erase_email} first"),
        "the title drops a punctuated leading handle",
    );
    let msg_titled = &titled_msgs[0];
    // Deliver and ack all so conn2 has an empty queue for the session-end wait check.
    let (st, _) = mcp_call(
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "limit": 10}),
    )
    .await;
    ensure(st == 200, "deliver privacy msgs");
    let (st, _) = mcp_call(
        &origin,
        &token2,
        "chat_next",
        json!({"wait_seconds": 0, "ack": [msg_erase.id, msg_held.id, msg_titled.id]}),
    )
    .await;
    ensure(st == 200, "ack privacy msgs");

    // Reply rate limit check (CHAT_REPLIES_PER_MINUTE = 1) on a fresh connection so prior
    // refused reply attempts in earlier steps never share its per-connection throttle bucket.
    let (_conn6, token6) = connect_device_app(
        &access,
        &mut db,
        &scope_a,
        "Rate Limit App",
        Some(&mcp_resource),
        &mcp_resource,
    )
    .await;
    let msg_rl1 = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@rate-limit-app first")
        .await
        .expect("send msg_rl1");
    let msg_rl2 = access
        .send_chat_message(&mut db, &scope_a, &conv_id, "@rate-limit-app second")
        .await
        .expect("send msg_rl2");
    let (st, _) = mcp_call(
        &origin,
        &token6,
        "chat_next",
        json!({"wait_seconds": 0, "limit": 10}),
    )
    .await;
    ensure(st == 200, "deliver rate-limit msgs");
    let (st, rep_ok) = mcp_call(
        &origin,
        &token6,
        "chat_reply",
        json!({"message_id": msg_rl1.id, "text": "First reply within rate limit"}),
    )
    .await;
    ensure(
        st == 200 && rep_ok.pointer("/result/isError") != Some(&json!(true)),
        &format!("first reply within rate limit must succeed (res={rep_ok})"),
    );
    let (_, rep_limited) = mcp_call(
        &origin,
        &token6,
        "chat_reply",
        json!({"message_id": msg_rl2.id, "text": "Second reply exceeds rate limit"}),
    )
    .await;
    ensure(
        rep_limited.pointer("/result/isError") == Some(&json!(true))
            && rep_limited.pointer("/result/structuredContent/error")
                == Some(&json!("rate_limited")),
        &format!(
            "second reply within the minute must be refused with rate_limited (res={rep_limited})"
        ),
    );

    // 9c. First message names the conversation. A delivered-but-unacked row ends on sweep.
    // Opening the thread does not write. The tenant's cap blocks another conversation.
    let bare = access
        .start_conversation(&mut db, &scope_a, "no handle here")
        .await;
    ensure(
        matches!(bare, Err(ChatError::Invalid { .. })),
        "starting a conversation requires exactly one @handle",
    );
    let started = access
        .start_conversation(
            &mut db,
            &scope_a,
            "@rate-limit-app   Title   from the first message",
        )
        .await
        .expect("start from first message");
    let (started_detail, started_msgs, _) = access
        .get_conversation(&mut db, &scope_a, &started, None)
        .await
        .expect("started thread");
    ensure(
        started_detail.title == "Title from the first message",
        "title drops the leading handle and collapses whitespace",
    );
    ensure(
        started_msgs.len() == 1 && started_msgs[0].status == "queued",
        "the first message is the opening staff message",
    );
    let saved: String = {
        let c = db.get_mut().await.expect("db");
        c.execute(
            "UPDATE core_agent_chat_messages SET status='delivered', delivered_at=now() WHERE id=$1",
            &[&started_msgs[0].id],
        )
        .await
        .expect("mark delivered");
        let saved: String = c
            .query_one(
                "SELECT enabled_session_id FROM core_agent_connections WHERE id=$1",
                &[&_conn6],
            )
            .await
            .expect("session id")
            .get(0);
        c.execute(
            "UPDATE core_agent_connections SET enabled_session_id=NULL WHERE id=$1",
            &[&_conn6],
        )
        .await
        .expect("clear session");
        saved
    };
    {
        let (_, still, _) = access
            .get_conversation(&mut db, &scope_a, &started, None)
            .await
            .expect("read without sweep");
        ensure(
            still.iter().any(|m| m.status == "delivered"),
            "reading a conversation must not end a delivered message",
        );
        let _bridge = access.subscribe_chat();
        let waiting = Instant::now();
        loop {
            let (_, swept, _) = access
                .get_conversation(&mut db, &scope_a, &started, None)
                .await
                .expect("after sweep");
            if swept
                .iter()
                .any(|m| m.id == started_msgs[0].id && m.status == "not_delivered")
            {
                break;
            }
            ensure(
                waiting.elapsed() < Duration::from_secs(90),
                "sweep ends a delivered message whose app is switched off",
            );
            db.release();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        {
            let c = db.get_mut().await.expect("db");
            c.execute(
                "UPDATE core_agent_connections SET enabled_session_id=$2 WHERE id=$1",
                &[&_conn6, &saved],
            )
            .await
            .expect("restore session");
        }
        let (st, again) = mcp_call(&origin, &token6, "chat_next", json!({"wait_seconds": 0})).await;
        ensure(st == 200, "chat_next after sweep");
        let returned = again.to_string();
        ensure(
            !returned.contains(&started_msgs[0].id),
            "a shut-off delivered message is not sent again",
        );
        let (st, late_ack) = mcp_call(
            &origin,
            &token6,
            "chat_next",
            json!({"wait_seconds": 0, "ack": [started_msgs[0].id]}),
        )
        .await;
        ensure(
            st == 200 && late_ack.pointer("/result/isError") != Some(&json!(true)),
            &format!("acking an ended message must be accepted (res={late_ack})"),
        );
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_a,
            CHAT_REPLIES_PER_MINUTE,
            json!(30),
        )
        .await;
        let (_, late_reply) = mcp_call(
            &origin,
            &token6,
            "chat_reply",
            json!({"message_id": started_msgs[0].id, "text": "too late"}),
        )
        .await;
        ensure(
            late_reply.pointer("/result/isError") == Some(&json!(true))
                && late_reply.to_string().contains("was ended"),
            &format!("a reply to an ended message must say so (res={late_reply})"),
        );
    }
    {
        let existing: i64 = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT count(*) FROM core_agent_chat_conversations WHERE tenant_id=$1 AND user_id=$2",
                &[&scope_a.tenant(), &scope_a.user()],
            )
            .await
            .expect("count conversations")
            .get(0);
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_a,
            CHAT_MAX_CONVERSATIONS,
            json!(existing),
        )
        .await;
        let capped = access
            .start_conversation(&mut db, &scope_a, "@rate-limit-app one more")
            .await;
        ensure(
            matches!(capped, Err(ChatError::Invalid { ref message, .. }) if message.contains("Open one you already have")),
            "a conversation over the tenant's limit is refused with a next step",
        );
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_a,
            CHAT_MAX_CONVERSATIONS,
            json!(100),
        )
        .await;
    }
    // The rate-limit app is already portable, so the identity handle index
    // holds `@rate-limit-app`. Make that row the company app for this account
    // and add the portable copy on Ada's other membership, working here.
    let (saved_identity, clash_id): (Option<i64>, i64) = {
        let c = db.get_mut().await.expect("db");
        let saved_identity: Option<i64> = c
            .query_one(
                "SELECT identity_id FROM core_agent_connections WHERE id=$1",
                &[&_conn6],
            )
            .await
            .expect("connection identity")
            .get(0);
        c.execute(
            "UPDATE core_agent_connections SET identity_id=NULL WHERE id=$1",
            &[&_conn6],
        )
        .await
        .expect("company copy of the handle");
        let clash_id: i64 = c
            .query_one(
                "INSERT INTO core_agent_connections(tenant_id, user_id, identity_id, agent_id, handle, client_id, resource, oauth_scope, expires_at, approved_client, enabled_session_id, permission_level, acting_tenant_id, acting_user_id) \
                 SELECT 2, 5, 1, 'clash-app', handle, client_id, resource, oauth_scope, expires_at, approved_client, $2, permission_level, tenant_id, user_id \
                 FROM core_agent_connections WHERE id=$1 RETURNING id",
                &[&_conn6, &session_id],
            )
            .await
            .expect("clash connection")
            .get(0);
        (saved_identity, clash_id)
    };
    {
        let clash = access
            .send_chat_message(&mut db, &scope_a, &conv_id, "@rate-limit-app which one")
            .await;
        let clash_msg = match clash {
            Err(ChatError::Invalid { message, .. }) => message,
            other => format!("expected ambiguous handle, got {other:?}"),
        };
        ensure(
            clash_msg.contains("Two of your AI bots use @rate-limit-app"),
            &clash_msg,
        );
        {
            let c = db.get_mut().await.expect("db");
            c.execute(
                "DELETE FROM core_agent_connections WHERE id=$1",
                &[&clash_id],
            )
            .await
            .expect("remove clash");
            c.execute(
                "UPDATE core_agent_connections SET identity_id=$2 WHERE id=$1",
                &[&_conn6, &saved_identity],
            )
            .await
            .expect("restore connection identity");
        }
    }

    // ADR 43: ending the browser session does NOT interrupt an enabled AI
    // connection or fail queued chat messages; chat_next stays live and
    // delivers the queued message (or times out cleanly).
    let origin_sess = origin.clone();
    let token2_sess = token2.clone();
    let waiter_sess = tokio::spawn(async move {
        mcp_call(
            &origin_sess,
            &token2_sess,
            "chat_next",
            json!({"wait_seconds": 2}),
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
        sessions
            .terminate_own(&mut tx, &scope_a, &session_id, None)
            .await
            .expect("terminate browser session");
        tx.commit().await.expect("commit");
    }
    let (_, sess_res) = waiter_sess.await.expect("waiter_sess");
    ensure(
        sess_res.pointer("/result/isError") == Some(&json!(false)),
        &format!(
            "ADR 43: ending browser session must not error waiting chat_next (res={sess_res})"
        ),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, thread_sess, _) = access
        .get_conversation(&mut db, &scope_a, &conv_id, None)
        .await
        .expect("thread after session end");
    let q1_after = thread_sess.iter().find(|m| m.id == q1.id).expect("q1");
    ensure(
        q1_after.status != "not_delivered",
        &format!(
            "ADR 43: ending browser session must keep queued message deliverable (status={})",
            q1_after.status
        ),
    );
    let heard: bool = {
        let c = db.get().await.expect("db");
        c.query_one(
            "SELECT EXISTS(SELECT 1 FROM core_agent_connections WHERE chat_heard_at IS NOT NULL)",
            &[],
        )
        .await
        .expect("heard")
        .get(0)
    };
    let now = std::time::SystemTime::now();
    ensure(
        heard
            && bilibi_agent::chat_app_listening(Some(now), now)
            && !bilibi_agent::chat_app_listening(
                now.checked_sub(std::time::Duration::from_secs(120)),
                now,
            ),
        "chat_next stamps when the bot was last heard, and only a recent poll is listening",
    );
    println!("OK 9: real tenant shutoff, queue depth cap, reply rate limit, and browser session end verified");

    // 10. Text absent from audit/exchange logs; legal hold protects from 90-day retention AND personal-data erasure.
    let (held_seq, erase_seq): (i64, i64) = {
        let c = db.get().await.expect("db");
        let audit_hits: i64 = c
            .query_one(
                "SELECT count(*) FROM base_audit_mutations \
                 WHERE old_values::text LIKE $1 OR new_values::text LIKE $1 \
                    OR old_values::text LIKE $2 OR new_values::text LIKE $2",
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
                 WHERE COALESCE(request_body::text,'') LIKE $1 \
                    OR COALESCE(response_body::text,'') LIKE $1 \
                    OR COALESCE(request_body::text,'') LIKE $2 \
                    OR COALESCE(response_body::text,'') LIKE $2",
                &[&format!("%{secret_phrase}%"), &format!("%{reply_secret}%")],
            )
            .await
            .expect("exchange check")
            .get(0);
        ensure(
            exchange_hits == 0,
            "chat message text must never appear in exchange log",
        );
        let integration: std::sync::Arc<bilibi_integration::Integration> = app
            .services
            .get(bilibi_integration::SERVICE)
            .expect("integration service");
        let excluded = [
            "agent_api.chat_next",
            "agent_api.chat_reply",
            "mcp.chat_next",
            "mcp.chat_reply",
        ];
        let unfiltered_rows = integration
            .own_agent_activity(&**c, &scope_a, 60, &[])
            .await
            .expect("own_agent_activity unfiltered");
        ensure(
            unfiltered_rows
                .iter()
                .any(|r| excluded.contains(&r.operation.as_str())),
            "unfiltered own_agent_activity must contain chat_next or chat_reply rows for scope_a",
        );
        let panel_rows = integration
            .own_agent_activity(&**c, &scope_a, 60, &excluded)
            .await
            .expect("own_agent_activity");
        ensure(
            panel_rows
                .iter()
                .all(|r| !excluded.contains(&r.operation.as_str())),
            "own_agent_activity must exclude chat_next and chat_reply rows in SQL",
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
        c.execute(
            "UPDATE core_agent_chat_conversations SET title='Typed name', title_derived=false WHERE id=$1",
            &[&conv2_id],
        )
        .await
        .expect("a typed name");
        // Backdate unheld msg1 and the typed conversation's message, and held msg_held.
        c.execute(
            "UPDATE core_agent_chat_messages SET created_at = now() - interval '95 days' WHERE id IN ($1, $2, $3)",
            &[&msg1.id, &msg_held.id, &other[0].id],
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

    let (held_empty, unheld_empty): (i64, i64) = {
        let c = db.get_mut().await.expect("db");
        let mut seqs = [0i64; 2];
        for (seq, id) in seqs.iter_mut().zip(["e".repeat(32), "f".repeat(32)]) {
            *seq = c
                .query_one(
                    "INSERT INTO core_agent_chat_conversations(id, tenant_id, user_id, title, updated_at) \
                     VALUES($1, $2, $3, 'Expired and empty', now() - interval '95 days') RETURNING seq",
                    &[&id, &scope_a.tenant(), &scope_a.user()],
                )
                .await
                .expect("empty conversation")
                .get(0);
        }
        privacy
            .place_hold(
                c,
                &scope_a,
                HoldTarget::Record {
                    kind: "core/agent.chat_conversation".into(),
                    id: seqs[0],
                },
                "Walkthrough legal hold on chat conversation",
            )
            .await
            .expect("place conversation hold");
        (seqs[0], seqs[1])
    };

    let sourceless = "d".repeat(32);
    let title_hold = {
        let c = db.get_mut().await.expect("db");
        let seq: i64 = c
            .query_one(
                "INSERT INTO core_agent_chat_conversations(id, tenant_id, user_id, title, title_derived) \
                 VALUES($1, $2, $3, 'Copied first message', true) RETURNING seq",
                &[&sourceless, &scope_a.tenant(), &scope_a.user()],
            )
            .await
            .expect("conversation whose first message is gone")
            .get(0);
        privacy
            .place_hold(
                c,
                &scope_a,
                HoldTarget::Record {
                    kind: "core/agent.chat_conversation".into(),
                    id: seq,
                },
                "Walkthrough legal hold on a derived title",
            )
            .await
            .expect("hold the derived title")
    };

    // Retention deletes the unheld >90d messages and skips legally held msg_held.
    let deleted = access
        .prune_chat_messages(&mut db, &scope_a)
        .await
        .expect("prune_chat_messages");
    ensure(
        deleted == 2,
        "retention must delete only the unheld expired messages",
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
        let remaining: Vec<i64> = c
            .query(
                "SELECT seq FROM core_agent_chat_conversations WHERE seq IN ($1, $2)",
                &[&held_empty, &unheld_empty],
            )
            .await
            .expect("empty conversations")
            .iter()
            .map(|row| row.get(0))
            .collect();
        ensure(
            remaining == [held_empty],
            "retention must keep a legally held empty conversation and delete the unheld one",
        );
        let title: String = c
            .query_one(
                "SELECT title FROM core_agent_chat_conversations WHERE id=$1",
                &[&conv_id],
            )
            .await
            .expect("title after retention")
            .get(0);
        ensure(
            title == "[expired]",
            "a derived title expires with the conversation's first message",
        );
        let typed: String = c
            .query_one(
                "SELECT title FROM core_agent_chat_conversations WHERE id=$1",
                &[&conv2_id],
            )
            .await
            .expect("typed title after retention")
            .get(0);
        ensure(typed == "Typed name", "retention must keep a typed title");
        let held_title: String = c
            .query_one(
                "SELECT title FROM core_agent_chat_conversations WHERE id=$1",
                &[&sourceless],
            )
            .await
            .expect("held derived title")
            .get(0);
        ensure(
            held_title == "Copied first message",
            "retention must keep a held derived title",
        );
    }
    {
        let c = db.get_mut().await.expect("db");
        privacy
            .release_hold(c, &scope_a, title_hold.id, "Walkthrough hold released")
            .await
            .expect("release the title hold");
    }
    access
        .prune_chat_messages(&mut db, &scope_a)
        .await
        .expect("prune after release");
    {
        let c = db.get().await.expect("db");
        let released_title: String = c
            .query_one(
                "SELECT title FROM core_agent_chat_conversations WHERE id=$1",
                &[&sourceless],
            )
            .await
            .expect("released derived title")
            .get(0);
        ensure(
            released_title == "[expired]",
            "a derived title expires once its conversation hold is released",
        );
    }

    // Run a real personal-data erasure request: erases msg_erase, keeps legally held msg_held.
    workflow
        .initialize(&mut db, &scope_a)
        .await
        .expect("workflow initialize");
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let executor =
        Executor::from_services(&app.services, &pool, QueueConfig::default()).expect("executor");
    let workers = tokio::spawn(executor.run(stop_rx));

    let titled_seq: i64 = db
        .get()
        .await
        .expect("db")
        .query_one(
            "SELECT seq FROM core_agent_chat_messages WHERE id=$1",
            &[&msg_titled.id],
        )
        .await
        .expect("titled_seq")
        .get(0);
    let conv_seq: i64 = {
        let c = db.get_mut().await.expect("db");
        let title = format!("{erase_email} conversation");
        c.execute(
            "UPDATE core_agent_chat_conversations SET title=$2 WHERE id=$1",
            &[&conv_id, &title],
        )
        .await
        .expect("title holds the email");
        c.query_one(
            "SELECT seq FROM core_agent_chat_conversations WHERE id=$1",
            &[&conv_id],
        )
        .await
        .expect("conversation seq")
        .get(0)
    };

    // Messages that hold no email or phone number: two about the person, one
    // about a contact since merged into them, and one about somebody else.
    // Only the first three belong to the request.
    let about_ids = [
        "1".repeat(32),
        "2".repeat(32),
        "3".repeat(32),
        "4".repeat(32),
    ];
    let merged = person_id.get() + 7_000_000;
    {
        let c = db.get().await.expect("db");
        c.execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) \
             VALUES($1,'person',$2::bigint::text,$3::bigint::text)",
            &[&scope_a.tenant(), &merged, &person_id.get()],
        )
        .await
        .expect("a contact merged into the person");
        for (id, about, body) in [
            (&about_ids[0], person_id.get(), "Linked question"),
            (&about_ids[1], person_id.get(), "Linked answer"),
            (&about_ids[2], person_id.get() + 1, "Unlinked question"),
            (&about_ids[3], merged, "Merged question"),
        ] {
            c.execute(
                "INSERT INTO core_agent_chat_messages \
                   (id, conversation_id, tenant_id, user_id, direction, connection_id, body, status, about_kind, about_id) \
                 SELECT $1, conversation_id, tenant_id, user_id, 'app', connection_id, $2, 'sent', 'person', $3::bigint::text \
                 FROM core_agent_chat_messages WHERE id=$4",
                &[id, &body, &about, &msg_erase.id],
            )
            .await
            .expect("message about a person");
        }
    }

    // 10a. Run a real personal-data access (export) request and verify core/agent.chat exports both messages.
    let access_req = {
        let c = db.get_mut().await.expect("db");
        privacy
            .receive(
                c,
                &scope_a,
                NewRequest {
                    kind: RequestKind::Access,
                    person: person_id,
                    identifiers: vec![Identifier::Email(erase_email.into())],
                    company: OrganisationId::new(company_a).expect("company id"),
                },
            )
            .await
            .expect("receive access")
    };
    let access_verified = {
        let c = db.get_mut().await.expect("db");
        privacy
            .verify(
                c,
                &scope_a,
                access_req.id,
                access_req.version,
                "Walkthrough access verification",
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
            .expect("verify access")
    };
    {
        let c = db.get_mut().await.expect("db");
        privacy
            .approve(c, &scope_a, access_verified.id, access_verified.version)
            .await
            .expect("approve access");
    }
    let mut export_ok = false;
    for _ in 0..80 {
        let c = db.get().await.expect("db");
        if let Some(row) = c
            .query_opt(
                "SELECT records::text FROM base_privacy_request_exports \
                 WHERE request_id=$1 AND store='core/agent.chat'",
                &[&access_req.id],
            )
            .await
            .expect("check export records")
        {
            let records_text: String = row.get(0);
            let want_unheld = format!("{erase_email} unheld");
            let want_held = format!("{erase_email} held");
            ensure(
                records_text.contains(&want_unheld) && records_text.contains(&want_held),
                &format!("core/agent.chat export must include both subject messages (got={records_text})"),
            );
            ensure(
                records_text.contains("Linked question")
                    && records_text.contains("Linked answer")
                    && records_text.contains("Merged question")
                    && !records_text.contains("Unlinked question"),
                &format!(
                    "the export holds the messages about this person only (got={records_text})"
                ),
            );
            export_ok = true;
            break;
        }
        let _ = c;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    ensure(
        export_ok,
        "personal-data access export must complete and include core/agent.chat messages",
    );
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
        located.iter().any(|(store, _, loc)| {
            *store == "core/agent.chat"
                && loc
                    .kinds
                    .iter()
                    .any(|kind| kind.kind == "core/agent.chat_message" && kind.by_person == 3)
        }),
        "locate must count the messages about the person",
    );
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
                    ConfirmedRecord {
                        store: "core/agent.chat".into(),
                        kind: "core/agent.chat_message".into(),
                        id: titled_seq.to_string(),
                    },
                    ConfirmedRecord {
                        store: "core/agent.chat".into(),
                        kind: "core/agent.chat_conversation".into(),
                        id: conv_seq.to_string(),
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
    // Whoever approves runs the erasure, so they need a desk in its company.
    db.get()
        .await
        .expect("db")
        .execute(
            "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES($1, $2, 1) ON CONFLICT DO NOTHING",
            &[&tenant_a, &scope_a2.user()],
        )
        .await
        .expect("desk for the approver");
    db.release();
    // Enroll TOTP on approver (scope_a2) so it can present a fresh step-up code for erasure approval.
    let now_step = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        / 30;
    let enrollment = app
        .user
        .begin_two_factor(&mut db, &scope_a2, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .expect("begin_two_factor");
    app.user
        .confirm_two_factor(&mut db, &scope_a2, &totp_code(&enrollment.key, now_step))
        .await
        .expect("confirm_two_factor");
    let approver_step_up = scope_a2
        .clone()
        .presenting_step_up(&totp_code(&enrollment.key, now_step + 1))
        .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(&detail.summary[0].value));
    workflow
        .execute_action(
            &mut db,
            &approver_step_up,
            PRIVACY_SUBJECT,
            sent.id,
            vote_action,
        )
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
            let title: String = c
                .query_one(
                    "SELECT title FROM core_agent_chat_conversations WHERE seq=$1",
                    &[&conv_seq],
                )
                .await
                .expect("conversation title")
                .get(0);
            ensure(
                title == "[erased]",
                "erasure sets the conversation title to [erased]",
            );
            let replaced: String = c
                .query_one(
                    "SELECT title FROM core_agent_chat_conversations WHERE id=$1",
                    &[&titled_id],
                )
                .await
                .expect("replaced title")
                .get(0);
            ensure(
                !replaced.contains(erase_email) && replaced != "[erased]",
                "erasing a first message replaces the title derived from it",
            );
            println!("title after erasing its first message: {replaced}");
            let linked: Vec<(String, bool)> = c
                .query(
                    "SELECT body, about_id IS NULL FROM core_agent_chat_messages \
                     WHERE id = ANY($1) ORDER BY id",
                    &[&about_ids.as_slice()],
                )
                .await
                .expect("messages about a person")
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
            ensure(
                linked
                    == [
                        ("[erased]".to_owned(), true),
                        ("[erased]".to_owned(), true),
                        ("Unlinked question".to_owned(), false),
                        ("[erased]".to_owned(), true),
                    ],
                &format!("erasure reaches the messages about the person only: {linked:?}"),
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
    println!("OK 10: text absent from audit/exchange, personal-data export returned chat messages, held message survived retention & erasure, unheld message erased");

    // 11. AI Chat bot states & status-bar AI tag consistency (#1566):
    // Create a clean portable staff identity with memberships in Tenant 1 and
    // Tenant 2 so all 5 states (zero connections, active here, working in
    // another tenant and reached by sending + unauthorized refusal, paused +
    // one-click turn-on, disconnected with recorded reason) are verified cleanly.
    {
        let pages = app
            .services
            .get::<bilibi_ui::page::PageService<Scope, bilibi_database::Error>>("core/agent.pages")
            .expect("core/agent.pages");
        let (tenant_a_name, scope_t1, scope_t2, cookie_t1, cookie_t2, token_t1, token_t2) = {
            let client = db.get().await.expect("db");
            let tenant_a_name: String = client
                .query_one("SELECT name FROM tenants WHERE id=$1", &[&tenant_a])
                .await
                .expect("tenant_a name")
                .get(0);
            let identity_id: i64 = client
                .query_one(
                    "INSERT INTO user_identities(kind, status, email, password_hash) \
                     VALUES('staff', 'active', 'bot-states@example.test', 'walkthrough-hash') RETURNING id",
                    &[],
                )
                .await
                .expect("identity")
                .get(0);
            let person_t1: i64 = client
                .query_one(
                    "INSERT INTO persons(tenant_id, name, kind, code) \
                     VALUES($1, 'Bot States Tester', 'human', 'BST-1') RETURNING id",
                    &[&tenant_a],
                )
                .await
                .expect("person t1")
                .get(0);
            let person_t2: i64 = client
                .query_one(
                    "INSERT INTO persons(tenant_id, name, kind, code) \
                     VALUES($1, 'Bot States Tester', 'human', 'BST-2') RETURNING id",
                    &[&tenant_b],
                )
                .await
                .expect("person t2")
                .get(0);
            let user_t1: i64 = client
                .query_one(
                    "INSERT INTO users(tenant_id, kind, status, name, identity_id, person_id, last_desk_id) \
                     VALUES($1, 'staff', 'active', 'Bot States Tester', $2, $3, 1) RETURNING id",
                    &[&tenant_a, &identity_id, &person_t1],
                )
                .await
                .expect("user t1")
                .get(0);
            let user_t2: i64 = client
                .query_one(
                    "INSERT INTO users(tenant_id, kind, status, name, identity_id, person_id, last_desk_id) \
                     VALUES($1, 'staff', 'active', 'Bot States Tester', $2, $3, 100) RETURNING id",
                    &[&tenant_b, &identity_id, &person_t2],
                )
                .await
                .expect("user t2")
                .get(0);
            client
                .execute(
                    "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES($1, $2, 1)",
                    &[&tenant_a, &user_t1],
                )
                .await
                .expect("desk t1");
            client
                .execute(
                    "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES($1, $2, 100)",
                    &[&tenant_b, &user_t2],
                )
                .await
                .expect("desk t2");
            for (tid, uid) in [(tenant_a, user_t1), (tenant_b, user_t2)] {
                let role_id: i64 = client
                    .query_one(
                        "SELECT id FROM roles WHERE tenant_id=$1 ORDER BY grant_all DESC, id LIMIT 1",
                        &[&tid],
                    )
                    .await
                    .expect("role")
                    .get(0);
                client
                    .execute(
                        "INSERT INTO principal_roles(tenant_id, user_id, role_id) VALUES($1, $2, $3)",
                        &[&tid, &uid, &role_id],
                    )
                    .await
                    .expect("grant role");
                client
                    .execute(
                        "INSERT INTO principal_capabilities(tenant_id, user_id, capability, is_allowed) \
                         VALUES($1, $2, 'agent.chat.view', true) ON CONFLICT DO NOTHING",
                        &[&tid, &uid],
                    )
                    .await
                    .expect("grant chat view");
            }
            let tok_t1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
            let tok_t2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2";
            let sid_t1 = bilibi_session::session_id(tok_t1);
            let sid_t2 = bilibi_session::session_id(tok_t2);
            client
                .execute(
                    "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                     VALUES($1, $2, $3, 'bst1', now() + interval '1 hour', 'portable'), \
                           ($4, $5, $6, 'bst2', now() + interval '1 hour', 'portable')",
                    &[&sid_t1, &tenant_a, &user_t1, &sid_t2, &tenant_b, &user_t2],
                )
                .await
                .expect("sessions");
            use sha2::Digest as _;
            let h1 = sha2::Sha256::digest(tok_t1.as_bytes());
            let h2 = sha2::Sha256::digest(tok_t2.as_bytes());
            let scope_t1 = authentication
                .authenticate_browser_session(
                    &**client,
                    tenant_a,
                    user_t1,
                    None,
                    None,
                    bilibi_tenancy::BrowserSessionEvidence::new("bst1".into(), &h1),
                )
                .await
                .expect("scope_t1");
            let scope_t2 = authentication
                .authenticate_browser_session(
                    &**client,
                    tenant_b,
                    user_t2,
                    None,
                    None,
                    bilibi_tenancy::BrowserSessionEvidence::new("bst2".into(), &h2),
                )
                .await
                .expect("scope_t2");
            (
                tenant_a_name,
                scope_t1,
                scope_t2,
                format!("{}={tok_t1}", bilibi_web::STAFF_COOKIE),
                format!("{}={tok_t2}", bilibi_web::STAFF_COOKIE),
                tok_t1,
                tok_t2,
            )
        };

        let is_prompt_open = |html: &str| {
            html.find("id=\"ai-chat-connect\"").is_some_and(|pos| {
                let tag_end = html[pos..].find('>').map(|off| pos + off).unwrap_or(pos);
                html[pos..tag_end].contains(" open")
            })
        };

        // 11a. Zero connections -> expanded first-time "Connect your AI" prompt, badge off.
        let (st, html_zero) = get_html(&format!("{origin}/ai/chat"), &cookie_t1).await;
        ensure(st == 200, &format!("GET /ai/chat zero connections: {st}"));
        ensure(
            is_prompt_open(&html_zero) && html_zero.contains("Connect your AI"),
            "zero connections must expand first-time Connect your AI prompt",
        );
        ensure(
            !html_zero.contains("id=\"ai-chat-bot-status\""),
            "zero connections must not render bot status card",
        );
        ensure(
            html_zero.contains("id=\"app-ai-tag\"")
                && html_zero.contains("data-state=\"off\"")
                && html_zero.contains("No AI bots connected. Open to connect one."),
            "zero connections badge must be off and consistent with /ai/chat",
        );

        // 11b. Connect a portable bot ("Studio Bot") and a tenant-bound bot ("Local Only Bot") in Tenant 1.
        let (portable_bot, tok_p) = connect_device_app(
            &access,
            &mut db,
            &scope_t1,
            "Studio Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        let (tb_bot, _tok_tb) = connect_device_app(
            &access,
            &mut db,
            &scope_t1,
            "Local Only Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        // Mark Local Only Bot as tenant-bound (identity_id = NULL) to simulate a tenant-SSO approval.
        db.get()
            .await
            .expect("db")
            .execute(
                "UPDATE core_agent_connections SET identity_id=NULL WHERE id=$1",
                &[&tb_bot],
            )
            .await
            .expect("make tenant-bound");

        // In Tenant 1 -> active chat composer, green badge ("on").
        let (st, html_active) = get_html(&format!("{origin}/ai/chat"), &cookie_t1).await;
        ensure(st == 200, "GET /ai/chat active");
        ensure(
            html_active.contains("id=\"chat-list-composer\"")
                && !html_active.contains("id=\"ai-chat-bot-status\"")
                && !html_active.contains("id=\"ai-chat-connect\""),
            "active bot in current tenant must render composer without setup prompt",
        );
        ensure(
            html_active.contains("id=\"app-ai-tag\"") && html_active.contains("data-state=\"on\""),
            "active bot in current tenant must show green on badge",
        );

        // 11b2. A live connection with no handle (approved before handles
        // existed) gets one from migration 026, made from its app name, so AI
        // Chat never skips it.
        {
            let client = db.get().await.expect("db");
            client
                .execute(
                    "UPDATE core_agent_connections SET handle=NULL WHERE id=$1",
                    &[&portable_bot],
                )
                .await
                .expect("clear handle");
            client
                .batch_execute(include_str!("../migrations/026-backfill-handles.sql"))
                .await
                .expect("backfill handles");
            let handle: Option<String> = client
                .query_one(
                    "SELECT handle FROM core_agent_connections WHERE id=$1",
                    &[&portable_bot],
                )
                .await
                .expect("handle")
                .get(0);
            ensure(
                handle.as_deref() == Some("studio-bot"),
                &format!("migration 026 must give a handle from the app name: {handle:?}"),
            );
        }

        // 11c. Browse Tenant 2 while Studio Bot (portable) works in Tenant 1
        // and Local Only Bot is bound to Tenant 1:
        // - Studio Bot is addressable here with no manual switch: the composer
        //   shows, the badge is green, and no bot status card or switch button
        //   appears anywhere.
        // - Local Only Bot is not addressable here.
        let (st, html_other) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(st == 200, &format!("GET /ai/chat other tenant: {st}"));
        ensure(
            html_other.contains("id=\"chat-list-composer\"")
                && html_other.contains("@studio-bot")
                && !html_other.contains("@local-only-bot")
                && !html_other.contains("id=\"ai-chat-bot-status\"")
                && !is_prompt_open(&html_other),
            &format!("a portable bot working in another tenant must be usable in AI Chat here: {html_other}"),
        );
        ensure(
            html_other.contains("id=\"app-ai-tag\"")
                && html_other.contains("data-state=\"on\"")
                && !html_other.contains("data-state=\"other_tenant\""),
            "status-bar AI badge must be on while a portable bot can be reached here",
        );
        let (st, html_settings) =
            get_html(&format!("{origin}/settings/ai-connections"), &cookie_t2).await;
        ensure(
            st == 200 && html_settings.contains(&format!("Working in {tenant_a_name}")),
            "AI Connect names the tenant the bot works in",
        );
        let apps_t2 = access
            .addressable_chat_apps(&db, &scope_t2)
            .await
            .expect("addressable in t2");
        ensure(
            apps_t2.iter().any(|app| app.connection_id == portable_bot)
                && !apps_t2.iter().any(|app| app.connection_id == tb_bot),
            "the portable bot is addressable in Tenant 2 and the tenant-bound bot is not",
        );

        // 11c2. Tenant AI off in Tenant 2 while portable_bot is active in Tenant 1:
        // DESIGN.md requires "AI · Off / Off in this tenant" first (never other_tenant),
        // and setup must be absent.
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_t2,
            bilibi_agent::TENANT_AI_ENABLED,
            json!(false),
        )
        .await;
        let (st, html_t2_off_other) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200,
            &format!("GET /ai/chat tenant off with other-tenant bot: {st}"),
        );
        ensure(
            html_t2_off_other.contains("id=\"app-ai-tag\"")
                && html_t2_off_other.contains(">AI · Off<")
                && html_t2_off_other.contains("data-state=\"off\"")
                && !html_t2_off_other.contains("data-state=\"other_tenant\"")
                && html_t2_off_other.contains(">Off in this tenant<")
                && html_t2_off_other.contains("id=\"ai-chat-tenant-off\"")
                && !html_t2_off_other.contains("id=\"chat-list-composer\"")
                && !html_t2_off_other.contains("id=\"app-ai-connect-heading\"")
                && !html_t2_off_other.contains("id=\"app-ai-connect\""),
            "tenant AI off in current tenant must take precedence over other-tenant state and omit setup",
        );
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_t2,
            bilibi_agent::TENANT_AI_ENABLED,
            json!(true),
        )
        .await;

        // (i) Another person (scope_a2) cannot reach or move Studio Bot.
        let steal = access
            .start_conversation(&mut db, &scope_a2, "@studio-bot hello")
            .await;
        ensure(
            matches!(steal, Err(ChatError::Invalid { .. } | ChatError::Forbidden))
                && working_tenant(&db, portable_bot).await.0 == tenant_a,
            &format!("another person's message must not reach or move the bot: {steal:?}"),
        );
        // (ii) A tenant-bound bot cannot be moved into Tenant 2.
        let forge = access
            .start_conversation(&mut db, &scope_t2, "@local-only-bot hello")
            .await;
        ensure(
            matches!(forge, Err(ChatError::Invalid { .. }))
                && working_tenant(&db, tb_bot).await.0 == tenant_a,
            &format!("a tenant-bound connection must not move into another tenant: {forge:?}"),
        );

        // (iii) Sending from Tenant 2 brings Studio Bot here. A chat_next
        // waiting in Tenant 1 answers calmly with the new tenant, and the next
        // one delivers the message with tenant_id and tenant_name.
        let tenant_b_name: String = db
            .get()
            .await
            .expect("db")
            .query_one("SELECT name FROM tenants WHERE id=$1", &[&tenant_b])
            .await
            .expect("tenant_b name")
            .get(0);
        let waiting = {
            let url = format!("{origin}/api/v1/chat/next");
            let token = tok_p.clone();
            tokio::spawn(
                async move { post_json(&url, &token, &json!({"wait_seconds": 10}), &[]).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        let moved_conv = access
            .start_conversation(
                &mut db,
                &scope_t2,
                "@studio-bot hello from the other tenant",
            )
            .await
            .expect("send moves the bot here");
        let (moved_to, holder) = working_tenant(&db, portable_bot).await;
        ensure(
            moved_to == tenant_b
                && holder.as_deref() == Some(bilibi_session::session_id(token_t2).as_str()),
            "the send moves the bot into Tenant 2 and binds this browser session",
        );
        let (st, moved_answer) = waiting.await.expect("waiting chat_next");
        ensure(
            st == 200
                && moved_answer["tenant_changed"] == true
                && moved_answer["tenant_id"] == tenant_b
                && moved_answer["tenant_name"] == tenant_b_name.as_str()
                && moved_answer["messages"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            &format!(
                "a chat_next waiting in Tenant 1 must answer the move calmly: {st} {moved_answer}"
            ),
        );
        let (st, delivered) = post_json(
            &format!("{origin}/api/v1/chat/next"),
            &tok_p,
            &json!({"wait_seconds": 0}),
            &[],
        )
        .await;
        ensure(
            st == 200
                && delivered["tenant_id"] == tenant_b
                && delivered["tenant_name"] == tenant_b_name.as_str()
                && delivered["messages"].as_array().is_some_and(|msgs| {
                    msgs.len() == 1 && msgs[0]["conversation_id"] == moved_conv.as_str()
                }),
            &format!(
                "chat_next in Tenant 2 must deliver the message with its tenant: {st} {delivered}"
            ),
        );
        let (st, hello) = mcp_call(&origin, &tok_p, "hello", json!({})).await;
        ensure(
            st == 200
                && hello.pointer("/result/structuredContent/tenant_id") == Some(&json!(tenant_b))
                && hello.pointer("/result/structuredContent/tenant_name")
                    == Some(&json!(tenant_b_name)),
            &format!("MCP answers name the tenant the bot works in: {hello}"),
        );
        let (st, html_t2_on) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200
                && html_t2_on.contains("id=\"app-ai-tag\"")
                && html_t2_on.contains("data-state=\"on\""),
            "badge in Tenant 2 stays green (on) after the bot moved here",
        );
        let queued_in_t2 = access
            .send_chat_message(
                &mut db,
                &scope_t2,
                &moved_conv,
                "@studio-bot Summarize the open invoices for this tenant",
            )
            .await
            .expect("queue a message in Tenant 2");
        ensure(
            queued_in_t2.status == "queued",
            "Tenant 2 message starts queued",
        );
        access
            .start_conversation(&mut db, &scope_t1, "@studio-bot List overdue invoices")
            .await
            .expect("sending from Tenant 1 moves the bot back");
        // ADR 40 requires the move itself to end the message, not the orphan sweep.
        let row = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT status, failure_reason FROM core_agent_chat_messages WHERE id=$1 AND tenant_id=$2",
                &[&queued_in_t2.id, &tenant_b],
            )
            .await
            .expect("read the old tenant's queued message after the move");
        let status: String = row.get(0);
        let reason: Option<String> = row.get(1);
        ensure(
            status == "not_delivered" && reason.as_deref() == Some("The AI bot moved to another tenant."),
            &format!("the chat-driven move must end the old tenant's queued message before cleanup: {status}, {reason:?}"),
        );
        println!("Tenant 2 message after sending from Tenant 1: {status}, {reason:?}");
        access
            .send_chat_message(&mut db, &scope_t2, &moved_conv, "@studio-bot Continue here")
            .await
            .expect("return the bot to Tenant 2 for the remaining states");

        let empty = std::collections::HashMap::new();
        let mut chat_t2 = pages
            .0
            .mount(bilibi_ui::page::PageRequest {
                db: &mut db,
                operation: "chat_list",
                scope: Some(&scope_t2),
                path: &empty,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await
            .expect("mount chat_t2")
            .expect("state");

        // Remove the tenant-bound bot in Tenant 1 so States 11c3, 11d & 11e test pure Tenant 2 states cleanly.
        access
            .revoke(&mut db, &scope_t1, tb_bot)
            .await
            .expect("revoke tb_bot");

        // 11c3. Connected bot in current tenant (Tenant 2) while tenant AI is off here:
        // has_any_connection must stay true so the panel shows the connected row with
        // no setup prompt.
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_t2,
            bilibi_agent::TENANT_AI_ENABLED,
            json!(false),
        )
        .await;
        let (st, html_t2_off_here) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200,
            &format!("GET /ai/chat tenant off with local bot: {st}"),
        );
        ensure(
            html_t2_off_here.contains("id=\"app-ai-tag\"")
                && html_t2_off_here.contains(">AI · Off<")
                && html_t2_off_here.contains(">Off in this tenant<")
                && html_t2_off_here.contains(&format!("id=\"app-ai-connection-{portable_bot}\""))
                && !html_t2_off_here.contains("id=\"app-ai-connect-heading\"")
                && !html_t2_off_here.contains("Connect your AI bot")
                && !html_t2_off_here.contains("id=\"app-ai-connect\"")
                && html_t2_off_here.contains("id=\"ai-chat-tenant-off\"")
                && !is_prompt_open(&html_t2_off_here),
            "connected bot here while tenant AI is off must stay visible without offering setup",
        );
        put_tenant_setting(
            &mut db,
            &mutations,
            &settings,
            &scope_t2,
            bilibi_agent::TENANT_AI_ENABLED,
            json!(true),
        )
        .await;

        // 11d. Paused / switched off -> NOT first-time setup, lists paused bot + one-click Turn on!
        access
            .set_enabled(&mut db, &scope_t2, portable_bot, false)
            .await
            .expect("pause bot");
        let (st, html_paused) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(st == 200, "GET /ai/chat paused");
        ensure(
            !is_prompt_open(&html_paused) && html_paused.contains("Connect another AI"),
            "paused bot must keep Connect another AI collapsed",
        );
        ensure(
            html_paused.contains("id=\"ai-chat-bot-status\"")
                && html_paused.contains("Your AI is paused")
                && html_paused.contains("Studio Bot")
                && html_paused.contains(&format!("id=\"ai-chat-turn-on-{portable_bot}\""))
                && html_paused.contains("Turn on"),
            "paused status card must list paused bot with one-click Turn on button",
        );
        ensure(
            html_paused.contains("id=\"app-ai-tag\"")
                && html_paused.contains("data-state=\"off\"")
                && html_paused.contains("Your AI bots are paused. Open to turn one on.")
                && html_paused.contains(">Paused<"),
            "status-bar badge must report Paused consistently with /ai/chat",
        );

        // One-click Turn on via live event -> immediately addressable in /ai/chat!
        let turn_on_evt = json!({"type": "switch_on", "id": portable_bot.to_string()});
        let resumed = chat_t2
            .update(bilibi_ui::page::LiveRequest {
                scope: &scope_t2,
                credential: token_t2,
                input: bilibi_ui::page::LiveInput::Event(&turn_on_evt),
                db: &mut db,
            })
            .await
            .expect("switch_on");
        ensure(
            resumed.html.contains("AI bot turned on.")
                && resumed.html.contains("id=\"chat-list-composer\"")
                && !resumed.html.contains("id=\"ai-chat-bot-status\""),
            "one-click Turn on must immediately restore active chat composer",
        );
        let (st, html_resumed) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200 && html_resumed.contains("data-state=\"on\""),
            "badge must return to green (on) after turning bot back on",
        );

        // 11e. Disconnected / ended with recorded reason -> NOT first-time setup, shows reason + reconnect link!
        access
            .revoke(&mut db, &scope_t2, portable_bot)
            .await
            .expect("revoke portable_bot");
        let (st, html_ended) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(st == 200, "GET /ai/chat disconnected");
        ensure(
            !is_prompt_open(&html_ended) && html_ended.contains("Connect another AI"),
            "disconnected bot must keep Connect another AI collapsed",
        );
        ensure(
            html_ended.contains("id=\"ai-chat-bot-status\"")
                && html_ended.contains("Your AI disconnected")
                && html_ended.contains("Studio Bot")
                && html_ended.contains("Connection ended — you revoked it.")
                && html_ended.contains("Open AI Connect"),
            &format!("disconnected status card must show recorded reason: {html_ended}"),
        );
        ensure(
            html_ended.contains("id=\"app-ai-tag\"")
                && html_ended.contains("data-state=\"off\"")
                && html_ended.contains("Your AI connection ended. Open to reconnect.")
                && html_ended.contains(">Disconnected<"),
            "status-bar badge must report Disconnected consistently with /ai/chat",
        );

        // Verify another recorded reason (password_reset) renders clearly too.
        db.get()
            .await
            .expect("db")
            .execute(
                "UPDATE core_agent_connections SET end_reason='password_reset' WHERE id=$1",
                &[&portable_bot],
            )
            .await
            .expect("set password_reset end_reason");
        let (st, html_reset) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200 && html_reset.contains("Connection ended — you reset your password."),
            "disconnected status card must render password_reset reason in plain words",
        );

        // 11f. Switched-off tenant-bound bot in another membership (Tenant 1) while browsing Tenant 2:
        // Must NOT be reported as connected in another tenant or trigger other_tenant badge;
        // must show Paused in Tenant 1 with no Turn on button and keep Connect another AI collapsed.
        db.get()
            .await
            .expect("db")
            .execute(
                "DELETE FROM core_agent_connections WHERE id IN ($1, $2)",
                &[&portable_bot, &tb_bot],
            )
            .await
            .expect("clean previous test connections");
        let (tb_off_bot, _tok_tb_off) = connect_device_app(
            &access,
            &mut db,
            &scope_t1,
            "Paused Local Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        db.get()
            .await
            .expect("db")
            .execute(
                "UPDATE core_agent_connections SET identity_id=NULL WHERE id=$1",
                &[&tb_off_bot],
            )
            .await
            .expect("make tb_off_bot tenant-bound");
        access
            .set_enabled(&mut db, &scope_t1, tb_off_bot, false)
            .await
            .expect("switch off tb_off_bot");
        let (st, html_tb_off) = get_html(&format!("{origin}/ai/chat"), &cookie_t2).await;
        ensure(
            st == 200,
            &format!("GET /ai/chat switched-off other-membership bot: {st}"),
        );
        ensure(
            !is_prompt_open(&html_tb_off)
                && html_tb_off.contains("Connect another AI")
                && !html_tb_off.contains("Your AI is connected in another tenant only")
                && html_tb_off.contains("Your AI is paused")
                && html_tb_off.contains("Paused Local Bot")
                && html_tb_off.contains(&format!("Paused in {tenant_a_name}"))
                && !html_tb_off.contains(&format!("id=\"ai-chat-turn-on-{tb_off_bot}\""))
                && html_tb_off.contains("id=\"app-ai-tag\"")
                && html_tb_off.contains("data-state=\"off\"")
                && !html_tb_off.contains("data-state=\"other_tenant\"")
                && html_tb_off.contains(">Paused<")
                && !html_tb_off.contains("id=\"app-ai-connect-heading\""),
            &format!("switched-off other-membership bot must report Paused, not connected in another tenant: {html_tb_off}"),
        );

        let _ = token_t1;
        println!("OK 11: AI Chat bot states (zero, active, handle backfill, other-tenant bot reached by sending + tenant in chat_next and MCP + authz refusal, tenant-off precedence, local-bot-while-tenant-off, paused + turn-on, switched-off other-membership, disconnected + reason) and status-bar badge verified");
    }

    // 12. Signed AI Chat push delivery, page context, core.agent.chat.current_page,
    //     sync chat_reply race, retries, shutoff, redaction, and non-push fallback (#1703).
    {
        use hmac::{Hmac, KeyInit, Mac};
        use sha2::Sha256;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        ensure(
            settings.encryption_available(),
            "Set BILIBI_SETTINGS_KEY (64-hex-char 32-byte key) to verify sealed chat push delivery.",
        );

        #[derive(Clone, Debug)]
        struct HookHit {
            uri: String,
            event: String,
            delivery: String,
            timestamp: String,
            signature: String,
            raw_body: Vec<u8>,
            sync_reply_status: Option<u16>,
        }
        #[derive(Clone)]
        enum HookBehavior {
            Ok200,
            LargeOk200,
            SyncReplyThen200 {
                origin: String,
                bearer: String,
                reply_text: String,
            },
            Status(u16),
        }
        struct HookState {
            hits: Mutex<Vec<HookHit>>,
            plan: Mutex<VecDeque<HookBehavior>>,
        }

        let hook_state = Arc::new(HookState {
            hits: Mutex::new(Vec::new()),
            plan: Mutex::new(VecDeque::new()),
        });
        let hook_state_srv = hook_state.clone();
        let hook_router = axum::Router::new().route(
            "/hook/chat",
            axum::routing::post(
                move |uri: axum::http::Uri,
                      headers: axum::http::HeaderMap,
                      body: axum::body::Bytes| {
                    let st = hook_state_srv.clone();
                    async move {
                        let hdr = |name: &str| {
                            headers
                                .get(name)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned()
                        };
                        let behavior = st
                            .plan
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(HookBehavior::Ok200);
                        let (status, reply_body, sync_reply_status) = match behavior {
                            HookBehavior::Ok200 => {
                                (axum::http::StatusCode::OK, "ok".to_owned(), None)
                            }
                            HookBehavior::LargeOk200 => {
                                (axum::http::StatusCode::OK, "x".repeat(6_144), None)
                            }
                            HookBehavior::Status(code) => (
                                axum::http::StatusCode::from_u16(code)
                                    .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
                                "err".to_owned(),
                                None,
                            ),
                            HookBehavior::SyncReplyThen200 {
                                origin,
                                bearer,
                                reply_text,
                            } => {
                                let parsed: Value =
                                    serde_json::from_slice(&body).unwrap_or(Value::Null);
                                let mid = parsed["message_id"].as_str().unwrap_or("").to_owned();
                                let cid =
                                    parsed["conversation_id"].as_str().unwrap_or("").to_owned();
                                let (rst, _rbody) = post_json(
                                    &format!("{origin}/api/v1/chat/reply"),
                                    &bearer,
                                    &json!({
                                        "message_id": mid,
                                        "conversation_id": cid,
                                        "text": reply_text,
                                    }),
                                    &[],
                                )
                                .await;
                                (axum::http::StatusCode::OK, "ok".to_owned(), Some(rst))
                            }
                        };
                        st.hits.lock().unwrap().push(HookHit {
                            uri: uri.to_string(),
                            event: hdr("bilibi-event"),
                            delivery: hdr("bilibi-delivery"),
                            timestamp: hdr("bilibi-timestamp"),
                            signature: hdr("bilibi-signature"),
                            raw_body: body.to_vec(),
                            sync_reply_status,
                        });
                        (status, reply_body)
                    }
                },
            ),
        );
        let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind webhook listener");
        let hook_addr = hook_listener.local_addr().expect("hook local_addr");
        let hook_server = tokio::spawn(async move {
            let _ = axum::serve(hook_listener, hook_router).await;
        });

        // Fresh live browser session for user_a (Step 9 ended the earlier session).
        let (push_session_token, scope_push) = {
            use sha2::Digest as _;
            let client = db.get().await.expect("db");
            let tok = "ccccccccccccccccccccccccccccccc3";
            let sid = bilibi_session::session_id(tok);
            client
                .execute(
                    "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                     VALUES($1, $2, $3, 'walkthrough-push', now() + interval '1 hour', 'portable')",
                    &[&sid, &tenant_a, &user_a],
                )
                .await
                .expect("push session");
            let hash = sha2::Sha256::digest(tok.as_bytes());
            let scope_p = authentication
                .authenticate_browser_session(
                    &**client,
                    tenant_a,
                    user_a,
                    None,
                    None,
                    bilibi_tenancy::BrowserSessionEvidence::new("walkthrough-push".into(), &hash),
                )
                .await
                .expect("auth scope_push");
            (tok, scope_p)
        };

        // Allow plain http://127.0.0.1:<hook_addr.port()> via ConnectorPolicy global setting.
        let allowed_entry = format!("127.0.0.1:{}", hook_addr.port());
        {
            let c = db.get_mut().await.expect("db");
            let mut tx = mutations
                .begin(
                    c,
                    scope_push.mutation_context("walkthrough.connector_policy"),
                )
                .await
                .expect("tx");
            settings
                .put(
                    &mut tx,
                    &scope_push,
                    Target::Global,
                    "integration.connector_allowed_destinations",
                    json!([allowed_entry]),
                )
                .await
                .expect("put connector_allowed_destinations");
            tx.commit()
                .await
                .expect("commit connector_allowed_destinations");
        }

        // Create two fresh bots in Tenant 1 for push and non-push verification.
        let (push_conn, push_token) = connect_device_app(
            &access,
            &mut db,
            &scope_push,
            "Demo Push Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        let (poll_conn, poll_token) = connect_device_app(
            &access,
            &mut db,
            &scope_push,
            "Demo Checkin Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        let (other_co_conn, other_co_token) = connect_device_app(
            &access,
            &mut db,
            &scope_push,
            "Demo Other Company Bot",
            Some(&mcp_resource),
            &mcp_resource,
        )
        .await;
        // Grant user_a a second desk in company 2 and switch other_co_bot to company 2
        // for two-company page_context isolation verification.
        db.get()
            .await
            .expect("db")
            .execute(
                "INSERT INTO user_desks(tenant_id, user_id, company_id) \
                 VALUES($1, $2, 2) \
                 ON CONFLICT DO NOTHING",
                &[&tenant_a, &user_a],
            )
            .await
            .expect("insert second desk for company 2");
        let (st, sw_co) = planned_commit(
            &origin,
            &other_co_token,
            json!({
                "operations": [{
                    "key": "core.agent.company.switch",
                    "input": { "company_id": 2 }
                }],
                "without_review": true
            }),
        )
        .await;
        ensure(
            st == 200 && sw_co["result"]["isError"] != true,
            &format!("switch other_co_bot to company 2: {st} {sw_co}"),
        );

        let hook_url_with_query = format!("http://{hook_addr}/hook/chat?internal_tag=do-not-leak");
        let hook_url_sanitized = format!("http://{hook_addr}/hook/chat");

        // 12a. Reject invalid URLs, cross-connection agent targeting, and review_entries cards.
        let (st, desc_push) = mcp_call(
            &origin,
            &push_token,
            "describe",
            json!({ "key": bilibi_agent::SET_CHAT_PUSH }),
        )
        .await;
        ensure(
            st == 200
                && desc_push["result"]["structuredContent"]["output"]["x-one-time-secret"] == true,
            &format!("set_chat_push output schema must carry x-one-time-secret=true: {desc_push}"),
        );
        let (st, review_refused) = mcp_call(
            &origin,
            &push_token,
            "review_entries",
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "push_url": hook_url_with_query }
                }]
            }),
        )
        .await;
        ensure(
            st == 200 && review_refused["result"]["isError"] == true,
            &format!("review_entries on set_chat_push must be refused: {review_refused}"),
        );
        let (st, cross_plan) = mcp_call(
            &origin,
            &poll_token,
            "plan",
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "id": push_conn, "push_url": hook_url_with_query }
                }]
            }),
        )
        .await;
        ensure(
            st == 200
                && cross_plan["result"]["structuredContent"]["valid"] == false
                && cross_plan["result"]["structuredContent"]["results"][0]["valid"] == false,
            &format!("agent targeting another connection in plan must be refused: {cross_plan}"),
        );
        let (st, cross_commit) = planned_commit(
            &origin,
            &poll_token,
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "id": push_conn, "push_url": hook_url_with_query }
                }],
                "without_review": true
            }),
        )
        .await;
        ensure(
            st == 200 && cross_commit["result"]["isError"] == true,
            &format!(
                "agent targeting another connection in commit must be refused: {cross_commit}"
            ),
        );
        let _ = poll_conn;
        let (st, bad_http) = planned_commit(
            &origin,
            &push_token,
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "push_url": "http://127.0.0.1:9/hook" }
                }],
                "without_review": true
            }),
        )
        .await;
        ensure(
            st == 200 && bad_http["result"]["isError"] == true,
            &format!("unlisted http:// push_url must be refused: {bad_http}"),
        );
        let (st, bad_app_url) = planned_commit(
            &origin,
            &push_token,
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "push_url": Value::Null, "app_url": "javascript:alert(1)" }
                }],
                "without_review": true
            }),
        )
        .await;
        ensure(
            st == 200 && bad_app_url["result"]["isError"] == true,
            &format!("javascript: app_url must be refused: {bad_app_url}"),
        );

        // 12b. Where chat messages are sent is the person's choice. The bot is
        // refused a new address and a new Open link and told where the person
        // enters them; once the person has, the bot keeps the stored address
        // and rotates the secret to receive its own.
        for (input, field, words) in [
            (
                json!({ "push_url": hook_url_with_query }),
                "push_url",
                "Only a person can choose where chat messages are sent.",
            ),
            (
                json!({ "push_url": Value::Null, "app_url": "https://chat.example/demo-push" }),
                "app_url",
                "Only a person can set the link behind the Open button.",
            ),
        ] {
            let operations = json!([{ "key": bilibi_agent::SET_CHAT_PUSH, "input": input }]);
            let (st, plan) = mcp_call(
                &origin,
                &push_token,
                "plan",
                json!({ "operations": operations }),
            )
            .await;
            let told = plan["result"]["structuredContent"]["results"][0]["error"]["fields"][field]
                [0]
            .as_str()
            .unwrap_or_default();
            ensure(
                st == 200
                    && plan["result"]["structuredContent"]["valid"] == false
                    && told.starts_with(words)
                    && told.contains("/settings/ai-connections"),
                &format!("a bot's new {field} must be refused with the page: {plan}"),
            );
            let (st, refused) = planned_commit(
                &origin,
                &push_token,
                json!({ "operations": operations, "without_review": true }),
            )
            .await;
            ensure(
                st == 200 && refused["result"]["isError"] == true,
                &format!("a bot's new {field} must not be saved: {refused}"),
            );
        }
        let person_set = person_sets_chat_push(
            &page_contracts,
            &mut db,
            &scope_push,
            push_session_token,
            json!({
                "id": push_conn,
                "push_url": hook_url_with_query,
                "app_url": "https://chat.example/demo-push"
            }),
        )
        .await;
        ensure(
            person_set["result"]["signing_secret"]
                .as_str()
                .is_some_and(|secret| secret.len() >= 32)
                && person_set["result"]["chat_push_url"] == hook_url_sanitized,
            &format!("the person's chat delivery save: {person_set}"),
        );
        let (st, set_res) = planned_commit(
            &origin,
            &push_token,
            json!({
                "operations": [{
                    "key": bilibi_agent::SET_CHAT_PUSH,
                    "input": { "push_url": hook_url_sanitized, "rotate_secret": true }
                }],
                "without_review": true
            }),
        )
        .await;
        ensure(
            st == 200 && set_res["result"]["isError"] != true,
            &format!("set_chat_push commit failed: {st} {set_res}"),
        );
        let committed = &set_res["result"]["structuredContent"]["results"][0]["result"]["result"];
        let signing_secret = committed["signing_secret"]
            .as_str()
            .expect("one-time signing_secret")
            .to_owned();
        ensure(
            signing_secret.len() >= 32
                && person_set["result"]["signing_secret"] != signing_secret.as_str()
                && committed["chat_push_configured"] == true
                && committed["chat_push_url"] == hook_url_sanitized
                && committed["chat_app_url"] == "https://chat.example/demo-push",
            &format!("unexpected set_chat_push result: {committed}"),
        );
        // Another of the person's bots sees that push is set, not where to.
        let (st, others) = mcp_call(
            &origin,
            &poll_token,
            "read",
            json!({ "key": bilibi_agent::LIST_CONNECTIONS, "input": {} }),
        )
        .await;
        let seen = others["result"]["structuredContent"]["result"]["entries"]
            .as_array()
            .and_then(|entries| entries.iter().find(|e| e["id"].as_i64() == Some(push_conn)))
            .cloned()
            .unwrap_or_default();
        ensure(
            st == 200 && seen["chat_push_configured"] == true && seen["chat_push_url"].is_null(),
            &format!("another bot must not read this bot's push address: {seen}"),
        );

        // Secret is sealed in DB (not stored as plaintext) and never returned in list or second save.
        let raw_db_secret: Vec<u8> = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT chat_push_secret FROM core_agent_connections WHERE id=$1",
                &[&push_conn],
            )
            .await
            .expect("read sealed secret")
            .get(0);
        ensure(
            !String::from_utf8_lossy(&raw_db_secret).contains(&signing_secret),
            "chat_push_secret in DB must be encrypted, never plaintext",
        );
        let (st, list_res) = mcp_call(
            &origin,
            &push_token,
            "read",
            json!({ "key": bilibi_agent::LIST_CONNECTIONS, "input": {} }),
        )
        .await;
        ensure(st == 200, &format!("list connections: {st} {list_res}"));
        let list_entries = list_res["result"]["structuredContent"]["result"]["entries"]
            .as_array()
            .expect("entries");
        let push_entry = list_entries
            .iter()
            .find(|e| e["id"].as_i64() == Some(push_conn))
            .expect("push_conn entry");
        ensure(
            push_entry["chat_push_configured"] == true
                && push_entry["chat_push_url"] == hook_url_sanitized
                && push_entry["chat_app_url"] == "https://chat.example/demo-push"
                && push_entry.get("signing_secret").is_none()
                && !list_res.to_string().contains(&signing_secret)
                && !list_res.to_string().contains("do-not-leak"),
            &format!("list must expose sanitized push URL without secret or query: {push_entry}"),
        );

        // Browser session (not an agent scope) can still explicitly target any of the user's
        // own connections and saving the sanitized display URL preserves the stored query string.
        let browser_save = page_write::during(
            PageWriteEvent {
                service: "core/agent.pages",
                name: "save_chat_push".into(),
                permit: PageWritePermit::Contracts(vec![bilibi_agent::SET_CHAT_PUSH]),
            },
            page_contracts.submit(
                &mut db,
                &Call {
                    scope: &scope_push,
                    credential: push_session_token,
                    service: "core/agent.pages",
                    event: "save_chat_push",
                    contract: bilibi_agent::SET_CHAT_PUSH,
                },
                json!({
                    "id": push_conn,
                    "push_url": hook_url_sanitized,
                    "app_url": "https://chat.example/demo-push-v2"
                }),
            ),
        )
        .await
        .expect("browser set_chat_push submit");
        ensure(
            browser_save["result"]["signing_secret"].is_null()
                && browser_save["result"]["chat_push_url"] == hook_url_sanitized
                && browser_save["result"]["chat_app_url"] == "https://chat.example/demo-push-v2",
            &format!("browser save must keep secret unrotated: {browser_save}"),
        );
        let stored_push_url: Option<String> = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT chat_push_url FROM core_agent_connections WHERE id=$1",
                &[&push_conn],
            )
            .await
            .expect("read chat_push_url")
            .get(0);
        ensure(
            stored_push_url.as_deref() == Some(hook_url_with_query.as_str()),
            &format!(
                "saving sanitized display URL must preserve stored query string: got={stored_push_url:?} expected={hook_url_with_query}"
            ),
        );

        // 12c. core.agent.chat.current_page (standalone + workspace + two-company isolation).
        let company_a = scope_push.current_company().map(|id| id.get());
        ensure(
            company_a == Some(1),
            &format!("expected walkthrough scope_push in company 1, got {company_a:?}"),
        );
        bilibi_tiling::note_page(
            tenant_a,
            scope_a.user(),
            company_a,
            "/companies/1?status=active&return_to=/secret&t=layout123",
        );
        let (st, cur_standalone) = mcp_call(
            &origin,
            &push_token,
            "read",
            json!({ "key": bilibi_agent::CURRENT_PAGE, "input": {} }),
        )
        .await;
        let cp = &cur_standalone["result"]["structuredContent"]["result"];
        ensure(
            st == 200
                && cp["available"] == true
                && cp["company_id"] == 1
                && cp["pathname"] == "/companies/1"
                && cp["record_kind"] == "company"
                && cp["record_id"] == "1"
                && cp["filters"]["status"] == "active"
                && cp["filters"].get("return_to").is_none()
                && cp["filters"].get("t").is_none()
                && cp["in_workspace"] == false,
            &format!("standalone current_page mismatch: {cur_standalone}"),
        );
        // Bot working in company 2 must NOT see company 1's standalone page.
        let (st, cur_other_co) = mcp_call(
            &origin,
            &other_co_token,
            "read",
            json!({ "key": bilibi_agent::CURRENT_PAGE, "input": {} }),
        )
        .await;
        let cp_other = &cur_other_co["result"]["structuredContent"]["result"];
        ensure(
            st == 200 && cp_other["available"] == false && cp_other["pathname"].is_null(),
            &format!("other-company bot must not see company 1 standalone page: {cur_other_co}"),
        );

        // Workspace tiles override standalone; /ai/chat is excluded from open_tiles.
        let desk = bilibi_tiling::Desk::attach_tiles(
            tenant_a,
            scope_a.user(),
            company_a,
            vec![
                bilibi_tiling::TileRef {
                    id: "t-chat".into(),
                    path: "/ai/chat".into(),
                    title: "AI Chat".into(),
                    focused: false,
                },
                bilibi_tiling::TileRef {
                    id: "t-comp".into(),
                    path: "/companies/1?q=acme&focus=1".into(),
                    title: "Company 1".into(),
                    focused: true,
                },
            ],
        );
        let (st, cur_ws) = mcp_call(
            &origin,
            &push_token,
            "read",
            json!({ "key": bilibi_agent::CURRENT_PAGE, "input": {} }),
        )
        .await;
        let cp_ws = &cur_ws["result"]["structuredContent"]["result"];
        ensure(
            st == 200
                && cp_ws["available"] == true
                && cp_ws["company_id"] == 1
                && cp_ws["in_workspace"] == true
                && cp_ws["pathname"] == "/companies/1"
                && cp_ws["record_kind"] == "company"
                && cp_ws["record_id"] == "1"
                && cp_ws["filters"]["q"] == "acme"
                && cp_ws["filters"].get("focus").is_none()
                && cp_ws["open_tiles"].as_array().is_some_and(|a| a.len() == 1),
            &format!("workspace current_page mismatch: {cur_ws}"),
        );
        // Bot working in company 2 must NOT see company 1's workspace page either.
        let (st, cur_ws_other) = mcp_call(
            &origin,
            &other_co_token,
            "read",
            json!({ "key": bilibi_agent::CURRENT_PAGE, "input": {} }),
        )
        .await;
        let cp_ws_other = &cur_ws_other["result"]["structuredContent"]["result"];
        ensure(
            st == 200 && cp_ws_other["available"] == false && cp_ws_other["pathname"].is_null(),
            &format!("other-company bot must not see company 1 workspace page: {cur_ws_other}"),
        );

        // A page opened after the workspace is the current page, except for the
        // chat tile, which goes with the tiles beside it.
        bilibi_tiling::note_page(tenant_a, scope_a.user(), company_a, "/companies");
        let seen = [false, true].map(|framed| {
            bilibi_tiling::current_view(tenant_a, scope_a.user(), "/ai/chat", framed)
                .map(|view| view.path)
        });
        ensure(
            seen == [
                Some("/companies".to_owned()),
                Some("/companies/1?q=acme&focus=1".to_owned()),
            ],
            &format!("the page turned to last is the current one: {seen:?}"),
        );
        drop(desk);
        let desk = bilibi_tiling::Desk::attach_tiles(
            tenant_a,
            scope_a.user(),
            company_a,
            vec![bilibi_tiling::TileRef {
                id: "t-comp".into(),
                path: "/companies/1?q=acme&focus=1".into(),
                title: "Company 1".into(),
                focused: true,
            }],
        );

        // Start fast queue executor to process core/agent-chat-push jobs.
        let (push_stop_tx, push_stop_rx) = tokio::sync::watch::channel(false);
        let push_executor = Executor::from_services(
            &app.services,
            &pool,
            QueueConfig {
                poll_interval: Duration::from_millis(80),
                ..QueueConfig::default()
            },
        )
        .expect("push executor");
        let push_workers = tokio::spawn(push_executor.run(push_stop_rx));

        // 12d. Signed push + synchronous chat_reply DURING webhook POST (no 409 race!).
        let sync_text = "PUSH_SYNC_SECRET_TEXT_1703 please inspect this company";
        hook_state
            .plan
            .lock()
            .unwrap()
            .push_back(HookBehavior::SyncReplyThen200 {
                origin: origin.clone(),
                bearer: push_token.clone(),
                reply_text: "Reviewed company 1 from push context.".into(),
            });
        let push_conv_id = access
            .start_conversation(&mut db, &scope_push, &format!("@demo-push-bot {sync_text}"))
            .await
            .expect("start push conv");

        // Wait for webhook hit + worker completion.
        let mut hit_sync = None;
        for _ in 0..80 {
            let first_hit = hook_state.hits.lock().unwrap().first().cloned();
            if let Some(hit) = first_hit {
                let status: String = db
                    .get()
                    .await
                    .expect("db")
                    .query_one(
                        "SELECT status FROM core_agent_chat_messages WHERE id=$1",
                        &[&hit.delivery],
                    )
                    .await
                    .expect("status")
                    .get(0);
                let last_st: Option<i16> = db
                    .get()
                    .await
                    .expect("db")
                    .query_one(
                        "SELECT chat_push_last_status FROM core_agent_connections WHERE id=$1",
                        &[&push_conn],
                    )
                    .await
                    .expect("last_status")
                    .get(0);
                if status == "replied" && last_st == Some(200) {
                    hit_sync = Some(hit);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let hit_sync = hit_sync.expect("signed push webhook hit + sync reply completion");
        ensure(
            hit_sync.event == "chat.message"
                && hit_sync.sync_reply_status == Some(200)
                && hit_sync.uri == "/hook/chat?internal_tag=do-not-leak",
            &format!(
                "sync chat_reply during push must succeed with 200 and preserved query string: {hit_sync:?}"
            ),
        );
        // Verify HMAC-SHA256 signature over "{ts}.{delivery_id}." + raw_body.
        let mut mac =
            <Hmac<Sha256> as KeyInit>::new_from_slice(signing_secret.as_bytes()).expect("hmac key");
        mac.update(hit_sync.timestamp.as_bytes());
        mac.update(b".");
        mac.update(hit_sync.delivery.as_bytes());
        mac.update(b".");
        mac.update(&hit_sync.raw_body);
        let expected_sig = format!(
            "v1={}",
            data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
        );
        ensure(
            hit_sync.signature == expected_sig,
            &format!(
                "Bilibi-Signature mismatch: got={} expected={}",
                hit_sync.signature, expected_sig
            ),
        );
        let pushed_json: Value =
            serde_json::from_slice(&hit_sync.raw_body).expect("parse pushed json");
        ensure(
            pushed_json["event"] == "chat.message"
                && pushed_json["message_id"] == hit_sync.delivery
                && pushed_json["conversation_id"] == push_conv_id
                && pushed_json["tenant_id"] == tenant_a
                && pushed_json["handle"] == "demo-push-bot"
                && pushed_json["text"]
                    .as_str()
                    .is_some_and(|s| s.contains(sync_text))
                && pushed_json["page_context"]["pathname"] == "/companies/1"
                && pushed_json["page_context"]["record_kind"] == "company"
                && pushed_json["page_context"]["record_id"] == "1"
                && pushed_json["page_context"]["filters"]["q"] == "acme",
            &format!("pushed JSON payload mismatch: {pushed_json}"),
        );

        // The message and its reply are both about the record on that page.
        let about: Vec<(String, Option<String>, Option<String>)> = db
            .get()
            .await
            .expect("db")
            .query(
                "SELECT direction, about_kind, about_id FROM core_agent_chat_messages \
                 WHERE conversation_id=$1 ORDER BY seq",
                &[&push_conv_id],
            )
            .await
            .expect("records the messages are about")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        ensure(
            about
                == ["staff", "app"].map(|direction| {
                    (
                        direction.to_owned(),
                        Some("company".to_owned()),
                        Some("1".to_owned()),
                    )
                }),
            &format!("a message and its reply are about the open record: {about:?}"),
        );
        println!("OK 12d: a message and its reply are about the record beside the chat");

        // 12e. Transient 503 retries with identical message_id and then delivers (queued -> delivered),
        //      even when the 2xx reply body exceeds the 4 KB read cap.
        hook_state.hits.lock().unwrap().clear();
        {
            let mut plan = hook_state.plan.lock().unwrap();
            plan.push_back(HookBehavior::Status(503));
            plan.push_back(HookBehavior::LargeOk200);
        }
        let retry_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                bilibi_agent::Outgoing {
                    body: "@demo-push-bot retry check",
                    with_page: false,
                    framed: false,
                },
            )
            .await
            .expect("send retry_msg");
        let without_page: bool = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT about_kind IS NULL AND page_context IS NULL \
                 FROM core_agent_chat_messages WHERE id=$1",
                &[&retry_msg.id],
            )
            .await
            .expect("message without its page")
            .get(0);
        ensure(
            without_page && retry_msg.about.is_none(),
            "a message whose page the person left out carries no page and is about nothing",
        );
        // Accelerate retryable backoff so the walkthrough completes promptly.
        let mut delivered_after_retry = false;
        for _ in 0..80 {
            let _ = db
                .get()
                .await
                .expect("db")
                .execute(
                    "UPDATE base_queue_jobs SET available_at = now() - interval '1 second' \
                     WHERE worker_id = $1 AND state = 'retryable'",
                    &[&"core/agent-chat-push"],
                )
                .await;
            let status: String = db
                .get()
                .await
                .expect("db")
                .query_one(
                    "SELECT status FROM core_agent_chat_messages WHERE id=$1",
                    &[&retry_msg.id],
                )
                .await
                .expect("retry status")
                .get(0);
            if status == "delivered" {
                delivered_after_retry = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ensure(
            delivered_after_retry,
            "transient 503 push must retry and transition queued -> delivered",
        );
        let retry_hits = hook_state.hits.lock().unwrap().clone();
        ensure(
            retry_hits.len() == 2
                && retry_hits[0].delivery == retry_msg.id
                && retry_hits[1].delivery == retry_msg.id,
            &format!(
                "retries must carry identical Bilibi-Delivery message_id: {:?}",
                retry_hits.iter().map(|h| &h.delivery).collect::<Vec<_>>()
            ),
        );

        // A rejected push remains available for the app to collect.
        hook_state.hits.lock().unwrap().clear();
        hook_state
            .plan
            .lock()
            .unwrap()
            .push_back(HookBehavior::Status(400));
        let fallback_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                "@demo-push-bot collect after push failure",
            )
            .await
            .expect("send fallback message");
        let mut failed_push = false;
        for _ in 0..80 {
            let row = db.get().await.expect("db").query_one(
                "SELECT m.status, c.chat_push_last_error FROM core_agent_chat_messages m JOIN core_agent_connections c ON c.id=m.connection_id WHERE m.id=$1",
                &[&fallback_msg.id],
            ).await.expect("push failure");
            let status: String = row.get(0);
            let error: Option<String> = row.get(1);
            if error.is_some() {
                ensure(status == "queued", "failed push keeps the message queued");
                failed_push = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ensure(failed_push, "push failure appears on the connection");
        let (_, fallback) =
            mcp_call(&origin, &push_token, "chat_next", json!({"wait_seconds":0})).await;
        ensure(
            fallback["result"]["structuredContent"]["messages"]
                .as_array()
                .is_some_and(|messages| {
                    messages
                        .iter()
                        .any(|message| message["message_id"] == fallback_msg.id)
                }),
            "the app can collect a message after push fails",
        );

        // 12f. Shutoff blocks queued retries (switching off marks not_delivered and stops delivery).
        hook_state.hits.lock().unwrap().clear();
        hook_state
            .plan
            .lock()
            .unwrap()
            .push_back(HookBehavior::Status(503));
        let shutoff_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                "@demo-push-bot shutoff check",
            )
            .await
            .expect("send shutoff_msg");
        // Wait for first 503 attempt to register, then switch off before retry fires.
        for _ in 0..40 {
            if !hook_state.hits.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        access
            .set_enabled(&mut db, &scope_push, push_conn, false)
            .await
            .expect("switch off push_conn");
        let _ = db
            .get()
            .await
            .expect("db")
            .execute(
                "UPDATE base_queue_jobs SET available_at = now() - interval '1 second' \
                 WHERE worker_id = $1 AND state = 'retryable'",
                &[&"core/agent-chat-push"],
            )
            .await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        let shutoff_status: String = db
            .get()
            .await
            .expect("db")
            .query_one(
                "SELECT status FROM core_agent_chat_messages WHERE id=$1",
                &[&shutoff_msg.id],
            )
            .await
            .expect("shutoff status")
            .get(0);
        ensure(
            shutoff_status == "not_delivered" && hook_state.hits.lock().unwrap().len() == 1,
            &format!(
                "shutoff must mark queued push not_delivered and prevent retries (status={shutoff_status}, hits={})",
                hook_state.hits.lock().unwrap().len()
            ),
        );

        // 12g. Privacy: base_integration_exchanges and audit_events contain ZERO message text,
        //      ZERO signing_secret, and ZERO unredacted Bilibi-Signature.
        {
            let c = db.get().await.expect("db");
            let exchange_leaks: i64 = c
                .query_one(
                    "SELECT count(*) FROM base_integration_exchanges \
                     WHERE system = 'core/agent.chat_push' \
                       AND (COALESCE(request_body::text, '') LIKE '%' || $1 || '%' \
                         OR COALESCE(request_headers::text, '') LIKE '%' || $2 || '%' \
                         OR COALESCE(request_headers::text, '') LIKE '%' || $3 || '%' \
                         OR COALESCE(request_body::text, '') LIKE '%/companies/1%')",
                    &[&sync_text, &signing_secret, &hit_sync.signature],
                )
                .await
                .expect("exchange leak check")
                .get(0);
            ensure(
                exchange_leaks == 0,
                "base_integration_exchanges must contain ZERO chat text, page_context, or signing secret/signature",
            );
            let audit_leaks: i64 = c
                .query_one(
                    "SELECT count(*) FROM base_audit_mutations \
                     WHERE COALESCE(old_values::text, '') LIKE '%' || $1 || '%' \
                        OR COALESCE(new_values::text, '') LIKE '%' || $1 || '%' \
                        OR COALESCE(old_values::text, '') LIKE '%' || $2 || '%' \
                        OR COALESCE(new_values::text, '') LIKE '%' || $2 || '%' \
                        OR COALESCE(new_values::text, '') LIKE '%/companies/1%'",
                    &[&sync_text, &signing_secret],
                )
                .await
                .expect("audit leak check")
                .get(0);
            ensure(
                audit_leaks == 0,
                "base_audit_mutations must contain ZERO chat text, page_context, or raw signing_secret",
            );
        }

        // 12h. Non-push fallback + honest status copy ("Reads messages when it next checks in", ZERO "Not listening").
        let app_url_res = person_sets_chat_push(
            &page_contracts,
            &mut db,
            &scope_push,
            push_session_token,
            json!({
                "id": poll_conn,
                "push_url": Value::Null,
                "app_url": "https://chat.example/checkin"
            }),
        )
        .await;
        ensure(
            app_url_res["result"]["chat_app_url"] == "https://chat.example/checkin",
            &format!("set app_url on non-push bot: {app_url_res}"),
        );
        let poll_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                "@demo-checkin-bot fallback with context",
            )
            .await
            .expect("send poll_msg");
        let cookie_a = format!("{}={push_session_token}", bilibi_web::STAFF_COOKIE);
        let (st, chat_html) =
            get_html(&format!("{origin}/ai/chat/{push_conv_id}"), &cookie_a).await;
        ensure(
            st == 200
                && !chat_html.contains("Not listening")
                && chat_html.contains("Reads messages when it next checks in")
                && chat_html.contains("https://chat.example/checkin")
                && chat_html.contains("Open Demo Checkin Bot"),
            &format!("non-push chat UI must show honest check-in copy and app_url, never 'Not listening' (st={st})"),
        );
        let (st, next_res) = post_json(
            &format!("{origin}/api/v1/chat/next"),
            &poll_token,
            &json!({ "wait_seconds": 0 }),
            &[],
        )
        .await;
        let delivered_msgs = next_res["messages"].as_array().expect("messages");
        let found_poll = delivered_msgs
            .iter()
            .find(|m| m["message_id"] == poll_msg.id)
            .expect("poll_msg in chat_next");
        ensure(
            st == 200
                && found_poll["page_context"]["company_id"] == 1
                && found_poll["page_context"]["pathname"] == "/companies/1"
                && found_poll["page_context"]["record_kind"] == "company"
                && found_poll["page_context"]["record_id"] == "1",
            &format!("chat_next fallback must deliver page_context: {next_res}"),
        );

        // Message sent while viewing company 1 to a bot working in company 2 must drop page_context.
        let other_co_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                "@demo-other-company-bot cross-company isolation check",
            )
            .await
            .expect("send other_co_msg");
        let (st, other_next) = post_json(
            &format!("{origin}/api/v1/chat/next"),
            &other_co_token,
            &json!({ "wait_seconds": 0 }),
            &[],
        )
        .await;
        let other_msgs = other_next["messages"].as_array().expect("other messages");
        let found_other = other_msgs
            .iter()
            .find(|m| m["message_id"] == other_co_msg.id)
            .expect("other_co_msg in chat_next");
        ensure(
            st == 200 && found_other["page_context"].is_null(),
            &format!("bot in company 2 must NOT receive company 1 page_context: {other_next}"),
        );
        // Also verify push delivery to other_co_bot (working in company 2) drops company 1 page_context.
        let other_push_set = person_sets_chat_push(
            &page_contracts,
            &mut db,
            &scope_push,
            push_session_token,
            json!({ "id": other_co_conn, "push_url": hook_url_sanitized }),
        )
        .await;
        ensure(
            other_push_set["result"]["chat_push_configured"] == true,
            &format!("enable push on other_co_bot: {other_push_set}"),
        );
        hook_state.hits.lock().unwrap().clear();
        hook_state
            .plan
            .lock()
            .unwrap()
            .push_back(HookBehavior::Ok200);
        let other_push_msg = access
            .send_chat_message(
                &mut db,
                &scope_push,
                &push_conv_id,
                "@demo-other-company-bot cross-company push check",
            )
            .await
            .expect("send other_push_msg");
        let mut other_push_hit = None;
        for _ in 0..60 {
            let hit = hook_state
                .hits
                .lock()
                .unwrap()
                .iter()
                .find(|h| h.delivery == other_push_msg.id)
                .cloned();
            if let Some(hit) = hit {
                other_push_hit = Some(hit);
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let other_push_hit = other_push_hit.expect("other_co_bot push webhook hit");
        let other_pushed_json: Value =
            serde_json::from_slice(&other_push_hit.raw_body).expect("parse other_co push json");
        ensure(
            other_pushed_json["page_context"].is_null(),
            &format!("push delivery to company 2 bot must drop company 1 page_context: {other_pushed_json}"),
        );

        drop(desk);
        let _ = push_stop_tx.send(true);
        let _ = push_workers.await;
        hook_server.abort();
        println!("OK 12: signed push delivery, HMAC verification, page_context, core.agent.chat.current_page, sync chat_reply race, transient retry, shutoff blocking, exchange/audit redaction, and non-push fallback verified");
    }

    server.abort();
    println!("ALL AI CHAT WALKTHROUGH CHECKS PASSED");
}
