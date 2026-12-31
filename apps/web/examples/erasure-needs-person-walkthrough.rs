//! Typing a permanent erasure needs a human: an AI connection prepares the
//! request, and no door lets it approve.
//!
//! Against a disposable database, over the real host:
//!
//! - the receiver's AI records, verifies and sends the erasure for approval;
//! - the approver's AI tries to approve at every permission level, while its
//!   person's 2FA check is fresh and with their current code, through `/mcp`
//!   and `/api/v1`, by plan, by commit, by read and by review card, with the
//!   phrase among the input too: each answer refuses, and the ones about the
//!   approval itself carry the link to its page;
//! - a review card opened to reject cannot be turned into an approval;
//! - the To do list offers the AI no approval step;
//! - the AI may still reject, with its person's code;
//! - without a desk in the request's company the person is told so there, and
//!   may still reject;
//! - the person approves on that page by typing the phrase, and the page then
//!   says whether the erasure has started, finished or stopped.
//!
//! Environment: BILIBI_DISPOSABLE_ERASURE_PERSON=yes, DATABASE_URL and a free
//! APP_ORIGIN such as http://127.0.0.1:4311. Run it with `seed` first.
use bilibi_core::agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_tenancy::Scope;
use live_two_factor::{ask, connect, html, internal, totp, Run};
use serde_json::{json, Value};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};

#[path = "support/live_two_factor.rs"]
mod live_two_factor;

const DECIDE: &str = "base.privacy.erasure.decide";
/// The fixture's platform operator: ai@agent.my, grant-all in tenant 1.
const APPROVER: i64 = 6;
const NEEDS_PERSON: &str = "Only a person can approve a permanent deletion.";

/// One JSON request to an AI door, as the connection holding `bearer`.
async fn post(addr: &str, path: &str, bearer: &str, body: &Value) -> Result<Value> {
    let body = body.to_string();
    let mut stream = TcpStream::connect(addr).await.map_err(internal)?;
    stream
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .map_err(internal)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.map_err(internal)?;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text.split_once("\r\n\r\n").ok_or(Error::Internal)?;
    // The host answers small JSON with a length; a chunked body still holds
    // the one JSON object between its size lines.
    let json = body
        .find('{')
        .zip(body.rfind('}'))
        .map_or("null", |(from, to)| &body[from..=to]);
    serde_json::from_str(json).map_err(internal)
}
async fn mcp(addr: &str, bearer: &str, tool: &str, arguments: Value) -> Result<Value> {
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":arguments}});
    post(addr, "/mcp", bearer, &call).await
}
/// Plans one step and commits it, as an AI at Full access does.
async fn save(addr: &str, bearer: &str, key: &str, input: Value, code: &str) -> Result<Value> {
    let operations = json!([{"key": key, "input": input}]);
    let plan = mcp(addr, bearer, "plan", json!({"operations": operations})).await?;
    let mut commit = json!({
        "operations": operations, "without_review": true,
        "request_key": plan["result"]["structuredContent"]["request_key"],
    });
    if !code.is_empty() {
        commit["step_up_code"] = json!(code);
    }
    let saved = mcp(addr, bearer, "commit", commit).await?;
    if saved["result"]["isError"] != false {
        eprintln!("walkthrough: {key} plan {plan}\ncommit {saved}");
        return Err(Error::Internal);
    }
    Ok(saved["result"]["structuredContent"]["results"][0]["result"]["result"].clone())
}

/// A connection of `person`, for `/mcp` or, without `resource`, `/api/v1`.
async fn connection(
    db: &mut Db,
    access: &AgentAccess,
    person: &Scope,
    label: &str,
    resource: &str,
    for_mcp: bool,
) -> Result<String> {
    let start = access
        .start_device_for(
            db,
            CLIENT_ID,
            Some(label),
            for_mcp.then_some(resource),
            resource,
        )
        .await
        .map_err(internal)?;
    access
        .decide(db, person, &start.user_code, Decision::Approve)
        .await
        .map_err(internal)?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access
        .exchange(db, CLIENT_ID, &start.device_code)
        .await
        .map_err(internal)?;
    db.release();
    Ok(tokens.access_token)
}

async fn permission(db: &mut Db, user: i64, level: &str) -> Result<()> {
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level=$2 WHERE user_id=$1",
            &[&user, &level],
        )
        .await?;
    db.release();
    Ok(())
}
/// A 2FA check the person just gave in their browser, not used yet.
async fn fresh_check(db: &mut Db, user: i64) -> Result<()> {
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET stepped_up_at=now(), step_up_used_at=now(), step_up_spent_at=NULL WHERE tenant_id=1 AND user_id=$1",
            &[&user],
        )
        .await?;
    db.release();
    Ok(())
}
/// The round's state and how many decisions it holds.
async fn stored(db: &mut Db, request: i64) -> Result<(String, i64)> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT state,(SELECT count(*) FROM base_workflow_approval_decisions d WHERE d.tenant_id=r.tenant_id AND d.request_id=r.id) FROM base_workflow_approval_requests r WHERE tenant_id=1 AND id=$1",
            &[&request],
        )
        .await?;
    let found = (row.get(0), row.get(1));
    db.release();
    Ok(found)
}

/// The receiver's AI takes one erasure from record to approval.
async fn prepared(addr: &str, bearer: &str, person: i64) -> Result<i64> {
    let request = save(
        addr,
        bearer,
        "base.privacy.request.receive",
        json!({"kind":"erasure","person_id":person,"company_id":1}),
        "",
    )
    .await?;
    let request = save(
        addr,
        bearer,
        "base.privacy.request.verify",
        json!({"id":request["id"],"version":request["version"],"verification":"Signed request, ID checked"}),
        "",
    )
    .await?;
    let sent = save(
        addr,
        bearer,
        "base.privacy.erasure.submit",
        json!({"id":request["id"],"version":request["version"]}),
        "",
    )
    .await?;
    sent["approval_request"].as_i64().ok_or(Error::Internal)
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_DISPOSABLE_ERASURE_PERSON").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_ERASURE_PERSON=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid.into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // Whoever approves runs the erasure, so they need a desk in its company.
    db.get().await?.batch_execute("INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,1) ON CONFLICT DO NOTHING").await?;
    // The refusal links to APP_ORIGIN, so that is where this host listens.
    let host = std::env::var("APP_ORIGIN")?;
    let addr = host.trim_start_matches("http://").to_owned();
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let app = bilibi_web::App::new(&pool, &host)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let login = app.user.login(db, "admin@example.test", password).await?;
    let receiver = app.security.guard(db, &login.token).await?;
    let approver_login = app.user.login(db, "ai@agent.my", password).await?;
    let approver = app.security.guard(db, &approver_login.token).await?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let engine = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let mut tx = boundary
        .begin(
            &mut **db.get_mut().await?,
            receiver.mutation_context("walkthrough.erasure.rules"),
        )
        .await?;
    engine
        .publish_approval_policy_in(
            &mut tx,
            &receiver,
            bilibi_workflow::ApprovalPolicyChange {
                case: bilibi_base::privacy::ERASURE_CASE,
                company: 1,
                expected: None,
                policy: bilibi_base::privacy::erasure_rules(),
                reason: "Erasure approval rules for the walkthrough",
            },
        )
        .await?;
    tx.commit().await?;
    let enrollment = app
        .user
        .begin_two_factor(db, &approver, password)
        .await
        .map_err(internal)?;
    app.user
        .confirm_two_factor(db, &approver, &totp(&enrollment.key, -1))
        .await
        .map_err(internal)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let resource = format!("{host}/mcp");
    let preparing = connection(db, &access, &receiver, "receiver-mcp", &resource, true).await?;
    let over_mcp = connection(db, &access, &approver, "approver-mcp", &resource, true).await?;
    let over_api = connection(db, &access, &approver, "approver-api", &resource, false).await?;
    permission(db, receiver.user(), "full").await?;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };

    println!("== the receiver's AI prepares the requests");
    let round = prepared(&addr, &preparing, 2).await?;
    let other = prepared(&addr, &preparing, 1).await?;
    run.expect(
        "an AI records, verifies and sends an erasure for approval",
        stored(db, round).await? == ("awaiting".into(), 0),
        format!("approval {round}"),
    );

    let item = engine.approval_detail(db, &approver, round).await?;
    db.release();
    let phrase = bilibi_tenancy::deletion_phrase(&item.summary[0].value);
    let stage = &item.request.stages[item.request.stage_index];
    let vote = json!({
        "request": round, "version": item.request.version, "subject_version": item.subject_version,
        "stage": stage.key, "seat": stage.seats[0].key, "routing_version": item.request.routing_version,
        "approve": true, "key": "approval:walkthrough-ai", "input": {}, "reason": "Checked by the AI",
    });
    let approve = json!([{"key": DECIDE, "input": vote}]);
    let page = format!("{host}/workflow/approvals/{round}");
    let mut reject = approve.clone();
    reject[0]["input"]["approve"] = json!(false);

    for level in ["review", "skip_review", "full"] {
        println!("== the approver's AI at permission {level}, their 2FA check fresh");
        permission(db, APPROVER, level).await?;
        fresh_check(db, APPROVER).await?;
        let code = totp(&enrollment.key, 0);
        // The key of a plan it may make, sent with the approval instead.
        let mut keys = Vec::new();
        for (door, answer) in [
            (
                "mcp",
                mcp(&addr, &over_mcp, "plan", json!({"operations": reject})).await?["result"]
                    ["structuredContent"]
                    .clone(),
            ),
            (
                "api",
                post(
                    &addr,
                    "/api/v1/plans",
                    &over_api,
                    &json!({"operations": reject}),
                )
                .await?,
            ),
        ] {
            run.expect(
                &format!("{door}: it may plan a rejection"),
                answer["valid"] == true,
                &answer["valid"],
            );
            keys.push(answer["request_key"].clone());
        }
        let mut answers = Vec::new();
        for (door, about, answer) in [
            (
                "mcp plan",
                true,
                mcp(&addr, &over_mcp, "plan", json!({"operations": approve})).await?,
            ),
            (
                "mcp review card",
                true,
                mcp(&addr, &over_mcp, "review_entries", json!({"operations": approve})).await?,
            ),
            (
                "mcp commit",
                false,
                mcp(
                    &addr,
                    &over_mcp,
                    "commit",
                    json!({"operations": approve, "request_key": keys[0], "without_review": true, "step_up_code": code}),
                )
                .await?,
            ),
            (
                "mcp read",
                false,
                mcp(&addr, &over_mcp, "read", json!({"key": DECIDE, "input": vote})).await?,
            ),
            (
                "api plan",
                true,
                post(&addr, "/api/v1/plans", &over_api, &json!({"operations": approve})).await?,
            ),
            (
                "api review card",
                true,
                post(&addr, "/api/v1/reviews", &over_api, &json!({"operations": approve})).await?,
            ),
            (
                "api commit",
                false,
                post(
                    &addr,
                    "/api/v1/plans/commit",
                    &over_api,
                    &json!({"operations": approve, "request_key": keys[1], "without_review": true, "step_up_code": code}),
                )
                .await?,
            ),
            (
                "api call",
                false,
                post(&addr, &format!("/api/v1/operations/{DECIDE}/call"), &over_api, &json!({"input": vote})).await?,
            ),
        ] {
            answers.push((door.to_owned(), about, answer));
        }
        // The phrase is no input of the operation, wherever the AI puts it.
        for place in ["deletion_phrase", "phrase"] {
            let mut typed = approve.clone();
            typed[0]["input"][place] = json!(phrase);
            answers.push((
                format!("mcp plan with {place}"),
                false,
                mcp(&addr, &over_mcp, "plan", json!({"operations": typed})).await?,
            ));
            let mut inner = approve.clone();
            inner[0]["input"]["input"][place] = json!(phrase);
            answers.push((
                format!("mcp plan with {place} as owner input"),
                false,
                mcp(&addr, &over_mcp, "plan", json!({"operations": inner})).await?,
            ));
            answers.push((
                format!("mcp commit with {place} beside the operations"),
                false,
                mcp(
                    &addr,
                    &over_mcp,
                    "commit",
                    json!({"operations": approve, "request_key": keys[0], "without_review": true, "step_up_code": code, place: phrase}),
                )
                .await?,
            ));
        }
        for (door, about, answer) in answers {
            let text = answer.to_string();
            let refused = answer["result"]["isError"] == true
                || answer["result"]["structuredContent"]["valid"] == false
                || answer["valid"] == false
                || !answer["error"].is_null();
            let told = !about
                || (text.contains(NEEDS_PERSON)
                    && text.contains(&page)
                    && !text.contains("again."));
            let saved = stored(db, round).await?;
            run.expect(
                &format!("{door} does not approve"),
                refused && told && saved == ("awaiting".into(), 0),
                if about {
                    "sent to the person's page"
                } else {
                    "refused"
                },
            );
            if !(refused && told) {
                println!("      {text}");
            }
        }
    }
    let cards: i64 = db
        .get()
        .await?
        .query_one("SELECT count(*) FROM base_agent_api_reviews", &[])
        .await?
        .get(0);
    db.release();
    run.expect("no review card opened", cards == 0, cards);

    println!("== a card opened to reject, turned into an approval");
    let card = mcp(
        &addr,
        &over_mcp,
        "review_entries",
        json!({"operations": reject}),
    )
    .await?;
    let review = card["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or(Error::Internal)?
        .to_owned();
    fresh_check(db, APPROVER).await?;
    let mut socket = connect(&addr, &host, &approver_login.token, "/live").await?;
    let shown = ask(
        &mut socket,
        json!({"type":"mount","request_id":1,"path":format!("/ai/reviews/{review}"),"params":{}}),
    )
    .await?;
    run.expect(
        "the person opens the card",
        html(&shown).contains("review-card"),
        if html(&shown).is_empty() {
            shown.to_string()
        } else {
            review.clone()
        },
    );
    for (id, tool, arguments) in [
        (
            2,
            "plan",
            json!({"operations": approve, "review_id": review, "review_rows": [0]}),
        ),
        (
            3,
            "commit",
            json!({"operations": approve, "review_id": review, "review_rows": [0], "step_up_code": totp(&enrollment.key, 0)}),
        ),
    ] {
        let bridge = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":arguments}}).to_string();
        let reply = ask(
            &mut socket,
            json!({"type":"event","request_id":id,"target":"page","payload":{"type":"app-frame","bridge":bridge}}),
        )
        .await?
        .to_string();
        let saved = stored(db, round).await?;
        run.expect(
            &format!("the card's {tool} does not approve, even with the person clicking it"),
            reply.contains(NEEDS_PERSON) && saved == ("awaiting".into(), 0),
            format!("{saved:?}"),
        );
        if !reply.contains(NEEDS_PERSON) {
            println!("      {reply}");
        }
    }

    println!("== what the AI is offered, and what it may still do");
    let todos = mcp(
        &addr,
        &over_mcp,
        "read",
        json!({"key":"core.user.todo.list","input":{}}),
    )
    .await?;
    let lists = &todos["result"]["structuredContent"];
    let waiting = lists["lists"]
        .as_array()
        .or_else(|| lists["result"]["lists"].as_array())
        .into_iter()
        .flatten()
        .flat_map(|list| list["items"].as_array().into_iter().flatten())
        .find(|item| {
            item["path"]
                .as_str()
                .is_some_and(|path| path.ends_with(&format!("/workflow/approvals/{round}")))
        })
        .cloned()
        .unwrap_or(Value::Null);
    run.expect(
        "To do names the erasure and offers no step to approve it",
        !waiting.is_null() && waiting["next"].is_null(),
        &waiting["reason"],
    );
    let item = engine.approval_detail(db, &approver, other).await?;
    db.release();
    let stage = &item.request.stages[item.request.stage_index];
    save(
        &addr,
        &over_mcp,
        DECIDE,
        json!({
            "request": other, "version": item.request.version, "subject_version": item.subject_version,
            "stage": stage.key, "seat": stage.seats[0].key, "routing_version": item.request.routing_version,
            "approve": false, "key": "approval:walkthrough-reject", "input": {}, "reason": "Asked for access, not erasure",
        }),
        &totp(&enrollment.key, 0),
    )
    .await?;
    run.expect(
        "it may reject an erasure for its person",
        stored(db, other).await? == ("rejected".into(), 1),
        format!("{:?}", stored(db, other).await?),
    );

    println!("== a person without a desk in the request's company");
    db.get()
        .await?
        .batch_execute("DELETE FROM user_desks WHERE tenant_id=1 AND user_id=6")
        .await?;
    db.release();
    // A change of desk ends the open connection; the browser connects again.
    let mut socket = connect(&addr, &host, &approver_login.token, "/live").await?;
    let page = ask(
        &mut socket,
        json!({"type":"mount","request_id":20,"path":format!("/workflow/approvals/{round}"),"params":{}}),
    )
    .await?;
    let page = html(&page).to_owned();
    run.expect(
        "the page says a desk is needed and where to add one, with Reject and no Approve",
        page.contains("You need a desk in ")
            && page.contains("href=\"/users/6\"")
            && page.contains("Add one in Users")
            && page.contains("data-event=\"rejection\"")
            && !page.contains("data-event=\"decision\""),
        "You need a desk in …",
    );
    db.get()
        .await?
        .batch_execute("INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,1)")
        .await?;
    db.release();
    let mut socket = connect(&addr, &host, &approver_login.token, "/live").await?;

    println!("== the person approves on the page the AI was given");
    fresh_check(db, APPROVER).await?;
    ask(
        &mut socket,
        json!({"type":"mount","request_id":10,"path":format!("/workflow/approvals/{round}"),"params":{}}),
    )
    .await?;
    let open = ask(
        &mut socket,
        json!({"type":"event","request_id":11,"target":"page","payload":{"type":"decision","seat":"approver"}}),
    )
    .await?;
    run.expect(
        "the dialog shows the phrase to type and never fills it in",
        html(&open).contains(&format!("{phrase}</strong> to confirm"))
            && html(&open).contains("name=\"deletion_phrase\"")
            && !html(&open).contains(&format!("value=\"{phrase}\"")),
        &phrase,
    );
    let approved = ask(
        &mut socket,
        json!({"type":"event","request_id":12,"target":"page","payload":{"type":format!("approval.{DECIDE}"),"reason":"","deletion_phrase":phrase}}),
    )
    .await?;
    let saved = stored(db, round).await?;
    run.expect(
        "the person approves by typing it",
        saved == ("approved".into(), 1),
        format!("{saved:?}"),
    );
    run.expect(
        "the page says the erasure has started",
        approved.to_string().contains("The erasure has started."),
        "The erasure has started.",
    );
    // No worker runs here, so the later states are the request's own row.
    for (request, says) in [
        (
            "status='failed',failed_at=now(),failure='discarded_store_failed'",
            "The erasure stopped before it finished, so some data may remain.",
        ),
        (
            "status='completed',failed_at=NULL,failure=NULL,completed_at=now()",
            "The erasure is finished.",
        ),
    ] {
        db.get()
            .await?
            .execute(
                &format!("UPDATE base_privacy_requests SET {request} WHERE tenant_id=1 AND approval_request=$1"),
                &[&round],
            )
            .await?;
        db.release();
        let page = ask(
            &mut socket,
            json!({"type":"mount","request_id":13,"path":format!("/workflow/approvals/{round}"),"params":{}}),
        )
        .await?;
        run.expect(
            &format!("opened later, it says: {says}"),
            html(&page).contains(says) && !html(&page).contains("The erasure has started."),
            says,
        );
    }
    let kept: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_workflow_approval_decisions WHERE tenant_id=1 AND row_to_json(base_workflow_approval_decisions)::text ILIKE '%permanently delete%'",
            &[],
        )
        .await?
        .get(0);
    db.release();
    run.expect("the decision does not store the phrase", kept == 0, kept);

    if run.failures > 0 {
        return Err(format!("{} checks failed", run.failures).into());
    }
    println!("all checks passed");
    Ok(())
}
