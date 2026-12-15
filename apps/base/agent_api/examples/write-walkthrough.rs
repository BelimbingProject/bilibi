//! Manual specimen using real app services and a disposable migrated database.
//! No mocks or test runner. Never prints credentials or 2FA codes.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error as AgentError, Registry, Reviews,
};
use bilibi_authz::grants::Grants;
use bilibi_database::Db;
use bilibi_step_up::StepUp;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}
fn operation(value: i64, version: i64) -> PlannedOperation {
    PlannedOperation {
        key: "base.agent_api.reference.write".into(),
        input: json!({"value":value,"expected_version":version}),
    }
}
async fn state(db: &bilibi_database::Db) -> Result<i64, Box<dyn std::error::Error>> {
    let client = db.get().await?;
    let row = client
        .query_opt(
            "SELECT value,version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?;
    let (value, version) = row
        .map(|r| (r.get::<_, i64>(0), r.get::<_, i64>(1)))
        .unwrap_or((0, 0));
    let row = client.query_one("SELECT (SELECT count(*) FROM base_audit_mutations WHERE auditable_type='base/agent_api.reference'), (SELECT count(*) FROM base_audit_actions WHERE event='base.agent_api.write')",&[]).await?;
    println!(
        "state: value={value} version={version} mutations={} actions={}",
        row.get::<_, i64>(0),
        row.get::<_, i64>(1),
    );
    Ok(version)
}
async fn preview(
    db: &mut Db,
    plans: &Plans,
    browser: &Browser<'_>,
    ops: &[PlannedOperation],
) -> Result<Value, Box<dyn std::error::Error>> {
    let review = plans.preview(db, browser, ops).await?;
    println!("dry-run review: {review}");
    Ok(review)
}
async fn attempt(
    db: &mut Db,
    plans: &Plans,
    scope: &Scope,
    browser: &Browser<'_>,
    ops: &[PlannedOperation],
) {
    println!("write: {:?}", plans.commit(db, scope, browser, ops).await);
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_AGENT_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_AGENT_DEMO=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35562")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let step_up = app.services.get::<StepUp>(bilibi_step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &login.token).await?;
    let browser = Browser {
        app: &app,
        token: &login.token,
    };
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;
    let viewer_browser = Browser {
        app: &app,
        token: &viewer_login.token,
    };
    let other_login = app
        .user
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let other = app.security.guard(db, &other_login.token).await?;
    let other_browser = Browser {
        app: &app,
        token: &other_login.token,
    };

    let version = state(db).await?;
    let ops = [operation(11, version)];
    preview(db, &plans, &browser, &ops).await?;
    attempt(db, &plans, &admin, &browser, &ops).await;
    let version = state(db).await?;

    println!(
        "two operations: second stale-version write is caught at preview and rolls back mid-commit:"
    );
    let ops = [operation(22, version), operation(33, version)];
    let stale_review = preview(db, &plans, &browser, &ops).await?;
    if stale_review["valid"] != false
        || stale_review["results"][0]["valid"] != true
        || stale_review["results"][1]["valid"] != false
        || stale_review["results"][1]["error"]
            != json!({"code":"rejected","reason":"record_changed","current_revision":version + 1})
    {
        return Err(
            format!("expected stale second step refusal in preview: {stale_review}").into(),
        );
    }
    let two_step = plans.commit(db, &admin, &browser, &ops).await;
    println!("write: {two_step:?}");
    assert!(
        matches!(two_step, Err(ref error) if error.is_conflict() && error.current_revision() == Some(&json!(version + 1))),
        "expected stale-version conflict carrying current_revision={} from commit, got {two_step:?}",
        version + 1
    );
    let expected_mcp_error =
        json!({"error":"rejected","reason":"record_changed","current_revision":version + 1});
    let mcp_args = json!({
        "operations": [
            {"key": "base.agent_api.reference.write", "input": {"value": 22, "expected_version": version}},
            {"key": "base.agent_api.reference.write", "input": {"value": 33, "expected_version": version}}
        ]
    });
    let mcp_request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "commit",
            "arguments": mcp_args
        }
    });
    let mcp_session = || Session {
        scope: &admin,
        authority: &browser,
        step_up: &step_up,
        reviews: &reviews,
        chat: None,
    };
    let mcp_outcome = mcp::dispatch(db, &registry, &plans, Some(mcp_session()), &mcp_request).await;
    match mcp_outcome {
        Outcome::Reply(reply) => {
            println!("mcp tools/call save-time stale: {reply}");
            assert_eq!(reply["result"]["isError"], true);
            assert_eq!(reply["result"]["structuredContent"], expected_mcp_error);
        }
        Outcome::Unavailable(error) => {
            panic!(
                "MCP save-time Backend(Stale) must not be treated as storage fault 503: {error:?}"
            );
        }
        Outcome::Unauthorized => panic!("unexpected MCP Unauthorized"),
        Outcome::Accepted => panic!("unexpected MCP Accepted"),
    }
    let card_outcome = mcp::card_call(db, &registry, &plans, mcp_session(), "commit", mcp_args)
        .await
        .expect("MCP card_call save-time Backend(Stale) must return tool error, not Err");
    println!("mcp card_call save-time stale: {card_outcome}");
    assert_eq!(card_outcome["isError"], true);
    assert_eq!(card_outcome["structuredContent"], expected_mcp_error);
    let version = state(db).await?;

    println!("refused previews preserve sanitized submitted input:");
    let invalid_ops = [PlannedOperation {
        key: "base.agent_api.reference.write".into(),
        input: json!({"value":"not-an-integer","expected_version":version,"stray_secret":"must-not-echo"}),
    }];
    let invalid_review = preview(db, &plans, &browser, &invalid_ops).await?;
    if invalid_review["valid"] != false
        || invalid_review["operations"][0]["input"]
            != json!({"value":"not-an-integer","expected_version":version})
        || invalid_review.to_string().contains("must-not-echo")
    {
        return Err(
            "invalid-input preview must preserve declared fields and scrub undeclared fields"
                .into(),
        );
    }
    let unknown_ops = [PlannedOperation {
        key: "base.agent_api.unknown".into(),
        input: json!({"secret":"must-not-echo"}),
    }];
    let unknown_review = preview(db, &plans, &browser, &unknown_ops).await?;
    if unknown_review["valid"] != false
        || unknown_review["operations"][0]["input"] != json!({})
        || unknown_review.to_string().contains("must-not-echo")
    {
        return Err("unknown-operation preview must fail closed with an empty input".into());
    }

    println!(
        "two chained operations: preview carries state without persisting, commit saves both:"
    );
    let chained = [operation(22, version), operation(33, version + 1)];
    let chained_review = preview(db, &plans, &browser, &chained).await?;
    if chained_review["valid"] != true
        || chained_review["results"][0]["preview"]["result"]["after"]
            != json!({"value":22,"version":version + 1})
        || chained_review["results"][1]["preview"]["result"]["before"]
            != json!({"value":22,"version":version + 1})
        || chained_review["results"][1]["preview"]["result"]["after"]
            != json!({"value":33,"version":version + 2})
    {
        return Err(format!(
            "expected carried state across chained preview steps: {chained_review}"
        )
        .into());
    }
    let after_preview_version = state(db).await?;
    if after_preview_version != version {
        return Err(format!(
            "preview persisted state: expected version {version}, got {after_preview_version}"
        )
        .into());
    }
    let committed = plans.commit(db, &admin, &browser, &chained).await?;
    println!("chained write: {committed}");
    let version = state(db).await?;
    if version != after_preview_version + 2 {
        return Err(format!(
            "chained commit did not advance version by 2: expected {}, got {version}",
            after_preview_version + 2
        )
        .into());
    }

    println!(
        "two chained operations: mid-commit failure on step 2 rolls back step 1 and its audit:"
    );
    let rollback_ops = [operation(76, version), operation(77, version + 1)];
    db.get().await?.batch_execute("CREATE FUNCTION e2_refuse_second() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.value=77 THEN RAISE EXCEPTION 'disposable step-2 failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER e2_refuse_second BEFORE UPDATE ON base_agent_api_reference FOR EACH ROW EXECUTE FUNCTION e2_refuse_second();").await?;
    let rollback_preview = preview(db, &plans, &browser, &rollback_ops).await?;
    let rollback_commit = plans.commit(db, &admin, &browser, &rollback_ops).await;
    db.get().await?.batch_execute("DROP TRIGGER e2_refuse_second ON base_agent_api_reference; DROP FUNCTION e2_refuse_second();").await?;
    if rollback_preview["valid"] != true || rollback_commit.is_ok() {
        return Err(format!(
            "expected valid preview and mid-commit rollback on step 2: preview={rollback_preview}, commit={rollback_commit:?}"
        )
        .into());
    }
    let after_rollback_version = state(db).await?;
    if after_rollback_version != version {
        return Err(format!(
            "mid-commit step-2 failure must roll back step 1: expected version {version}, got {after_rollback_version}"
        )
        .into());
    }

    println!("three chained operations with stale third step: step 2 carries state, step 3 fails:");
    let partial = [
        operation(41, version),
        operation(42, version + 1),
        operation(43, version),
    ];
    let partial_review = preview(db, &plans, &browser, &partial).await?;
    if partial_review["valid"] != false
        || partial_review["results"][0]["valid"] != true
        || partial_review["results"][1]["valid"] != true
        || partial_review["results"][1]["preview"]["result"]["before"]["value"] != 41
        || partial_review["results"][2]["valid"] != false
        || partial_review["results"][2]["error"]["reason"] != "record_changed"
    {
        return Err(format!("expected step 2 valid and step 3 stale: {partial_review}").into());
    }
    if state(db).await? != version {
        return Err("partial multi-step preview must roll back all simulated writes".into());
    }
    if !matches!(
        plans.commit(db, &admin, &browser, &partial).await,
        Err(bilibi_agent_api::Error::PlanRejected(_))
    ) {
        return Err("expected PlanRejected for stale third step".into());
    }

    println!(
        "two operations with invalid first step: step 1 rolls back cleanly, step 2 still previews:"
    );
    let invalid_first = [operation(41, version + 99), operation(42, version)];
    let invalid_first_review = preview(db, &plans, &browser, &invalid_first).await?;
    if invalid_first_review["valid"] != false
        || invalid_first_review["results"][0]["valid"] != false
        || invalid_first_review["results"][1]["valid"] != true
    {
        return Err(
            format!("expected step 1 invalid and step 2 valid: {invalid_first_review}").into(),
        );
    }
    let version = state(db).await?;
    println!("live permission revoked after dry run:");
    let ops = [operation(44, version)];
    preview(db, &plans, &browser, &ops).await?;
    grants
        .set_direct(
            db,
            &admin,
            admin.user(),
            "base.agent-api.reference.update",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let denied_review = preview(db, &plans, &browser, &ops).await?;
    if denied_review["valid"] != false
        || denied_review["results"][0]["error"]["code"] != "missing_capability"
        || denied_review["operations"][0]["input"] != json!({"value":44,"expected_version":version})
    {
        return Err("missing-capability preview must preserve sanitized submitted input".into());
    }
    let denied_commit = plans.commit(db, &admin, &browser, &ops).await;
    println!("write: {denied_commit:?}");
    let Err(AgentError::PlanRejected(ref denied_results)) = denied_commit else {
        return Err("expected PlanRejected when capability is explicitly denied".into());
    };
    let denied_error = &denied_results[0]["error"];
    assert_eq!(denied_error["code"], "missing_capability");
    assert_eq!(
        denied_error["capability"],
        "base.agent-api.reference.update"
    );
    assert_eq!(denied_error["scope"], "tenant");
    assert_eq!(denied_error["scope_reason"], "explicitly_denied");
    assert!(denied_error["hint"]
        .as_str()
        .is_some_and(|hint| !hint.is_empty()));
    state(db).await?;
    grants
        .set_direct(
            db,
            &admin,
            admin.user(),
            "base.agent-api.reference.update",
            None,
        )
        .await?;

    println!("structured missing_capability context across plan and MCP doors:");
    let viewer_review = plans.preview(db, &viewer_browser, &ops).await?;
    let viewer_error = &viewer_review["results"][0]["error"];
    assert_eq!(viewer_review["valid"], false);
    assert_eq!(viewer_error["code"], "missing_capability");
    assert_eq!(
        viewer_error["capability"],
        "base.agent-api.reference.update"
    );
    assert_eq!(viewer_error["scope"], "tenant");
    assert_eq!(viewer_error["scope_reason"], "missing_grant");
    assert!(viewer_error["hint"]
        .as_str()
        .is_some_and(|hint| !hint.is_empty()));
    println!("viewer plan refusal: {viewer_error}");

    for (caller, authority, tool, arguments, expected_cap, expected_scope, expected_reason) in [
        (
            &viewer,
            &viewer_browser,
            "read",
            json!({"key": "base.agent_api.reference.read", "input": {}}),
            "base.agent-api.reference.view",
            "tenant",
            "missing_grant",
        ),
        (
            &viewer,
            &viewer_browser,
            "describe",
            json!({"key": "base.agent_api.reference.read"}),
            "base.agent-api.reference.view",
            "tenant",
            "missing_grant",
        ),
        (
            &viewer,
            &viewer_browser,
            "guide",
            json!({"key": "base.agent_api.reference"}),
            "base.agent-api.reference.view",
            "tenant",
            "missing_grant",
        ),
        (
            &viewer,
            &viewer_browser,
            "read",
            json!({"key": "base.agent_api.reference.read", "input": {}, "tenant_id": 2}),
            "base.agent-api.reference.view",
            "tenant",
            "tenant_business_data",
        ),
        (
            &other,
            &other_browser,
            "read",
            json!({"key": "base.agent_api.reference.read", "input": {}, "tenant_id": 1}),
            bilibi_tenancy::SETUP,
            "platform",
            "tenant_setup_not_allowed",
        ),
    ] {
        let session = Session {
            scope: caller,
            authority,
            step_up: &step_up,
            reviews: &reviews,
            chat: None,
        };
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        let Outcome::Reply(reply) =
            mcp::dispatch(db, &registry, &plans, Some(session), &message).await
        else {
            return Err(format!("expected MCP reply for {tool}").into());
        };
        let body = &reply["result"]["structuredContent"];
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(body["error"], "forbidden");
        assert_eq!(body["reason"], "missing_capability");
        assert_eq!(body["capability"], expected_cap);
        assert_eq!(body["scope"], expected_scope);
        assert_eq!(body["scope_reason"], expected_reason);
        assert!(body["hint"].as_str().is_some_and(|hint| !hint.is_empty()));
        println!("mcp {tool} refusal: {body}");
    }
    app.user
        .logout(db, &viewer_login.token, &viewer_login.csrf)
        .await?;
    app.user
        .logout(db, &other_login.token, &other_login.csrf)
        .await?;

    println!("reference changed after dry run:");
    preview(db, &plans, &browser, &ops).await?;
    let fresh = [operation(55, version)];
    attempt(db, &plans, &admin, &browser, &fresh).await;
    let stale_preview = preview(db, &plans, &browser, &ops).await?;
    assert_eq!(stale_preview["valid"], false);
    assert_eq!(
        stale_preview["results"][0]["error"],
        json!({"code":"rejected","reason":"record_changed","current_revision":version + 1})
    );
    if stale_preview["operations"][0]["input"] != json!({"value":44,"expected_version":version}) {
        return Err("stale-version preview must preserve sanitized submitted input".into());
    }
    let stale_commit = plans.commit(db, &admin, &browser, &ops).await;
    println!("write: {stale_commit:?}");
    assert!(matches!(
        stale_commit,
        Err(bilibi_agent_api::Error::PlanRejected(ref results))
            if results[0]["error"] == json!({"code":"rejected","reason":"record_changed","current_revision":version + 1})
    ));
    let version = state(db).await?;

    println!("core.company.update stale version carries current_revision only when authorized:");
    let company_row = db
        .get()
        .await?
        .query_one(
            "SELECT id, version FROM companies WHERE tenant_id = 1 AND deleted_at IS NULL AND status = 'active' ORDER BY id LIMIT 1",
            &[],
        )
        .await?;
    let company_id: i64 = company_row.get(0);
    let company_version: i64 = company_row.get(1);
    let stale_company = [PlannedOperation {
        key: "core.company.update".into(),
        input: json!({
            "company_id": company_id,
            "version": company_version + 99,
            "fields": { "name": "Stale Rename" }
        }),
    }];
    let company_review = preview(db, &plans, &browser, &stale_company).await?;
    assert_eq!(company_review["valid"], false);
    assert_eq!(
        company_review["results"][0]["error"],
        json!({"code":"rejected","reason":"record_changed","current_revision":company_version})
    );
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_browser = Browser {
        app: &app,
        token: &viewer_login.token,
    };
    let unauthorized_review = preview(db, &plans, &viewer_browser, &stale_company).await?;
    assert_eq!(unauthorized_review["valid"], false);
    assert_eq!(
        unauthorized_review["results"][0]["error"]["code"],
        "missing_capability"
    );
    assert!(
        unauthorized_review["results"][0]["error"]
            .get("current_revision")
            .is_none(),
        "unauthorized caller must never learn current_revision"
    );
    app.user
        .logout(db, &viewer_login.token, &viewer_login.csrf)
        .await?;

    println!("audit action failure rolls back owner write and mutation:");
    let ops = [operation(66, version)];
    db.get().await?.batch_execute("CREATE FUNCTION e2_refuse_action() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.event='base.agent_api.write' THEN RAISE EXCEPTION 'disposable audit failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER e2_refuse_action BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION e2_refuse_action();").await?;
    attempt(db, &plans, &admin, &browser, &ops).await;
    db.get().await?.batch_execute("DROP TRIGGER e2_refuse_action ON base_audit_actions; DROP FUNCTION e2_refuse_action();").await?;
    state(db).await?;

    println!("session revoked after dry run:");
    preview(db, &plans, &browser, &ops).await?;
    app.user.logout(db, &login.token, &login.csrf).await?;
    attempt(db, &plans, &admin, &browser, &ops).await;
    state(db).await?;
    println!("Walkthrough complete. Disposable reference and audit evidence retained.");
    Ok(())
}
