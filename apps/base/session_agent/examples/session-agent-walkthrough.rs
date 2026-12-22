//! Disposable-database walkthrough for `base/session_agent` over MCP (`read`,
//! `plan`, `commit`) and `PageContracts` (`/system/sessions`, `/settings/sessions`,
//! and `session.dashboard-stats`). Never prints credentials or session tokens.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_base::{
    authz::grants::Grants,
    session::{OWN_PATH, OWN_SIGN_OUT, OWN_SIGN_OUT_OTHERS, PATH, TERMINATE},
    step_up::StepUp,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "session-agent-walkthrough", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

struct Connector<'a> {
    scope: &'a Scope,
    authority: &'a dyn PlanAuthority,
    registry: &'a Registry,
    plans: &'a Plans,
    step_up: &'a StepUp,
    reviews: &'a Reviews,
}
impl Connector<'_> {
    async fn raw_call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let result = mcp::dispatch(
            db,
            self.registry,
            self.plans,
            Some(Session {
                scope: self.scope,
                authority: self.authority,
                step_up: self.step_up,
                reviews: self.reviews,
                chat: None,
            }),
            &message,
        )
        .await;
        let Outcome::Reply(reply) = result else {
            return Err(format!("{name} did not return an MCP reply").into());
        };
        Ok(reply)
    }
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let reply = self.raw_call(db, name, arguments).await?;
        if reply["result"]["isError"] != false {
            return Err(format!("{name} refused: {}", reply["result"]["structuredContent"]).into());
        }
        Ok(reply["result"]["structuredContent"].clone())
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let answer = self
            .call(db, "read", json!({ "key": key, "input": input }))
            .await
            .map_err(|error| format!("{key}: {error}"))?;
        Ok(answer["result"].clone())
    }
    async fn plan(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "plan", json!({ "operations": operations }))
            .await
    }
    async fn commit(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "commit", json!({ "operations": operations }))
            .await
    }
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let ops = json!([{ "key": key, "input": input }]);
        let preview = self.plan(db, &ops).await?;
        if preview["valid"] != true {
            return Err(format!("{key} preview refused: {}", preview["results"]).into());
        }
        self.commit(db, &ops).await
    }
}

async fn connect_agent(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
    name: &str,
) -> Result<(Scope, String, Arc<AgentAccess>, AgentClaims)> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access.start_device(db, CLIENT_ID, name).await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let scope = access.seal(db, &claims, name, None).await?;
    Ok((scope, login.token, access, claims))
}

async fn login_with_device(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
    ip: &str,
    ua: &str,
) -> Result<String> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let client = db.get().await?;
    let _ = app
        .security
        .sessions
        .describe(&**client, &login.token, Some(ip), Some(ua))
        .await?;
    Ok(login.token)
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_SESSION_AGENT_DEMO").as_deref() != Ok("yes") {
        return Err(
            "set BILIBI_DISPOSABLE_SESSION_AGENT_DEMO=yes and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35584")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_base::step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;

    let (op_scope, op_token, op_access, op_claims) =
        connect_agent(db, &app, "ai@agent.my", "Session operator walkthrough").await?;
    let op_auth = AgentAuthority {
        access: &op_access,
        claims: op_claims,
    };
    let operator = Connector {
        scope: &op_scope,
        authority: &op_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    let (staff_scope, staff_primary_token, staff_access, staff_claims) =
        connect_agent(db, &app, "staff@example.test", "Session staff walkthrough").await?;
    let staff_auth = AgentAuthority {
        access: &staff_access,
        claims: staff_claims,
    };
    let staff = Connector {
        scope: &staff_scope,
        authority: &staff_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    // Seed two additional staff browser sessions with user agent metadata.
    let extra_a_token = login_with_device(
        db,
        &app,
        "staff@example.test",
        "198.51.100.10",
        "Mozilla/5.0 (X11; Linux x86_64) Chrome/131.0",
    )
    .await?;
    let extra_b_token = login_with_device(
        db,
        &app,
        "staff@example.test",
        "198.51.100.11",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X) Safari/605.1",
    )
    .await?;

    println!("== 1. Operator list and non-operator refusal");
    let op_list = operator
        .read(db, bilibi_session_agent::SESSION_LIST, json!({}))
        .await?;
    let entries = op_list["entries"].as_array().ok_or("entries array")?;
    assert!(
        entries.len() >= 4,
        "expected at least 4 active sessions, got {}",
        entries.len()
    );
    let linux_entry = entries
        .iter()
        .find(|row| row["ip_address"] == "198.51.100.10")
        .ok_or("missing extra_a in operator list")?;
    let linux_key = linux_entry["session_key"]
        .as_str()
        .ok_or("session_key string")?
        .to_owned();
    assert_eq!(linux_entry["is_current"], false);

    for (connector, key) in [
        (&operator, bilibi_session_agent::SESSION_LIST),
        (&staff, bilibi_session_agent::OWN_LIST),
    ] {
        let first = connector.read(db, key, json!({})).await?;
        let far = connector
            .read(db, key, json!({ "page": 9_223_372_036_854_775_807_u64 }))
            .await?;
        assert_eq!(far["page"], 9_223_372_036_854_775_807_u64);
        assert_eq!(far["total_entries"], first["total_entries"]);
        assert_eq!(far["entries"], json!([]));
        let overflow = connector
            .raw_call(
                db,
                "read",
                json!({ "key": key, "input": { "page": 9_223_372_036_854_775_808_u64 } }),
            )
            .await?;
        assert_eq!(overflow["result"]["isError"], true);
    }

    let denied_list = staff
        .raw_call(
            db,
            "read",
            json!({ "key": bilibi_session_agent::SESSION_LIST, "input": {} }),
        )
        .await?;
    assert_eq!(denied_list["result"]["isError"], true);
    let denied_terminate = staff
        .plan(
            db,
            &json!([{ "key": TERMINATE, "input": { "session_key": linux_key } }]),
        )
        .await?;
    assert_eq!(denied_terminate["valid"], false);

    println!(
        "== 2. Operator terminates extra_a over MCP (and cannot terminate own holder session)"
    );
    let op_holder = entries
        .iter()
        .find(|row| row["is_current"] == true)
        .and_then(|row| row["session_key"].as_str())
        .ok_or("missing operator holder is_current session")?
        .to_owned();
    let self_terminate = operator
        .plan(
            db,
            &json!([{ "key": TERMINATE, "input": { "session_key": op_holder } }]),
        )
        .await?;
    assert_eq!(self_terminate["valid"], false);
    assert!(self_terminate
        .to_string()
        .contains("You cannot terminate your current session."));
    let term_res = operator
        .write(db, TERMINATE, json!({ "session_key": linux_key }))
        .await?;
    assert_eq!(
        term_res["results"][0]["result"]["result"]["terminated"],
        true
    );
    assert!(
        app.security.guard(db, &extra_a_token).await.is_err(),
        "terminated extra_a session must no longer guard"
    );

    println!("== 3. Own session list & single sign_out over MCP (plus stale UI race check)");
    let own_before = staff
        .read(db, bilibi_session_agent::OWN_LIST, json!({}))
        .await?;
    let own_entries = own_before["entries"].as_array().ok_or("own entries")?;
    assert_eq!(own_entries.len(), 2, "expected primary + extra_b active");
    assert_eq!(own_before["other_count"], 1);
    let primary_entry = own_entries
        .iter()
        .find(|row| row["is_current"] == true)
        .ok_or("missing primary holder is_current session")?;
    let primary_key = primary_entry["session_key"]
        .as_str()
        .ok_or("primary session_key string")?
        .to_owned();
    let self_sign_out = staff
        .plan(
            db,
            &json!([{ "key": OWN_SIGN_OUT, "input": { "session_key": primary_key } }]),
        )
        .await?;
    assert_eq!(self_sign_out["valid"], false);
    assert!(self_sign_out
        .to_string()
        .contains("This device stays signed in from this page."));
    let mac_entry = own_entries
        .iter()
        .find(|row| row["ip_address"] == "198.51.100.11")
        .ok_or("missing extra_b in own list")?;
    assert_eq!(mac_entry["is_current"], false);
    let mac_key = mac_entry["session_key"]
        .as_str()
        .ok_or("mac session_key string")?
        .to_owned();
    let staff_browser_primary = app.security.guard(db, &staff_primary_token).await?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/session_agent.pages")?;
    let empty_query = HashMap::new();
    let mut own_race_live = pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&staff_browser_primary),
            operation: "own",
            path: &empty_query,
            query: &empty_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("own race live state")?;
    let _ = own_race_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Refresh,
        })
        .await?;
    let race_dialog = own_race_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Event(&json!({ "type": "request_sign_out", "key": mac_key })),
        })
        .await?;
    assert!(race_dialog.html.contains("sign-out-session-confirm"));

    let sign_out_res = staff
        .write(db, OWN_SIGN_OUT, json!({ "session_key": mac_key }))
        .await?;
    assert_eq!(
        sign_out_res["results"][0]["result"]["result"]["signed_out"],
        true
    );
    assert!(
        app.security.guard(db, &extra_b_token).await.is_err(),
        "signed-out extra_b session must no longer guard"
    );
    let race_done = own_race_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Event(&json!({ "type": "sign_out" })),
        })
        .await?;
    assert!(race_done.html.contains("That session had already ended."));

    println!("== 4. Own sign_out_others over MCP preserves non-listed sessions");
    let extra_c_token = login_with_device(
        db,
        &app,
        "staff@example.test",
        "198.51.100.12",
        "Mozilla/5.0 (Windows NT 10.0) Edge/130.0",
    )
    .await?;
    let mut own_live = pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&staff_browser_primary),
            operation: "own",
            path: &empty_query,
            query: &empty_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("own live state")?;
    let _ = own_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Refresh,
        })
        .await?;
    let own_html = own_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Event(&json!({ "type": "request_sign_out_others" })),
        })
        .await?;
    assert!(own_html.html.contains("sign-out-other-sessions-confirm"));
    let own_done = own_live
        .update(LiveRequest {
            db,
            scope: &staff_browser_primary,
            credential: &staff_primary_token,
            input: LiveInput::Event(&json!({ "type": "sign_out_others" })),
        })
        .await?;
    assert!(own_done.html.contains("1 other session signed out."));
    assert!(
        app.security.guard(db, &extra_c_token).await.is_err(),
        "extra_c should be ended by sign_out_others"
    );
    assert!(
        app.security.guard(db, &staff_primary_token).await.is_ok(),
        "current browser session must remain open"
    );

    println!("== 5. MCP own.sign_out_others + operator /system/sessions page + dashboard panel");
    let extra_d_token = login_with_device(
        db,
        &app,
        "staff@example.test",
        "198.51.100.13",
        "Mozilla/5.0 (X11; Linux x86_64) Firefox/132.0",
    )
    .await?;
    let others_res = staff.write(db, OWN_SIGN_OUT_OTHERS, json!({})).await?;
    assert_eq!(
        others_res["results"][0]["result"]["result"]["signed_out_count"],
        1
    );
    assert!(app.security.guard(db, &extra_d_token).await.is_err());
    assert!(
        app.security.guard(db, &staff_primary_token).await.is_ok(),
        "holder session must stay signed in after MCP own.sign_out_others"
    );
    let own_after_others = staff
        .read(db, bilibi_session_agent::OWN_LIST, json!({}))
        .await?;
    assert_eq!(own_after_others["other_count"], 0);
    let remaining_own = own_after_others["entries"]
        .as_array()
        .ok_or("remaining own entries")?;
    assert_eq!(remaining_own.len(), 1);
    assert_eq!(remaining_own[0]["is_current"], true);

    let op_browser = app.security.guard(db, &op_token).await?;
    let extra_op_view_target_token = login_with_device(
        db,
        &app,
        "staff@example.test",
        "198.51.100.14",
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)",
    )
    .await?;
    let op_rendered = pages
        .0
        .render(PageRequest {
            db,
            scope: Some(&op_browser),
            operation: "index",
            path: &empty_query,
            query: &empty_query,
            body: &[],
            framed: false,
        })
        .await?;
    assert!(op_rendered.html.contains("198.51.100.14"));
    let own_rendered = pages
        .0
        .render(PageRequest {
            db,
            scope: Some(&op_browser),
            operation: "own",
            path: &empty_query,
            query: &empty_query,
            body: &[],
            framed: false,
        })
        .await?;
    assert!(own_rendered.html.contains(OWN_PATH) || own_rendered.html.contains("Your sessions"));

    let panel_path = HashMap::from([(
        "entry".to_owned(),
        "base-dashboard-session-stats".to_owned(),
    )]);
    let panel_query = HashMap::from([
        ("editing".to_owned(), "false".to_owned()),
        ("refresh".to_owned(), "0".to_owned()),
    ]);
    let mut panel = pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&op_browser),
            operation: "dashboard-stats",
            path: &panel_path,
            query: &panel_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("dashboard panel")?;
    let panel_body = panel
        .update(LiveRequest {
            db,
            scope: &op_browser,
            credential: &op_token,
            input: LiveInput::Refresh,
        })
        .await?;
    assert!(panel_body.html.contains(PATH));
    assert!(panel_body.html.contains("Open"));
    assert!(panel_body.html.contains("Signed-in users"));
    assert!(!panel_body.html.contains("Durable"));
    assert!(!panel_body.html.contains("Platform"));

    let op_list_after = operator
        .read(db, bilibi_session_agent::SESSION_LIST, json!({}))
        .await?;
    let target_key = op_list_after["entries"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["ip_address"] == "198.51.100.14")
                .and_then(|row| row["session_key"].as_str())
        })
        .ok_or("missing 198.51.100.14")?
        .to_owned();
    let current_key = op_list_after["entries"].as_array().and_then(|rows| {
        rows.iter()
            .find(|row| {
                row["session_key"]
                    .as_str()
                    .is_some_and(|key| key != target_key)
                    && row["user_id"] == op_scope.user()
            })
            .and_then(|row| row["session_key"].as_str())
    });
    let mut op_live = pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&op_browser),
            operation: "index",
            path: &empty_query,
            query: &empty_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("operator live state")?;
    let _ = op_live
        .update(LiveRequest {
            db,
            scope: &op_browser,
            credential: &op_token,
            input: LiveInput::Refresh,
        })
        .await?;
    if let Some(op_self_key) = current_key {
        let self_refused = op_live
            .update(LiveRequest {
                db,
                scope: &op_browser,
                credential: &op_token,
                input: LiveInput::Event(
                    &json!({ "type": "request_terminate", "key": op_self_key }),
                ),
            })
            .await?;
        assert!(self_refused
            .html
            .contains("You cannot terminate your current session."));
    }
    let confirm = op_live
        .update(LiveRequest {
            db,
            scope: &op_browser,
            credential: &op_token,
            input: LiveInput::Event(&json!({ "type": "request_terminate", "key": target_key })),
        })
        .await?;
    assert!(confirm.html.contains("terminate-session-confirm"));
    let term_done = op_live
        .update(LiveRequest {
            db,
            scope: &op_browser,
            credential: &op_token,
            input: LiveInput::Event(&json!({ "type": "terminate" })),
        })
        .await?;
    assert!(term_done.html.contains("Session terminated."));
    assert!(app
        .security
        .guard(db, &extra_op_view_target_token)
        .await
        .is_err());

    let audit_rows: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='session' AND old_values->>'payload'='[redacted]'",
            &[],
        )
        .await?
        .get(0);
    assert!(
        audit_rows >= 5,
        "expected at least 5 audited session-ending actions, got {audit_rows}"
    );
    println!("session-agent-walkthrough ok ({audit_rows} audit rows)");
    Ok(())
}
