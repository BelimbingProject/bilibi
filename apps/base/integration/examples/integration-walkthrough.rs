//! Manual service walkthrough against an explicitly supplied disposable DB.
//! No test harness or assertions; prints exchange outcomes for inspection.
//!
//! Starts a local fixture HTTP server, sends outgoing calls (retained preview,
//! HTTP error, body limit, stream, connect failure, timeout), records incoming
//! calls for a tenant and for the tenantless system path, then reads them back
//! through every visibility and capability gate, deletes one with audit and
//! prunes an aged payload. It then checks row retention, the bounded list
//! count (issue 541), the AI Connect exchange operations and page-contract
//! deletion, and exits non-zero when one of those checks fails. Run against a
//! freshly migrated database.
use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use bilibi_agent_api::{
    mcp::{self, Outcome as McpOutcome, Session as McpSession},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_authz::SystemScope;
use bilibi_base::step_up::StepUp;
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error as DbError, Result as DbResult};
use bilibi_integration::{
    Call, Direction, Filter, Incoming, Integration, Origin, Outcome, Outgoing, Target, DELETE,
    DELETE_EXCHANGE, GET_EXCHANGE, LIST, LIST_EXCHANGES, PAYLOAD_EXCHANGE, SERVICE,
};
use bilibi_module_registry::Services;
use bilibi_schedule::Schedule;
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio_postgres::Transaction;

struct WalkAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
    tag: &'a str,
}
impl PlanAuthority for WalkAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, self.tag, None)
                .await
                .map_err(|e| match e {
                    OAuthError::Other(err) => err,
                    _ => DbError::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

async fn connect_walk_agent(
    services: &Services,
    db: &mut Db,
    tenant: i64,
    user: i64,
    name: &str,
) -> DbResult<(Scope, String, Arc<AgentAccess>, AgentClaims)> {
    let sessions = services.get::<bilibi_base::session::Sessions>("base/session.sessions")?;
    let access = services.get::<AgentAccess>("core/agent.grants")?;
    let token = format!("walk-session-{tenant}-{user}-{name}");
    let browser = {
        let client = db.get().await?;
        let sid = bilibi_base::session::session_id(&token);
        client.execute("INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,$2,$3,$4,now()+interval '24 hours','portable') ON CONFLICT DO NOTHING", &[&sid, &tenant, &user, &format!("csrf-{tenant}-{user}-{name}")]).await?;
        sessions.check(&**client, &token).await?
    };
    let dev = access
        .start_device(db, CLIENT_ID, name)
        .await
        .map_err(|_| DbError::Internal)?;
    access
        .decide(db, &browser, &dev.user_code, Decision::Approve)
        .await
        .map_err(|_| DbError::Internal)?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access
        .exchange(db, CLIENT_ID, &dev.device_code)
        .await
        .map_err(|_| DbError::Internal)?;
    let claims = access
        .authenticate(db, &tokens.access_token, None)
        .await
        .map_err(|_| DbError::Internal)?;
    let scope = access
        .seal(db, &claims, name, None)
        .await
        .map_err(|_| DbError::Internal)?;
    Ok((scope, token, access, claims))
}

async fn mcp_call(
    db: &mut bilibi_database::Db,
    registry: &Registry,
    plans: &Plans,
    step_up: &StepUp,
    reviews: &Reviews,
    scope: &Scope,
    authority: &dyn PlanAuthority,
    name: &str,
    arguments: Value,
) -> DbResult<Value> {
    let message = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    match mcp::dispatch(
        db,
        registry,
        plans,
        Some(McpSession {
            scope,
            authority,
            step_up,
            reviews,
            chat: None,
        }),
        &message,
    )
    .await
    {
        McpOutcome::Reply(reply) => Ok(reply),
        _ => Err(DbError::Internal),
    }
}

fn show(label: &str, result: Result<impl std::fmt::Debug, impl std::fmt::Display>) {
    match result {
        Ok(value) => println!("{label}: ok {value:?}"),
        Err(error) => println!("{label}: refused — {error}"),
    }
}

async fn fixture() -> std::io::Result<u16> {
    let app = Router::new()
        .route(
            "/items",
            get(|| async {
                (
                    [(header::SET_COOKIE, "session=server-secret")],
                    Json(json!({
                        "items": [{"id": 1, "name": "Widget", "price": 12.5, "in_stock": true}],
                        "access_token": "remote-token",
                        "next": "https://partner.example/items?page=2&api_key=leak",
                    })),
                )
            }),
        )
        .route(
            "/missing",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "no such item"})),
                )
            }),
        )
        .route("/big", get(|| async { vec![b'x'; 64 * 1024] }))
        .route(
            "/download",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/csv")],
                    vec![b'a'; 1024 * 1024],
                )
                    .into_response()
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "late"
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(port)
}

#[tokio::main]
async fn main() -> DbResult<()> {
    if std::env::var("BILIBI_DISPOSABLE_INTEGRATION_DEMO").as_deref() != Ok("yes") {
        return Err(bilibi_database::Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(
        &std::env::var("DATABASE_URL").map_err(|_| bilibi_database::Error::Invalid)?,
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let integration = services.get::<Integration>(SERVICE)?;
    let schedule = services.get::<Schedule>("base/schedule.store")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get_mut().await?;

    // Fixture: tenant 1 is the operator; user 4 is its grant_all admin. Tenant
    // 2's manager (user 5) may list only; tenant 1's viewer (user 2) nothing.
    client.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING", &[]).await?;
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,true) ON CONFLICT DO NOTHING", &[&LIST]).await?;
    let admin = authentication
        .authenticate(&**client, 1, 4, "walkthrough".into())
        .await?;
    let viewer = authentication
        .authenticate(&**client, 1, 2, "walkthrough".into())
        .await?;
    let other = authentication
        .authenticate(&**client, 2, 5, "walkthrough".into())
        .await?;
    let port = fixture()
        .await
        .map_err(|_| bilibi_database::Error::Internal)?;
    let base = format!("http://127.0.0.1:{port}");
    let call = |operation: &str| Call {
        system: "partner".into(),
        operation: operation.into(),
        owner_type: Some("walkthrough/orders".into()),
        owner_id: Some(17),
        ..Call::default()
    };

    println!("== outgoing");
    let retained = integration
        .send(
            Origin::User(&admin),
            &Call {
                retain_payload: true,
                correlation_id: Some("order-17".into()),
                ..call("items.fetch")
            },
            Outgoing::get(format!(
                "http://alice:hunter2@127.0.0.1:{port}/items?api_key=sekret#frag"
            ))
            .header("Authorization", "Bearer outbound-secret")
            .header("X-Request-Id", "req-1")
            .json(json!({"password": "p4ss", "quantity": 3, "note": "free text"})),
        )
        .await;
    let retained_id = retained
        .as_ref()
        .map(|reply| reply.exchange_id.clone())
        .ok();
    show("retained 200", retained.map(|r| (r.status, r.json())));
    let missing = integration
        .send(
            Origin::User(&admin),
            &call("items.missing"),
            Outgoing::get(format!("{base}/missing")),
        )
        .await;
    let missing_id = missing.as_ref().map(|reply| reply.exchange_id.clone()).ok();
    show(
        "http error is a reply",
        missing.map(|r| (r.status, r.exchange_id)),
    );
    show(
        "body limit",
        integration
            .send(
                Origin::User(&admin),
                &call("items.big"),
                Outgoing::get(format!("{base}/big")).max_body_bytes(1024),
            )
            .await
            .map(|r| r.status),
    );
    let target =
        std::env::temp_dir().join(format!("bilibi-integration-{}.csv", std::process::id()));
    let mut file = tokio::fs::File::create(&target)
        .await
        .map_err(|_| bilibi_database::Error::Internal)?;
    show(
        "system stream",
        integration
            .stream(
                Origin::System,
                &Call {
                    system: "geonames".into(),
                    operation: "reference.download".into(),
                    ..Call::default()
                },
                Outgoing::get(format!("{base}/download")),
                &mut file,
            )
            .await
            .map(|s| {
                (
                    s.status,
                    s.bytes,
                    std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
                )
            }),
    );
    let _ = std::fs::remove_file(&target);
    show(
        "streamed over limit",
        integration
            .stream(
                Origin::System,
                &Call {
                    system: "geonames".into(),
                    operation: "reference.download".into(),
                    ..Call::default()
                },
                Outgoing::get(format!("{base}/download")).max_body_bytes(4096),
                &mut tokio::io::sink(),
            )
            .await
            .map(|s| s.bytes),
    );
    show(
        "connect failure",
        integration
            .send(
                Origin::User(&admin),
                &call("items.fetch"),
                Outgoing::get("http://127.0.0.1:1/items"),
            )
            .await
            .map(|r| r.status),
    );
    show(
        "timeout",
        integration
            .send(
                Origin::User(&admin),
                &call("items.slow"),
                Outgoing::get(format!("{base}/slow")).timeout(Duration::from_millis(500)),
            )
            .await
            .map(|r| r.status),
    );
    show(
        "invalid scheme is not sent",
        integration
            .send(
                Origin::User(&admin),
                &call("items.fetch"),
                Outgoing::get("file:///etc/passwd"),
            )
            .await
            .map(|r| r.status),
    );
    show(
        "empty operation is not sent",
        integration
            .send(
                Origin::User(&admin),
                &call(""),
                Outgoing::get(format!("{base}/items")),
            )
            .await
            .map(|r| r.status),
    );

    println!("== incoming");
    let principal = SystemScope::rehydrate(&**client, 2, None).await?;
    let principal_id = integration
        .record_incoming_principal(
            &principal,
            &Incoming {
                operation: Some("webhook.deliver".into()),
                response_status: Some(200),
                retain_payload: true,
                request_body: Some(json!({"quantity": 3})),
                ..Incoming::default()
            },
        )
        .await?;
    let principal_row = integration.get(&**client, &other, &principal_id).await?;
    if principal_row.tenant_id != Some(2) || principal_row.user_id.is_some() {
        return Err(DbError::Internal);
    }
    let principal_list = integration
        .list(
            &**client,
            &other,
            &Filter {
                direction: Direction::Incoming,
                ..Filter::default()
            },
            1,
            25,
        )
        .await?;
    if !principal_list
        .entries
        .iter()
        .any(|row| row.id == principal_id)
    {
        return Err(DbError::Internal);
    }
    let payload = integration
        .payload(&**client, &admin, &principal_id)
        .await?;
    if payload.request_body.is_none()
        || integration
            .record_incoming_principal(
                &principal,
                &Incoming {
                    response_status: Some(999),
                    ..Incoming::default()
                },
            )
            .await
            .is_ok()
    {
        return Err(DbError::Internal);
    }
    println!("tenant principal incoming row visible without a user");
    show(
        "tenant 2 refused PATCH",
        integration
            .record_incoming(
                &other,
                &Incoming {
                    method: Some("patch".into()),
                    endpoint: Some("/api/companies/100?access_token=leak".into()),
                    operation: Some("company.update".into()),
                    response_status: Some(403),
                    duration_ms: Some(12),
                    connection_id: Some("connection-7".into()),
                    agent_id: Some("agent-42".into()),
                    run_id: Some("run-9".into()),
                    ..Incoming::default()
                },
            )
            .await,
    );
    let refused = integration
        .record_incoming_system(&Incoming {
            method: Some("POST".into()),
            endpoint: Some("/api/v1/operations".into()),
            response_status: Some(401),
            duration_ms: Some(3),
            ..Incoming::default()
        })
        .await;
    let refused_id = refused.as_ref().ok().cloned();
    show("unauthenticated credential (system)", refused);
    show(
        "unknown outcome, operation as endpoint (system)",
        integration
            .record_incoming_system(&Incoming {
                operation: Some("mcp.initialize".into()),
                ..Incoming::default()
            })
            .await,
    );
    show(
        "status 999 refused",
        integration
            .record_incoming_system(&Incoming {
                response_status: Some(999),
                ..Incoming::default()
            })
            .await,
    );

    println!("== visibility");
    for (label, scope, direction) in [
        ("operator admin, outgoing", &admin, Direction::Outgoing),
        ("operator admin, incoming", &admin, Direction::Incoming),
        ("tenant 2 lister, incoming", &other, Direction::Incoming),
        ("tenant 1 viewer, outgoing", &viewer, Direction::Outgoing),
    ] {
        let filter = Filter {
            direction,
            ..Filter::default()
        };
        match integration.list(&**client, scope, &filter, 1, 25).await {
            Ok(page) => {
                println!("{label}: {} rows", page.total_entries);
                for row in page.entries {
                    println!(
                        "  {} tenant={:?} user={:?} {} {:?} {} status={:?} {} error={:?}/{:?} {}ms agent={:?}",
                        row.id, row.tenant_id, row.user_id, row.system, row.method, row.endpoint,
                        row.response_status, row.outcome, row.error_class, row.error_message,
                        row.duration_ms.unwrap_or(-1), row.agent_id
                    );
                }
            }
            Err(error) => println!("{label}: refused — {error}"),
        }
    }
    if let Some(id) = &refused_id {
        show(
            "tenant 2 opens a system row",
            integration.get(&**client, &other, id).await.map(|s| s.id),
        );
        show(
            "operator opens a system row",
            integration
                .get(&**client, &admin, id)
                .await
                .map(|s| (s.id, s.tenant_id)),
        );
    }
    let filtered = Filter {
        direction: Direction::Outgoing,
        outcome: Some(Outcome::HttpError),
        search: "missing".into(),
        ..Filter::default()
    };
    show(
        "search 'missing' + http_error",
        integration
            .list(&**client, &admin, &filtered, 1, 25)
            .await
            .map(|p| {
                p.entries
                    .into_iter()
                    .map(|e| e.operation)
                    .collect::<Vec<_>>()
            }),
    );
    let since = Filter {
        since: Some(SystemTime::now() + Duration::from_secs(60)),
        ..Filter::default()
    };
    show(
        "future since",
        integration
            .list(&**client, &admin, &since, 1, 25)
            .await
            .map(|p| p.total_entries),
    );
    show(
        "page size 30",
        integration
            .list(&**client, &admin, &Filter::default(), 1, 30)
            .await
            .map(|p| p.total_entries),
    );

    println!("== payload");
    if let Some(id) = &retained_id {
        match integration.payload(&**client, &admin, id).await {
            Ok(payload) => {
                for (name, value) in [
                    ("request_headers", payload.request_headers),
                    ("request_body", payload.request_body),
                    ("response_headers", payload.response_headers),
                    ("response_body", payload.response_body),
                ] {
                    println!(
                        "  {name}: {}",
                        value.map_or("none".into(), |v| v.to_string())
                    );
                }
            }
            Err(error) => println!("admin payload: refused — {error}"),
        }
        show(
            "tenant 2 payload (no capability)",
            integration.payload(&**client, &other, id).await.map(|_| ()),
        );
    }
    if let Some(id) = &missing_id {
        show(
            "non-retained payload",
            integration
                .payload(&**client, &admin, id)
                .await
                .map(|p| p.response_body),
        );
    }

    println!("== delete");
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,false) ON CONFLICT DO NOTHING", &[&DELETE]).await?;
    if let Some(id) = &missing_id {
        show(
            "tenant 2 deletes tenant 1 row",
            integration.delete(client, &other, id).await,
        );
        show(
            "operator admin deletes",
            integration
                .delete(
                    client,
                    &admin
                        .clone()
                        .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(id)),
                    id,
                )
                .await,
        );
        show(
            "deleted row",
            integration.get(&**client, &admin, id).await.map(|s| s.id),
        );
        let audit = client
            .query_one(
                "SELECT event,actor_type,actor_id,old_values::text FROM base_audit_mutations WHERE auditable_type='base/integration.exchange' ORDER BY id DESC LIMIT 1",
                &[],
            )
            .await?;
        println!(
            "  audit: {} by {}/{} old={}",
            audit.get::<_, String>(0),
            audit.get::<_, String>(1),
            audit.get::<_, i64>(2),
            audit.get::<_, String>(3)
        );
    }

    println!("== retention");
    if let Some(id) = &retained_id {
        client
            .execute("UPDATE base_integration_exchanges SET occurred_at=now()-interval '40 days' WHERE public_id=$1", &[id])
            .await?;
        show(
            "prune 30 days",
            integration
                .prune_payloads(client, 30, SystemTime::now())
                .await,
        );
        show(
            "prune again",
            integration
                .prune_payloads(client, 30, SystemTime::now())
                .await,
        );
        show(
            "payload after prune",
            integration
                .payload(&**client, &admin, id)
                .await
                .map(|p| (p.request_headers, p.response_body)),
        );
        show(
            "metadata after prune",
            integration
                .get(&**client, &admin, id)
                .await
                .map(|s| (s.operation, s.response_status)),
        );
    }
    println!("== row retention and the bounded count");
    let mut failures = 0;
    let mut check = |label: &str, ok: bool, saw: String| {
        println!("{} {label}: {saw}", if ok { "ok   " } else { "FAIL " });
        failures += u32::from(!ok);
    };
    // 10,050 aged incoming rows for tenant 1, and one row 100 days old.
    client
        .execute(
            "INSERT INTO base_integration_exchanges(public_id,tenant_id,direction,system,operation,endpoint,path,outcome,occurred_at) \
             SELECT 'bulk-'||n,1,'incoming','walkthrough','bulk.read','/bulk','/bulk','success',now()-interval '200 days'-(n||' seconds')::interval \
             FROM generate_series(1,10050) n",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO base_integration_exchanges(public_id,tenant_id,direction,system,operation,endpoint,path,outcome,occurred_at) \
             VALUES('bulk-recent',1,'incoming','walkthrough','bulk.read','/bulk','/bulk','success',now()-interval '100 days')",
            &[],
        )
        .await?;
    let bulk = Filter {
        direction: Direction::Incoming,
        search: "bulk.read".into(),
        ..Filter::default()
    };
    let page = integration.list(&**client, &admin, &bulk, 1, 25).await?;
    check(
        "10,051 matching rows are counted to the cap and marked as more",
        page.total_entries == 10_000 && page.more && page.entries.len() == 25,
        format!(
            "total {} more {} rows {}",
            page.total_entries,
            page.more,
            page.entries.len()
        ),
    );
    let past = integration.list(&**client, &admin, &bulk, 401, 25).await?;
    check(
        "a page past the cap reads nothing",
        past.entries.is_empty() && past.total_pages == 400,
        format!("rows {} pages {}", past.entries.len(), past.total_pages),
    );
    client
        .batch_execute("ANALYZE base_integration_exchanges")
        .await?;
    let plan: String = client
        .query(
            "EXPLAIN SELECT id FROM base_integration_exchanges WHERE occurred_at<now() AND id>0 \
             AND (request_headers IS NOT NULL OR request_body IS NOT NULL OR response_headers IS NOT NULL OR response_body IS NOT NULL) \
             ORDER BY id LIMIT 500",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get::<_, String>(0))
        .collect::<Vec<_>>()
        .join(" ");
    check(
        "the payload prune reads the partial index, not the whole log",
        plan.contains("base_integration_exchanges_payload_idx"),
        plan.chars().take(160).collect(),
    );
    let pruned = integration
        .prune_rows(client, 180, SystemTime::now())
        .await?;
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM base_integration_exchanges WHERE public_id LIKE 'bulk-%'",
            &[],
        )
        .await?
        .get(0);
    check(
        "retention at 180 days deletes the 10,050 older rows and keeps the newer one",
        pruned == 10_050 && left == 1,
        format!("deleted {pruned}, left {left}"),
    );
    let again = integration
        .prune_rows(client, 180, SystemTime::now())
        .await?;
    let page = integration.list(&**client, &admin, &bulk, 1, 25).await?;
    check(
        "a second run deletes nothing, and the small result is counted exactly",
        again == 0 && page.total_entries == 1 && !page.more,
        format!(
            "deleted {again}, total {} more {}",
            page.total_entries, page.more
        ),
    );
    show(
        "retention of 0 days is refused",
        integration.prune_rows(client, 0, SystemTime::now()).await,
    );
    let registered = schedule.definition("base/integration-payload-retention");
    println!(
        "schedule definition: {:?}",
        registered.map(|r| (
            r.key(),
            r.owner(),
            r.definition().expression,
            r.fingerprint().to_string()
        ))
    );

    println!("== AI Connect & PageContracts");
    let (registry, plans, reviews, step_up, pages, sessions) = (
        services.get::<Registry>("base/agent_api.registry")?,
        services.get::<Plans>("base/agent_api.plans")?,
        services.get::<Reviews>("base/agent_api.reviews")?,
        services.get::<StepUp>("base/step_up.gate")?,
        services.get::<PageService<Scope, DbError>>("base/integration.pages")?,
        services.get::<bilibi_base::session::Sessions>("base/session.sessions")?,
    );
    let (op_agent, browser_token, op_access, op_claims) =
        connect_walk_agent(&services, db, 1, 4, "walk-op").await?;
    let op_auth = WalkAuthority {
        access: &op_access,
        claims: op_claims,
        tag: "walk-op",
    };
    let listed = mcp_call(db, &registry, &plans, &step_up, &reviews, &op_agent, &op_auth, "read", json!({ "key": LIST_EXCHANGES, "input": { "direction": "outgoing", "page": 1, "page_size": 25 } })).await?;
    check(
        "agent list succeeds",
        listed["result"]["isError"] == false
            && listed["result"]["structuredContent"]["result"]["entries"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
        format!("{listed}"),
    );
    let bad_page = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "read",
        json!({ "key": LIST_EXCHANGES, "input": { "page": 9_223_372_036_854_775_808_u64 } }),
    )
    .await?;
    check(
        "extreme page rejected on page field",
        bad_page["result"]["isError"] == true
            && bad_page["result"]["structuredContent"]["error"] == "invalid_input"
            && bad_page["result"]["structuredContent"]["fields"]["page"].is_array(),
        format!("{bad_page}"),
    );
    let bad_page_size = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "read",
        json!({ "key": LIST_EXCHANGES, "input": { "page_size": 300 } }),
    )
    .await?;
    check(
        "page_size above AI Connect cap rejected on page_size field",
        bad_page_size["result"]["isError"] == true
            && bad_page_size["result"]["structuredContent"]["error"] == "invalid_input"
            && bad_page_size["result"]["structuredContent"]["fields"]["page_size"].is_array(),
        format!("{bad_page_size}"),
    );

    let seed_a_id = integration
        .send(
            Origin::User(&admin),
            &call("agent.delete"),
            Outgoing::get(format!("{base}/items")),
        )
        .await
        .map_err(|_| DbError::Internal)?
        .exchange_id;
    let seed_b_id = integration
        .send(
            Origin::User(&admin),
            &call("page.delete"),
            Outgoing::get(format!("{base}/items")),
        )
        .await
        .map_err(|_| DbError::Internal)?
        .exchange_id;
    let tenant2_id = integration
        .record_incoming(
            &other,
            &Incoming {
                method: Some("POST".into()),
                endpoint: Some("/mcp".into()),
                operation: Some(LIST_EXCHANGES.into()),
                response_status: Some(200),
                duration_ms: Some(5),
                client_identity: Some("walk-client".into()),
                targets: vec![Target {
                    operation: LIST_EXCHANGES.into(),
                    kind: Some("base/integration.exchange".into()),
                    count: 1,
                    id: Some("ex-1".into()),
                }],
                ..Incoming::default()
            },
        )
        .await?;
    let got = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "read",
        json!({ "key": GET_EXCHANGE, "input": { "id": seed_a_id } }),
    )
    .await?;
    check(
        "agent get succeeds",
        got["result"]["isError"] == false
            && got["result"]["structuredContent"]["result"]["id"] == seed_a_id,
        format!("{got}"),
    );
    let got_meta = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "read",
        json!({ "key": GET_EXCHANGE, "input": { "id": tenant2_id } }),
    )
    .await?;
    check(
        "agent get returns client_identity and targets",
        got_meta["result"]["isError"] == false
            && got_meta["result"]["structuredContent"]["result"]["client_identity"]
                == "walk-client"
            && got_meta["result"]["structuredContent"]["result"]["targets"]
                == json!([{
                    "operation": LIST_EXCHANGES,
                    "kind": "base/integration.exchange",
                    "count": 1,
                    "id": "ex-1"
                }]),
        format!("{got_meta}"),
    );
    let (viewer_agent, _, viewer_access, viewer_claims) =
        connect_walk_agent(&services, db, 1, 2, "walk-view").await?;
    let viewer_auth = WalkAuthority {
        access: &viewer_access,
        claims: viewer_claims,
        tag: "walk-view",
    };
    let denied_payload = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &viewer_agent,
        &viewer_auth,
        "read",
        json!({ "key": PAYLOAD_EXCHANGE, "input": { "id": seed_a_id } }),
    )
    .await?;
    check(
        "unauthorized payload read refused",
        denied_payload["result"]["isError"] == true
            && denied_payload["result"]["structuredContent"]["error"] == "forbidden"
            && denied_payload["result"]["structuredContent"]["reason"] == "missing_capability",
        format!("{denied_payload}"),
    );
    if let Some(ref rid) = retained_id {
        let pay = mcp_call(
            db,
            &registry,
            &plans,
            &step_up,
            &reviews,
            &op_agent,
            &op_auth,
            "read",
            json!({ "key": PAYLOAD_EXCHANGE, "input": { "id": rid } }),
        )
        .await?;
        check(
            "operator payload read succeeds",
            pay["result"]["isError"] == false
                && pay["result"]["structuredContent"]["result"]["id"] == rid.as_str(),
            format!("{pay}"),
        );
    }

    {
        let client = db.get().await?;
        client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,true),(2,5,$2,false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed", &[&DELETE, &LIST]).await?;
    }
    let (other_agent, _, other_access, other_claims) =
        connect_walk_agent(&services, db, 2, 5, "walk-other").await?;
    let other_auth = WalkAuthority {
        access: &other_access,
        claims: other_claims,
        tag: "walk-other",
    };
    let no_list_plan = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &other_agent,
        &other_auth,
        "plan",
        json!({ "operations": [{ "key": DELETE_EXCHANGE, "input": { "id": tenant2_id } }] }),
    )
    .await?;
    check(
        "delete without list refused at preview",
        no_list_plan["result"]["isError"] == false
            && no_list_plan["result"]["structuredContent"]["valid"] == false
            && no_list_plan["result"]["structuredContent"]["results"][0]["error"]["code"]
                == "missing_capability",
        no_list_plan["result"]["structuredContent"]["results"].to_string(),
    );

    let del_plan = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "plan",
        json!({ "operations": [{ "key": DELETE_EXCHANGE, "input": { "id": seed_a_id } }] }),
    )
    .await?;
    check(
        "AI connection cannot preview delete without a person",
        del_plan["result"]["isError"] == false
            && del_plan["result"]["structuredContent"]["valid"] == false
            && del_plan["result"]["structuredContent"]["results"][0]["error"]["code"] == "rejected"
            && del_plan["result"]["structuredContent"]["results"][0]["error"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)),
        del_plan["result"]["structuredContent"]["results"].to_string(),
    );
    {
        let op_client = db.get_mut().await?;
        integration
            .delete(
                op_client,
                &admin
                    .clone()
                    .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(&seed_a_id)),
                &seed_a_id,
            )
            .await?;
    }
    let gone = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "read",
        json!({ "key": GET_EXCHANGE, "input": { "id": seed_a_id } }),
    )
    .await?;
    check(
        "deleted exchange no longer found",
        gone["result"]["isError"] == true
            && gone["result"]["structuredContent"]["error"] == "not_found",
        format!("{gone}"),
    );
    let gone_plan = mcp_call(
        db,
        &registry,
        &plans,
        &step_up,
        &reviews,
        &op_agent,
        &op_auth,
        "plan",
        json!({ "operations": [{ "key": DELETE_EXCHANGE, "input": { "id": seed_a_id } }] }),
    )
    .await?;
    check(
        "delete missing exchange returns not_found at preview",
        gone_plan["result"]["isError"] == false
            && gone_plan["result"]["structuredContent"]["valid"] == false
            && gone_plan["result"]["structuredContent"]["results"][0]["error"]["code"]
                == "not_found",
        gone_plan["result"]["structuredContent"]["results"].to_string(),
    );

    let browser_scope = {
        let client = db.get().await?;
        sessions.check(&**client, &browser_token).await?
    };
    let path_map = HashMap::from([("id".to_owned(), seed_b_id.clone())]);
    let empty_q = HashMap::new();
    let mut page = pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&browser_scope),
            operation: "exchange",
            path: &path_map,
            query: &empty_q,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(DbError::Internal)?;
    let confirm = page
        .update(LiveRequest {
            db,
            scope: &browser_scope,
            credential: &browser_token,
            input: LiveInput::Event(&json!({ "type": "confirm_delete" })),
        })
        .await?;
    check(
        "page confirm dialog rendered",
        confirm.html.contains("exchange-delete-confirm"),
        String::new(),
    );
    let refused = page
        .update(LiveRequest {
            db,
            scope: &browser_scope,
            credential: &browser_token,
            input: LiveInput::Event(&json!({ "type": "delete", "deletion_phrase": "wrong" })),
        })
        .await?;
    check(
        "wrong deletion phrase keeps typed confirmation open",
        refused.redirect.is_none()
            && refused.html.contains("exchange-delete-confirm")
            && refused.html.contains("permanently delete"),
        refused.html.clone(),
    );
    let done = page
        .update(LiveRequest {
            db,
            scope: &browser_scope,
            credential: &browser_token,
            input: LiveInput::Event(&json!({
                "type": "delete",
                "deletion_phrase": bilibi_tenancy::deletion_phrase(&seed_b_id),
            })),
        })
        .await?;
    check(
        "page delete via PageContracts redirects",
        done.redirect.as_deref() == Some("/system/api-exchanges") && done.flash.is_some(),
        format!("{:?}", done.redirect),
    );

    if failures > 0 {
        println!("{failures} check(s) failed");
        return Err(DbError::Internal);
    }
    Ok(())
}
