//! End-to-end walkthrough proving AI Connect completed writes return verified
//! Bilibi page links (`path`, `url`, `links`, and unprompted `next` / text
//! instructions), omit pages the user cannot open, and open in the browser.
//!
//! Environment: BILIBI_DISPOSABLE_AI_CONNECT_WHERE_TO_SEE=yes and DATABASE_URL.
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_core::agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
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

/// Walkthrough-only write that answers with the path it was given and no
/// result page of its own, so the returned path is the only link candidate.
struct ReturnedPath;

impl WriteHandler for ReturnedPath {
    fn owner(&self) -> &'static str {
        "base/agent_api"
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let path = input["path"].as_str().ok_or(Error::Invalid)?;
            Ok(json!({"path": path}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let path = input["path"].as_str().ok_or(Error::Invalid)?.to_owned();
            let tenant = scope.tenant();
            let result = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        // A harmless real write, so the step has the audit row
                        // every write must have; the path stays in the answer.
                        let value = path.len() as i64 % 101;
                        let after = json!({"path": path});
                        sql.execute(
                            "INSERT INTO base_agent_api_reference(tenant_id,value,version) VALUES($1,$2,1) ON CONFLICT(tenant_id) DO UPDATE SET value=excluded.value,version=base_agent_api_reference.version+1",
                            &[&tenant, &value],
                        )
                        .await?;
                        Ok((
                            after.clone(),
                            vec![Change {
                                kind: "base/agent_api.reference".into(),
                                id: tenant,
                                old: Value::Null,
                                new: after,
                            }],
                        ))
                    })
                })
                .await?;
            Ok(result.into())
        })
    }
}

fn returned_path_schema() -> Value {
    json!({"type":"object","required":["path"],"properties":{"path":{"type":"string","description":"Required. A path this write answers with."}}})
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "agent-api.walkthrough-returned-path",
        Provenance { module: "base/agent_api", source: file!(), line: line!() },
        &Definitions {
            operations: &[Operation {
                key: "base.agent_api.walkthrough.returned_path",
                title: "Walkthrough: answer with a path",
                summary: "Walkthrough-only write that returns a path and declares no result page",
                keywords: &["walkthrough", "path", "link"],
                capability: "admin.person.create",
                input: returned_path_schema,
                output: || json!({"type":"object"}),
                handler: Handler::SafeWrite(&ReturnedPath),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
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

async fn planned_call(
    addr: &str,
    auth: &str,
    method: &str,
    mut params: Value,
) -> Result<HttpReply> {
    let plan = mcp_call(
        addr,
        auth,
        method,
        json!({"name":"plan","arguments":{"operations":params["arguments"]["operations"]}}),
    )
    .await?
    .json();
    params["arguments"]["request_key"] = plan["result"]["structuredContent"]["request_key"].clone();
    mcp_call(addr, auth, method, params).await
}

async fn mcp_call(addr: &str, auth: &str, method: &str, params: Value) -> Result<HttpReply> {
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))
    .map_err(internal)?;
    send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &body,
    )
    .await
}

async fn connect_device(
    db: &mut Db,
    grants: &AgentAccess,
    actor: &Scope,
    label: &str,
    mcp_resource: &str,
) -> Result<(i64, String)> {
    let start = grants
        .start_device_for(db, CLIENT_ID, Some(label), Some(mcp_resource), mcp_resource)
        .await
        .map_err(internal)?;
    grants
        .decide(db, actor, &start.user_code, Decision::Approve)
        .await
        .map_err(internal)?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = grants
        .exchange(db, CLIENT_ID, &start.device_code)
        .await
        .map_err(internal)?;
    let id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT max(id) FROM core_agent_connections WHERE agent_id=$1",
            &[&label],
        )
        .await?
        .get(0);
    Ok((id, tokens.access_token))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_AI_CONNECT_WHERE_TO_SEE").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_AI_CONNECT_WHERE_TO_SEE=yes: this writes to the database it is given.");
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
    let authz_grants = std::sync::Arc::new(());
    let server_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(server_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let session_raw = "1111111111111111111111111111111a";
    let session_id = bilibi_base::session::session_id(session_raw);
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,'csrf-wt',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
                &[&session_id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'admin.person.create',true),(1,1,'admin.person.view',true),(1,1,'admin.person.list',true),(1,1,'base.records.view',true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
                &[],
            )
            .await?;
    }
    let browser_admin = {
        let client = db.get().await?;
        sessions.check(&**client, session_raw).await?
    };

    let mcp_resource = format!("{origin}/mcp");
    let (conn_id, token) =
        connect_device(db, &grants, &browser_admin, "WhereToSeeBot", &mcp_resource).await?;
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE core_agent_connections SET enabled_session_id=$1, permission_level='skip_review' WHERE id=$2",
                &[&session_id, &conn_id],
            )
            .await?;
    }

    let auth = format!("Bearer {token}");
    let cookie = format!("{}={session_raw}", bilibi_web::STAFF_COOKIE);
    let mut run = Run { failures: 0 };

    // 1. MCP initialize & setup prompt include unprompted link instructions.
    let init = mcp_call(
        &addr,
        &auth,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "wt", "version": "1"}}),
    )
    .await?;
    let init_json = init.json();
    let instructions = init_json["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    run.check(
        "MCP initialize instructions require sharing completed-work links without waiting to be asked",
        instructions.contains("without waiting to be asked") && instructions.contains("`links`"),
        instructions,
    );

    let _ = authz_grants;
    let setup_page = send_http(
        &addr,
        "GET",
        "/settings/ai-connections",
        &[("Cookie", &cookie)],
        &[],
    )
    .await?;
    run.check(
        "AI Connect page setup prompt tells the AI to share completed-work links without waiting to be asked",
        setup_page.status == 200 && setup_page.body.contains("without waiting to be asked"),
        format!("status={}", setup_page.status),
    );

    // 2. Direct MCP commit (core.person.create) -> returns path, url, links, next & text block, and opens in browser.
    // `kind` is required and declares the default "human", so an app may leave it out of every call.
    let person_ops = json!([{"key": "core.person.create", "input": {"name": "Ada Walkthrough", "email": "ada.wt@example.test"}}]);
    let plan = mcp_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name":"plan","arguments":{"operations":person_ops}}),
    )
    .await?
    .json();
    run.check(
        "A plan fills a required field the app left out with its declared default",
        plan["result"]["structuredContent"]["valid"] == true
            && plan["result"]["structuredContent"]["operations"][0]["input"]["kind"] == "human",
        format!("plan={}", plan["result"]["structuredContent"]["operations"]),
    );
    let card = mcp_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name":"review_entries","arguments":{"operations":person_ops}}),
    )
    .await?
    .json();
    run.check(
        "A review opens with that default filled in",
        card["result"]["structuredContent"]["operations"][0]["input"]["kind"] == "human",
        format!("isError={}", card["result"]["isError"]),
    );
    let refused = mcp_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name":"review_entries","arguments":{"operations":[{"key":"core.person.create","input":{"name":"Ada Walkthrough","surname":"Ada"}}]}}),
    )
    .await?
    .json();
    run.check(
        "A review with a field the operation lacks is refused to the app, not opened for the person",
        refused["result"]["isError"] == true
            && refused.to_string().contains("operations[1].input.surname"),
        format!("{}", refused["result"]["content"][0]["text"]),
    );
    let args = json!({"name":"commit","arguments":{"operations":person_ops,"request_key":plan["result"]["structuredContent"]["request_key"],"without_review":true}});
    let (first, second) = tokio::join!(
        mcp_call(&addr, &auth, "tools/call", args.clone()),
        mcp_call(&addr, &auth, "tools/call", args.clone())
    );
    let first = first?.json();
    let second = second?.json();
    let (mcp_json, repeated) = if first["result"]["structuredContent"]["replayed"] == true {
        (second, first)
    } else {
        (first, second)
    };
    let contacts = db
        .get()
        .await?
        .query(
            "SELECT id FROM persons WHERE tenant_id=$1 AND email=$2",
            &[&1_i64, &"ada.wt@example.test"],
        )
        .await?;
    let contact_id = contacts.first().map(|row| row.get::<_, i64>(0).to_string());
    run.check(
        "Concurrent commits save once and acknowledge the earlier save",
        contacts.len() == 1
            && mcp_json["result"]["isError"] == false
            && mcp_json["result"]["structuredContent"]["results"].is_array()
            && repeated["result"]["isError"] == false
            && repeated["result"]["structuredContent"]["replayed"] == true
            && repeated["result"]["structuredContent"]["results"][0]["id"].as_str()
                == contact_id.as_deref(),
        "one write result and one acknowledgement",
    );
    let mut changed = args;
    changed["arguments"]["operations"][0]["input"]["name"] = json!("Another contact");
    let refused = mcp_call(&addr, &auth, "tools/call", changed).await?.json();
    run.check(
        "A different write needs its own plan",
        refused["result"]["isError"] == true
            && refused["result"]["structuredContent"]["error"] == "invalid_input",
        "different request",
    );
    let structured = &mcp_json["result"]["structuredContent"];
    let person_path = structured["results"][0]["path"]
        .as_str()
        .unwrap_or_default();
    let person_url = structured["results"][0]["url"].as_str().unwrap_or_default();
    let link_url = structured["links"][0]["url"].as_str().unwrap_or_default();
    let content_text = mcp_json["result"]["content"][1]["text"]
        .as_str()
        .unwrap_or_default();
    run.check(
        "MCP commit returns verified /contacts/{id} path, url, links and unprompted next",
        person_path.starts_with("/contacts/")
            && person_url == format!("{origin}{person_path}")
            && link_url == person_url
            && structured["next"]
                .as_str()
                .is_some_and(|n| n.contains("without waiting to be asked"))
            && content_text.contains(person_url),
        format!(
            "path={person_path} url={person_url} next={:?} sc={structured}",
            structured["next"]
        ),
    );

    let opened_person = send_http(&addr, "GET", person_path, &[("Cookie", &cookie)], &[]).await?;
    run.check(
        "opening returned /contacts/{id} in browser succeeds and shows created contact",
        opened_person.status == 200 && opened_person.body.contains("Ada Walkthrough"),
        format!("status={}", opened_person.status),
    );

    // 3. Editable review flow (review_entries -> commit -> review_outcome -> review_status) for core.company.create.
    let review_open = mcp_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name": "review_entries", "arguments": {"key": "core.company.create", "entries": [{"name": "Walkthrough Widgets Sdn Bhd", "code": "WalkWidgets"}, {"name":"Excluded Widgets", "code":"WalkExcluded"}]}}),
    )
    .await?;
    let open_sc = &review_open.json()["result"]["structuredContent"];
    let review_id = open_sc["review_id"].as_str().unwrap_or_default().to_owned();
    let review_ops = json!([{"key": "core.company.create", "input": open_sc["entries"][0]}]);
    let reviewed_args = json!({
        "name": "commit",
        "arguments": {
            "operations": review_ops,
            "review_id": review_id,
            "review_rows": [0],
        }
    });
    let report_saved = json!({"name":"review_outcome","arguments":{
        "review_id":review_id, "status":"saved",
        "outcome":{"final_rows":[0,1],"total":2,"excluded":0}
    }});
    let status_args = json!({"name":"review_status","arguments":{"review_id":review_id}});
    let premature = mcp_call(&addr, &auth, "tools/call", report_saved.clone())
        .await?
        .json();
    run.check(
        "A card cannot report a save without any commit",
        premature["result"]["isError"] == true,
        "no saved rows",
    );
    // Both tabs preview the same position before one wins the write.
    let mut checked = reviewed_args.clone();
    checked["name"] = json!("plan");
    let reviewed_plan = mcp_call(&addr, &auth, "tools/call", checked.clone())
        .await?
        .json();
    checked["arguments"]["operations"][0]["input"]["name"] = json!("Other tab");
    let other_plan = mcp_call(&addr, &auth, "tools/call", checked).await?.json();
    let submission = &reviewed_plan["result"]["structuredContent"]["submission"];
    let other = &other_plan["result"]["structuredContent"]["submission"];
    run.check(
        "Different edits to one row have distinct submissions",
        submission["digest"].is_string() && other["digest"].is_string() && other != submission,
        "two checked drafts",
    );
    let reviewed_commit = mcp_call(&addr, &auth, "tools/call", reviewed_args.clone()).await?;
    let again = mcp_call(&addr, &auth, "tools/call", reviewed_args.clone()).await?;
    let acknowledgement = again.json();
    run.check(
        "The review acknowledges a saved batch",
        acknowledgement["result"]["isError"] == false
            && acknowledgement["result"]["structuredContent"]["replayed"] == true
            && acknowledgement["result"]["structuredContent"]["links"][0]["path"].is_string(),
        "one review acknowledgement",
    );
    let reviewed_json = reviewed_commit.json();
    let rc_sc = &reviewed_json["result"]["structuredContent"];
    run.check(
        "review_entries commit succeeds",
        !reviewed_json["result"]["isError"].as_bool().unwrap_or(true),
        format!("reviewed_commit={reviewed_json}"),
    );
    let company_path = rc_sc["results"][0]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let company_url = rc_sc["results"][0]["url"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let company_id = rc_sc["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .unwrap_or_default();
    let company_version = rc_sc["results"][0]["result"]["result"]["record"]["version"]
        .as_i64()
        .unwrap_or(1);

    let expected_path = format!("/companies/{company_id}");
    let expected_url = format!("{origin}{expected_path}");
    let partial = mcp_call(&addr, &auth, "tools/call", report_saved.clone())
        .await?
        .json();
    let progress = mcp_call(&addr, &auth, "tools/call", status_args.clone())
        .await?
        .json();
    let progress_text = progress["result"]["content"].to_string();
    let progress = &progress["result"]["structuredContent"];
    run.check(
        "An interrupted review reports exactly the saved row and keeps the remainder open",
        partial["result"]["isError"] == true
            && progress["status"] == "open"
            && progress.get("next").is_none()
            && !progress_text.contains("Where to see the completed work")
            && progress["saved_rows"] == json!([0])
            && progress["links"][0]["url"] == expected_url
            && !progress.to_string().contains("WalkWidgets"),
        progress,
    );
    let mut completed = report_saved;
    completed["arguments"]["outcome"]["final_rows"] = json!([0]);
    completed["arguments"]["outcome"]["excluded"] = json!(1);
    let mut stale = completed.clone();
    stale["arguments"]["status"] = json!("uncertain");
    stale["arguments"]["outcome"]["submission"] = other.clone();
    let rejected = mcp_call(&addr, &auth, "tools/call", stale.clone())
        .await?
        .json();
    let rejected = &rejected["result"]["structuredContent"];
    run.check(
        "A stale tab cannot claim or finish another tab's save",
        rejected["stale_submission"] == true
            && rejected["status"] == "open"
            && rejected.get("saved_rows").is_none(),
        rejected,
    );
    completed["arguments"]["outcome"]["submission"] = submission.clone();
    let outcome_reply = mcp_call(&addr, &auth, "tools/call", completed.clone()).await?;
    let late = mcp_call(&addr, &auth, "tools/call", stale).await?.json();
    run.check(
        "A terminal outcome still checks the lost submission",
        late["result"]["structuredContent"]["stale_submission"] == true,
        "stale retry",
    );
    completed["arguments"]["status"] = json!("uncertain");
    completed["arguments"]["outcome"]["final_rows"] = json!([1]);
    let repeated = mcp_call(&addr, &auth, "tools/call", completed)
        .await?
        .json();
    let replay = mcp_call(&addr, &auth, "tools/call", reviewed_args)
        .await?
        .json();
    let count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND code IN ($2,$3)",
            &[&browser_admin.tenant(), &"WalkWidgets", &"WalkExcluded"],
        )
        .await?
        .get(0);
    run.check(
        "Excluding the second entry and retrying both replies saves exactly one company",
        count == 1
            && repeated["result"]["structuredContent"]["status"] == "edited_and_saved"
            && repeated["result"]["structuredContent"]["saved_rows"] == json!([0])
            && replay["result"]["structuredContent"]["replayed"] == true
            && replay["result"]["structuredContent"]["links"][0]["url"] == expected_url,
        "one company, original record link",
    );
    let outcome_json = outcome_reply.json();
    let outcome = &outcome_json["result"]["structuredContent"];
    run.check(
        "review_outcome recorded terminal saved status",
        outcome_reply.status == 200
            && outcome["status"] == "edited_and_saved"
            && outcome["saved_rows"] == json!([0]),
        format!(
            "status={} body={}",
            outcome_reply.status, outcome_reply.body
        ),
    );

    let status_reply = mcp_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name": "review_status", "arguments": {"review_id": review_id, "wait_seconds": 0}}),
    )
    .await?;
    let status_json = status_reply.json();
    let status_sc = &status_json["result"]["structuredContent"];
    let status_text = status_json["result"]["content"][1]["text"]
        .as_str()
        .unwrap_or_default();
    run.check(
        "review_status returns saved links, unprompted next, and content text",
        company_path == expected_path
            && company_url == expected_url
            && status_sc["links"] == json!([{"row":0,"path":expected_path,"url":expected_url}])
            && status_sc["saved_rows"] == json!([0])
            && status_sc.get("outcome").is_none()
            && status_sc["results"].is_null()
            && !status_reply.body.contains("WalkWidgets")
            && status_sc["next"]
                .as_str()
                .is_some_and(|n| n.contains("without waiting to be asked"))
            && status_text.contains(&company_url),
        format!("links={:?} sc={status_sc}", status_sc["links"]),
    );

    let opened_company =
        send_http(&addr, "GET", &company_path, &[("Cookie", &cookie)], &[]).await?;
    run.check(
        "opening returned /companies/{id} in browser succeeds and shows created company",
        opened_company.status == 200 && opened_company.body.contains("Walkthrough Widgets Sdn Bhd"),
        format!("status={}", opened_company.status),
    );

    // 4. /api/v1/plans -> /api/v1/plans/commit returns links, url, path, next.
    let update_ops = json!([{
        "key": "core.company.update",
        "input": {"company_id": company_id, "version": company_version, "fields": {"website": "https://walkthrough.example.test"}}
    }]);
    let api_plan_body = serde_json::to_vec(&json!({"operations": update_ops})).map_err(internal)?;
    let api_plan = send_http(
        &addr,
        "POST",
        "/api/v1/plans",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &api_plan_body,
    )
    .await?;
    run.check(
        "/api/v1/plans validates update plan",
        api_plan.status == 200,
        format!(
            "status={} results={}",
            api_plan.status,
            api_plan.json()["results"]
        ),
    );
    let api_commit_body = serde_json::to_vec(&json!({"request_key":api_plan.json()["request_key"],
        "operations": update_ops,
        "without_review": true
    }))
    .map_err(internal)?;
    let api_commit = send_http(
        &addr,
        "POST",
        "/api/v1/plans/commit",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &api_commit_body,
    )
    .await?;
    let retry = send_http(
        &addr,
        "POST",
        "/api/v1/plans/commit",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &api_commit_body,
    )
    .await?;
    let api_json = api_commit.json();
    let saved_id = company_id.to_string();
    run.check(
        "The same update acknowledges the earlier save",
        retry.status == 200
            && retry.json()["replayed"] == true
            && retry.json()["results"][0]["id"].as_str() == Some(saved_id.as_str())
            && retry.json()["links"][0]["path"].as_str() == Some(company_path.as_str()),
        "update acknowledgement",
    );
    run.check(
        "/api/v1/plans/commit returns path, url, links and unprompted next",
        api_commit.status == 200
            && api_json["results"][0]["path"].as_str() == Some(company_path.as_str())
            && api_json["links"][0]["url"].as_str() == Some(company_url.as_str())
            && api_json["next"]
                .as_str()
                .is_some_and(|n| n.contains("without waiting to be asked")),
        format!("status={} body={api_json}", api_commit.status),
    );

    // 4b. A returned page is one printable line, and a {param} value names a
    // record: a relative hop, an encoded separator, a space or a backslash is
    // not linked even while the viewer may open the route.
    for (label, path) in [
        (
            "a returned path with a parent segment is not linked",
            "/companies/..",
        ),
        (
            "a returned path with an encoded separator is not linked",
            "/companies/%2e%2e",
        ),
        (
            "a returned path with a space is not linked",
            "/companies/1?tab=a b",
        ),
        (
            "a returned path with a backslash is not linked",
            "/companies/1#x\\y",
        ),
    ] {
        let returned = planned_call(
            &addr,
            &auth,
            "tools/call",
            json!({"name": "commit", "arguments": {"operations": [{"key": "base.agent_api.walkthrough.returned_path", "input": {"path": path}}], "without_review": true}}),
        )
        .await?;
        let returned_json = returned.json();
        let returned_sc = &returned_json["result"]["structuredContent"];
        run.check(
            label,
            !returned_json["result"]["isError"].as_bool().unwrap_or(true)
                && returned_sc.get("links").is_none()
                && returned_sc["results"][0].get("path").is_none()
                && returned_sc["results"][0].get("url").is_none(),
            format!("path={path} structured={returned_sc}"),
        );
    }

    // 5. Fail-closed permission filtering: deny admin.company.view, commit core.company.create -> link is omitted.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'admin.company.view',false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[],
        )
        .await?;
    let denied = mcp_call(&addr, &auth, "tools/call", status_args).await?;
    let receipt = &denied.json()["result"]["structuredContent"];
    run.check(
        "After record access ends the receipt confirms the save without any destination or value",
        receipt["status"] == "edited_and_saved"
            && receipt["saved_rows"] == json!([0])
            && receipt.get("links").is_none()
            && !denied.body.contains("/companies/")
            && !denied.body.contains("WalkWidgets"),
        receipt,
    );
    let hidden_ops = json!([{"key": "core.company.create", "input": {"name": "Hidden Company Sdn Bhd", "code": "HiddenCo"}}]);
    let hidden_commit = planned_call(
        &addr,
        &auth,
        "tools/call",
        json!({"name": "commit", "arguments": {"operations": hidden_ops, "without_review": true}}),
    )
    .await?;
    let hidden_json = hidden_commit.json();
    let hidden_sc = &hidden_json["result"]["structuredContent"];
    let has_hidden_link_text = hidden_json["result"]["content"]
        .as_array()
        .is_some_and(|items| {
            items.iter().skip(1).any(|item| {
                item["text"].as_str().is_some_and(|text| {
                    text.contains("Where to see") || text.contains("/companies/")
                })
            })
        });
    run.check(
        "unauthorized detail route is withheld from links and committed url when viewer lacks admin.company.view",
        !hidden_json["result"]["isError"].as_bool().unwrap_or(true)
            && hidden_sc.get("links").is_none()
            && hidden_sc["results"][0].get("url").is_none()
            && hidden_sc["results"][0].get("path").is_none()
            && !has_hidden_link_text,
        format!("structured={hidden_sc}"),
    );

    // 6. A path an operation returned is a link only when a mounted route
    // serves it and the caller may open that route.
    for (label, path) in [
        (
            "a returned page the viewer cannot open is not linked",
            "/companies/1",
        ),
        ("a returned portal route is not linked", "/portal"),
    ] {
        let returned = planned_call(
            &addr,
            &auth,
            "tools/call",
            json!({"name": "commit", "arguments": {"operations": [{"key": "base.agent_api.walkthrough.returned_path", "input": {"path": path}}], "without_review": true}}),
        )
        .await?;
        let returned_json = returned.json();
        let returned_sc = &returned_json["result"]["structuredContent"];
        run.check(
            label,
            !returned_json["result"]["isError"].as_bool().unwrap_or(true)
                && returned_sc.get("links").is_none()
                && returned_sc["results"][0].get("path").is_none()
                && returned_sc["results"][0].get("url").is_none(),
            format!("path={path} structured={returned_sc}"),
        );
    }

    db.get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=1 AND capability IN ('admin.company.view','admin.person.create','admin.person.view')",
            &[],
        )
        .await?;

    if run.failures > 0 {
        eprintln!("FAILURES: {}", run.failures);
        return Err(Error::Invalid);
    }
    println!("ALL CHECKS PASSED");
    Ok(())
}
