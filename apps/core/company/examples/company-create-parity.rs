//! Browser and AI Connect parity for Company creation and duplicate review.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-create-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_company::{CompanyService, CreateOutcome, NewCompany, SERVICE};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;
const CREATE: &str = "core.company.create";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company create parity walkthrough";

    async fn connect<'a>(
        access: &'a AgentAccess,
        db: &mut Db,
        browser: &Scope,
    ) -> Result<(Agent<'a>, Scope), Error> {
        let device = access.start_device(db, CLIENT_ID, Self::NAME).await?;
        access
            .decide(db, browser, &device.user_code, Decision::Approve)
            .await?;
        tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        let claims = access.authenticate(db, &tokens.access_token, None).await?;
        let scope = access.seal(db, &claims, Self::NAME, None).await?;
        Ok((Agent { access, claims }, scope))
    }
}
impl PlanAuthority for Agent<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, Self::NAME, None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => bilibi_database::Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

#[derive(Default)]
struct Checks(usize);
impl Checks {
    fn check(&mut self, label: &str, passed: bool, detail: impl std::fmt::Debug) {
        if passed {
            println!("PASS {label}");
        } else {
            self.0 += 1;
            println!("FAIL {label}: {detail:?}");
        }
    }
}

async fn mount(db: &mut Db, pages: &Pages, scope: &Scope) -> Result<State, Error> {
    pages
        .0
        .mount(PageRequest {
            db,
            operation: "create",
            scope: Some(scope),
            path: &HashMap::new(),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or_else(|| bilibi_database::Error::Internal.into())
}

async fn send(
    db: &mut Db,
    state: &mut State,
    scope: &Scope,
    credential: &str,
    event: &Value,
) -> Result<LiveBody, Error> {
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(event),
        })
        .await?)
}

async fn create_baseline(
    db: &mut Db,
    companies: &CompanyService,
    scope: &Scope,
    name: &str,
    code: &str,
    registration: &str,
) -> Result<i64, Error> {
    match companies
        .create_company(
            db,
            scope,
            &NewCompany {
                name: name.into(),
                code: Some(code.into()),
                registration_number: Some(registration.into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => Ok(company.id),
        CreateOutcome::Refused(errors) => Err(format!("baseline refused: {errors:?}").into()),
    }
}

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    id: i64,
) -> Result<Vec<(Value, Value)>, Error> {
    Ok(client
        .query(
            "SELECT old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='company' AND auditable_id=$2
             ORDER BY id",
            &[&tenant, &id.to_string()],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

fn same_create_history(rows: &[(Value, Value)], reason: &str) -> bool {
    matches!(rows, [(created_old, created_new), (context_old, context_new)]
        if created_old.is_null()
            && created_new["create_anyway"]["reason"] == reason
            && created_new["create_anyway"]["candidate_ids"].as_array().is_some_and(|ids| !ids.is_empty())
            && context_old == &json!({"metadata":null,"scope_activities":null})
            && context_new == &json!({"metadata":{"tier":"gold"},"scope_activities":{"industry":"Manufacturing"}}))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_COMPANY_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_COMPANY_DEMO=disposable for this walkthrough".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35576")?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let companies = app.services.get::<CompanyService>(SERVICE)?;
    let pages = app.services.get::<Pages>("core/company.pages")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &login.token).await?;
    let tenant = manager.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let browser_registration = format!("BROWSER-{stamp}");
    let agent_registration = format!("AGENT-{stamp}");
    let browser_baseline = create_baseline(
        db,
        &companies,
        &manager,
        &format!("Browser baseline {stamp}"),
        &format!("browser_base_{stamp}"),
        &browser_registration,
    )
    .await?;
    let _agent_baseline = create_baseline(
        db,
        &companies,
        &manager,
        &format!("Agent baseline {stamp}"),
        &format!("agent_base_{stamp}"),
        &agent_registration,
    )
    .await?;
    let mut checks = Checks::default();

    println!("== browser duplicate confirmation");
    let mut page = mount(db, &pages, &manager).await?;
    let browser_form = json!({
        "name":format!("Browser reviewed {stamp}"),
        "code":format!("browser_new_{stamp}"),
        "code_edited":true,
        "registration_number":browser_registration,
        "scope_activities":"{\"industry\":\"Manufacturing\"}",
        "metadata":"{\"tier\":\"gold\"}",
    });
    let event = |kind: &str, intent: Option<&str>| {
        let mut event = browser_form.clone();
        event["type"] = json!(kind);
        if let Some(intent) = intent {
            event["intent"] = json!(intent);
        }
        event
    };
    send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", None),
    )
    .await?;
    send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;
    send(
        db,
        &mut page,
        &manager,
        &login.token,
        &json!({"type":"duplicate_reason","reason":"Reviewed duplicate"}),
    )
    .await?;
    let browser_result = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &json!({"type":"confirm_create_anyway"}),
    )
    .await?;
    let browser_id: i64 = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &format!("browser_new_{stamp}")],
        )
        .await?
        .ok_or_else(|| format!("browser create missing: {}", browser_result.notice))?
        .get(0);
    checks.check(
        "browser duplicate confirmation creates through the Company operation",
        browser_result.redirect == Some(format!("/companies/{browser_id}")),
        (&browser_result.redirect, browser_id, browser_baseline),
    );

    println!("== AI Connect duplicate confirmation");
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;
    let mut ai_input = json!({
        "name":format!("Agent reviewed {stamp}"),
        "code":format!("agent_new_{stamp}"),
        "registration_number":agent_registration,
        "scope_activities":{"industry":"Manufacturing"},
        "metadata":{"tier":"gold"},
    });
    let first = [PlannedOperation {
        key: CREATE.into(),
        input: ai_input.clone(),
    }];
    let preview = plans.preview(db, &agent, &first).await?;
    let candidates = preview["results"][0]["preview"]["result"]["duplicate_candidates"]
        .as_array()
        .ok_or("missing duplicate candidates")?
        .iter()
        .filter_map(|candidate| candidate["id"].as_i64())
        .collect::<Vec<_>>();
    ai_input["create_anyway"] = json!({"candidate_ids":candidates,"reason":"Reviewed duplicate"});
    let operation = [PlannedOperation {
        key: CREATE.into(),
        input: ai_input,
    }];
    let reviewed = plans.preview(db, &agent, &operation).await?;
    checks.check(
        "AI Connect reviews the duplicate create under the live owner rules",
        reviewed["valid"] == true,
        &reviewed,
    );
    let committed = plans.commit(db, &agent_scope, &agent, &operation).await?;
    let agent_id = committed["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("missing created Company ID")?;

    let browser_history = history(&client, tenant, browser_id).await?;
    let agent_history = history(&client, tenant, agent_id).await?;
    checks.check(
        "browser and AI create the same structured values",
        client
            .query_one(
                "SELECT b.scope_activities=b2.scope_activities AND b.metadata=b2.metadata
                 FROM companies b JOIN companies b2 ON b2.tenant_id=b.tenant_id
                 WHERE b.tenant_id=$1 AND b.id=$2 AND b2.id=$3",
                &[&tenant, &browser_id, &agent_id],
            )
            .await?
            .get(0),
        (browser_id, agent_id),
    );
    checks.check(
        "browser and AI retain the same create and context history",
        same_create_history(&browser_history, "Reviewed duplicate")
            && same_create_history(&agent_history, "Reviewed duplicate"),
        (&browser_history, &agent_history),
    );

    println!("== live permission refusal");
    let mut denied_page = mount(db, &pages, &manager).await?;
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false)",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    let denied_input = json!({
        "name":format!("Denied agent {stamp}"),
        "code":format!("denied_agent_{stamp}"),
    });
    let denied_preview = plans
        .preview(
            db,
            &agent,
            &[PlannedOperation {
                key: CREATE.into(),
                input: denied_input,
            }],
        )
        .await?;
    let denied_browser = send(
        db,
        &mut denied_page,
        &manager,
        &login.token,
        &json!({
            "type":"create_company",
            "name":format!("Denied browser {stamp}"),
            "code":format!("denied_browser_{stamp}"),
            "code_edited":true,
        }),
    )
    .await?;
    let denied_count: i64 = client
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND code IN ($2,$3)",
            &[
                &tenant,
                &format!("denied_agent_{stamp}"),
                &format!("denied_browser_{stamp}"),
            ],
        )
        .await?
        .get(0);
    checks.check(
        "browser and AI recheck a live Company create denial",
        denied_preview["valid"] == false
            && denied_browser.redirect.as_deref() == Some("/companies")
            && denied_browser
                .flash
                .as_ref()
                .is_some_and(|(_, message)| message.contains("permission"))
            && denied_count == 0,
        (
            denied_preview,
            denied_browser.redirect,
            denied_browser.flash,
            denied_count,
        ),
    );
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;

    if checks.0 > 0 {
        return Err(format!("{} checks failed", checks.0).into());
    }
    println!("PASS all Company create parity checks");
    Ok(())
}
