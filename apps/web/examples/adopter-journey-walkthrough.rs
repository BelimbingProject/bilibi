//! End-to-end adopter onboarding journey walkthrough (BelimbingProject/bilibi#1209).
//!
//! Starts from a fresh database with zero tenants or demo data, serves the real
//! `bilibi-web` HTTP application and background queue worker on a free local
//! port (`APP_ORIGIN`), and plays the real onboarding journey:
//!
//! 1. Provision a new tenant with an operating company and first owner.
//! 2. The first owner accepts their invitation, creates an onboarding role, and
//!    invites a second member with that role and **no desk**.
//! 3. The invited member accepts their invitation in headless Chromium (real
//!    browser session, zero desks).
//! 4. An AI client connects through OAuth discovery and the device grant
//!    targeting `/mcp`; the invited member approves the single code in the real
//!    browser and does nothing else (no desk, no review cards).
//! 5. Through real `/mcp` JSON-RPC calls, the AI searches for `"import"`, reads
//!    the import guide, and imports a messy companies sheet and a messy contacts
//!    sheet (with `null` cells, duplicates, bad rows, and an email collision
//!    between two different people), checking every `/mcp` reply stays below the
//!    configured byte ceiling.
//! 6. The deskless member opens `/imports` and the run detail page in the real
//!    browser.
//! 7. Assert only outcomes: expected records exist, contacts are linked to
//!    their companies, `/imports` shows the runs with zero browser console or
//!    page errors, the person did nothing but approve one code, and no `/mcp`
//!    reply exceeded the size cap.
//!
//! Environment: `BILIBI_DISPOSABLE_ADOPTER_JOURNEY=yes`, `DATABASE_URL`,
//! `WALKTHROUGH_CHROMIUM` (a sandbox-capable Chromium or Chrome), and
//! `BILIBI_MAIL_DIR` (a private folder for the development mailbox).
use bilibi_authz::{
    grants::{CreatedRole, Grants},
    roles::NewRole,
};
use bilibi_company::NewCompany;
use bilibi_database::{Error, Result};
use bilibi_mail::Mailbox;
use bilibi_queue::{Config as QueueConfig, Executor};
use bilibi_user::{InvitationInput, TenantOwnerTarget};
use serde_json::{json, Value};
use std::{os::unix::fs::DirBuilderExt, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    time::{sleep, timeout, Instant},
};

const TENANT_NAME: &str = "Northwind Logistics";
const OPERATING_COMPANY_NAME: &str = "Northwind Logistics Sdn Bhd";
const OPERATING_COMPANY_CODE: &str = "northwind";

const OWNER_EMAIL: &str = "owner@northwind.example.test";
const OWNER_PASSWORD: &str = "NorthwindOwner#2026";

const MEMBER_NAME: &str = "Mina Tan";
const MEMBER_EMAIL: &str = "mina.tan@northwind.example.test";
const MEMBER_PASSWORD: &str = "NorthwindMember#2026";

const AGENT_NAME: &str = "onboarding-assistant";
const COMPANIES_FILE: &str = "adopter-companies.csv";
const CONTACTS_FILE: &str = "adopter-contacts.csv";

/// Every `/mcp` JSON-RPC reply must stay strictly below this byte ceiling so a
/// bulk operation or discovery call never dumps an unbounded payload into an
/// AI context window.
const MAX_MCP_REPLY_BYTES: usize = 32_768;

const WAIT: Duration = Duration::from_secs(60);

struct Run {
    failures: u32,
}

impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("adopter-journey: {error:?}");
    Error::Internal
}

fn mailbox_dir() -> PathBuf {
    std::env::var("BILIBI_MAIL_DIR")
        .unwrap_or_else(|_| ".local/mailbox".into())
        .into()
}

async fn invitation_token(
    mailbox: &Mailbox,
    before: usize,
    origin: &str,
    recipient: &str,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let entries = mailbox.entries().map_err(internal)?;
        if entries.len() > before {
            for entry in entries {
                let wire = mailbox.read(&entry.id).map_err(internal)?;
                let message =
                    bilibi_mail::parse(wire.as_bytes(), &bilibi_mail::ParseLimits::default())
                        .map_err(internal)?;
                if !message.to.iter().any(|to| to.email == recipient) {
                    continue;
                }
                let text = message.text.ok_or(Error::Internal)?;
                let prefix = format!("{origin}/accept/");
                if let Some(token) = text
                    .lines()
                    .find_map(|line| line.strip_prefix(&prefix))
                    .map(str::trim)
                    .filter(|token| {
                        token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                {
                    return Ok(token.to_owned());
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(internal(format!(
                "timed out waiting for invitation email to {recipient}"
            )));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

// ---- minimal HTTP/1.1 client ------------------------------------------------

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn cookie(&self, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        self.headers.iter().find_map(|(k, v)| {
            if !k.eq_ignore_ascii_case("set-cookie") {
                return None;
            }
            let value = v.strip_prefix(&prefix)?;
            let token = value.split(';').next().unwrap_or_default();
            (!token.is_empty()).then(|| token.to_owned())
        })
    }

    fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.body).map_err(internal)
    }
}

fn decode_chunked(raw: &str) -> Result<String> {
    let mut rest = raw;
    let mut out = String::new();
    loop {
        let (size_line, after) = rest.split_once("\r\n").ok_or(Error::Internal)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(internal)?;
        if size == 0 {
            break;
        }
        if after.len() < size + 2 {
            return Err(Error::Internal);
        }
        out.push_str(&after[..size]);
        rest = &after[size + 2..];
    }
    Ok(out)
}

async fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<HttpReply> {
    let mut stream = TcpStream::connect(addr).await.map_err(internal)?;
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        request.push_str("\r\n");
    }
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(internal)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.map_err(internal)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| internal("HTTP reply missing header terminator"))?;
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| internal("HTTP reply missing status code"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        decode_chunked(payload)?
    } else {
        payload.to_owned()
    };
    Ok(HttpReply {
        status,
        headers,
        body,
    })
}

fn form_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

// ---- tracked MCP client -----------------------------------------------------

struct McpClient {
    addr: String,
    token: String,
    next_id: u64,
    calls: usize,
    max_reply_bytes: usize,
    max_reply_label: String,
    oversized: Vec<(String, usize)>,
}

impl McpClient {
    fn new(addr: String, token: String) -> Self {
        Self {
            addr,
            token,
            next_id: 0,
            calls: 0,
            max_reply_bytes: 0,
            max_reply_label: String::new(),
            oversized: Vec::new(),
        }
    }

    async fn rpc(
        &mut self,
        label: &str,
        method: &str,
        params: Value,
        authenticated: bool,
    ) -> Result<Value> {
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": method,
            "params": params,
        })
        .to_string();
        let auth = format!("Bearer {}", self.token);
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ];
        if authenticated {
            headers.push(("Authorization", auth.as_str()));
        }
        let reply = http_request(&self.addr, "POST", "/mcp", &headers, Some(&payload)).await?;
        let bytes = reply.body.len();
        self.calls += 1;
        if bytes > self.max_reply_bytes {
            self.max_reply_bytes = bytes;
            self.max_reply_label = label.to_owned();
        }
        if bytes > MAX_MCP_REPLY_BYTES {
            self.oversized.push((label.to_owned(), bytes));
        }
        if reply.status != 200 {
            return Err(internal(format!(
                "MCP {label} returned HTTP {}: {}",
                reply.status, reply.body
            )));
        }
        let parsed = reply.json()?;
        if let Some(error) = parsed.get("error") {
            return Err(internal(format!("MCP {label} JSON-RPC error: {error}")));
        }
        parsed
            .get("result")
            .cloned()
            .ok_or_else(|| internal(format!("MCP {label} missing result")))
    }

    async fn tool(&mut self, label: &str, name: &str, arguments: Value) -> Result<(Value, bool)> {
        let result = self
            .rpc(
                label,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                true,
            )
            .await?;
        Ok((
            result["structuredContent"].clone(),
            result["isError"] == json!(true),
        ))
    }

    async fn read_op(&mut self, key: &str, input: Value) -> Result<Value> {
        let (body, is_error) = self
            .tool(
                &format!("read:{key}"),
                "read",
                json!({ "key": key, "input": input }),
            )
            .await?;
        if is_error {
            return Err(internal(format!("MCP read {key} failed: {body}")));
        }
        Ok(body["result"].clone())
    }

    async fn plan_and_commit(&mut self, label: &str, key: &str, input: Value) -> Result<Value> {
        let operations = json!([{ "key": key, "input": input }]);
        let (plan, plan_err) = self
            .tool(
                &format!("plan:{label}"),
                "plan",
                json!({ "operations": operations }),
            )
            .await?;
        if plan_err || plan["valid"] != json!(true) {
            return Err(internal(format!("MCP plan {label} failed: {plan}")));
        }
        let (commit, commit_err) = self
            .tool(
                &format!("commit:{label}"),
                "commit",
                json!({ "operations": plan["operations"],"request_key":plan["request_key"] }),
            )
            .await?;
        if commit_err {
            return Err(internal(format!("MCP commit {label} failed: {commit}")));
        }
        if commit.get("review_id").is_some()
            || commit.get("error").and_then(Value::as_str) == Some("review_required")
        {
            return Err(internal(format!(
                "MCP commit {label} unexpectedly required a review card: {commit}"
            )));
        }
        Ok(commit["results"][0]["result"]["result"].clone())
    }

    async fn wait_for_import(&mut self, label: &str, run_id: i64) -> Result<Value> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            let run = self
                .read_op("base.bulk_data.import.get", json!({ "id": run_id }))
                .await?;
            let state = run["state"].as_str().unwrap_or("");
            if matches!(state, "completed" | "failed" | "cancelled") {
                return Ok(run);
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err(internal(format!(
            "import run {run_id} ({label}) did not finish in time"
        )))
    }
}

// ---- headless Chromium over private DevTools pipe ---------------------------

struct Browser {
    child: Child,
    tx: ChildStdin,
    rx: BufReader<ChildStdout>,
    profile: PathBuf,
    session: Option<String>,
    next: u64,
    console_errors: Vec<String>,
    page_errors: Vec<String>,
}

impl Browser {
    async fn launch(binary: &str) -> Result<Self> {
        // Chromium puts Unix sockets under TMPDIR, whose path must stay short.
        let profile =
            PathBuf::from("/tmp").join(format!("bilibi-adopter-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&profile).map_err(internal)?;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#)
            .arg(binary)
            .args([
                "--headless",
                "--remote-debugging-pipe",
                "--window-size=1280,900",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
                "--disable-sync",
                "--disable-dev-shm-usage",
                "--disable-gpu",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .env("TMPDIR", &profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(internal)?;
        let tx = child.stdin.take().ok_or(Error::Internal)?;
        let rx = BufReader::new(child.stdout.take().ok_or(Error::Internal)?);
        Ok(Self {
            child,
            tx,
            rx,
            profile,
            session: None,
            next: 0,
            console_errors: Vec::new(),
            page_errors: Vec::new(),
        })
    }

    fn record_event(&mut self, event: &Value) {
        let Some(method) = event.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = &event["params"];
        match method {
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let text = details["exception"]["description"]
                    .as_str()
                    .or_else(|| details["text"].as_str())
                    .unwrap_or("uncaught page exception");
                self.page_errors.push(text.to_owned());
            }
            "Runtime.consoleAPICalled" if params["type"].as_str() == Some("error") => {
                let text = params["args"]
                    .as_array()
                    .map(|args| {
                        args.iter()
                            .filter_map(|arg| {
                                arg["value"]
                                    .as_str()
                                    .or_else(|| arg["description"].as_str())
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_else(|| "console.error".into());
                self.console_errors.push(text);
            }
            "Log.entryAdded" if params["entry"]["level"].as_str() == Some("error") => {
                let text = params["entry"]["text"]
                    .as_str()
                    .unwrap_or("browser log error");
                self.console_errors.push(text.to_owned());
            }
            _ => {}
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let mut message = json!({ "id": self.next, "method": method, "params": params });
        if let Some(session) = &self.session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        self.tx.write_all(&bytes).await.map_err(internal)?;
        loop {
            let mut reply = Vec::new();
            let read = timeout(WAIT, self.rx.read_until(0, &mut reply))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            if read == 0 {
                eprintln!("adopter-journey: Chromium closed its pipe during {method}");
                return Err(Error::Internal);
            }
            reply.pop();
            let reply: Value = serde_json::from_slice(&reply).map_err(internal)?;
            if reply.get("id").is_none() {
                self.record_event(&reply);
                continue;
            }
            if reply["id"].as_u64() != Some(self.next) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(internal((method, error)));
            }
            return Ok(reply["result"].clone());
        }
    }

    async fn open_page(&mut self) -> Result<()> {
        let target = self
            .call("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let attached = self
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target["targetId"], "flatten": true }),
            )
            .await?;
        self.session = Some(
            attached["sessionId"]
                .as_str()
                .ok_or(Error::Internal)?
                .to_owned(),
        );
        self.call("Runtime.enable", json!({})).await?;
        self.call("Log.enable", json!({})).await?;
        self.call(
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
        )
        .await?;
        Ok(())
    }

    async fn go(&mut self, url: &str) -> Result<()> {
        self.read("window.__adopterLeaving = true").await;
        self.call("Page.navigate", json!({ "url": url })).await?;
        self.until(
            url,
            "!window.__adopterLeaving && document.readyState === 'complete'",
        )
        .await
    }

    async fn read(&mut self, expression: &str) -> Value {
        match self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await
        {
            Ok(reply) if reply.get("exceptionDetails").is_none() => {
                reply["result"]["value"].clone()
            }
            _ => Value::Null,
        }
    }

    async fn until(&mut self, what: &str, expression: &str) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self.read(expression).await == json!(true) {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        let at = self.read("location.href").await;
        println!("FAIL  waited for {what}: not seen at {at}");
        Err(Error::Internal)
    }

    async fn close(mut self) -> Vec<String> {
        self.session = None;
        let _ = self.call("Browser.close", json!({})).await;
        if timeout(Duration::from_secs(10), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        let mut left = processes_of(&self.profile);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !left.is_empty() && Instant::now() < deadline {
            sleep(Duration::from_millis(100)).await;
            left = processes_of(&self.profile);
        }
        for pid in &left {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", pid])
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.profile);
        left
    }
}

fn processes_of(profile: &std::path::Path) -> Vec<String> {
    let needle = profile.display().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().into_string().ok()?;
            let line = std::fs::read(entry.path().join("cmdline")).ok()?;
            String::from_utf8_lossy(&line)
                .contains(&needle)
                .then_some(pid)
        })
        .collect()
}

// ---- journey orchestration --------------------------------------------------

struct JourneyContext<'a> {
    addr: &'a str,
    origin: &'a str,
    member_token: &'a str,
    tenant_id: i64,
    member_user_id: i64,
}

async fn run_journey(
    browser: &mut Browser,
    db: &mut bilibi_database::Db,
    run: &mut Run,
    ctx: &JourneyContext<'_>,
) -> Result<()> {
    browser.open_page().await?;

    println!("== 3. Invited member accepts invitation in the real browser (no desk)");
    browser
        .go(&format!("{}/accept/{}", ctx.origin, ctx.member_token))
        .await?;
    browser
        .until(
            "invitation acceptance form",
            "!!document.querySelector('#invitation-form input[name=\"invitation[password]\"]')",
        )
        .await?;
    browser
        .read(&format!(
            "(() => {{\
                const pw = document.querySelector('#invitation-form input[name=\"invitation[password]\"]');\
                const confirm = document.querySelector('#invitation-form input[name=\"invitation[password_confirmation]\"]');\
                pw.value = {pw:?};\
                confirm.value = {pw:?};\
                document.querySelector('#invitation-submit').click();\
            }})()",
            pw = MEMBER_PASSWORD,
        ))
        .await;
    browser
        .until(
            "signed-in dashboard after accepting invite",
            "location.pathname === '/dashboard' && document.readyState === 'complete'",
        )
        .await?;

    // Leave `/dashboard` before revoking the initial session so no background
    // shell request races with the session reset and logs a spurious 401.
    browser.go("about:blank").await?;

    // Clear the invited member's desk (as on accounts without a desk, matching
    // `universal-import-walkthrough.rs`) so they sign in and run the entire
    // AI Connect + import journey with a role and NO desk (`user_desks = 0`).
    {
        let client = db.get().await?;
        let member_person_id: Option<i64> = client
            .query_one(
                "SELECT person_id FROM users WHERE tenant_id = $1 AND id = $2",
                &[&ctx.tenant_id, &ctx.member_user_id],
            )
            .await?
            .get(0);
        if let Some(person_id) = member_person_id {
            client
                .execute(
                    "DELETE FROM user_desks WHERE tenant_id = $1 AND person_id = $2",
                    &[&ctx.tenant_id, &person_id],
                )
                .await?;
        }
        client
            .execute(
                "UPDATE users SET last_desk_id = NULL WHERE tenant_id = $1 AND id = $2",
                &[&ctx.tenant_id, &ctx.member_user_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM sessions WHERE user_id = $1",
                &[&ctx.member_user_id],
            )
            .await?;
    }
    db.release();

    // Sign back in via the real browser as the deskless member (confirming no
    // choose-a-desk wall blocks a member who has a role and no desk).
    browser.go(&format!("{}/login", ctx.origin)).await?;
    browser
        .until("sign-in form", "!!document.querySelector('#login-form')")
        .await?;
    browser
        .read(&format!(
            "(() => {{\
                document.querySelector('#login-form input[type=email]').value = {email:?};\
                document.querySelector('#login-form input[type=password]').value = {pw:?};\
                document.querySelector('#login-submit').click();\
            }})()",
            email = MEMBER_EMAIL,
            pw = MEMBER_PASSWORD,
        ))
        .await;
    browser
        .until(
            "signed-in dashboard for deskless member",
            "location.pathname === '/dashboard' && document.readyState === 'complete'",
        )
        .await?;

    println!("== 4. External AI app connects via OAuth discovery + /mcp device flow with one browser approval");
    let prm = http_request(
        ctx.addr,
        "GET",
        "/.well-known/oauth-protected-resource/mcp",
        &[],
        None,
    )
    .await?;
    let prm_json = prm.json()?;
    let mcp_resource = prm_json["resource"]
        .as_str()
        .ok_or_else(|| internal("protected resource metadata missing resource"))?
        .to_owned();
    let expected_resource = format!("{}/mcp", ctx.origin);
    run.expect(
        "protected resource metadata names /mcp",
        prm.status == 200 && mcp_resource == expected_resource,
        format!("status={} resource={mcp_resource}", prm.status),
    );

    let as_meta = http_request(
        ctx.addr,
        "GET",
        "/.well-known/oauth-authorization-server",
        &[],
        None,
    )
    .await?;
    let as_json = as_meta.json()?;
    let device_endpoint = as_json["device_authorization_endpoint"]
        .as_str()
        .and_then(|u| u.strip_prefix(ctx.origin))
        .ok_or_else(|| internal("discovery missing device_authorization_endpoint"))?
        .to_owned();
    let token_endpoint = as_json["token_endpoint"]
        .as_str()
        .and_then(|u| u.strip_prefix(ctx.origin))
        .ok_or_else(|| internal("discovery missing token_endpoint"))?
        .to_owned();

    let device_form = format!(
        "client_id={}&agent_id={}&resource={}",
        form_encode(bilibi_agent::CLIENT_ID),
        form_encode(AGENT_NAME),
        form_encode(&mcp_resource),
    );
    let device_reply = http_request(
        ctx.addr,
        "POST",
        &device_endpoint,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&device_form),
    )
    .await?;
    if device_reply.status != 200 {
        return Err(internal(format!(
            "device authorization failed: HTTP {} {}",
            device_reply.status, device_reply.body
        )));
    }
    let device_json = device_reply.json()?;
    let device_code = device_json["device_code"]
        .as_str()
        .ok_or_else(|| internal("missing device_code"))?
        .to_owned();
    let verification_uri = device_json["verification_uri_complete"]
        .as_str()
        .ok_or_else(|| internal("missing verification_uri_complete"))?
        .to_owned();

    // The ONLY action the invited member performs: open the device link and click Approve.
    browser.go(&verification_uri).await?;
    browser
        .until(
            "device approval button",
            "!!document.querySelector('#device-approval-form #device-approve')",
        )
        .await?;
    browser
        .read("document.querySelector('#device-approve').click()")
        .await;
    browser
        .until(
            "device approval confirmation",
            "!!document.querySelector('#device-completed') && document.body.innerText.includes('Connection approved')",
        )
        .await?;

    let token_form = format!(
        "grant_type={}&client_id={}&device_code={}",
        form_encode(bilibi_agent::DEVICE_GRANT),
        form_encode(bilibi_agent::CLIENT_ID),
        form_encode(&device_code),
    );
    let token_reply = http_request(
        ctx.addr,
        "POST",
        &token_endpoint,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&token_form),
    )
    .await?;
    if token_reply.status != 200 {
        return Err(internal(format!(
            "token exchange failed: HTTP {} {}",
            token_reply.status, token_reply.body
        )));
    }
    let access_token = token_reply.json()?["access_token"]
        .as_str()
        .ok_or_else(|| internal("token reply missing access_token"))?
        .to_owned();

    println!("== 5. AI connects to /mcp and imports messy companies + contacts sheets");
    let mut mcp = McpClient::new(ctx.addr.to_owned(), access_token);

    let _init = mcp
        .rpc(
            "initialize",
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": AGENT_NAME, "version": "1.0" },
            }),
            false,
        )
        .await?;
    let _tools = mcp
        .rpc("tools/list", "tools/list", json!({}), false)
        .await?;

    let (hello, hello_err) = mcp.tool("hello", "hello", json!({})).await?;
    if hello_err {
        return Err(internal(format!("MCP hello failed: {hello}")));
    }

    let (search_hits, search_err) = mcp
        .tool("search:import", "search", json!({ "query": "import" }))
        .await?;
    if search_err {
        return Err(internal(format!(
            "MCP search(import) failed: {search_hits}"
        )));
    }
    let top_hit = &search_hits["result"][0];
    run.expect(
        "searching 'import' over /mcp ranks the bulk_data guide #1",
        top_hit["type"] == json!("guide") && top_hit["key"] == json!("base.bulk_data"),
        format!("top hit = {top_hit}"),
    );

    let (_guide, guide_err) = mcp
        .tool(
            "guide:base.bulk_data",
            "guide",
            json!({ "key": "base.bulk_data" }),
        )
        .await?;
    if guide_err {
        return Err(internal("MCP guide(base.bulk_data) failed"));
    }

    let _types = mcp.read_op("base.bulk_data.types", json!({})).await?;
    let _co_schema = mcp
        .read_op(
            "base.bulk_data.schema",
            json!({ "record_type": "core.company.create" }),
        )
        .await?;
    let _ct_schema = mcp
        .read_op(
            "base.bulk_data.schema",
            json!({ "record_type": "core/person.contacts" }),
        )
        .await?;

    // Messy companies sheet: 3 clean companies (including null optional cells),
    // 1 duplicate registration number, 2 bad rows (missing name, invalid email).
    let company_load = mcp
        .plan_and_commit(
            "import.load:companies",
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.company.create",
                "file_name": COMPANIES_FILE,
                "duplicates": "skip",
                "columns": ["name", "registration_number", "email", "phone"],
                "rows": [
                    ["Acme Supply Sdn Bhd", "202001001111", "sales@acmesupply.example.test", "+60312345678"],
                    ["Harbor Hardware Pte Ltd", "201902002222", null, null],
                    ["Sunrise Foods Trading", "202103003333", "hello@sunrisefoods.example.test", null],
                    ["ACME SUPPLY SDN. BHD.", "202001001111", "dup@acmesupply.example.test", null],
                    [null, "202204004444", "noname@bad.example.test", null],
                    ["Broken Email Co", "202305005555", "not-an-email", null],
                ]
            }),
        )
        .await?;
    let company_run_id = company_load["id"]
        .as_i64()
        .ok_or_else(|| internal(format!("company import missing id: {company_load}")))?;
    let company_done = mcp.wait_for_import("companies", company_run_id).await?;
    let _company_err_rows = mcp
        .read_op(
            "base.bulk_data.import.rows",
            json!({ "id": company_run_id, "outcome": "error" }),
        )
        .await?;
    println!(
        "  companies import run {company_run_id}: state={} create={} skip={} error={}",
        company_done["state"],
        company_done["result"]["create"],
        company_done["result"]["skip"],
        company_done["result"]["error"]
    );

    // Messy contacts sheet: 3 clean contacts linked by registration number and
    // company name (with null optional cells), 1 exact duplicate, 1 email
    // collision with a different person, 1 invalid email, 1 unknown company.
    let contact_load = mcp
        .plan_and_commit(
            "import.load:contacts",
            "base.bulk_data.import.load",
            json!({
                "record_type": "core/person.contacts",
                "file_name": CONTACTS_FILE,
                "duplicates": "skip",
                "columns": ["name", "email", "phone", "company"],
                "rows": [
                    ["Rajan Pillai", "rajan@acmesupply.example.test", "+60123450001", "202001001111"],
                    ["Siti Aminah", "siti@harborhardware.example.test", null, "Harbor Hardware Pte Ltd"],
                    ["Kenji Sato", "kenji@sunrisefoods.example.test", "+60123450003", "202103003333"],
                    ["Rajan Pillai", "rajan@acmesupply.example.test", "+60123450001", "202001001111"],
                    ["Daniel Lim", "siti@harborhardware.example.test", null, "Harbor Hardware Pte Ltd"],
                    ["Bad Contact", "not-a-valid-email", null, "Acme Supply Sdn Bhd"],
                    ["Unlinked Contact", "unlinked@nowhere.example.test", null, "Nonexistent Corp 999"],
                ]
            }),
        )
        .await?;
    let contact_run_id = contact_load["id"]
        .as_i64()
        .ok_or_else(|| internal(format!("contact import missing id: {contact_load}")))?;
    let contact_done = mcp.wait_for_import("contacts", contact_run_id).await?;
    let _contact_rows = mcp
        .read_op(
            "base.bulk_data.import.rows",
            json!({ "id": contact_run_id }),
        )
        .await?;
    println!(
        "  contacts import run {contact_run_id}: state={} create={} skip={} error={}",
        contact_done["state"],
        contact_done["result"]["create"],
        contact_done["result"]["skip"],
        contact_done["result"]["error"]
    );

    println!("== 6. Deskless member opens /imports and run detail in the real browser");
    browser.go(&format!("{}/imports", ctx.origin)).await?;
    browser
        .until(
            "import history list showing both runs",
            &format!(
                "!!document.querySelector('#imports') && !!document.querySelector('#imports-{company_run_id}') && !!document.querySelector('#imports-{contact_run_id}')"
            ),
        )
        .await?;
    let history_text = browser
        .read("document.querySelector('#imports')?.innerText ?? ''")
        .await;
    let history_shows_runs = history_text
        .as_str()
        .is_some_and(|text| text.contains(COMPANIES_FILE) && text.contains(CONTACTS_FILE));

    browser
        .go(&format!("{}/imports/{contact_run_id}", ctx.origin))
        .await?;
    browser
        .until(
            "import run detail rows",
            "!!document.querySelector('#import-rows') && document.body.innerText.includes('Rajan Pillai')",
        )
        .await?;
    let detail_text = browser
        .read("document.querySelector('#import-rows')?.innerText ?? ''")
        .await;
    let detail_shows_outcomes = detail_text
        .as_str()
        .is_some_and(|text| text.contains("Rajan Pillai") && text.contains("Daniel Lim"));

    println!("== 7. Outcome assertions");
    let client = db.get().await?;

    // Outcome 1: expected companies and contacts exist, bad/duplicate rows did not corrupt good rows.
    let companies: Vec<String> = client
        .query(
            "SELECT name FROM companies WHERE tenant_id = $1 ORDER BY name",
            &[&ctx.tenant_id],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let expected_companies = vec![
        "Acme Supply Sdn Bhd".to_owned(),
        "Harbor Hardware Pte Ltd".to_owned(),
        OPERATING_COMPANY_NAME.to_owned(),
        "Sunrise Foods Trading".to_owned(),
    ];
    run.expect(
        "the expected companies exist (no duplicates or bad rows saved)",
        companies == expected_companies,
        format!("{companies:?}"),
    );

    let contacts: Vec<(String, Option<String>)> = client
        .query(
            "SELECT p.name, p.email
             FROM persons p
             WHERE p.tenant_id = $1
               AND NOT EXISTS (
                 SELECT 1 FROM users u
                 WHERE u.tenant_id = p.tenant_id AND u.person_id = p.id
               )
             ORDER BY p.name",
            &[&ctx.tenant_id],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let expected_contacts = vec![
        (
            "Kenji Sato".to_owned(),
            Some("kenji@sunrisefoods.example.test".to_owned()),
        ),
        (
            "Rajan Pillai".to_owned(),
            Some("rajan@acmesupply.example.test".to_owned()),
        ),
        (
            "Siti Aminah".to_owned(),
            Some("siti@harborhardware.example.test".to_owned()),
        ),
    ];
    run.expect(
        "the expected contacts exist (duplicates, email collisions, and bad rows rejected)",
        contacts == expected_contacts,
        format!("{contacts:?}"),
    );

    // Outcome 2: imported contacts are linked to their exact companies.
    let links: Vec<(String, String)> = client
        .query(
            "SELECT p.name, c.name
             FROM person_affiliations a
             JOIN persons p ON p.tenant_id = a.tenant_id AND p.id = a.person_id
             JOIN companies c ON c.tenant_id = a.tenant_id AND c.id = a.organisation_id
             WHERE a.tenant_id = $1
               AND a.unlinked_at IS NULL
               AND p.email IN (
                 'rajan@acmesupply.example.test',
                 'siti@harborhardware.example.test',
                 'kenji@sunrisefoods.example.test'
               )
             ORDER BY p.name",
            &[&ctx.tenant_id],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let expected_links = vec![
        ("Kenji Sato".to_owned(), "Sunrise Foods Trading".to_owned()),
        ("Rajan Pillai".to_owned(), "Acme Supply Sdn Bhd".to_owned()),
        (
            "Siti Aminah".to_owned(),
            "Harbor Hardware Pte Ltd".to_owned(),
        ),
    ];
    run.expect(
        "every imported contact is linked to its company",
        links == expected_links,
        format!("{links:?}"),
    );

    // Outcome 3: history page shows the runs cleanly in the real browser.
    run.expect(
        "the /imports history page and run detail show both runs in the browser",
        history_shows_runs && detail_shows_outcomes,
        format!("history={history_shows_runs} detail={detail_shows_outcomes}"),
    );
    run.expect(
        "the browser saw zero console errors and zero uncaught page errors",
        browser.console_errors.is_empty() && browser.page_errors.is_empty(),
        format!(
            "console_errors={:?} page_errors={:?}",
            browser.console_errors, browser.page_errors
        ),
    );

    // Outcome 4: the person did nothing but approve one code (no desk, no review cards, one connection).
    let member_desks: i64 = client
        .query_one(
            "SELECT count(*)
             FROM user_desks d
             JOIN users u ON u.tenant_id = d.tenant_id AND u.person_id = d.person_id
             WHERE u.tenant_id = $1 AND u.id = $2",
            &[&ctx.tenant_id, &ctx.member_user_id],
        )
        .await?
        .get(0);
    let review_cards: i64 = client
        .query_one(
            "SELECT count(*) FROM base_agent_api_reviews WHERE tenant_id = $1",
            &[&ctx.tenant_id],
        )
        .await?
        .get(0);
    let member_connections: i64 = client
        .query_one(
            "SELECT count(*) FROM core_agent_connections WHERE tenant_id = $1 AND user_id = $2",
            &[&ctx.tenant_id, &ctx.member_user_id],
        )
        .await?
        .get(0);
    run.expect(
        "the invited member did nothing but approve one code (0 desks, 0 review cards, 1 connection)",
        member_desks == 0 && review_cards == 0 && member_connections == 1,
        format!(
            "desks={member_desks} review_cards={review_cards} connections={member_connections}"
        ),
    );

    // Outcome 5: every single /mcp reply stayed under the byte ceiling.
    run.expect(
        &format!(
            "every /mcp reply stayed under {MAX_MCP_REPLY_BYTES} bytes across {} calls",
            mcp.calls
        ),
        mcp.oversized.is_empty() && mcp.max_reply_bytes <= MAX_MCP_REPLY_BYTES,
        format!(
            "max={} bytes ({}) oversized={:?}",
            mcp.max_reply_bytes, mcp.max_reply_label, mcp.oversized
        ),
    );

    db.release();
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let started = Instant::now();
    if std::env::var("BILIBI_DISPOSABLE_ADOPTER_JOURNEY").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_ADOPTER_JOURNEY=yes: this runs on a fresh disposable DATABASE_URL."
        );
        return Err(Error::Invalid);
    }
    let chromium = std::env::var("WALKTHROUGH_CHROMIUM")
        .ok()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            eprintln!("Set WALKTHROUGH_CHROMIUM to a sandbox-capable Chromium or Chrome.");
            Error::Invalid
        })?;

    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;

    // Ensure migrations are present (idempotent on a `seed`-prepared DB, and
    // also works directly on a completely empty DB).
    bilibi_web::migrate(db).await?;
    db.release();

    // Ensure local artifacts directory exists for bulk import source staging.
    let artifacts_root = std::env::current_dir()
        .map_err(internal)?
        .join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&artifacts_root)
        .map_err(internal)?;

    // Bind the real web host to a free local port and match APP_ORIGIN exactly.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let origin = format!("http://{addr}");
    std::env::set_var("APP_ORIGIN", &origin);

    let app = bilibi_web::App::new_server(&pool, &origin)?;
    // Apply production reference seeds with the single App instance (idempotent
    // when run under `scripts/run-walkthroughs.sh` with `seed` prepare).
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    db.release();

    // Confirm the database is genuinely fresh (no tenants or demo records).
    let existing_tenants: i64 = db
        .get()
        .await?
        .query_one("SELECT count(*) FROM tenants", &[])
        .await?
        .get(0);
    db.release();
    if existing_tenants != 0 {
        return Err(internal(format!(
            "expected a fresh database with 0 tenants, found {existing_tenants}"
        )));
    }

    if !app.secure_origin(db).await? {
        return Err(internal(
            "APP_ORIGIN was rejected; ensure BILIBI_ENV=development was seeded",
        ));
    }
    db.release();

    let (stop, mut stop_rx) = watch::channel(false);
    let executor = Executor::from_services(
        &app.services,
        &pool,
        QueueConfig {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(300),
        },
    )?;
    let worker_handle = tokio::spawn(executor.run(stop_rx.clone()));
    let app_for_server = app.clone();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app_for_server)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.wait_for(|stopped| *stopped).await;
        })
        .await;
    });

    println!("== 1. Provision fresh tenant and first owner");
    let mailbox = Mailbox::new(mailbox_dir(), 100);
    let before_owner_mail = mailbox.entries().map(|e| e.len()).unwrap_or(0);
    let company = NewCompany {
        name: OPERATING_COMPANY_NAME.into(),
        code: Some(OPERATING_COMPANY_CODE.into()),
        ..NewCompany::default()
    };
    let (tenant_id, _owner_invite) = app
        .user
        .provision_tenant_owner(
            db,
            TenantOwnerTarget::Create {
                name: TENANT_NAME,
                company: &company,
            },
            OWNER_EMAIL,
        )
        .await
        .map_err(internal)?;
    let owner_token = invitation_token(&mailbox, before_owner_mail, &origin, OWNER_EMAIL).await?;
    db.release();

    // First owner accepts their invitation through the real HTTP endpoint.
    let owner_accept = http_request(
        &addr,
        "POST",
        &format!("/accept/{owner_token}"),
        &[
            ("Origin", origin.as_str()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(&format!(
            "invitation%5Bpassword%5D={}&invitation%5Bpassword_confirmation%5D={}",
            form_encode(OWNER_PASSWORD),
            form_encode(OWNER_PASSWORD),
        )),
    )
    .await?;
    let owner_session = owner_accept
        .cookie("__Host-bilibi_session")
        .filter(|_| {
            owner_accept.status == 303 && owner_accept.header("location") == Some("/dashboard")
        })
        .ok_or_else(|| {
            internal(format!(
                "owner invitation acceptance failed: HTTP {} location={:?}",
                owner_accept.status,
                owner_accept.header("location")
            ))
        })?;
    let owner_scope = app.security.guard(db, &owner_session).await?;

    println!("== 2. First owner creates an onboarding role and invites a deskless member");
    let operating_company_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT company_id FROM tenant_primary_companies WHERE tenant_id = $1",
            &[&tenant_id],
        )
        .await?
        .get(0);
    db.release();
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let role_caps: Vec<String> = [
        "admin.company.list",
        "admin.company.view",
        "admin.company.create",
        "admin.company.update",
        bilibi_company::TENANT_WIDE,
        "admin.person.list",
        "admin.person.view",
        "admin.person.create",
        "admin.person.update",
        "admin.person.import",
        "admin.affiliation.list",
        "admin.affiliation.view",
        "admin.affiliation.create",
        "admin.affiliation.update",
        "admin.affiliation.import",
        "admin.import.view",
        "admin.import.create",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let role_id = match grants
        .create_role_with_capabilities(
            db,
            &owner_scope,
            &NewRole {
                company_id: Some(operating_company_id),
                name: "Onboarding Operations".into(),
                code: "onboarding_ops".into(),
                description: "Can import companies and contacts and inspect import history.".into(),
            },
            &role_caps,
        )
        .await?
    {
        CreatedRole::Created(id) => id,
        CreatedRole::Refused(errors) => {
            return Err(internal(format!("role creation refused: {errors:?}")));
        }
    };

    let before_member_mail = mailbox.entries().map(|e| e.len()).unwrap_or(0);
    let invited = app
        .user
        .invite_member(
            db,
            &owner_scope,
            &InvitationInput {
                name: MEMBER_NAME.into(),
                email: MEMBER_EMAIL.into(),
                roles: vec![role_id],
                companies: Vec::new(),
            },
        )
        .await
        .map_err(internal)?;
    let member_token =
        invitation_token(&mailbox, before_member_mail, &origin, MEMBER_EMAIL).await?;
    let member_user_id = invited.user;
    db.release();

    let ctx = JourneyContext {
        addr: &addr,
        origin: &origin,
        member_token: &member_token,
        tenant_id,
        member_user_id,
    };

    let mut run = Run { failures: 0 };
    let mut browser = Browser::launch(&chromium).await?;
    let journey = run_journey(&mut browser, db, &mut run, &ctx).await;
    let left = browser.close().await;
    run.expect(
        "no browser process is left behind",
        left.is_empty(),
        format!("{} left", left.len()),
    );

    let _ = stop.send(true);
    let _ = server_handle.await;
    let _ = worker_handle.await;

    journey?;
    if run.failures > 0 {
        eprintln!("adopter-journey: {} check(s) failed", run.failures);
        return Err(Error::Internal);
    }
    println!(
        "all adopter onboarding journey checks passed in {:.2}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
