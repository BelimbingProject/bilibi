//! Manual specimen using real app services and a disposable migrated database.
//! No mocks or test runner. Never prints credentials or 2FA codes.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, Registry, Reviews, WriteHandler, DEFINITIONS,
};
use bilibi_authz::grants::Grants;
use bilibi_database::{Change, Db, Error as DbError, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const FENCED_REVIEW_GUC: &str = "walkthrough.test_reviews";

struct FencedReference;

fn fenced_write_schema() -> Value {
    json!({"type":"object","required":["value"],"properties":{
        "value":{"type":"integer","minimum":0,"maximum":100},
        "expected_version":{"type":"integer","minimum":0,"maximum":9007199254740991_i64}
    }})
}

fn fenced_digest(tenant: i64, current_version: i64, value: i64) -> String {
    format!("t{tenant}:v{current_version}->{value}")
}

fn parse_review_fences(raw: Option<String>) -> Vec<String> {
    raw.filter(|text| !text.is_empty())
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
        .unwrap_or_default()
}

impl WriteHandler for FencedReference {
    fn owner(&self) -> &'static str {
        "base/agent_api"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let value = input["value"].as_i64().ok_or(DbError::Invalid)?;
            let row = client
                .query_opt(
                    "SELECT value,version FROM base_agent_api_reference WHERE tenant_id=$1 FOR UPDATE",
                    &[&scope.tenant()],
                )
                .await?;
            let (current_value, version) = row
                .map(|row| (row.get::<_, i64>(0), row.get::<_, i64>(1)))
                .unwrap_or((0, 0));
            if let Some(expected) = input.get("expected_version").and_then(Value::as_i64) {
                if expected != version {
                    return Err(bilibi_agent_api::record_changed(version));
                }
            }
            let raw = client
                .query_opt("SELECT current_setting($1, true)", &[&FENCED_REVIEW_GUC])
                .await?
                .and_then(|row| row.get::<_, Option<String>>(0));
            let mut fences = parse_review_fences(raw);
            fences.push(fenced_digest(scope.tenant(), version, value));
            let encoded = serde_json::to_string(&fences).map_err(|_| DbError::Invalid)?;
            client
                .query_opt(
                    "SELECT set_config($1, $2, true)",
                    &[&FENCED_REVIEW_GUC, &encoded],
                )
                .await?;
            Ok(json!({
                "before":{"value":current_value,"version":version},
                "after":{"value":value,"version":version + 1}
            })
            .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let tenant = scope.tenant();
            let value = input["value"].as_i64().ok_or(DbError::Invalid)?;
            let expected = input.get("expected_version").and_then(Value::as_i64);
            let result = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        sql.execute(
                            "SELECT pg_advisory_xact_lock(hashtextextended('agent-reference-' || $1::text,0))",
                            &[&tenant.to_string()],
                        )
                        .await?;
                        let old = sql
                            .query_opt(
                                "SELECT value,version FROM base_agent_api_reference WHERE tenant_id=$1 FOR UPDATE",
                                &[&tenant],
                            )
                            .await?;
                        let old_version =
                            old.as_ref().map(|row| row.get::<_, i64>(1)).unwrap_or(0);
                        let digest = fenced_digest(tenant, old_version, value);
                        let raw = sql
                            .query_opt(
                                "SELECT current_setting($1, true)",
                                &[&FENCED_REVIEW_GUC],
                            )
                            .await?
                            .and_then(|row| row.get::<_, Option<String>>(0));
                        let mut fences = parse_review_fences(raw);
                        let Some(pos) = fences.iter().position(|entry| entry == &digest) else {
                            return Err(DbError::Conflict);
                        };
                        fences.remove(pos);
                        let encoded =
                            serde_json::to_string(&fences).map_err(|_| DbError::Invalid)?;
                        sql.query_opt(
                            "SELECT set_config($1, $2, true)",
                            &[&FENCED_REVIEW_GUC, &encoded],
                        )
                        .await?;
                        if let Some(expected) = expected {
                            if old_version != expected {
                                return Err(DbError::stale(old_version));
                            }
                        }
                        let before = old
                            .map(|row| {
                                json!({"value":row.get::<_,i64>(0),"version":row.get::<_,i64>(1)})
                            })
                            .unwrap_or(Value::Null);
                        sql.execute(
                            "INSERT INTO base_agent_api_reference(tenant_id,value,version) VALUES($1,$2,1) ON CONFLICT(tenant_id) DO UPDATE SET value=excluded.value,version=base_agent_api_reference.version+1",
                            &[&tenant, &value],
                        )
                        .await?;
                        let after = json!({"value":value,"version":old_version + 1});
                        Ok((
                            after.clone(),
                            vec![Change {
                                kind: "base/agent_api.reference".into(),
                                id: tenant,
                                old: before,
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

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "agent-api.walkthrough-fenced-reference",
        Provenance {
            module: "base/agent_api",
            source: file!(),
            line: line!(),
        },
        &Definitions {
            operations: &[Operation {
                key: "base.agent_api.reference.fenced_write",
                title: "Set fenced reference value",
                summary: "Walkthrough-only reference write fenced by a transaction-local review GUC",
                keywords: &["reference", "fenced", "walkthrough"],
                capability: "base.agent-api.reference.update",
                input: fenced_write_schema,
                output: || json!({"type":"object"}),
                handler: Handler::SafeWrite(&FencedReference),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}

fn fenced_operation(value: i64, version: Option<i64>) -> PlannedOperation {
    let input = match version {
        Some(expected_version) => json!({"value":value,"expected_version":expected_version}),
        None => json!({"value":value}),
    };
    PlannedOperation {
        key: "base.agent_api.reference.fenced_write".into(),
        input,
    }
}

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
    let operator_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let operator = app.security.guard(db, &operator_login.token).await?;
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
    let expected_mcp_error = json!({
        "error": "rejected",
        "reason": "record_changed",
        "current_revision": version + 1,
        "committed": false,
        "write_outcome": "rolled_back"
    });
    let checked = plans.preview_for_door(db, &browser, &ops).await?;
    let mcp_args = json!({
        "request_key":checked["request_key"],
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
        "fenced Path 1 single-step and upfront-preview drift fence, plus Path 2 dependent chain:"
    );
    let fenced_single = [fenced_operation(81, Some(version))];
    let fenced_single_review = preview(db, &plans, &browser, &fenced_single).await?;
    if fenced_single_review["valid"] != true {
        return Err(
            format!("expected valid single-step fenced preview: {fenced_single_review}").into(),
        );
    }
    let fenced_single_commit = plans.commit(db, &admin, &browser, &fenced_single).await?;
    println!("fenced single-step write: {fenced_single_commit}");
    let after_fenced_single = state(db).await?;
    if after_fenced_single != version + 1 {
        return Err(format!(
            "fenced single-step commit did not advance version by 1: expected {}, got {after_fenced_single}",
            version + 1
        )
        .into());
    }
    let version = after_fenced_single;

    let fenced_drift = [fenced_operation(82, None), fenced_operation(83, None)];
    let fenced_drift_commit = plans.commit(db, &admin, &browser, &fenced_drift).await;
    println!("fenced Path 1 drift refusal: {fenced_drift_commit:?}");
    assert!(
        matches!(
            fenced_drift_commit,
            Err(ref error) if error.is_conflict() && error.current_revision().is_none()
        ),
        "expected Path 1 upfront-preview GUC drift conflict without current_revision, got {fenced_drift_commit:?}"
    );
    if state(db).await? != version {
        return Err("fenced Path 1 drift conflict must roll back step 1".into());
    }

    // Three dependent steps, the shape of a grouped book, starter chart and
    // first fiscal year: each step's preview and fence must see the state the
    // step before it left behind, without a `$ref` or a separate plan.
    let fenced_dependent = [
        fenced_operation(84, Some(version)),
        fenced_operation(85, Some(version + 1)),
        fenced_operation(86, Some(version + 2)),
    ];
    let fenced_dependent_review = preview(db, &plans, &browser, &fenced_dependent).await?;
    if fenced_dependent_review["valid"] != true
        || fenced_dependent_review["results"][0]["preview"]["result"]["after"]
            != json!({"value":84,"version":version + 1})
        || fenced_dependent_review["results"][1]["preview"]["result"]["before"]
            != json!({"value":84,"version":version + 1})
        || fenced_dependent_review["results"][1]["preview"]["result"]["after"]
            != json!({"value":85,"version":version + 2})
        || fenced_dependent_review["results"][2]["preview"]["result"]["before"]
            != json!({"value":85,"version":version + 2})
        || fenced_dependent_review["results"][2]["preview"]["result"]["after"]
            != json!({"value":86,"version":version + 3})
    {
        return Err(format!(
            "expected carried state across three fenced dependent previews: {fenced_dependent_review}"
        )
        .into());
    }
    if state(db).await? != version {
        return Err("fenced dependent preview must not persist state".into());
    }
    let fenced_dependent_commit = plans
        .commit(db, &admin, &browser, &fenced_dependent)
        .await?;
    println!("fenced dependent Path 2 write: {fenced_dependent_commit}");
    let version = state(db).await?;
    if version != after_fenced_single + 3 {
        return Err(format!(
            "fenced dependent Path 2 commit did not advance version by 3: expected {}, got {version}",
            after_fenced_single + 3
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
            &operator,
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

    println!("AI Connect seams: work_company_id defaulting, clear errors, and describe guides:");
    for op_key in [
        "core.product.price",
        "core.product.price.add",
        "core.company.time_zone.set",
        "core.user.desk.set",
        "core.user.sso.configure",
    ] {
        let described = registry
            .describe(&**db.get().await?, &admin, op_key)
            .await?;
        let required = described["input"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            !required.iter().any(|field| field == "company_id"),
            "{op_key} must not require company_id: {required:?}"
        );
    }
    let no_desk_tz = preview(
        db,
        &plans,
        &browser,
        &[PlannedOperation {
            key: "core.company.time_zone.set".into(),
            input: json!({"time_zone": "Asia/Kuala_Lumpur"}),
        }],
    )
    .await?;
    assert_eq!(no_desk_tz["valid"], false);
    assert_eq!(no_desk_tz["results"][0]["error"]["code"], "invalid_input");
    assert!(no_desk_tz["results"][0]["error"]["fields"]["company_id"].is_array());

    // Give staff@example.test (user 3) the admin role and a desk at company 1 so its session has current_company = 1.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id, user_id, role_id) VALUES (1, 3, 4) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let seat_ops = [PlannedOperation {
        key: "core.user.desk.set".into(),
        input: json!({"user_id": 3, "company_id": 1, "assigned": true}),
    }];
    plans.commit(db, &admin, &browser, &seat_ops).await?;
    // Preview and commit agree on a desk write that would change nothing,
    // and both say why.
    let held = "This person already has a desk in that company.";
    for (input, why) in [
        (
            json!({"user_id": 3, "company_id": 1, "assigned": true}),
            held,
        ),
        (
            json!({"user_id": 3, "company_id": 2, "assigned": false}),
            "This person has no desk in that company.",
        ),
    ] {
        let ops = [PlannedOperation {
            key: "core.user.desk.set".into(),
            input,
        }];
        let planned = preview(db, &plans, &browser, &ops).await?;
        assert_eq!(planned["valid"], false, "{planned}");
        assert_eq!(planned["results"][0]["error"]["reason"], why, "{planned}");
        let committed = plans.commit(db, &admin, &browser, &ops).await;
        assert!(
            format!("{committed:?}").contains(why),
            "commit must say why: {committed:?}"
        );
    }
    let desk_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let desk_admin = app.security.guard(db, &desk_login.token).await?;
    let desk_browser = Browser {
        app: &app,
        token: &desk_login.token,
    };
    let current_company = desk_admin
        .current_company()
        .expect("seated admin must have a current working company")
        .get();
    assert_eq!(current_company, 1);

    let tz_preview = preview(
        db,
        &plans,
        &desk_browser,
        &[PlannedOperation {
            key: "core.company.time_zone.set".into(),
            input: json!({"time_zone": "Asia/Kuala_Lumpur"}),
        }],
    )
    .await?;
    assert_eq!(tz_preview["valid"], true);
    assert_eq!(
        tz_preview["results"][0]["preview"]["result"]["company_id"],
        current_company
    );
    let desk_preview = preview(
        db,
        &plans,
        &desk_browser,
        &[PlannedOperation {
            key: "core.user.desk.set".into(),
            input: json!({"user_id": 1, "assigned": true}),
        }],
    )
    .await?;
    // The omitted company is the current one, where user 1 already sits.
    assert_eq!(desk_preview["valid"], false, "{desk_preview}");
    assert_eq!(desk_preview["work_company_id"], current_company);
    assert_eq!(desk_preview["results"][0]["error"]["reason"], held);
    let linked_desk = [
        PlannedOperation {
            key: "core.company.create".into(),
            input: json!({"name": "Linked Desk Company"}),
        },
        PlannedOperation {
            key: "core.user.desk.set".into(),
            input: json!({"company_id": {"$ref": "1.id"}, "user_id": 1, "assigned": true}),
        },
    ];
    let linked_desk_preview = preview(db, &plans, &browser, &linked_desk).await?;
    assert_eq!(linked_desk_preview["valid"], true, "{linked_desk_preview}");
    assert_eq!(
        linked_desk_preview["results"][1]["preview"]["result"]["owner_preview"]["company_id"],
        json!({"$ref": "1.id"})
    );
    let tenant_wide = "admin.company.tenant-wide.manage";
    let admin_user = admin.user();
    let tenant = admin.tenant();
    let held_tenant_wide: Option<bool> = db
        .get()
        .await?
        .query_opt(
            "SELECT is_allowed FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &admin_user, &tenant_wide],
        )
        .await?
        .map(|row| row.get(0));
    db.get().await?.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
        &[&tenant, &admin_user, &tenant_wide],
    ).await?;
    let linked_desk_denied = preview(db, &plans, &browser, &linked_desk).await?;
    assert_eq!(linked_desk_denied["valid"], false, "{linked_desk_denied}");
    assert_eq!(
        linked_desk_denied["results"][1]["error"]["scope_reason"],
        "target_not_allowed"
    );
    match held_tenant_wide {
        Some(allowed) => {
            db.get().await?.execute(
                "UPDATE principal_capabilities SET is_allowed=$4 WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
                &[&tenant, &admin_user, &tenant_wide, &allowed],
            ).await?;
        }
        None => {
            db.get().await?.execute(
                "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
                &[&tenant, &admin_user, &tenant_wide],
            ).await?;
        }
    }
    let linked_desk_restored = preview(db, &plans, &browser, &linked_desk).await?;
    assert_eq!(
        linked_desk_restored["valid"], true,
        "{linked_desk_restored}"
    );
    let linked_commit = plans.commit(db, &admin, &browser, &linked_desk).await?;
    let linked_company = linked_commit["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("the company step must report its created id")?;
    let linked_desk_result = &linked_commit["results"][1]["result"]["result"];
    assert_eq!(linked_desk_result["company_id"], json!(linked_company));
    assert_eq!(
        linked_desk_result["company_name"],
        json!("Linked Desk Company")
    );
    assert_eq!(linked_desk_result["path"], json!("/users/1"));
    println!("\ntwo creates in one plan: the second links to the first's new record:");
    let two_creates = [
        PlannedOperation {
            key: "core.company.create".into(),
            input: json!({"name": "Chained Address Company"}),
        },
        PlannedOperation {
            key: "core.address.company.create_and_attach".into(),
            input: json!({
                "company_id": {"$ref": "1.id"},
                "address": {"line1": "12 Example Street", "locality": "Kuala Lumpur", "country_iso": "MY"},
                "attachment": {"kinds": ["headquarters"]},
            }),
        },
    ];
    let two_creates_preview = preview(db, &plans, &browser, &two_creates).await?;
    assert_eq!(two_creates_preview["valid"], true, "{two_creates_preview}");
    assert_eq!(
        two_creates_preview["results"][1]["preview"]["result"]["owner_preview"]["owner"],
        json!({"$ref": "1.id"}),
        "the address step previews the company reference without guessing its ID: {two_creates_preview}"
    );
    let two_creates_commit = plans.commit(db, &admin, &browser, &two_creates).await?;
    let chained_company = two_creates_commit["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("the company step must report its created id")?;
    let chained_address = two_creates_commit["results"][1]["result"]["result"]["address"]["id"]
        .as_i64()
        .ok_or("the address step must report its created id")?;
    let chained_owner: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT organisation_id FROM address_attachments WHERE tenant_id=$1 AND address_id=$2",
            &[&tenant, &chained_address],
        )
        .await?
        .get(0);
    assert_eq!(
        chained_owner, chained_company,
        "the address created in step 2 must belong to the company created in step 1"
    );
    println!(
        "\nadd a record and change it twice in one plan: links to its ID and to its new version:"
    );
    let changed = |from: usize, name: &str| PlannedOperation {
        key: "core.company.update".into(),
        input: json!({
            "company_id": {"$ref": "1.id"},
            "version": {"$ref": format!("{from}.version")},
            "fields": {"name": name},
        }),
    };
    let created_and_changed = [
        PlannedOperation {
            key: "core.company.create".into(),
            input: json!({"name": "Versioned Company"}),
        },
        changed(1, "Versioned Company One"),
        changed(2, "Versioned Company Two"),
    ];
    let companies = "SELECT count(*) FROM companies WHERE tenant_id=$1";
    let before: i64 = db
        .get()
        .await?
        .query_one(companies, &[&tenant])
        .await?
        .get(0);
    let versioned_preview = preview(db, &plans, &browser, &created_and_changed).await?;
    println!("{versioned_preview:#}");
    assert_eq!(versioned_preview["valid"], true, "{versioned_preview}");
    assert!(
        !versioned_preview["results"][2]["preview"]["result"]["owner_preview"]
            .to_string()
            .contains("/companies/"),
        "a preview gives no address for a record it rolls back"
    );
    let after: i64 = db
        .get()
        .await?
        .query_one(companies, &[&tenant])
        .await?
        .get(0);
    assert_eq!(before, after, "a preview keeps nothing it ran ahead");
    let versioned = plans
        .commit(db, &admin, &browser, &created_and_changed)
        .await?;
    let versioned_company = versioned["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("the company step must report its created id")?;
    let name: String = db
        .get()
        .await?
        .query_one(
            "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &versioned_company],
        )
        .await?
        .get(0);
    assert_eq!(name, "Versioned Company Two");
    // Another record's version can be the same number, so it is not taken.
    let mut other = created_and_changed[..2].to_vec();
    other[1].input["company_id"] = json!(versioned_company);
    let refused = preview(db, &plans, &browser, &other).await?;
    assert_eq!(refused["valid"], false, "{refused}");
    assert!(refused["results"][1]["error"]["fields"]["version"].is_array());
    // A row lock on a record the preview rolls back does not stop the run ahead.
    let typed = |operation: &str, version: &str, name: &str| PlannedOperation {
        key: format!("core.company.reference_type.{operation}"),
        input: json!({"kind": "legal_entity_type", "id": {"$ref": "1.id"}, "version": {"$ref": version}, "name": name}),
    };
    let type_and_changes = [
        PlannedOperation {
            key: "core.company.reference_type.create".into(),
            input: json!({"kind": "legal_entity_type", "code": "walkthrough_type", "name": "Walkthrough Type"}),
        },
        typed("update", "1.version", "Walkthrough Type One"),
        typed("update", "2.version", "Walkthrough Type Two"),
    ];
    let typed_preview = preview(db, &plans, &browser, &type_and_changes).await?;
    assert_eq!(typed_preview["valid"], true, "{typed_preview}");
    assert_eq!(
        typed_preview["results"][1]["preview"]["result"]["owner_preview"]["id"],
        json!("the new company_reference_type (step 1)")
    );
    assert_eq!(
        typed_preview["results"][2]["preview"]["result"]["owner_preview"]["changes"][0]["from"],
        "Walkthrough Type One"
    );
    let mut stale = type_and_changes.clone();
    stale[2].input["version"] = json!({"$ref": "1.version"});
    let refused = preview(db, &plans, &browser, &stale).await?;
    assert_eq!(refused["results"][2]["error"]["current_revision"], 2);
    assert!(matches!(
        plans.commit(db, &admin, &browser, &stale).await,
        Err(AgentError::PlanRejected(_))
    ));
    // The other `kind` numbers its own rows, so the new ID is not taken there.
    let mut other_kind = type_and_changes.clone();
    other_kind[1].input["kind"] = json!("department_type");
    let refused = preview(db, &plans, &browser, &other_kind).await?;
    assert_eq!(refused["valid"], false, "{refused}");
    assert!(refused["results"][1]["error"]["fields"]["id"].is_array());
    let saved = plans
        .commit(db, &admin, &browser, &type_and_changes)
        .await?;
    let type_id = saved["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("missing reference type ID")?;
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT name, version FROM company_legal_entity_types WHERE id=$1",
            &[&type_id],
        )
        .await?;
    assert_eq!(row.get::<_, String>("name"), "Walkthrough Type Two");
    assert_eq!(row.get::<_, i64>("version"), 3);
    // Two changes cannot use the same version of an existing type.
    let mut repeated = type_and_changes[1..].to_vec();
    for change in &mut repeated {
        change.input["id"] = json!(type_id);
        change.input["version"] = json!(3);
    }
    let refused = preview(db, &plans, &browser, &repeated).await?;
    assert!(refused["results"][1]["error"]["fields"]["version"].is_array());
    // An ID in a field for another kind would name a wrong record that exists.
    let mut wrong = created_and_changed[..2].to_vec();
    wrong[1].input = json!({"company_id": 1, "version": {"$ref": "1.id"}, "fields": {"name": "x"}});
    let refused = preview(db, &plans, &browser, &wrong).await?;
    println!("{:#}", refused["results"][1]["error"]);
    assert_eq!(refused["valid"], false);
    assert!(refused["results"][1]["error"]["fields"]["version"].is_array());
    let sso_preview = preview(
        db,
        &plans,
        &desk_browser,
        &[PlannedOperation {
            key: "core.user.sso.configure".into(),
            input: json!({"configuration": "not-json"}),
        }],
    )
    .await?;
    assert_eq!(sso_preview["valid"], false);
    assert_eq!(sso_preview["results"][0]["error"]["code"], "invalid_input");
    assert!(
        sso_preview["results"][0]["error"]["fields"]["configuration"].is_array(),
        "core.user.sso.configure must report field error on configuration: {sso_preview}"
    );
    let product_created = plans
        .commit(
            db,
            &desk_admin,
            &desk_browser,
            &[PlannedOperation {
                key: "core.product.create".into(),
                input: json!({"name": "Walkthrough Item", "kind": "goods", "base_unit": "EA"}),
            }],
        )
        .await?;
    let product_id = product_created["results"][0]["result"]["result"]["id"]
        .as_i64()
        .expect("created product id");
    let price_preview = preview(
        db,
        &plans,
        &desk_browser,
        &[PlannedOperation {
            key: "core.product.price.add".into(),
            input: json!({
                "product": product_id,
                "currency": "MYR",
                "effective_on": "2026-12-01",
                "amount": "25.00"
            }),
        }],
    )
    .await?;
    assert_eq!(price_preview["valid"], true);
    assert_eq!(
        price_preview["results"][0]["preview"]["result"]["after"]["selling_company"],
        current_company
    );

    let desk_mcp_session = || Session {
        scope: &desk_admin,
        authority: &desk_browser,
        step_up: &step_up,
        reviews: &reviews,
        chat: None,
    };
    let bad_price_read = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(desk_mcp_session()),
        &json!({
            "jsonrpc": "2.0",
            "id": 91,
            "method": "tools/call",
            "params": {
                "name": "read",
                "arguments": {
                    "key": "core.product.price",
                    "input": {"product": product_id, "currency": "MYR", "on": "not-a-date"}
                }
            }
        }),
    )
    .await;
    let Outcome::Reply(bad_price_reply) = bad_price_read else {
        return Err("expected MCP reply for bad core.product.price date".into());
    };
    assert_eq!(bad_price_reply["result"]["isError"], true);
    assert_eq!(
        bad_price_reply["result"]["structuredContent"]["error"],
        "invalid_input"
    );
    assert!(
        bad_price_reply["result"]["structuredContent"]["fields"]["on"].is_array(),
        "core.product.price must report field error on 'on': {bad_price_reply}"
    );
    let ok_price_read = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(desk_mcp_session()),
        &json!({
            "jsonrpc": "2.0",
            "id": 93,
            "method": "tools/call",
            "params": {
                "name": "read",
                "arguments": {
                    "key": "core.product.price",
                    "input": {"product": product_id, "currency": "MYR", "on": "2026-12-01"}
                }
            }
        }),
    )
    .await;
    let Outcome::Reply(ok_price_reply) = ok_price_read else {
        return Err("expected MCP reply for core.product.price without company_id".into());
    };
    assert_eq!(ok_price_reply["result"]["isError"], false);
    assert_eq!(
        ok_price_reply["result"]["structuredContent"]["result"]["missing"],
        true
    );

    let desk_ops = json!([{
        "key": "core.user.desk.set",
        "input": {"assigned": false, "person_id": 1}
    }]);
    let checked = plans
        .preview_for_door(
            db,
            &desk_browser,
            &serde_json::from_value::<Vec<PlannedOperation>>(desk_ops.clone())?,
        )
        .await?;
    let bad_desk_commit = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(desk_mcp_session()),
        &json!({
            "jsonrpc": "2.0",
            "id": 92,
            "method": "tools/call",
            "params": {
                "name": "commit",
                "arguments": {
                    "request_key":checked["request_key"], "operations":desk_ops
                }
            }
        }),
    )
    .await;
    let Outcome::Reply(bad_desk_reply) = bad_desk_commit else {
        return Err("expected MCP reply for invalid desk commit".into());
    };
    assert_eq!(bad_desk_reply["result"]["isError"], true);
    assert_eq!(
        bad_desk_reply["result"]["structuredContent"]["error"],
        "plan_rejected"
    );
    assert_eq!(
        bad_desk_reply["result"]["structuredContent"]["committed"],
        false
    );
    assert_eq!(
        bad_desk_reply["result"]["structuredContent"]["write_outcome"],
        "rolled_back"
    );
    assert_eq!(
        bad_desk_reply["result"]["structuredContent"]["results"][0]["error"]["code"],
        "invalid_input"
    );
    for (op_key, expected_guide) in [
        ("base.grid.view.save", "base.grid.views"),
        (
            "core.company.department.list",
            "core.company.administration",
        ),
        ("core.user.account.read", "core.user.account_administration"),
    ] {
        let described = registry
            .describe(&**db.get().await?, &desk_admin, op_key)
            .await?;
        let guide_keys: Vec<&str> = described["guides"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| g["key"].as_str())
            .collect();
        assert!(
            guide_keys.contains(&expected_guide),
            "describe({op_key}) must include {expected_guide}, got {guide_keys:?}"
        );
    }
    app.user
        .logout(db, &desk_login.token, &desk_login.csrf)
        .await?;

    println!("session revoked after dry run:");
    preview(db, &plans, &browser, &ops).await?;
    app.user.logout(db, &login.token, &login.csrf).await?;
    attempt(db, &plans, &admin, &browser, &ops).await;
    state(db).await?;
    println!("Walkthrough complete. Disposable reference and audit evidence retained.");
    Ok(())
}
