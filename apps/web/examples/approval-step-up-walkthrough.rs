//! A decision on Waiting for me takes the reason, the choice, the phrase that
//! confirms a permanent deletion and the 2FA code in one submit, and never
//! decides without a check of its own.
//!
//! Against a disposable database, on erasure requests (their approval asks
//! for 2FA every time):
//!
//! - the dialog shows the reason, the phrase and the code field together, and a
//!   rejection asks for no phrase;
//! - no phrase or a wrong one approves nothing, keeps the reason and spends no
//!   code; letter case and spacing make no difference;
//! - a wrong or missing code decides nothing and keeps the reason and choice;
//! - a valid code decides once, with the reason typed before it;
//! - that code leaves nothing over: the next request asks again and refuses
//!   the used code;
//! - after a check that left the page (2FA setup), the address opens the same
//!   choice again and the check covers one decision;
//! - an approver whose only factor is company sign-in is sent there with the
//!   choice in the return address and decides once after it;
//! - one who also has an authenticator is offered only that, and it decides;
//! - under "ask every time" a used check no longer hides the code field;
//! - a code typed into any form covers its own action only: under "ask every
//!   time" it opens no window, and under the window it leaves no unused check
//!   for an "ask every time" action;
//! - an address for an older version, another choice or an account that may
//!   not decide opens nothing.
//!
//! Environment: BILIBI_DISPOSABLE_APPROVAL_STEP_UP=yes and DATABASE_URL. Run it
//! with `seed` first. With `prepare` it stops once the requests wait, for a
//! browser.
use bilibi_authz::grants::Grants;
use bilibi_base::privacy::{NewRequest, Privacy, RequestKind};
use bilibi_base::step_up::InlinePrompt;
use bilibi_database::{Db, Error, MutationBoundary, Result};
use live_two_factor::{ask, connect, html, internal, totp, Run};
use serde_json::{json, Value};

#[path = "support/live_two_factor.rs"]
mod live_two_factor;

const DECIDE: &str = "approval.base.privacy.erasure.decide";
/// The fixture's platform operator: ai@agent.my, grant-all in tenant 1.
const APPROVER: i64 = 6;
/// manager@example.test, who has a desk, so can hold company sign-in.
const MANAGER: i64 = 1;
/// The fixture's grant-all `admin` role.
const ADMIN_ROLE: i64 = 4;
/// admin@example.test, who receives and verifies, so may not decide.
const RECEIVER: i64 = 4;

/// What the database holds for one request: its state, and each decision's
/// outcome and reason.
async fn stored(db: &mut Db, request: i64) -> Result<(String, Vec<(String, String)>)> {
    let client = db.get().await?;
    let state = client
        .query_one(
            "SELECT state FROM base_workflow_approval_requests WHERE tenant_id=1 AND id=$1",
            &[&request],
        )
        .await?
        .get(0);
    let decisions = client
        .query(
            "SELECT outcome,reason FROM base_workflow_approval_decisions WHERE tenant_id=1 AND request_id=$1 ORDER BY id",
            &[&request],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    db.release();
    Ok((state, decisions))
}

/// The phrase the open dialog shows, read back from the page.
fn phrase(page: &str) -> String {
    page.split_once("data-phrase=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(phrase, _)| phrase.replace("&#39;", "'").replace("&#x27;", "'"))
        .unwrap_or_default()
}

async fn session(db: &mut Db, user: i64) -> Result<(String, String)> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let id = bilibi_base::session::session_id(&token);
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,$2,$3,now()+interval '24 hours','portable')",
        &[&id, &user, &uuid::Uuid::new_v4().simple().to_string()],
    ).await?;
    db.release();
    Ok((token, id))
}

/// What a check given outside the page records on the session.
async fn stepped_up(db: &mut Db, session: &str) -> Result<()> {
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now(), step_up_used_at=now(), step_up_spent_at=NULL WHERE id=$1",
        &[&session],
    ).await?;
    db.release();
    Ok(())
}

/// The version part of the address the page gives an open decision.
async fn address(db: &mut Db, request: i64, choice: &str) -> Result<Value> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT a.version,p.version FROM base_workflow_approval_requests a JOIN base_privacy_requests p ON p.tenant_id=a.tenant_id AND p.id=a.subject_id WHERE a.tenant_id=1 AND a.id=$1",
            &[&request],
        )
        .await?;
    let (approval, subject): (i64, i64) = (row.get(0), row.get(1));
    db.release();
    Ok(json!({"decide": choice, "seat": "approver", "version": format!("{approval}-{subject}")}))
}

struct Page {
    socket: live_two_factor::Socket,
    request_id: i64,
}
impl Page {
    async fn open(&mut self, request: i64, params: Value) -> Result<String> {
        self.send(
            json!({"type":"mount","path":format!("/workflow/approvals/{request}"),"params":params}),
        )
        .await
    }
    async fn event(&mut self, payload: Value) -> Result<String> {
        self.send(json!({"type":"event","target":"page","payload":payload}))
            .await
    }
    async fn send(&mut self, mut intent: Value) -> Result<String> {
        self.request_id += 1;
        intent["request_id"] = json!(self.request_id);
        Ok(html(&ask(&mut self.socket, intent).await?).to_owned())
    }
}

fn asks_code(page: &str) -> bool {
    page.contains("name=\"step_up_code\"") && page.contains("2FA required")
}
fn dialog(page: &str) -> bool {
    page.contains("id=\"approval-reason-dialog\"")
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_DISPOSABLE_APPROVAL_STEP_UP").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_APPROVAL_STEP_UP=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid.into());
    }
    let step = std::env::args().nth(1);
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    // Production seeds (the request flow) build their own app: run them first,
    // in their own process.
    if step.as_deref() == Some("seed") {
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // Whoever approves runs the erasure, so they need a desk in its company.
    db.get().await?.batch_execute("INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,1) ON CONFLICT DO NOTHING").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let host = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &host)?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let login = app.user.login(db, "admin@example.test", password).await?;
    let receiver = app.security.guard(db, &login.token).await?;
    let login = app.user.login(db, "ai@agent.my", password).await?;
    let approver_session = bilibi_base::session::session_id(&login.token);
    let approver = app.security.guard(db, &login.token).await?;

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
    let privacy = app.services.get::<Privacy>(bilibi_base::privacy::SERVICE)?;
    let mut rounds = Vec::new();
    for person in [1, 2, 1, 2, 2] {
        let client = &mut **db.get_mut().await?;
        let request = privacy
            .receive(
                client,
                &receiver,
                NewRequest {
                    kind: RequestKind::Erasure,
                    person: person.try_into()?,
                    identifiers: Vec::new(),
                    company: 1.try_into()?,
                },
            )
            .await?;
        let request = privacy
            .verify(
                client,
                &receiver,
                request.id,
                request.version,
                "Signed request, ID checked",
                &[],
            )
            .await?;
        let sent = privacy
            .submit_erasure(client, &receiver, request.id, request.version)
            .await?;
        rounds.push(sent.approval_request.ok_or(Error::Internal)?);
    }
    db.release();
    println!("waiting for approval: {rounds:?}");
    if step.as_deref() == Some("prepare") {
        return Ok(());
    }

    let enrollment = app
        .user
        .begin_two_factor(db, &approver, password)
        .await
        .map_err(internal)?;
    app.user
        .confirm_two_factor(db, &approver, &totp(&enrollment.key, -1))
        .await
        .map_err(internal)?;
    let users = app
        .services
        .get::<bilibi_user::UserService>("core/user.accounts")?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2)",
            &[&MANAGER, &ADMIN_ROLE],
        )
        .await?;
    db.release();
    stepped_up(db, &approver_session).await?;
    let (_, connection) = users
        .save_identity_configuration(
            db,
            &approver,
            1,
            None,
            bilibi_user::IdentityConfiguration {
                label: "Company sign-in".into(),
                enabled: true,
                protocol: json!({"issuer":"https://sso.example.com","client_id":"bilibi"}),
                step_up_acr: Some("gold".into()),
                ..Default::default()
            },
            Some("walkthrough".into()),
        )
        .await?;
    stepped_up(db, &approver_session).await?;
    users
        .link_external_identity(
            db,
            &approver,
            &connection,
            MANAGER,
            "https://sso.example.com",
            "walkthrough-approver",
        )
        .await?;
    let login = app.user.login(db, "manager@example.test", password).await?;
    let manager_scope = app.security.guard(db, &login.token).await?;
    let step_up = app.step_up.clone();
    let settings = app
        .services
        .get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let (token, session_id) = session(db, APPROVER).await?;
    let (manager_token, manager_session) = session(db, MANAGER).await?;
    let (other_token, _) = session(db, RECEIVER).await?;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };
    let mut page = Page {
        socket: connect(&addr, &host, &token, "/live?framed=true").await?,
        request_id: 0,
    };

    let company = rounds[4];
    let mut manager = Page {
        socket: connect(&addr, &host, &manager_token, "/live?framed=true").await?,
        request_id: 0,
    };
    manager.open(company, json!({})).await?;
    let open = manager
        .event(json!({"type":"decision","seat":"approver"}))
        .await?;
    let typed = phrase(&open);
    run.expect(
        "company sign-in alone draws no code boxes",
        dialog(&open) && !open.contains("name=\"step_up_code\""),
        "open",
    );
    let sent = manager
        .event(json!({"type":DECIDE,"reason":"Checked at the desk","deletion_phrase":typed}))
        .await?;
    run.expect(
        "the submit goes to the 2FA prompt, which returns to the same choice",
        sent.contains("data-step-up-return")
            && sent.contains("decide=approve")
            && !sent.contains("Checked at the desk")
            && !sent.contains("permanently+delete")
            && !sent.contains("permanently%20delete")
            && stored(db, company).await? == ("awaiting".into(), vec![]),
        "prompt",
    );
    let back = address(db, company, "approve").await?;
    stepped_up(db, &manager_session).await?;
    manager.open(company, back).await?;
    manager
        .event(json!({"type":DECIDE,"reason":"Checked at the desk","deletion_phrase":typed}))
        .await?;
    let saved = stored(db, company).await?;
    run.expect(
        "after company sign-in the decision saves once",
        saved
            == (
                "approved".into(),
                vec![("approved".into(), "Checked at the desk".into())],
            ),
        format!("{saved:?}"),
    );

    let first = rounds[0];
    page.open(first, json!({})).await?;
    let open = page
        .event(json!({"type":"decision","seat":"approver"}))
        .await?;
    run.expect(
        "the dialog takes the reason, the phrase and the code together",
        dialog(&open)
            && asks_code(&open)
            && open.contains("name=\"reason\"")
            && open.contains("name=\"deletion_phrase\""),
        "open",
    );
    let typed = phrase(&open);
    run.expect(
        "the phrase names the person",
        typed.starts_with("permanently delete ") && typed.len() > "permanently delete ".len(),
        &typed,
    );
    let unused = totp(&enrollment.key, 0);
    for (label, wrong) in [
        ("no phrase", ""),
        (
            "the name alone",
            typed.trim_start_matches("permanently delete "),
        ),
        ("another name", "permanently delete Someone Else"),
    ] {
        let refused = page
            .event(json!({"type":DECIDE,"reason":"Scope checked with Ada","deletion_phrase":wrong,"step_up_code":unused}))
            .await?;
        run.expect(
            &format!("{label} approves nothing and keeps the reason"),
            dialog(&refused)
                && refused.contains("Scope checked with Ada")
                && refused.contains("does not match")
                && stored(db, first).await? == ("awaiting".into(), vec![]),
            "refused",
        );
    }
    for (label, code, line) in [
        ("a wrong code", "000000", "That code was not accepted."),
        (
            "a missing code",
            "",
            "Enter the current code from your authenticator app.",
        ),
    ] {
        let refused = page
            .event(json!({"type":DECIDE,"reason":"Scope checked with Ada","deletion_phrase":typed,"step_up_code":code}))
            .await?;
        run.expect(
            &format!("{label} keeps the reason and the choice, and decides nothing"),
            dialog(&refused)
                && refused.contains("Scope checked with Ada")
                && refused.contains("Approve permanent deletion")
                && refused.contains(line)
                && asks_code(&refused)
                && stored(db, first).await? == ("awaiting".into(), vec![]),
            line,
        );
    }
    // The code sent with the wrong phrases was never spent.
    let used = unused;
    let loose = format!("  {} ", typed.to_uppercase().replace(' ', "  "));
    let decided = page
        .event(json!({"type":DECIDE,"reason":"Scope checked with Ada","deletion_phrase":loose,"step_up_code":used}))
        .await?;
    let saved = stored(db, first).await?;
    run.expect(
        "the phrase in capitals with extra spaces, and that same code, approve with the reason",
        !dialog(&decided)
            && decided.contains("Your decision was saved.")
            && saved
                == (
                    "approved".into(),
                    vec![("approved".into(), "Scope checked with Ada".into())],
                ),
        format!("{saved:?}"),
    );

    let second = rounds[1];
    page.open(second, json!({})).await?;
    let open = page
        .event(json!({"type":"rejection","seat":"approver"}))
        .await?;
    run.expect(
        "the code covered one decision: the next request asks again, and a rejection asks for no phrase",
        dialog(&open) && asks_code(&open) && !open.contains("name=\"deletion_phrase\""),
        "open",
    );
    for (label, code) in [("no code", None), ("the used code", Some(&used))] {
        let mut submit = json!({"type":DECIDE,"reason":"Not her account"});
        if let Some(code) = code {
            submit["step_up_code"] = json!(code);
        }
        let refused = page.event(submit).await?;
        run.expect(
            &format!("{label} does not decide the next request"),
            refused.contains("Not her account")
                && refused.contains("Request rejection")
                && stored(db, second).await? == ("awaiting".into(), vec![]),
            "refused",
        );
    }
    page.event(
        json!({"type":DECIDE,"reason":"Not her account","step_up_code":totp(&enrollment.key, 1)}),
    )
    .await?;
    let saved = stored(db, second).await?;
    run.expect(
        "a rejection saves its own reason",
        saved
            == (
                "rejected".into(),
                vec![("rejected".into(), "Not her account".into())],
            ),
        format!("{saved:?}"),
    );

    // Setting 2FA up leaves the page, then lands on the decision's address
    // with the check the setup recorded.
    let (third, fourth) = (rounds[2], rounds[3]);
    let reject = address(db, third, "reject").await?;
    let unchecked = page.open(third, reject.clone()).await?;
    run.expect(
        "the address alone opens the choice and still asks for the code",
        dialog(&unchecked) && unchecked.contains("Request rejection") && asks_code(&unchecked),
        "open",
    );
    page.event(json!({"type":DECIDE,"reason":"Sent twice"}))
        .await?;
    run.expect(
        "the address alone decides nothing",
        stored(db, third).await? == ("awaiting".into(), vec![]),
        "awaiting",
    );
    let mut old = reject.clone();
    old["version"] = json!("0-999");
    let stale = page.open(third, old).await?;
    run.expect(
        "an address for another version opens nothing and says why",
        !dialog(&stale) && stale.contains(bilibi_ui::stale_record()),
        "stale",
    );
    let closed = page
        .open(second, address(db, second, "reject").await?)
        .await?;
    run.expect(
        "so does an address for a request that is already decided",
        !dialog(&closed) && closed.contains(bilibi_ui::stale_record()),
        "closed",
    );
    let mut other = Page {
        socket: connect(&addr, &host, &other_token, "/live?framed=true").await?,
        request_id: 0,
    };
    let foreign = other.open(third, reject.clone()).await?;
    run.expect(
        "someone who may not decide gets no dialog and no message from the address",
        !dialog(&foreign) && !foreign.contains("This request changed"),
        "no dialog",
    );
    stepped_up(db, &session_id).await?;
    let back = page.open(third, reject).await?;
    run.expect(
        "after a check that left the page the same choice is open with no code to enter",
        dialog(&back) && back.contains("Request rejection") && !asks_code(&back),
        "open",
    );
    page.event(json!({"type":DECIDE,"reason":"Sent twice"}))
        .await?;
    let saved = stored(db, third).await?;
    run.expect(
        "that check covers the decision",
        saved
            == (
                "rejected".into(),
                vec![("rejected".into(), "Sent twice".into())],
            ),
        format!("{saved:?}"),
    );
    page.open(fourth, json!({})).await?;
    let open = page
        .event(json!({"type":"decision","seat":"approver"}))
        .await?;
    run.expect(
        "and only that one",
        dialog(&open) && asks_code(&open),
        "asks again",
    );

    let enrolled = users
        .begin_two_factor(db, &manager_scope, password)
        .await
        .map_err(internal)?;
    users
        .confirm_two_factor(db, &manager_scope, &totp(&enrolled.key, -1))
        .await
        .map_err(internal)?;
    let (beside_token, _) = session(db, MANAGER).await?;
    let mut beside = Page {
        socket: connect(&addr, &host, &beside_token, "/live?framed=true").await?,
        request_id: 0,
    };
    beside.open(fourth, json!({})).await?;
    let open = beside
        .event(json!({"type":"decision","seat":"approver"}))
        .await?;
    run.expect(
        "an authenticator beside company sign-in keeps the boxes and offers only itself",
        dialog(&open)
            && asks_code(&open)
            && open.contains("name=\"step_up_method\" value=\"core.user.authenticator\"")
            && !open.contains("core.user.provider"),
        "open",
    );
    beside
        .event(json!({"type":DECIDE,"reason":"Scope agreed","deletion_phrase":phrase(&open),"step_up_method":"core.user.authenticator","step_up_code":totp(&enrolled.key, 0)}))
        .await?;
    let saved = stored(db, fourth).await?;
    run.expect(
        "and its code decides",
        saved
            == (
                "approved".into(),
                vec![("approved".into(), "Scope agreed".into())],
            ),
        format!("{saved:?}"),
    );

    let protected = "core.user.sso.configure";
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now(), step_up_used_at=now(), step_up_spent_at=now() WHERE tenant_id=1 AND user_id=$1",
        &[&MANAGER],
    ).await?;
    db.release();
    let mut tx = boundary
        .begin(
            &mut **db.get_mut().await?,
            manager_scope.mutation_context("walkthrough.step_up.enforce"),
        )
        .await?;
    settings
        .put(
            &mut tx,
            &manager_scope,
            bilibi_base::settings::Target::Global,
            "instance.role",
            json!("production"),
        )
        .await?;
    tx.commit().await?;
    db.release();
    let on = step_up
        .inline_prompt(&manager_scope, &[protected], "/")
        .await?;
    let mut tx = boundary
        .begin(
            &mut **db.get_mut().await?,
            manager_scope.mutation_context("walkthrough.step_up.every_time"),
        )
        .await?;
    settings
        .put(
            &mut tx,
            &manager_scope,
            bilibi_base::settings::Target::Tenant,
            "step_up.policy",
            json!({"core.user.sso.configure":"every_time"}),
        )
        .await?;
    tx.commit().await?;
    db.release();
    let every_time = step_up
        .inline_prompt(&manager_scope, &[protected], "/")
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET step_up_spent_at=NULL WHERE tenant_id=1 AND user_id=$1",
            &[&MANAGER],
        )
        .await?;
    db.release();
    let fresh = step_up
        .inline_prompt(&manager_scope, &[protected], "/")
        .await?;
    run.expect(
        "ask every time asks for the code after a used check, not after a fresh one",
        matches!(on, InlinePrompt::Hidden)
            && matches!(every_time, InlinePrompt::Code { .. })
            && matches!(fresh, InlinePrompt::Hidden),
        "prompts",
    );

    // A code typed into a form, whichever form presents it.
    let enrolled = users
        .begin_two_factor(db, &receiver, password)
        .await
        .map_err(internal)?;
    users
        .confirm_two_factor(db, &receiver, &totp(&enrolled.key, -1))
        .await
        .map_err(internal)?;
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=NULL, step_up_used_at=NULL, step_up_spent_at=NULL WHERE tenant_id=1 AND user_id=$1",
        &[&RECEIVER],
    ).await?;
    db.release();
    let typed = bilibi_base::step_up::present_inline(&receiver, &totp(&enrolled.key, 0), "");
    step_up.require(&typed, protected, "walkthrough").await?;
    let opened: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM sessions WHERE tenant_id=1 AND user_id=$1 AND stepped_up_at IS NOT NULL",
            &[&RECEIVER],
        )
        .await?
        .get(0);
    db.release();
    let next = step_up.inline_prompt(&receiver, &[protected], "/").await?;
    run.expect(
        "under ask every time a typed code covers its action and opens no window",
        opened == 0 && matches!(next, InlinePrompt::Code { .. }),
        format!("{opened} session(s) with a check"),
    );
    for (mode, context) in [
        ("on", "walkthrough.step_up.window"),
        ("every_time", "walkthrough.step_up.every_time_again"),
    ] {
        let mut tx = boundary
            .begin(
                &mut **db.get_mut().await?,
                manager_scope.mutation_context(context),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &manager_scope,
                bilibi_base::settings::Target::Tenant,
                "step_up.policy",
                json!({"core.user.sso.configure": mode}),
            )
            .await?;
        tx.commit().await?;
        db.release();
        if mode == "on" {
            let typed =
                bilibi_base::step_up::present_inline(&receiver, &totp(&enrolled.key, 1), "");
            step_up.require(&typed, protected, "walkthrough").await?;
            run.expect(
                "under the window a typed code opens it",
                step_up.holds(&receiver, protected).await?,
                "window",
            );
        }
    }
    let next = step_up.inline_prompt(&receiver, &[protected], "/").await?;
    run.expect(
        "and leaves no unused check for an ask-every-time action",
        matches!(next, InlinePrompt::Code { .. }),
        "asks again",
    );

    if run.failures > 0 {
        eprintln!("{} check(s) failed", run.failures);
        return Err(Error::Invalid.into());
    }
    println!("PASS: one entry decides an approval that needs 2FA");
    Ok(())
}
