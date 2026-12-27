//! Disposable-database walkthrough for `base/system_agent` over MCP (`read`,
//! `plan`, `commit`) and `PageContracts`, plus the Feedback list's paging,
//! filtered empty state and search. Never prints credentials or 2FA codes.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_base::{authz::grants::Grants, step_up::StepUp};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_system_instance::{InstallationMode, INSTANCE_ROLE_KEY};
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
                .prove(tx, &self.claims, true, "system-agent-walkthrough", None)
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
    async fn read(&self, db: &mut Db, key: &str) -> Result<Value> {
        let answer = self
            .call(db, "read", json!({ "key": key, "input": {} }))
            .await
            .map_err(|error| format!("{key}: {error}"))?;
        Ok(answer["result"].clone())
    }
    async fn plan(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "plan", json!({ "operations": operations }))
            .await
    }
    async fn commit(
        &self,
        db: &mut Db,
        operations: &Value,
        plan: &Value,
        step_up_code: Option<&str>,
    ) -> Result<Value> {
        let mut args = json!({ "operations": operations, "request_key":plan["request_key"] });
        if let Some(code) = step_up_code {
            args["step_up_code"] = json!(code);
        }
        self.call(db, "commit", args).await
    }
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let ops = json!([{ "key": key, "input": input }]);
        let preview = self.plan(db, &ops).await?;
        if preview["valid"] != true {
            return Err(format!("{key} preview refused: {}", preview["results"]).into());
        }
        self.commit(db, &ops, &preview, None).await
    }
}

fn totp_code(key: &str, offset: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for c in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(c.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let step = (now / 30 + offset) as u64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}

async fn enroll_totp(db: &mut Db, app: &bilibi_web::App, scope: &Scope) -> Result<String> {
    let enrollment = app
        .user
        .begin_two_factor(db, scope, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    app.user
        .confirm_two_factor(db, scope, &totp_code(&enrollment.key, -1))
        .await?;
    Ok(enrollment.key)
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

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_SYSTEM_AGENT_DEMO").as_deref() != Ok("yes") {
        return Err(
            "set BILIBI_DISPOSABLE_SYSTEM_AGENT_DEMO=yes and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) \
             VALUES(1,'Operator','Platform Co','PLAT','admin@example.test',1,4,1) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35583")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_base::step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;

    let (ai_scope, ai_token, ai_access, ai_claims) =
        connect_agent(db, &app, "ai@agent.my", "System Core Admin walkthrough").await?;
    let ai_browser = app.security.guard(db, &ai_token).await?;
    let ai_totp = enroll_totp(db, &app, &ai_browser).await?;
    // Clear the browser's fresh 2FA window from enrollment so the Full-access
    // agent connection must present a 2FA code for step-up actions.
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET stepped_up_at=NULL,step_up_used_at=NULL,step_up_spent_at=NULL WHERE user_id=$1",
            &[&ai_browser.user()],
        )
        .await?;
    let ai_connection = ai_claims.connection;
    let ai_auth = AgentAuthority {
        access: &ai_access,
        claims: ai_claims,
    };
    let ai = Connector {
        scope: &ai_scope,
        authority: &ai_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    let (owner_scope, owner_token, owner_access, owner_claims) =
        connect_agent(db, &app, "admin@example.test", "System Owner walkthrough").await?;
    let owner_browser = app.security.guard(db, &owner_token).await?;
    let owner_totp = enroll_totp(db, &app, &owner_browser).await?;
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET stepped_up_at=NULL,step_up_used_at=NULL,step_up_spent_at=NULL WHERE user_id=$1",
            &[&owner_browser.user()],
        )
        .await?;
    let owner_auth = AgentAuthority {
        access: &owner_access,
        claims: owner_claims,
    };
    let owner = Connector {
        scope: &owner_scope,
        authority: &owner_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    println!("== 1. Locale read & set");
    let before_locale = ai.read(db, bilibi_system_agent::LOCALE_READ).await?;
    assert!(before_locale["supported"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["code"] == "en-MY")));
    let bad_locale = ai
        .plan(
            db,
            &json!([{
                "key": bilibi_base::system::LOCALE_SET,
                "input": { "locale": "xx-BAD" }
            }]),
        )
        .await?;
    assert_eq!(bad_locale["valid"], false);
    let set_locale = ai
        .write(
            db,
            bilibi_base::system::LOCALE_SET,
            json!({ "locale": "en-MY" }),
        )
        .await?;
    assert_eq!(
        set_locale["results"][0]["result"]["result"]["locale"],
        "en-MY"
    );

    println!("== 2. Instance read & same-role save (no 2FA required)");
    let before_instance = ai.read(db, bilibi_system_agent::INSTANCE_READ).await?;
    assert_eq!(before_instance["role"], "development");
    let save_role = ai
        .write(
            db,
            bilibi_base::system::INSTANCE_SAVE,
            json!({
                "expected_role": "development",
                "role": "development"
            }),
        )
        .await?;
    assert_eq!(
        save_role["results"][0]["result"]["result"]["role"],
        "development"
    );

    println!("== 3. Instance stale expected_role + role change step-up");
    let stale_role = ai
        .plan(
            db,
            &json!([{
                "key": bilibi_base::system::INSTANCE_SAVE,
                "input": { "expected_role": "staging", "role": "staging" }
            }]),
        )
        .await?;
    assert_eq!(stale_role["valid"], false);

    let role_ops = json!([{
        "key": bilibi_base::system::INSTANCE_SAVE,
        "input": {
            "expected_role": "development",
            "role": "staging"
        }
    }]);
    let role_plan = ai.plan(db, &role_ops).await?;
    assert_eq!(role_plan["valid"], true);
    let role_missing_2fa = ai
        .raw_call(
            db,
            "commit",
            json!({ "operations": role_ops, "request_key":role_plan["request_key"] }),
        )
        .await?;
    assert_eq!(role_missing_2fa["result"]["isError"], true);
    assert_eq!(
        role_missing_2fa["result"]["structuredContent"]["error"],
        "step_up_required"
    );
    let role_saved = ai
        .commit(db, &role_ops, &role_plan, Some(&totp_code(&ai_totp, 0)))
        .await?;
    assert_eq!(
        role_saved["results"][0]["result"]["result"]["role"],
        "staging"
    );
    let back_ops = json!([{
        "key": bilibi_base::system::INSTANCE_SAVE,
        "input": {
            "expected_role": "staging",
            "role": "development"
        }
    }]);
    let back_plan = ai.plan(db, &back_ops).await?;
    ai.commit(db, &back_ops, &back_plan, Some(&totp_code(&ai_totp, 1)))
        .await?;

    println!("== 4. Non-Core-Admin refused on instance, non-owner refused on installation_mode");
    let owner_instance = owner
        .raw_call(
            db,
            "read",
            json!({ "key": bilibi_system_agent::INSTANCE_READ, "input": {} }),
        )
        .await?;
    assert_eq!(owner_instance["result"]["isError"], true);
    let ai_install = ai
        .raw_call(
            db,
            "read",
            json!({ "key": bilibi_system_agent::INSTALLATION_MODE_READ, "input": {} }),
        )
        .await?;
    assert_eq!(ai_install["result"]["isError"], true);

    println!("== 5. Owner installation mode read & switch with fresh 2FA");
    let mode_before = owner
        .read(db, bilibi_system_agent::INSTALLATION_MODE_READ)
        .await?;
    assert_eq!(mode_before["mode"], InstallationMode::Shared.as_str());
    let mode_ops = json!([{
        "key": bilibi_base::system::INSTALLATION_MODE_SET,
        "input": { "expected_mode": "shared", "mode": "isolated" }
    }]);
    let mode_plan = owner.plan(db, &mode_ops).await?;
    let mode_missing_2fa = owner
        .raw_call(
            db,
            "commit",
            json!({ "operations": mode_ops, "request_key":mode_plan["request_key"] }),
        )
        .await?;
    assert_eq!(mode_missing_2fa["result"]["isError"], true);
    assert_eq!(
        mode_missing_2fa["result"]["structuredContent"]["error"],
        "step_up_required"
    );
    let mode_isolated = owner
        .commit(db, &mode_ops, &mode_plan, Some(&totp_code(&owner_totp, 0)))
        .await?;
    assert_eq!(
        mode_isolated["results"][0]["result"]["result"]["mode"],
        "isolated"
    );
    let shared = json!([{
        "key": bilibi_base::system::INSTALLATION_MODE_SET,
        "input": { "expected_mode": "isolated", "mode": "shared" }
    }]);
    let shared_plan = owner.plan(db, &shared).await?;
    owner
        .commit(db, &shared, &shared_plan, Some(&totp_code(&owner_totp, 1)))
        .await?;

    println!("== 6. Browser PageContracts path (base/settings_editor.pages for ui.locale)");
    let settings_pages = app
        .services
        .get::<PageService<Scope, Error>>("base/settings_editor.pages")?;
    let empty = HashMap::new();
    let mut state = settings_pages
        .0
        .mount(PageRequest {
            db,
            operation: "global",
            scope: Some(&ai_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("settings page did not mount")?;
    state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "edit_setting",
                "key": "ui.locale"
            })),
            db,
        })
        .await?;
    let body = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                "key": "ui.locale",
                "settings[ui.locale]": "en-GB"
            })),
            db,
        })
        .await?;
    assert!(body.html.contains("1 setting updated."));

    println!("== 7. Diagnostics list, clear, audit, and live status-bar wake");
    let recorder = app
        .services
        .get::<bilibi_perf::Recorder>("base/perf.recorder")?;
    let mut wake = recorder.subscribe_diagnostics();
    db.get()
        .await?
        .execute(
            "INSERT INTO base_perf_diagnostics (severity, source, kind, message, count, first_seen, last_seen) \
             VALUES ('error', 'walkthrough/source', 'walkthrough.err', 'Walkthrough error occurred.', 2, now(), now()), \
                    ('warning', 'walkthrough/source', 'walkthrough.warn', 'Walkthrough warning occurred.', 3, now(), now()) \
             ON CONFLICT (severity, source, kind) DO UPDATE SET count = excluded.count, last_seen = excluded.last_seen",
            &[],
        )
        .await?;
    let listed = ai.read(db, bilibi_system_agent::DIAGNOSTICS_LIST).await?;
    assert_eq!(listed["errors"], 2);
    assert_eq!(listed["warnings"], 3);
    assert_eq!(listed["groups"], 2);
    let clear_ops = json!([{ "key": bilibi_perf::DIAGNOSTICS_CLEAR, "input": {} }]);
    let clear_preview = ai.plan(db, &clear_ops).await?;
    assert_eq!(clear_preview["valid"], true);
    assert_eq!(
        clear_preview["results"][0]["preview"]["result"]["recorded_groups"],
        2
    );
    assert_eq!(
        clear_preview["results"][0]["preview"]["result"]["recorded_errors"],
        2
    );
    assert_eq!(
        clear_preview["results"][0]["preview"]["result"]["recorded_warnings"],
        3
    );
    let (viewer_scope, viewer_token, viewer_access, viewer_claims) =
        connect_agent(db, &app, "viewer@example.test", "System Viewer walkthrough").await?;
    let viewer_browser = app.security.guard(db, &viewer_token).await?;
    let viewer_auth = AgentAuthority {
        access: &viewer_access,
        claims: viewer_claims,
    };
    let viewer = Connector {
        scope: &viewer_scope,
        authority: &viewer_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };
    let viewer_list_denied = viewer
        .raw_call(
            db,
            "read",
            json!({ "key": bilibi_system_agent::DIAGNOSTICS_LIST, "input": {} }),
        )
        .await?;
    assert_eq!(viewer_list_denied["result"]["isError"], true);
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles (tenant_id, user_id, role_id) \
             SELECT 1, 2, id FROM roles WHERE tenant_id = 1 AND code = 'system_viewer' \
             ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let viewer_listed = viewer
        .read(db, bilibi_system_agent::DIAGNOSTICS_LIST)
        .await?;
    assert_eq!(viewer_listed["groups"], 2);
    let viewer_clear_denied = viewer.plan(db, &clear_ops).await?;
    assert_eq!(viewer_clear_denied["valid"], false);
    let viewer_diag_pages = app
        .services
        .get::<PageService<Scope, Error>>("base/system_agent.diagnostics-pages")?;
    let mut viewer_diag_state = viewer_diag_pages
        .0
        .mount(PageRequest {
            db,
            operation: "index",
            scope: Some(&viewer_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("viewer diagnostics page did not mount")?;
    let viewer_page_html = viewer_diag_state
        .update(LiveRequest {
            scope: &viewer_browser,
            credential: &viewer_token,
            input: LiveInput::Refresh,
            db,
        })
        .await?;
    assert!(!viewer_page_html.html.contains("request_clear_diagnostics"));
    let viewer_event_denied = viewer_diag_state
        .update(LiveRequest {
            scope: &viewer_browser,
            credential: &viewer_token,
            input: LiveInput::Event(&json!({ "type": "request_clear_diagnostics" })),
            db,
        })
        .await?;
    assert!(viewer_event_denied
        .html
        .contains("You do not have permission to clear server diagnostics."));
    assert!(!viewer_event_denied
        .html
        .contains("diagnostics-clear-confirm"));
    let cleared = ai.commit(db, &clear_ops, &clear_preview, None).await?;
    assert_eq!(
        cleared["results"][0]["result"]["result"]["cleared_groups"],
        2
    );
    assert_eq!(
        cleared["results"][0]["result"]["result"]["cleared_errors"],
        2
    );
    assert_eq!(
        cleared["results"][0]["result"]["result"]["cleared_warnings"],
        3
    );
    let change = wake.try_recv()?;
    assert_eq!(change.tenant, ai_browser.tenant());
    assert_eq!(change.user, None);
    let after_clear = ai.read(db, bilibi_system_agent::DIAGNOSTICS_LIST).await?;
    assert_eq!(after_clear["groups"], 0);

    // Prove the browser ConfirmDialog -> PageContracts -> status-bar wake path.
    db.get()
        .await?
        .execute(
            "INSERT INTO base_perf_diagnostics (severity, source, kind, message, count, first_seen, last_seen) \
             VALUES ('warning', 'walkthrough/ui', 'walkthrough.ui.warn', 'Walkthrough UI warning.', 1, now(), now()) \
             ON CONFLICT (severity, source, kind) DO UPDATE SET count = excluded.count, last_seen = excluded.last_seen",
            &[],
        )
        .await?;
    let diag_pages = app
        .services
        .get::<PageService<Scope, Error>>("base/system_agent.diagnostics-pages")?;
    let mut status_state = diag_pages
        .0
        .mount(PageRequest {
            db,
            operation: "status",
            scope: Some(&ai_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("diagnostics status embed did not mount")?;
    let mut status_subs = status_state.subscriptions();
    assert_eq!(status_subs.len(), 1);
    let status_before = status_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Refresh,
            db,
        })
        .await?;
    assert!(status_before.html.contains("1 warning"));
    let mut diag_state = diag_pages
        .0
        .mount(PageRequest {
            db,
            operation: "index",
            scope: Some(&ai_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("diagnostics page did not mount")?;
    let confirm_open = diag_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "request_clear_diagnostics" })),
            db,
        })
        .await?;
    assert!(confirm_open.html.contains("diagnostics-clear-confirm"));
    let confirm_cancelled = diag_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "cancel_clear_diagnostics" })),
            db,
        })
        .await?;
    assert!(!confirm_cancelled.html.contains("diagnostics-clear-confirm"));
    diag_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "request_clear_diagnostics" })),
            db,
        })
        .await?;
    let diag_cleared = diag_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "confirm_clear_diagnostics" })),
            db,
        })
        .await?;
    assert!(diag_cleared.html.contains("Server diagnostics cleared."));
    assert!(!diag_cleared.html.contains("diagnostics-clear-confirm"));
    assert!(!diag_cleared.html.contains("request_clear_diagnostics"));
    let status_wake = status_subs[0].receiver.try_recv()?;
    assert_eq!(status_wake.tenant, ai_browser.tenant());
    let status_after = status_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Refresh,
            db,
        })
        .await?;
    assert!(!status_after.html.contains("1 warning"));
    let flash_dismissed = diag_state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "clear-flash", "key": "success" })),
            db,
        })
        .await?;
    assert!(!flash_dismissed.html.contains("Server diagnostics cleared."));

    println!(
        "== 8. Feedback inbox: AI attribution, stale page, filtered empty state, backslash search"
    );
    let submitted = ai
        .write(
            db,
            bilibi_system_agent::FEEDBACK_SUBMIT,
            json!({
                "kind": "friction",
                "area": "/system/feedback",
                "summary": "Walkthrough AI feedback",
                "details": "Sent by the walkthrough AI connection.",
            }),
        )
        .await?;
    let feedback_id = submitted["results"][0]["result"]["result"]["id"]
        .as_i64()
        .ok_or("feedback submit returned no id")?;
    let expected_actor: String = db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(NULLIF(btrim(display_label), ''), agent_id) FROM core_agent_connections WHERE id=$1",
            &[&ai_connection],
        )
        .await?
        .get(0);
    let stored_actor: String = db
        .get()
        .await?
        .query_one(
            "SELECT actor_name FROM base_feedback WHERE id=$1",
            &[&feedback_id],
        )
        .await?
        .get(0);
    db.get()
        .await?
        .execute(
            "INSERT INTO base_feedback (tenant_id, user_id, source, actor_name, kind, summary, details) \
             SELECT 1, 1, 'human', 'Walkthrough', 'idea', 'Walkthrough feedback ' || n, \
                    CASE WHEN n = 7 THEN 'path C:\\temp\\file' ELSE '' END \
             FROM generate_series(1, 61) AS n",
            &[],
        )
        .await?;
    let total = db
        .get()
        .await?
        .query_one("SELECT COUNT(*) FROM base_feedback", &[])
        .await?
        .get::<_, i64>(0) as u64;
    // One copy button per row.
    let rows = |html: &str| html.matches("id=\"feedback-copy-").count() as u64;
    let feedback = |query: &[(&str, &str)]| {
        query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<HashMap<_, _>>()
    };
    let system_pages = app
        .services
        .get::<PageService<Scope, Error>>("base/system_agent.pages")?;
    let stale = feedback(&[("page", "99")]);
    let mut inbox = system_pages
        .0
        .mount(PageRequest {
            db,
            operation: "feedback",
            scope: Some(&ai_browser),
            path: &empty,
            query: &stale,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("feedback page did not mount")?;
    let last = inbox
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Params(&stale),
            db,
        })
        .await?;
    let expected = (total - 1) % 25 + 1;
    println!(
        "/system/feedback?page=99 shows {} rows (expected {expected}), page={:?}",
        rows(&last.html),
        last.query.get("page")
    );
    let mut failures = Vec::new();
    if rows(&last.html) != expected
        || last.query.get("page").cloned() != Some(total.div_ceil(25).to_string())
        || last.html.contains("No feedback yet")
    {
        failures.push("a stale page did not move to the last page");
    }

    let nothing = inbox
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Params(&feedback(&[("search", "zzzz")])),
            db,
        })
        .await?;
    println!(
        "/system/feedback?search=zzzz: no-match text {}, Clear {}",
        nothing.html.contains("No feedback matches"),
        nothing.html.contains("feedback-clear")
    );
    if nothing.html.contains("No feedback yet")
        || !nothing.html.contains("No feedback matches")
        || !nothing.html.contains("feedback-clear")
    {
        failures.push("a search that matches nothing did not say so with Clear");
    }
    let cleared = inbox
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "clear_filters" })),
            db,
        })
        .await?;
    println!(
        "Clear search and filters shows {} rows, search={:?}",
        rows(&cleared.html),
        cleared.query.get("search")
    );
    if rows(&cleared.html) != total.min(25) || cleared.query.contains_key("search") {
        failures.push("Clear search and filters did not show every row");
    }

    let backslash = inbox
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Params(&feedback(&[("search", "\\")])),
            db,
        })
        .await?;
    println!(
        "/system/feedback?search=\\ shows {} rows, C:\\temp row {}",
        rows(&backslash.html),
        backslash.html.contains("C:\\temp")
    );
    if rows(&backslash.html) != 1 || !backslash.html.contains("C:\\temp") {
        failures.push("a backslash search did not find C:\\temp");
    }
    let actor_params = feedback(&[("search", expected_actor.as_str())]);
    let by_actor = inbox
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Params(&actor_params),
            db,
        })
        .await?;
    println!(
        "AI source {:?}, stored {:?}, search shows {} rows",
        expected_actor,
        stored_actor,
        rows(&by_actor.html)
    );
    if stored_actor.is_empty()
        || !stored_actor.contains(&expected_actor)
        || rows(&by_actor.html) != 1
        || !by_actor.html.contains(&stored_actor)
    {
        failures.push("AI feedback did not name its connection in Source or search");
    }
    assert!(failures.is_empty(), "feedback inbox: {failures:?}");

    let audit_rows = db
        .get()
        .await?
        .query(
            "SELECT auditable_type,new_values::text FROM base_audit_mutations \
             WHERE new_values::text LIKE ANY($1) OR auditable_type = 'base/perf.diagnostics' ORDER BY id",
            &[&vec![
                format!("%{INSTANCE_ROLE_KEY}%"),
                "%installation.mode%".to_owned(),
                "%locale%".to_owned(),
            ]],
        )
        .await?;
    assert!(audit_rows
        .iter()
        .any(|row| row.get::<_, String>(0) == "base/perf.diagnostics"));
    assert!(!audit_rows.is_empty());
    println!(
        "system-agent-walkthrough ok ({} audit rows)",
        audit_rows.len()
    );
    Ok(())
}
