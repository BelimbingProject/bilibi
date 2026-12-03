//! Browser and AI Connect parity for Company legal entity type, structured
//! metadata and business activities. Run only against a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-details-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_company::{CompanyService, CreateOutcome, NewCompany, SERVICE};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;
const UPDATE: &str = "core.company.update";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company details parity walkthrough";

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

async fn mount(db: &mut Db, pages: &Pages, scope: &Scope, id: i64) -> Result<State, Error> {
    pages
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(scope),
            path: &HashMap::from([("id".into(), id.to_string())]),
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
    event: Value,
) -> Result<(), Error> {
    state
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(&event),
        })
        .await?;
    Ok(())
}

async fn create(
    db: &mut Db,
    companies: &CompanyService,
    scope: &Scope,
    name: &str,
    code: &str,
) -> Result<i64, Error> {
    match companies
        .create_company(
            db,
            scope,
            &NewCompany {
                name: name.into(),
                code: Some(code.into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => Ok(company.id),
        CreateOutcome::Refused(errors) => Err(format!("{errors:?}").into()),
    }
}

async fn version(client: &tokio_postgres::Client, tenant: i64, id: i64) -> Result<i64, Error> {
    Ok(client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &id],
        )
        .await?
        .get(0))
}

async fn agent_update(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    company_id: i64,
    version: i64,
    field: &str,
    value: Value,
) -> Result<Value, Error> {
    let operation = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({
            "company_id": company_id,
            "version": version,
            "fields": {(field): value},
        }),
    }];
    let preview = plans.preview(db, agent, &operation).await?;
    if preview["valid"] != true {
        return Err(format!("invalid preview: {preview}").into());
    }
    plans.commit(db, scope, agent, &operation).await?;
    Ok(preview)
}

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    id: i64,
) -> Result<Vec<(Value, Value)>, Error> {
    let auditable = id.to_string();
    Ok(client
        .query(
            "SELECT old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='company' AND auditable_id=$2
               AND (old_values ? 'legal_entity_type_id' OR old_values ? 'metadata' OR old_values ? 'scope_activities')
             ORDER BY id",
            &[&tenant, &auditable],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35575")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let companies = app.services.get::<CompanyService>(SERVICE)?;
    let pages = app.services.get::<Pages>("core/company.pages")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let manager_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let tenant = manager.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    client
        .batch_execute("DELETE FROM companies WHERE code IN ('details_browser','details_agent')")
        .await?;
    let browser_id = create(
        db,
        &companies,
        &manager,
        "Details Browser",
        "details_browser",
    )
    .await?;
    let agent_id = create(db, &companies, &manager, "Details Agent", "details_agent").await?;
    let legal_type: i64 = client
        .query_one(
            "SELECT id FROM company_legal_entity_types WHERE is_active ORDER BY id LIMIT 1",
            &[],
        )
        .await?
        .get(0);
    let mut checks = Checks::default();

    println!("== browser path");
    let mut page = mount(db, &pages, &manager, browser_id).await?;
    let mut browser_version = version(&client, tenant, browser_id).await?;
    send(
        db,
        &mut page,
        &manager,
        &manager_login.token,
        json!({"type":"save_legal_entity_type","id":browser_id.to_string(),"value":legal_type.to_string(),"version":browser_version.to_string()}),
    )
    .await?;
    browser_version += 1;
    send(
        db,
        &mut page,
        &manager,
        &manager_login.token,
        json!({"type":"save_structured_field","id":browser_id.to_string(),"field":"metadata","value":"{\"tier\":\"gold\"}","version":browser_version.to_string()}),
    )
    .await?;
    browser_version += 1;
    send(
        db,
        &mut page,
        &manager,
        &manager_login.token,
        json!({"type":"add_activity","value":"Consulting","version":browser_version.to_string()}),
    )
    .await?;

    println!("== AI Connect path");
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;
    let mut ai_version = version(&client, tenant, agent_id).await?;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        ai_version,
        "legal_entity_type_id",
        json!(legal_type),
    )
    .await?;
    ai_version += 1;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        ai_version,
        "metadata",
        json!({"tier":"gold"}),
    )
    .await?;
    ai_version += 1;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        ai_version,
        "business_activities",
        json!(["Consulting"]),
    )
    .await?;

    let browser_row = client
        .query_one(
            "SELECT legal_entity_type_id,metadata,scope_activities FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &browser_id],
        )
        .await?;
    let ai_row = client
        .query_one(
            "SELECT legal_entity_type_id,metadata,scope_activities FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &agent_id],
        )
        .await?;
    let browser_values: (Option<i64>, Option<Value>, Option<Value>) =
        (browser_row.get(0), browser_row.get(1), browser_row.get(2));
    let ai_values: (Option<i64>, Option<Value>, Option<Value>) =
        (ai_row.get(0), ai_row.get(1), ai_row.get(2));
    checks.check(
        "browser and AI save the same Company details",
        browser_values == ai_values,
        (&browser_values, &ai_values),
    );
    let browser_history = history(&client, tenant, browser_id).await?;
    let ai_history = history(&client, tenant, agent_id).await?;
    checks.check(
        "browser and AI retain the same detail history",
        browser_history == ai_history && browser_history.len() == 3,
        (&browser_history, &ai_history),
    );

    println!("== live permission refusal");
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.company.update'",
            &[&tenant, &manager.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'admin.company.update',false)",
            &[&tenant, &manager.user()],
        )
        .await?;
    let denied_operation = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({
            "company_id": agent_id,
            "version": version(&client, tenant, agent_id).await?,
            "fields": {"metadata":{"tier":"blocked"}},
        }),
    }];
    let denied_preview = plans.preview(db, &agent, &denied_operation).await?;
    checks.check(
        "AI review rechecks a live Company permission denial",
        denied_preview["valid"] == false,
        denied_preview,
    );
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.company.update'",
            &[&tenant, &manager.user()],
        )
        .await?;

    println!("== matching removal");
    send(
        db,
        &mut page,
        &manager,
        &manager_login.token,
        json!({"type":"request_remove_activity","index":"0"}),
    )
    .await?;
    send(
        db,
        &mut page,
        &manager,
        &manager_login.token,
        json!({"type":"remove_activity"}),
    )
    .await?;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        version(&client, tenant, agent_id).await?,
        "business_activities",
        Value::Null,
    )
    .await?;
    let browser_history = history(&client, tenant, browser_id).await?;
    let ai_history = history(&client, tenant, agent_id).await?;
    checks.check(
        "browser and AI retain the same activity removal",
        browser_history == ai_history && browser_history.len() == 4,
        (&browser_history, &ai_history),
    );

    println!("== shared activity rules");
    let token = &manager_login.token;
    let browser_version = version(&client, tenant, browser_id).await?;
    send(
        db,
        &mut page,
        &manager,
        token,
        json!({"type":"add_activity","value":"  Sales  ","version":browser_version.to_string()}),
    )
    .await?;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        version(&client, tenant, agent_id).await?,
        "business_activities",
        json!(["  Sales ", "Sales", " "]),
    )
    .await?;
    let stored = |id: i64| {
        let client = &client;
        async move {
            Ok::<Option<Value>, Error>(
                client
                    .query_one(
                        "SELECT scope_activities FROM companies WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id],
                    )
                    .await?
                    .get(0),
            )
        }
    };
    let (browser_stored, ai_stored) = (stored(browser_id).await?, stored(agent_id).await?);
    checks.check(
        "browser and AI store the same trimmed, deduplicated activities",
        browser_stored == Some(json!(["Sales"])) && browser_stored == ai_stored,
        (&browser_stored, &ai_stored),
    );
    let browser_history = history(&client, tenant, browser_id).await?;
    let ai_history = history(&client, tenant, agent_id).await?;
    checks.check(
        "browser and AI retain the same history for normalised activities",
        browser_history == ai_history && browser_history.len() == 5,
        (&browser_history, &ai_history),
    );

    let before = version(&client, tenant, browser_id).await?;
    for event in [
        json!({"type":"save_structured_field","id":browser_id.to_string(),"field":"metadata","value":"{not json","version":before.to_string()}),
        json!({"type":"save_legal_entity_type","id":browser_id.to_string(),"value":"abc","version":before.to_string()}),
        json!({"type":"save_structured_field","id":browser_id.to_string(),"field":"metadata","value":"{}","version":"abc"}),
        json!({"type":"add_activity","value":"Retail","version":"abc"}),
        json!({"type":"add_activity","value":"   ","version":before.to_string()}),
    ] {
        let outcome = send(db, &mut page, &manager, token, event.clone()).await;
        checks.check(
            "page shows a field error for malformed input and saves nothing",
            outcome.is_ok() && version(&client, tenant, browser_id).await? == before,
            (&event, outcome.is_ok()),
        );
    }

    let both = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({
            "company_id": agent_id,
            "version": version(&client, tenant, agent_id).await?,
            "fields": {"business_activities":["A"],"scope_activities":{"k":1}},
        }),
    }];
    let both_preview = plans.preview(db, &agent, &both).await?;
    checks.check(
        "AI refuses business and scope activities in one patch",
        both_preview["valid"] == false,
        both_preview,
    );

    send(
        db,
        &mut page,
        &manager,
        token,
        json!({"type":"request_remove_activity","index":"0"}),
    )
    .await?;
    send(
        db,
        &mut page,
        &manager,
        token,
        json!({"type":"remove_activity"}),
    )
    .await?;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        version(&client, tenant, agent_id).await?,
        "business_activities",
        Value::Null,
    )
    .await?;
    send(
        db,
        &mut page,
        &manager,
        token,
        json!({"type":"save_structured_field","id":browser_id.to_string(),"field":"scope_activities","value":"{\"k\":1}","version":version(&client, tenant, browser_id).await?.to_string()}),
    )
    .await?;
    agent_update(
        db,
        &plans,
        &agent,
        &agent_scope,
        agent_id,
        version(&client, tenant, agent_id).await?,
        "scope_activities",
        json!({"k":1}),
    )
    .await?;
    let replace = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({
            "company_id": agent_id,
            "version": version(&client, tenant, agent_id).await?,
            "fields": {"business_activities":["A"]},
        }),
    }];
    let replace_preview = plans.preview(db, &agent, &replace).await?;
    checks.check(
        "AI refuses to replace structured scope data with activities",
        replace_preview["valid"] == false,
        replace_preview,
    );
    let browser_version = version(&client, tenant, browser_id).await?;
    let refused = send(
        db,
        &mut page,
        &manager,
        token,
        json!({"type":"add_activity","value":"A","version":browser_version.to_string()}),
    )
    .await;
    checks.check(
        "page refuses to replace structured scope data with activities",
        refused.is_err() && version(&client, tenant, browser_id).await? == browser_version,
        refused.is_err(),
    );
    let browser_history = history(&client, tenant, browser_id).await?;
    let ai_history = history(&client, tenant, agent_id).await?;
    checks.check(
        "browser and AI retain the same history after the refusals",
        browser_history == ai_history && browser_history.len() == 7,
        (&browser_history, &ai_history),
    );

    if checks.0 > 0 {
        return Err(format!("{} checks failed", checks.0).into());
    }
    println!("All Company detail parity checks passed.");
    Ok(())
}
