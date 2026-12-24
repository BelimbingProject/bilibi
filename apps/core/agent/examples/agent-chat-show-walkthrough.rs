//! Running-system walkthrough of the AI bot showing a page (ADR 42).
//!
//! Proves `core.agent.chat.show` over `/mcp`: no chat window is a clear
//! answer, a registered workspace receives main, tile and link, a main move
//! needs one recent unused staff message on this connection, a miss does not
//! consume that message, an only-chat workspace opens a new tile, and another
//! site, the workspace, an unknown path and the installation page are refused.
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_tenancy::{Authentication, Scope};
use bilibi_tiling::{queued, Desk};
use bilibi_web::App;
use serde_json::{json, Value};

fn ensure(cond: bool, message: &str) {
    if !cond {
        panic!("walkthrough failed: {message}");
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

async fn send_http(method: &str, url: &str, bearer: &str, body: &[u8]) -> (u16, Value) {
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
    req.push_str("Accept: application/json, text/event-stream\r\n\r\n");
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

async fn show(base: &str, bearer: &str, input: Value) -> Value {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "read",
            "arguments": {"key": "core.agent.chat.show", "input": input}
        }
    });
    let bytes = serde_json::to_vec(&payload).expect("encode");
    let (status, body) = send_http("POST", &format!("{base}/mcp"), bearer, &bytes).await;
    ensure(status == 200, &format!("HTTP {status}: {body}"));
    let failed = body["result"]["isError"].as_bool().unwrap_or(true);
    ensure(!failed, &format!("show returned an error: {body}"));
    let result = body["result"]["structuredContent"]["result"].clone();
    ensure(
        !result.is_null(),
        &format!("missing structured result: {body}"),
    );
    ensure(
        body["result"]["structuredContent"]["meta"]["operation"] == "core.agent.chat.show",
        "exchange envelope names the operation",
    );
    result
}

fn expect_reason(result: &Value, reason: &str) {
    ensure(
        result["shown"] == false && result["reason"] == reason,
        &format!("expected {reason}, got {result}"),
    );
    ensure(
        !result["message"].as_str().unwrap_or("").is_empty(),
        "a refusal names what happened",
    );
}

async fn connect_device_app(
    access: &AgentAccess,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    name: &str,
    mcp_resource: &str,
) -> (i64, String) {
    let started = access
        .start_device_for(db, CLIENT_ID, Some(name), Some(mcp_resource), mcp_resource)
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
        .authenticate(db, &tokens.access_token, Some(mcp_resource))
        .await
        .expect("authenticate");
    (claims.connection, tokens.access_token)
}

#[tokio::main]
async fn main() {
    ensure(
        std::env::var("BILIBI_DISPOSABLE_AGENT_SHOW_DEMO").as_deref() == Ok("yes"),
        "Set BILIBI_DISPOSABLE_AGENT_SHOW_DEMO=yes against a disposable database.",
    );
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL required");
    let pool = bilibi_database_pool::pool(&database_url).expect("connect pool");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let origin = format!("http://{addr}");
    let app = App::new(&pool, &origin).expect("boot App");
    let router = bilibi_web::staff_router(app.clone());
    let _server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let access: std::sync::Arc<AgentAccess> =
        app.services.get("core/agent.grants").expect("grants");
    let authentication: std::sync::Arc<Authentication> = app
        .services
        .get("base/tenancy.authentication")
        .expect("authentication");
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db)
        .await
        .expect("install walkthrough fixture");
    bilibi_walkthrough_fixture::set_instance_role(&db, "development")
        .await
        .expect("set instance role");

    let scope = {
        let client = db.get().await.expect("db");
        let tenant: i64 = 1;
        let user: i64 = 1;
        let token = "walkthrough-show-session-token-001";
        let session_id = bilibi_session::session_id(token);
        client
            .execute(
                "INSERT INTO sessions(id, tenant_id, user_id, csrf, expires_at, authentication_authority) \
                 VALUES($1, $2, $3, 'walkthrough-show', now() + interval '1 hour', 'portable')",
                &[&session_id, &tenant, &user],
            )
            .await
            .expect("session");
        let admin_role: i64 = client
            .query_one(
                "SELECT id FROM roles WHERE tenant_id=$1 AND grant_all=true ORDER BY id LIMIT 1",
                &[&tenant],
            )
            .await
            .expect("admin role")
            .get(0);
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id, user_id, role_id) \
                 VALUES($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&tenant, &user, &admin_role],
            )
            .await
            .expect("principal role");
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(token.as_bytes());
        authentication
            .authenticate_browser_session(
                &**client,
                tenant,
                user,
                None,
                None,
                bilibi_tenancy::BrowserSessionEvidence::new("walkthrough-show".into(), &hash),
            )
            .await
            .expect("scope")
    };

    let mcp_resource = format!("{origin}/mcp");
    let (_connection, token) =
        connect_device_app(&access, &mut db, &scope, "Show Bot", &mcp_resource).await;
    let apps = access
        .addressable_chat_apps(&db, &scope)
        .await
        .expect("addressable");
    let handle = apps
        .iter()
        .find(|app| app.handle == "show-bot")
        .map(|app| app.handle.clone())
        .expect("show-bot handle");
    let conversation = access
        .start_conversation(&mut db, &scope, &format!("@{handle} Show a page"))
        .await
        .expect("start_conversation");

    let tenant = scope.tenant();
    let user = scope.user();
    let base = origin;

    let none = show(
        &base,
        &token,
        json!({"path": "/companies", "place": "tile"}),
    )
    .await;
    expect_reason(&none, "no_chat_window");
    ensure(queued(tenant, user).is_none(), "no window queues nothing");
    println!("OK 1: no chat window is a clear answer, not an error");

    let unasked = show(
        &base,
        &token,
        json!({"path": "/companies", "place": "main"}),
    )
    .await;
    expect_reason(&unasked, "not_asked");
    println!("OK 2: main without a message is refused");

    let asked = access
        .send_chat_message(
            &mut db,
            &scope,
            &conversation,
            &format!("@{handle} show me the companies"),
        )
        .await
        .expect("send asked")
        .id;
    let missed = show(
        &base,
        &token,
        json!({"path": "/companies", "place": "main", "message_id": asked}),
    )
    .await;
    expect_reason(&missed, "no_chat_window");
    println!("OK 3: a miss does not consume the person's message");

    let paths = vec!["/companies".to_owned(), "/ai/chat".to_owned()];
    let desk = Desk::attach(tenant, user, &paths);
    let moved = show(
        &base,
        &token,
        json!({"path": "/companies", "place": "main", "message_id": asked}),
    )
    .await;
    ensure(
        moved["shown"] == true && moved["place"] == "main",
        &format!("expected the main tile, got {moved}"),
    );
    let waiting = queued(tenant, user).expect("a move is waiting");
    ensure(
        waiting.place == "main" && waiting.path == "/companies",
        &format!("queued {waiting:?}"),
    );
    let again = show(
        &base,
        &token,
        json!({"path": "/companies", "place": "main", "message_id": asked}),
    )
    .await;
    expect_reason(&again, "not_asked");
    ensure(
        queued(tenant, user).expect("still one move").path == "/companies",
        "a used message does not queue a second move",
    );
    let offered = show(&base, &token, json!({"path": "/users", "place": "link"})).await;
    ensure(
        offered["shown"] == true && offered["place"] == "link",
        &format!("expected a Show link, got {offered}"),
    );
    let offers = bilibi_tiling::offers(tenant, user);
    ensure(
        offers.iter().any(|offer| offer.path == "/users"),
        &format!("chat offers {offers:?}"),
    );
    println!("OK 4: main moves once, and a link does not move the page");
    drop(desk);

    let asked_tile = access
        .send_chat_message(
            &mut db,
            &scope,
            &conversation,
            &format!("@{handle} show me companies in a new tile"),
        )
        .await
        .expect("send tile")
        .id;
    let only_chat = vec!["/ai/chat".to_owned()];
    let desk = Desk::attach(tenant, user, &only_chat);
    let opened = show(
        &base,
        &token,
        json!({"path": "/companies?q=acme", "place": "main", "message_id": asked_tile}),
    )
    .await;
    ensure(
        opened["shown"] == true && opened["place"] == "tile",
        &format!("an only-chat workspace opens a new tile, got {opened}"),
    );
    let waiting = queued(tenant, user).expect("tile queued");
    ensure(
        waiting.place == "tile" && waiting.path == "/companies?q=acme",
        &format!("queued {waiting:?}"),
    );
    println!("OK 5: the chat tile is not replaced, and the query is kept");
    drop(desk);

    let no_chat = vec!["/companies".to_owned()];
    let desk = Desk::attach(tenant, user, &no_chat);
    let absent = show(&base, &token, json!({"path": "/users", "place": "tile"})).await;
    expect_reason(&absent, "no_chat_window");
    drop(desk);
    println!("OK 6: a workspace without the chat tile is not a target");

    let desk = Desk::attach(tenant, user, &paths);
    expect_reason(
        &show(
            &base,
            &token,
            json!({"path": "https://evil.example/companies", "place": "tile"}),
        )
        .await,
        "unserved",
    );
    expect_reason(
        &show(
            &base,
            &token,
            json!({"path": "/workspace", "place": "tile"}),
        )
        .await,
        "unserved",
    );
    expect_reason(
        &show(
            &base,
            &token,
            json!({"path": "/no-such-page", "place": "tile"}),
        )
        .await,
        "unserved",
    );
    expect_reason(
        &show(
            &base,
            &token,
            json!({"path": "/system/database-tables", "place": "tile"}),
        )
        .await,
        "forbidden",
    );
    drop(desk);
    println!(
        "OK 7: another site, the workspace, an unknown path and the database tables page are refused"
    );
}
