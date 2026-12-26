//! Two doors, one answer: the drift check for the command line.
//!
//! The command line is a door to the operation contracts, as `/mcp` is. This
//! walkthrough serves the real host on a local port, signs the command line
//! in through the device grant (a fixture account approves the code the way
//! the `/oauth/device` page does), opens an MCP connection for the same
//! account, and sends the same request through both doors: `hello`, a
//! search, a describe, a read, a refused input, an unknown key, a write's
//! review, and a write a second account may not make. Each pair of answers
//! must be the same JSON. It then commits the reviewed write through the
//! command line and reads it back through MCP.
//!
//! It also checks what makes the command line only a door: every request it
//! made reached the versioned API (the server's own exchange log says so), a
//! changed operation is refused as a stale ref before anything is sent, and
//! no token appears in anything it printed, while its saved sign-in is a
//! private file.
//!
//! Each line says what was compared; a line starting `FAIL` makes the run
//! exit non-zero. Environment: BILIBI_TWO_DOORS_DEMO=disposable, DATABASE_URL
//! (an empty disposable database) and APP_ORIGIN (`http://127.0.0.1:<free port>`).
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_axi::{run, Invocation};
use bilibi_database::Db;
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// Fixture scanner, not a production adapter: every file is clean, so the
/// walkthrough proves the upload path, not a malware verdict.
struct Clean;
impl Scanner for Clean {
    fn name(&self) -> &str {
        "two-doors"
    }
    fn version(&self) -> String {
        "1.0 (walkthrough)".into()
    }
    fn scan<'a>(
        &'a self,
        _file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async { Verdict::Clean })
    }
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Checks {
    failures: usize,
}
impl Checks {
    fn expect(&mut self, what: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok   {what}");
        } else {
            self.failures += 1;
            println!("FAIL {what}: {saw}");
        }
    }
    /// The same JSON from both doors.
    fn same(&mut self, what: &str, cli: &Value, mcp: &Value) {
        self.expect(
            what,
            cli == mcp && !cli.is_null(),
            format!("command line {cli} / MCP {mcp}"),
        );
    }
}

/// One saved sign-in folder: the command line as one account.
struct Cli {
    home: PathBuf,
    /// Everything it printed, for the token check.
    printed: String,
}
impl Cli {
    /// Runs the command with `--json` and returns what it printed and its exit code.
    async fn json(&mut self, args: &[&str]) -> Outcome<(Value, u8)> {
        self.json_with(args, None).await
    }
    /// `json` with something on standard input.
    async fn json_with(&mut self, args: &[&str], stdin: Option<&str>) -> Outcome<(Value, u8)> {
        let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        args.push("--json".into());
        let outcome = run(Invocation {
            args,
            home: self.home.clone(),
            self_report: Some("two-doors/walkthrough".into()),
            stdin: stdin.map(str::to_owned),
        })
        .await;
        self.printed.push_str(&outcome.stdout);
        Ok((serde_json::from_str(&outcome.stdout)?, outcome.code))
    }
    /// The same, as the TOON an agent reads.
    async fn text(&mut self, args: &[&str]) -> (String, u8) {
        let outcome = run(Invocation {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            home: self.home.clone(),
            self_report: None,
            stdin: None,
        })
        .await;
        self.printed.push_str(&outcome.stdout);
        (outcome.stdout, outcome.code)
    }
}

/// One MCP `tools/call` over HTTP; the tool's structured content and whether
/// the tool reported an error.
async fn mcp(addr: &str, token: &str, tool: &str, arguments: Value) -> Outcome<(Value, bool)> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}).to_string();
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text.split_once("\r\n\r\n").ok_or("MCP sent no body")?;
    if !head.starts_with("HTTP/1.1 200") {
        return Err(format!("MCP answered {}", head.lines().next().unwrap_or_default()).into());
    }
    let reply: Value = serde_json::from_str(payload)?;
    let result = reply.get("result").ok_or("MCP sent no result")?;
    Ok((
        result["structuredContent"].clone(),
        result["isError"] == true,
    ))
}

/// One fixture change to the AI connection a link test binds to.
async fn set_connection(db: &mut Db, connection: i64, sql: &str) -> Outcome {
    db.get().await?.execute(sql, &[&connection]).await?;
    Ok(())
}

/// Plans and commits `core.document.upload_link`, returning its one-time URL.
async fn upload_link(addr: &str, token: &str) -> Outcome<String> {
    let operations =
        json!([{"key":"core.document.upload_link","input":{"file_name":"ticket.txt"}}]);
    let (plan, _) = mcp(addr, token, "plan", json!({"operations": operations})).await?;
    if plan["valid"] != true {
        return Err(format!("the upload link did not plan: {plan}").into());
    }
    let (made, failed) = mcp(
        addr,
        token,
        "commit",
        json!({"operations": plan["operations"],"request_key":plan["request_key"]}),
    )
    .await?;
    if failed {
        return Err(format!("the upload link commit failed: {made}").into());
    }
    made["results"][0]["result"]["result"]["url"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "the upload link commit returned no URL".into())
}

/// One raw HTTP POST of bytes with a bearer token: the AI Connect upload
/// door. Returns the status and the JSON answer.
async fn post_bytes(
    addr: &str,
    token: Option<&str>,
    path: &str,
    bytes: &[u8],
) -> Outcome<(u16, Value)> {
    let mut stream = TcpStream::connect(addr).await?;
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n{authorization}Content-Length: {}\r\n\r\n",
        bytes.len()
    );
    stream.write_all(request.as_bytes()).await?;
    stream.write_all(bytes).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text.split_once("\r\n\r\n").ok_or("upload sent no body")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, serde_json::from_str(payload).unwrap_or(Value::Null)))
}

/// Signs a command-line folder in as `account`: the command line starts the
/// device grant, the account approves its code, the command line collects.
async fn sign_in(
    db: &mut Db,
    access: &AgentAccess,
    account: &Scope,
    origin: &str,
    home: &Path,
    name: &str,
) -> Outcome<Cli> {
    let mut cli = Cli {
        home: home.to_owned(),
        printed: String::new(),
    };
    let (started, _) = cli.json(&["login", origin, "--name", name]).await?;
    let code = started["code"].as_str().ok_or("login printed no code")?;
    access.decide(db, account, code, Decision::Approve).await?;
    let (finished, exit) = cli.json(&["login", "--wait", "20"]).await?;
    if exit != 0 || finished["login"] != "signed in" {
        return Err(format!("the command line did not sign in: {finished}").into());
    }
    Ok(cli)
}

/// An MCP-audience access token for `account`, through the same device grant.
async fn mcp_token(
    db: &mut Db,
    access: &AgentAccess,
    account: &Scope,
    origin: &str,
    name: &str,
) -> Outcome<String> {
    let resource = format!("{origin}/mcp");
    let start = access
        .start_device_for(db, CLIENT_ID, Some(name), Some(&resource), &resource)
        .await?;
    access
        .decide(db, account, &start.user_code, Decision::Approve)
        .await?;
    Ok(access
        .exchange(db, CLIENT_ID, &start.device_code)
        .await?
        .access_token)
}

#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_TWO_DOORS_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_TWO_DOORS_DEMO=disposable, DATABASE_URL to an empty disposable database and APP_ORIGIN to http://127.0.0.1:<free port>".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let origin = std::env::var("APP_ORIGIN")?;
    let addr = origin
        .strip_prefix("http://")
        .ok_or("APP_ORIGIN must be http://127.0.0.1:<port> here")?
        .to_owned();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let scratch = std::env::temp_dir().join(format!("bilibi-two-doors-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &origin)?;
    // The reference pick-lists a document is filed under, as an installed site
    // has them; the fixture alone leaves them out.
    db.release();
    bilibi_database::seeds::run(
        db,
        &bilibi_web::modules()?,
        app.services.catalog()?,
        &app.services,
    )
    .await?;
    // A Dev copy may issue tokens over loopback HTTP, and asks no 2FA.
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    // Private storage for the AI Connect file upload, and a scanner that
    // calls everything clean (this executable only).
    for (key, folder) in [
        ("artifacts.storage_root", "artifacts"),
        ("media.disks", "media"),
    ] {
        let path = scratch.join("storage").join(folder);
        std::fs::DirBuilder::new().recursive(true).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let value = if key == "media.disks" {
            json!({"local": path})
        } else {
            json!(path)
        };
        db.get()
            .await?
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,$2,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value = excluded.value",
                &[&key, &value],
            )
            .await?;
    }
    // Room above the old 64 MiB buffered cap, for the optional large-upload
    // proof below (BILIBI_LARGE_UPLOAD_PROOF=1); it moves 65 MiB, so CI keeps
    // it off and the small uploads prove the same code path.
    let large_proof = std::env::var("BILIBI_LARGE_UPLOAD_PROOF").is_ok();
    if large_proof {
        let limits = 80 * 1024 * 1024;
        for (key, tenant, scope_type, scope_id) in [
            ("artifacts.max_bytes", 0_i64, "global", 0_i64),
            ("media.stream_max_bytes", 0_i64, "global", 0_i64),
            ("core.document.max_upload_bytes", 1_i64, "tenant", 1_i64),
        ] {
            db.get()
                .await?
                .execute(
                    "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,$2,$3,$4,$5,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value = excluded.value",
                    &[&key, &tenant, &scope_type, &scope_id, &json!(limits)],
                )
                .await?;
        }
    }
    app.services
        .get::<Media>(bilibi_media::SERVICE)?
        .bind_scanner(Arc::new(Clean))?;
    app.services
        .get::<bilibi_base::authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    // The fixture's administrator works at a desk, as a write needs one.
    db.get()
        .await?
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,3,1) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let admin_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let router = bilibi_web::staff_router(app.clone());
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut checks = Checks { failures: 0 };

    println!("== sign in: the command line through the device grant, MCP beside it");
    let mut cli = sign_in(
        db,
        &access,
        &admin,
        &origin,
        &scratch.join("admin"),
        "two doors: command line",
    )
    .await?;
    let token = mcp_token(db, &access, &admin, &origin, "two doors: MCP").await?;
    println!("ok   both doors hold a connection of the same account");
    {
        let mut stream = TcpStream::connect(&addr).await?;
        let body = "{}";
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let text = String::from_utf8_lossy(&raw);
        checks.expect(
            "POST /mcp without Accept explains the 406",
            text.starts_with("HTTP/1.1 406")
                && text.contains("not_acceptable")
                && text.contains("application/json, text/event-stream"),
            text.lines().next().unwrap_or_default(),
        );
    }

    println!("== the same request through both doors");
    let (cli_hello, _) = cli.json(&["hello", "two", "doors"]).await?;
    let (mcp_hello, _) = mcp(&addr, &token, "hello", json!({"message": "two doors"})).await?;
    checks.same("hello", &cli_hello, &mcp_hello);

    let (cli_found, _) = cli.json(&["search", "company"]).await?;
    let (mcp_found, _) = mcp(&addr, &token, "search", json!({"query": "company"})).await?;
    checks.same(
        "search: operations and guides",
        &cli_found["result"],
        &mcp_found["result"],
    );
    checks.same("search: pages", &cli_found["pages"], &mcp_found["pages"]);
    let (cli_more, _) = cli.json(&["search", "company", "--limit", "30"]).await?;
    let (mcp_more, _) = mcp(
        &addr,
        &token,
        "search",
        json!({"query": "company", "limit": 30}),
    )
    .await?;
    checks.same("search: more on request", &cli_more, &mcp_more);
    let count = |found: &Value| found["result"].as_array().map_or(0, Vec::len);
    checks.expect(
        "search answers with ten results, and more only when asked",
        (count(&mcp_found), count(&mcp_more)) == (10, 30),
        json!([count(&mcp_found), count(&mcp_more)]),
    );

    let read_key = "core.company.reachable";
    let (cli_described, _) = cli.json(&["describe", read_key]).await?;
    let (mcp_described, _) = mcp(&addr, &token, "describe", json!({"key": read_key})).await?;
    checks.same("describe", &cli_described, &mcp_described);

    let (cli_read, _) = cli.json(&["read", read_key]).await?;
    let (mcp_read, _) = mcp(&addr, &token, "read", json!({"key": read_key, "input": {}})).await?;
    checks.same("read", &cli_read, &mcp_read);

    println!("== several in one call, each with its own answer");
    let unknown_key = "core.company.nothing_here";
    let (cli_many, exit) = cli.json(&["describe", read_key, unknown_key]).await?;
    let (mcp_many, failed) = mcp(
        &addr,
        &token,
        "describe",
        json!({"keys": [read_key, unknown_key]}),
    )
    .await?;
    checks.same("describe two", &cli_many["results"], &mcp_many["results"]);
    checks.expect(
        "describe two: the unknown key is refused alone",
        exit == 0
            && !failed
            && cli_many["results"][0]["input"] == cli_described["input"]
            && cli_many["results"][1]["error"] == "unknown_operation",
        &cli_many["results"][1],
    );
    let guide_key = mcp_found["result"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|hit| hit["type"] == "guide")
        .and_then(|hit| hit["key"].as_str())
        .ok_or("the search found no guide")?;
    let (cli_guides, _) = cli.json(&["guide", guide_key, unknown_key]).await?;
    let (mcp_guides, _) = mcp(
        &addr,
        &token,
        "guide",
        json!({"keys": [guide_key, unknown_key]}),
    )
    .await?;
    checks.same("guide two", &cli_guides["results"], &mcp_guides["results"]);
    let reads = json!([
        {"key": read_key, "input": {}},
        {"key": read_key, "input": {"nope": 1}},
        {"key": "core.user.todo.list", "input": {}},
    ]);
    let (cli_reads, exit) = cli
        .json_with(&["read", "--file", "-"], Some(&reads.to_string()))
        .await?;
    let (mcp_reads, failed) = mcp(&addr, &token, "read", json!({"reads": reads})).await?;
    checks.same("read three", &cli_reads["results"], &mcp_reads["results"]);
    checks.expect(
        "read three: the wrong input is refused alone",
        exit == 0
            && !failed
            && cli_reads["results"][0]["result"] == cli_read["result"]
            && cli_reads["results"][1]["error"] == "invalid_input"
            && cli_reads["results"][2]["result"]["lists"].is_array(),
        &cli_reads["results"][1],
    );
    let both = mcp(
        &addr,
        &token,
        "read",
        json!({"key": read_key, "reads": reads}),
    )
    .await;
    checks.expect(
        "read: `key` sent with `reads` is refused, not dropped",
        both.is_err(),
        format!("{both:?}"),
    );

    println!("== the same refusal through both doors");
    let (cli_bad, exit) = cli.json(&["read", read_key, "nope=1"]).await?;
    let (mcp_bad, failed) = mcp(
        &addr,
        &token,
        "read",
        json!({"key": read_key, "input": {"nope": 1}}),
    )
    .await?;
    checks.same(
        "refused input: field errors",
        &cli_bad["fields"],
        &mcp_bad["fields"],
    );
    checks.expect(
        "refused input: both doors say invalid_input",
        exit == 1
            && failed
            && cli_bad["code"] == "INVALID_INPUT"
            && mcp_bad["error"] == "invalid_input",
        format!("{} / {}", cli_bad["code"], mcp_bad["error"]),
    );
    let (cli_unknown, exit) = cli.json(&["describe", "core.company.nothing_here"]).await?;
    let (mcp_unknown, failed) = mcp(
        &addr,
        &token,
        "describe",
        json!({"key": "core.company.nothing_here"}),
    )
    .await?;
    checks.expect(
        "unknown key: both doors refuse",
        exit == 1 && failed && cli_unknown["code"] == "UNKNOWN_OPERATION",
        format!("{} / {mcp_unknown}", cli_unknown["code"]),
    );

    println!("== a write: one review, whichever door asks");
    let write_key = "core.company.create";
    let operations =
        json!([{"key": write_key, "input": {"name": "Two Doors Trading", "status": "active"}}]);
    let (mut cli_plan, _) = cli
        .json(&["plan", write_key, "name=Two Doors Trading", "status=active"])
        .await?;
    let reference = cli_plan["ref"]
        .as_str()
        .ok_or_else(|| format!("plan printed no ref: {cli_plan}"))?
        .to_owned();
    // The ref is the command line's own; everything else is the server's review.
    if let Some(plan) = cli_plan.as_object_mut() {
        plan.remove("ref");
    }
    let (mut mcp_plan, _) = mcp(&addr, &token, "plan", json!({"operations": operations})).await?;
    cli_plan.as_object_mut().unwrap().remove("request_key");
    mcp_plan.as_object_mut().unwrap().remove("request_key");
    checks.same("plan: the review", &cli_plan, &mcp_plan);

    println!("== a write the account may not make: the same refusal");
    let mut viewer_cli = sign_in(
        db,
        &access,
        &viewer,
        &origin,
        &scratch.join("viewer"),
        "two doors: viewer command line",
    )
    .await?;
    let viewer_token = mcp_token(db, &access, &viewer, &origin, "two doors: viewer MCP").await?;
    let (cli_denied, _) = viewer_cli
        .json(&["plan", write_key, "name=Two Doors Trading", "status=active"])
        .await?;
    let (mcp_denied, _) = mcp(
        &addr,
        &viewer_token,
        "plan",
        json!({"operations": operations}),
    )
    .await?;
    let refused = |answer: &Value| {
        answer["valid"] == false || answer["error"] == "forbidden" || answer["code"] == "FORBIDDEN"
    };
    checks.expect(
        "a viewer's write is refused at both doors",
        refused(&cli_denied) && refused(&mcp_denied),
        format!("command line {cli_denied} / MCP {mcp_denied}"),
    );
    // The command line prints a refusal with its own words around the server's fields.
    for (name, answer) in [("command line", &cli_denied), ("MCP", &mcp_denied)] {
        checks.expect(
            &format!("the viewer's refusal names the missing permission ({name})"),
            answer.to_string().contains("forbidden")
                || answer.to_string().contains("missing_capability"),
            answer,
        );
    }
    checks.same(
        "a viewer's refused plan: the same results",
        &cli_denied
            .get("results")
            .cloned()
            .unwrap_or(json!("refused before review")),
        &mcp_denied
            .get("results")
            .cloned()
            .unwrap_or(json!("refused before review")),
    );

    println!("== the command line commits only what was reviewed");
    let (stale, exit) = cli.json(&["commit", &"0".repeat(64)]).await?;
    checks.expect(
        "an unknown ref is a stale ref, and nothing is written",
        exit == 1 && stale["code"] == "STALE_REF",
        &stale,
    );
    let (_, exit) = cli
        .json(&[
            "commit",
            &reference,
            write_key,
            "name=Two Doors Trading Two",
        ])
        .await?;
    checks.expect("commit takes no operations beside the ref", exit == 2, exit);
    // The ref names the sign-in it was reviewed under: the same account,
    // signed in again elsewhere, cannot commit under it.
    let mut again = sign_in(
        db,
        &access,
        &admin,
        &origin,
        &scratch.join("admin-again"),
        "two doors: second sign-in",
    )
    .await?;
    let (crossed, exit) = again.json(&["commit", &reference]).await?;
    checks.expect(
        "a ref does not cross to another sign-in",
        exit == 1 && crossed["code"] == "STALE_REF",
        &crossed,
    );
    let written: i64 = {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM companies WHERE name LIKE 'Two Doors%'",
                &[],
            )
            .await?;
        row.get(0)
    };
    checks.expect("no refused commit wrote anything", written == 0, written);
    // The person's 2FA code travels on standard input and is never printed.
    const CODE: &str = "731964-two-doors-code";
    let (committed, exit) = cli
        .json_with(&["commit", &reference, "--code-stdin"], Some(CODE))
        .await?;
    let id = committed
        .pointer("/results/0/result/result/record/id")
        .and_then(Value::as_i64);
    checks.expect(
        "the reviewed write commits",
        exit == 0 && id.is_some(),
        &committed,
    );
    let receipt = |answer: &Value| {
        answer["replayed"] == true && !answer.to_string().contains("Two Doors Trading")
    };
    let saved_id = id.unwrap_or_default().to_string();
    let (again, exit) = cli.json(&["commit", &reference]).await?;
    checks.expect(
        "the same ref confirms the save",
        exit == 0
            && receipt(&again)
            && again["tenant_id"] == admin.tenant()
            && again["work_company_id"] == 1
            && again["results"][0]["id"].as_str() == Some(saved_id.as_str())
            && again["links"][0]["path"] == format!("/companies/{saved_id}"),
        exit,
    );
    let role: i64 = db
        .get()
        .await?
        .query_one(
            "DELETE FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 RETURNING role_id",
            &[&admin.tenant(), &admin.user()],
        )
        .await?
        .get(0);
    let (_, denied) = mcp(
        &addr,
        &token,
        "read",
        json!({"key":"core.company.get","input":{"company_id":id}}),
    )
    .await?;
    let (reduced, exit) = cli.json(&["commit", &reference]).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3)",
            &[&admin.tenant(), &admin.user(), &role],
        )
        .await?;
    let companies: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND name LIKE 'Two Doors%'",
            &[&admin.tenant()],
        )
        .await?
        .get(0);
    checks.expect(
        "one company and a receipt after the role changes",
        denied
            && exit == 0
            && receipt(&reduced)
            && reduced.get("results").is_none()
            && reduced.get("links").is_none()
            && companies == 1,
        format!("denied={denied} exit={exit} companies={companies}"),
    );
    let (after, _) = mcp(
        &addr,
        &token,
        "read",
        json!({"key": "core.company.get", "input": {"company_id": id.unwrap_or_default()}}),
    )
    .await?;
    checks.expect(
        "MCP reads the company the command line created",
        after.to_string().contains("Two Doors Trading"),
        &after,
    );
    let (by_kind, kind_err) = mcp(
        &addr,
        &token,
        "read",
        json!({"key":"base.search.records","input":{"q":"Two Doors Trading","kind":"company"}}),
    )
    .await?;
    let (by_table, table_err) = mcp(
        &addr,
        &token,
        "read",
        json!({"key":"base.search.records","input":{"q":"Two Doors Trading","kind":"companies"}}),
    )
    .await?;
    checks.expect(
        "search kind accepts the reference spelling and the table id",
        !kind_err
            && !table_err
            && by_kind["result"]["hits"].as_array().is_some_and(|hits| {
                hits.iter()
                    .any(|hit| hit["kind"] == "companies" && hit["record_kind"] == "company")
            })
            && by_kind["result"]["hits"] == by_table["result"]["hits"],
        format!("{by_kind} / {by_table}"),
    );
    let (card, card_err) = mcp(
        &addr,
        &token,
        "review_entries",
        json!({"key":"core.company.create","entries":[{"name":"Card Co","status":"active"}]}),
    )
    .await?;
    checks.expect(
        "a same-key review describes the operation once",
        !card_err && card.get("operation").is_some() && card.get("descriptions").is_none(),
        &card,
    );
    let (cli_again, _) = cli
        .json(&["plan", write_key, "name=Two Doors Trading", "status=active"])
        .await?;
    let (mcp_again, _) = mcp(&addr, &token, "plan", json!({"operations": operations})).await?;
    checks.same(
        "the same plan again: both doors see the new duplicate",
        &cli_again["results"],
        &mcp_again["results"],
    );

    println!("== a saved plan ages out");
    // A plan past its day is removed unread by the next run, whatever that run
    // is for.
    let (aged, _) = cli
        .json(&["plan", write_key, "name=Two Doors Aged", "status=active"])
        .await?;
    let aged_ref = aged["ref"].as_str().unwrap_or_default().to_owned();
    let folder = std::fs::read_dir(&cli.home)?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "plans"))
        .ok_or("the plan folder is not beside the saved sign-in")?;
    let saved = folder.join(&aged_ref);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&saved)?
        .set_modified(old)?;
    cli.text(&["--help"]).await;
    checks.expect(
        "an abandoned plan is swept by the next run",
        !saved.exists(),
        saved.display(),
    );
    let (expired, exit) = cli.json(&["commit", &aged_ref]).await?;
    checks.expect(
        "an expired saved plan is refused as stale and deleted",
        exit == 1 && expired["code"] == "STALE_REF" && !saved.exists(),
        &expired,
    );

    println!("== AI Connect: log a call, find it, attach a file");
    // An AI asked to log a call searches for those words and must land on the
    // create, ahead of the guide and of every other activity operation.
    for words in ["log a call", "log call"] {
        let (found, _) = mcp(&addr, &token, "search", json!({"query": words})).await?;
        checks.expect(
            &format!("a search for \"{words}\" puts the create first"),
            found["result"][0]["key"] == "core.activity.create",
            &found["result"],
        );
    }
    // A person's own words, none of them in the operation's title.
    for (words, key) in [
        ("what is waiting for me", "core.user.todo.list"),
        ("we have a new customer", "core.company.create"),
        ("which appointments do I have", "core.activity.list"),
        ("load this Excel file", "base.bulk_data.import.load"),
        ("take away his access", "core.user.membership.remove"),
        ("raise the price", "core.product.price.add"),
    ] {
        let (found, _) = mcp(&addr, &token, "search", json!({"query": words})).await?;
        let first: Vec<&Value> = found["result"]
            .as_array()
            .into_iter()
            .flatten()
            .take(5)
            .map(|entry| &entry["key"])
            .collect();
        checks.expect(
            &format!("a search for \"{words}\" finds {key} in the first five"),
            first.iter().any(|found| **found == key),
            json!(first),
        );
    }
    // Log a call with only what the person said: no times, no status.
    let call = json!([{"key":"core.activity.create","input":{"tags":["call"],"title":"Called Mdm Tan","direction":"outbound"}}]);
    let (call_plan, _) = mcp(&addr, &token, "plan", json!({"operations": call})).await?;
    checks.expect(
        "a call plans from a title and direction alone",
        call_plan["valid"] == true,
        &call_plan,
    );
    let planned = call_plan["operations"].clone();
    checks.expect(
        "the plan binds the call's times for the person to approve",
        planned[0]["input"]["starts_at"].is_string() && planned[0]["input"]["ends_at"].is_string(),
        &call_plan,
    );
    let (logged, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": planned,"request_key":call_plan["request_key"]}),
    )
    .await?;
    checks.expect("the call logs", !failed, &logged);
    // Find it the way an AI would: one search, no company id, no kind guess.
    let (found, _) = mcp(
        &addr,
        &token,
        "read",
        json!({"key":"base.search.records","input":{"q":"Mdm Tan"}}),
    )
    .await?;
    let hit = found["result"]["hits"]
        .as_array()
        .and_then(|hits| hits.iter().find(|hit| hit["kind"] == "activities"))
        .cloned()
        .unwrap_or(Value::Null);
    checks.expect(
        "search finds the activity, with the record kind a reference uses",
        hit["kind"] == "activities" && hit["record_kind"] == "core.activity.activity",
        &found,
    );
    let activity_id = hit["id"].as_str().unwrap_or_default().parse::<i64>()?;
    let (activity, _) = mcp(
        &addr,
        &token,
        "read",
        json!({"key":"core.activity.get","input":{"id":activity_id}}),
    )
    .await?;
    let activity = &activity["result"];
    let span = ["starts_at", "ends_at"]
        .iter()
        .filter_map(|key| activity[*key].as_str())
        .filter_map(|at| at.parse::<jiff::Timestamp>().ok())
        .collect::<Vec<_>>();
    checks.expect(
        "the logged call is held and lasts 15 minutes, without the person saying so",
        activity["status"] == "held"
            && span.len() == 2
            && span[1].as_second() - span[0].as_second() == 15 * 60,
        activity,
    );
    // Attach a file: the raw upload door, then the reviewed create.
    let bytes = b"Quotation for Mdm Tan: two chairs, RM 1,200.\n";
    let (status, uploaded) = post_bytes(
        &addr,
        Some(&token),
        "/mcp/uploads?file_name=quotation.txt",
        bytes,
    )
    .await?;
    let artifact = uploaded["result"]["artifact_id"]
        .as_str()
        .unwrap_or_default();
    checks.expect(
        "the AI uploads a file and gets the artifact_id create takes",
        status == 200 && !artifact.is_empty(),
        &uploaded,
    );
    // Above the old 64 MiB buffered cap: the body is streamed to disk.
    if large_proof {
        let mut large = String::from("Minutes:\n");
        while large.len() < 65 * 1024 * 1024 {
            large.push_str("line of minutes\n");
        }
        let (status, large_file) = post_bytes(
            &addr,
            Some(&token),
            "/mcp/uploads?file_name=minutes.txt",
            large.as_bytes(),
        )
        .await?;
        checks.expect(
            "a 65 MiB upload streams through with its artifact_id",
            status == 200
                && large_file["result"]["artifact_id"].is_string()
                && large_file["result"]["byte_size"].as_u64() == Some(large.len() as u64),
            &large_file,
        );
    }

    let document = json!([{"key":"core.document.create","input":{
        "name":"Quotation for Mdm Tan",
        "source":"internal",
        "artifact_id":artifact,
        "related":[{"kind":"company","id":id.unwrap_or_default().to_string()}]
    }}]);
    let (document_plan, _) = mcp(&addr, &token, "plan", json!({"operations": document})).await?;
    checks.expect(
        "the uploaded file plans as a document about the company",
        document_plan["valid"] == true,
        &document_plan,
    );
    let (attached, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": document,"request_key":document_plan["request_key"]}),
    )
    .await?;
    checks.expect("the uploaded file becomes a document", !failed, &attached);

    // A hosted client that cannot send raw HTTP asks for a short-lived link.
    let link = json!([{"key":"core.document.upload_link","input":{"file_name":"ticket.txt"}}]);
    let (link_plan, _) = mcp(&addr, &token, "plan", json!({"operations": link})).await?;
    checks.expect(
        "an upload link plans",
        link_plan["valid"] == true,
        &link_plan,
    );
    let (made, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": link_plan["operations"],"request_key":link_plan["request_key"]}),
    )
    .await?;
    let made = &made["results"][0]["result"]["result"];
    let url = made["url"].as_str().unwrap_or_default();
    checks.expect(
        "the upload link is returned once, with its expiry",
        !failed && !url.is_empty() && made["expires_at"].is_string(),
        made,
    );
    let (replayed, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": link_plan["operations"], "request_key":link_plan["request_key"]}),
    )
    .await?;
    let tickets: i64 = db.get().await?.query_one(
        "SELECT count(*) FROM core_document_upload_links WHERE tenant_id=$1 AND user_id=$2 AND file_name='ticket.txt'",
        &[&admin.tenant(), &admin.user()],
    ).await?.get(0);
    checks.expect(
        "a retry confirms the save without returning another upload link",
        !failed && receipt(&replayed) && !replayed.to_string().contains(url) && tickets == 1,
        tickets,
    );
    let path = url.strip_prefix(&origin).unwrap_or(url);
    let (status, ticket_file) = post_bytes(&addr, None, path, b"Ticket upload.\n").await?;
    checks.expect(
        "the upload link takes one file without a bearer token",
        status == 200 && ticket_file["result"]["artifact_id"].is_string(),
        &ticket_file,
    );
    let (spent, _) = post_bytes(&addr, None, path, b"Ticket upload again.\n").await?;
    checks.expect(
        "the upload link is spent after one use",
        spent == 404,
        spent,
    );

    // A link lives only while the AI grant that issued it still stands.
    let grant_token =
        mcp_token(db, &access, &admin, &origin, "two doors: upload link grant").await?;
    let grant: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM core_agent_connections WHERE tenant_id=$1 AND user_id=$2 AND resource=$3 AND revoked_at IS NULL ORDER BY id DESC LIMIT 1",
            &[&admin.tenant(), &admin.user(), &format!("{origin}/mcp")],
        )
        .await?
        .get(0);
    set_connection(
        db,
        grant,
        "UPDATE core_agent_connections SET permission_level='full' WHERE id=$1",
    )
    .await?;
    let lowered = upload_link(&addr, &grant_token).await?;
    set_connection(
        db,
        grant,
        "UPDATE core_agent_connections SET permission_level='review' WHERE id=$1",
    )
    .await?;
    let (status, _) = post_bytes(
        &addr,
        None,
        lowered.strip_prefix(&origin).unwrap_or(&lowered),
        b"Lowered permission.\n",
    )
    .await?;
    checks.expect(
        "an upload link dies when the AI grant's permission is lost",
        status == 404,
        status,
    );
    set_connection(
        db,
        grant,
        "UPDATE core_agent_connections SET permission_level='full' WHERE id=$1",
    )
    .await?;
    let expired = upload_link(&addr, &grant_token).await?;
    set_connection(
        db,
        grant,
        "UPDATE core_agent_connections SET expires_at=now()-interval '1 second' WHERE id=$1",
    )
    .await?;
    let (status, _) = post_bytes(
        &addr,
        None,
        expired.strip_prefix(&origin).unwrap_or(&expired),
        b"Expired grant.\n",
    )
    .await?;
    checks.expect(
        "an upload link dies when its AI grant expires",
        status == 404,
        status,
    );
    set_connection(
        db,
        grant,
        "UPDATE core_agent_connections SET expires_at=now()+interval '1 hour' WHERE id=$1",
    )
    .await?;
    let revoked = upload_link(&addr, &grant_token).await?;
    access.revoke(db, &admin, grant).await?;
    let (status, _) = post_bytes(
        &addr,
        None,
        revoked.strip_prefix(&origin).unwrap_or(&revoked),
        b"Revoked grant.\n",
    )
    .await?;
    checks.expect(
        "an upload link dies when its AI grant is revoked",
        status == 404,
        status,
    );

    // The command line saves what was reviewed: a slow approval changes nothing.
    let (planned, _) = cli
        .json(&[
            "plan",
            "core.activity.create",
            "tags=[\"call\"]",
            "title=Called Mr Lim",
            "direction=inbound",
        ])
        .await?;
    let reviewed = planned["operations"][0]["input"].clone();
    let call_ref = planned["ref"].as_str().unwrap_or_default().to_owned();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let (saved, exit) = cli.json(&["commit", &call_ref]).await?;
    let times = |record: &Value| {
        ["starts_at", "ends_at"].map(|key| record[key].as_str()?.parse::<jiff::Timestamp>().ok())
    };
    let record = &saved["results"][0]["result"]["result"];
    checks.expect(
        "a call committed by ref saves the reviewed times, whole minutes",
        exit == 0
            && times(&reviewed) == times(record)
            && times(record)
                .iter()
                .all(|at| at.is_some_and(|at| at.as_second() % 60 == 0)),
        format!("reviewed {reviewed} / saved {saved}"),
    );
    let (unreviewed, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": call,"request_key":call_plan["request_key"]}),
    )
    .await?;
    checks.expect(
        "a commit never fills a call's times itself",
        failed,
        &unreviewed,
    );
    let minutes = scratch.join("minutes.json");
    std::fs::write(
        &minutes,
        json!([{"key":"core.document.create","input":{
            "file_name":"minutes.txt",
            "content":"TWludXRlcw=="
        }}])
        .to_string(),
    )?;
    let (planned, _) = cli
        .json(&["plan", "--file", &minutes.to_string_lossy()])
        .await?;
    let file_ref = planned["ref"].as_str().unwrap_or_default().to_owned();
    let kept = std::fs::read_to_string(folder.join(&file_ref))?;
    checks.expect(
        "a saved plan keeps no file content",
        !kept.contains("TWludXRlcw=="),
        &kept,
    );
    let (unsent, exit) = cli.json(&["commit", &file_ref]).await?;
    checks.expect(
        "a commit without the unsaved content names it and keeps the plan",
        exit == 1
            && unsent["needed"] == json!(["step 1: content"])
            && folder.join(&file_ref).exists(),
        &unsent,
    );
    let (saved, exit) = cli
        .json(&["commit", &file_ref, "--file", &minutes.to_string_lossy()])
        .await?;
    checks.expect(
        "the command line attaches a file sent as content",
        exit == 0 && saved["results"].is_array(),
        &saved,
    );
    let (planned, _) = cli
        .json(&["plan", "--file", &minutes.to_string_lossy()])
        .await?;
    let refused_ref = planned["ref"].as_str().unwrap_or_default().to_owned();
    let other = scratch.join("other-minutes.json");
    std::fs::write(
        &other,
        std::fs::read_to_string(&minutes)?.replace("TWludXRlcw==", "T3RoZXI="),
    )?;
    let (refused, exit) = cli
        .json(&["commit", &refused_ref, "--file", &other.to_string_lossy()])
        .await?;
    checks.expect(
        "a refused commit writes nothing and removes its plan",
        exit == 1 && refused["code"] == "STALE_REF" && !folder.join(&refused_ref).exists(),
        &refused,
    );
    // A hosted app holds no token: the file travels in the tool call itself.
    let inline = |content: String| {
        json!([{"key":"core.document.create","input":{
            "source":"internal",
            "file_name":"minutes.txt",
            "content":content
        }}])
    };
    // 8 MiB of text, and one byte more of "a", as base64. The first line
    // matters: libmagic 5.46 takes a file of one repeated letter for a tape
    // image.
    let largest = inline(format!("TWludXRlczoK{}YWE=", "YWFh".repeat(2_796_199)));
    let (inline_plan, _) = mcp(&addr, &token, "plan", json!({"operations": largest})).await?;
    checks.expect(
        "an 8 MiB file plans from tool calls alone, without being echoed",
        inline_plan["valid"] == true && inline_plan["operations"][0]["input"]["content"].is_null(),
        &inline_plan["results"],
    );
    let (inline_saved, failed) = mcp(
        &addr,
        &token,
        "commit",
        json!({"operations": largest,"request_key":inline_plan["request_key"]}),
    )
    .await?;
    checks.expect("the inline file becomes a document", !failed, &inline_saved);
    let over = inline("YWFh".repeat(2_796_203));
    let (over_plan, _) = mcp(&addr, &token, "plan", json!({"operations": over})).await?;
    checks.expect(
        "one byte over 8 MiB is refused",
        over_plan["valid"] == false && over_plan.to_string().contains("at most 8 MiB"),
        &over_plan["results"],
    );
    let (bad_plan, _) = mcp(
        &addr,
        &token,
        "plan",
        json!({"operations": inline("not base64".into())}),
    )
    .await?;
    checks.expect(
        "invalid base64 is refused",
        bad_plan["valid"] == false && bad_plan.to_string().contains("not valid base64"),
        &bad_plan["results"],
    );
    let (status, unnamed) = post_bytes(&addr, Some(&token), "/mcp/uploads", bytes).await?;
    checks.expect(
        "an upload without a file name is an invalid request",
        status == 400 && unnamed["error"] == "invalid_request",
        &unnamed,
    );

    println!("== the 406 names the header it wants");
    {
        let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string();
        let mut stream = TcpStream::connect(&addr).await?;
        stream
            .write_all(
                format!(
                    "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let text = String::from_utf8_lossy(&raw);
        checks.expect(
            "a request without Accept is refused with the header to send",
            text.starts_with("HTTP/1.1 406")
                && text.contains("Accept: application/json, text/event-stream"),
            text,
        );
    }

    println!("== only a door");
    let connections = access.list_connections(db, &admin).await?;
    let client = db.get().await?;
    let ours = connections
        .iter()
        .find(|connection| connection.agent_id == "two doors: command line")
        .ok_or("the command line's connection is not listed")?;
    let rows = client
        .query(
            "SELECT endpoint, count(*) FROM base_integration_exchanges WHERE connection_id=$1 GROUP BY 1 ORDER BY 1",
            &[&ours.id.to_string()],
        )
        .await?;
    let endpoints: Vec<String> = rows.iter().map(|row| row.get::<_, String>(0)).collect();
    checks.expect(
        "every request of the command line reached the versioned API",
        !endpoints.is_empty()
            && endpoints
                .iter()
                .all(|endpoint| endpoint.starts_with("/api/v1/")),
        endpoints.join(", "),
    );
    let (text, _) = cli.text(&["search", "company"]).await;
    checks.expect(
        "the default output is TOON with next steps",
        text.contains("operations[")
            && text.contains("{key,kind,title}:")
            && text.contains("help["),
        &text,
    );
    let saved = std::fs::read_to_string(scratch.join("admin").join(format!(
        "{}.json",
        cli_hello["server_name"].as_str().unwrap_or_default()
    )))?;
    let saved: Value = serde_json::from_str(&saved)?;
    let secrets: Vec<&str> = ["access_token", "refresh_token"]
        .iter()
        .filter_map(|name| saved[*name].as_str())
        .collect();
    checks.expect(
        "no token in anything the command line printed",
        secrets.len() == 2 && secrets.iter().all(|secret| !cli.printed.contains(secret)),
        "a token was printed",
    );
    checks.expect(
        "the 2FA code given on standard input is not printed",
        !cli.printed.contains(CODE),
        "the code was printed",
    );

    println!("== a sign-in answer that is not one prints no credential");
    // A stand-in for a server that answers the token endpoint badly: first a
    // 200 that carries tokens but is not a whole token response, then a
    // refusal that repeats them. Neither may reach the output.
    const LEAK: &str = "LEAK-two-doors";
    let stub = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let stub_origin = format!("http://{}", stub.local_addr()?);
    tokio::spawn(async move {
        let bodies = [
            (
                "200 OK",
                json!({"access_token": format!("{LEAK}-access"), "refresh_token": format!("{LEAK}-refresh")}),
            ),
            (
                "400 Bad Request",
                json!({"error": "invalid_request", "access_token": format!("{LEAK}-access"), "refresh_token": format!("{LEAK}-refresh"), "id_token": format!("{LEAK}-id")}),
            ),
        ];
        for (status, body) in bodies {
            let Ok((mut stream, _)) = stub.accept().await else {
                return;
            };
            // The whole request: its head, then the body its length names.
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let Ok(read) = stream.read(&mut chunk).await else {
                    return;
                };
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                    if read == 0 {
                        break;
                    }
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|length| length.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if sent.len() >= length || read == 0 {
                    break;
                }
            }
            let body = body.to_string();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    // A saved sign-in whose access token has run out, so the next command refreshes.
    let stub_home = scratch.join("stub");
    let mut stub_cli = Cli {
        home: stub_home.clone(),
        printed: String::new(),
    };
    {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&stub_home)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let saved = json!({"origin": stub_origin, "server_name": "stub", "client_id": "bilibi-native", "sign_in": "stub", "access_token": null, "access_expires_at": 0, "refresh_token": "spent", "pending": null});
        std::io::Write::write_all(
            &mut options.open(stub_home.join("stub.json"))?,
            saved.to_string().as_bytes(),
        )?;
        std::io::Write::write_all(&mut options.open(stub_home.join("current"))?, b"stub")?;
    }
    let (malformed, exit_malformed) = stub_cli.json(&["hello"]).await?;
    let (refused, exit_refused) = stub_cli.json(&["hello"]).await?;
    checks.expect(
        "a token response that is not one is a plain protocol error",
        exit_malformed == 1 && malformed["code"] == "NOT_BILIBI",
        &malformed,
    );
    checks.expect(
        "a refusal that repeats tokens prints its code alone",
        exit_refused == 1 && refused["code"] == "INVALID_REQUEST",
        &refused,
    );
    checks.expect(
        "neither answer's tokens reach the output",
        !stub_cli.printed.contains(LEAK),
        "a token from a malformed answer was printed",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |path: &Path| std::fs::metadata(path).map(|meta| meta.permissions().mode() & 0o777);
        let folder = mode(&scratch.join("admin"))?;
        let file = mode(&scratch.join("admin").join(format!(
            "{}.json",
            cli_hello["server_name"].as_str().unwrap_or_default()
        )))?;
        checks.expect(
            "the saved sign-in is private to its owner",
            folder == 0o700 && file == 0o600,
            format!("folder {folder:o}, file {file:o}"),
        );
    }
    let (out, exit) = cli.text(&["logout"]).await;
    checks.expect(
        "logout forgets the saved sign-in",
        exit == 0 && out.contains("forgotten") && !scratch.join("admin").join("current").exists(),
        &out,
    );
    let _ = std::fs::remove_dir_all(&scratch);
    if checks.failures > 0 {
        return Err(format!("{} check(s) failed", checks.failures).into());
    }
    println!("two doors, one answer");
    Ok(())
}
