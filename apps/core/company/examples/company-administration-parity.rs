//! Browser and AI Connect parity for Company administration. Run only against
//! a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-administration-parity --locked
//! ```
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
const SERVICE: &str = "core/company.pages";
const REFERENCE_LIST: &str = "core.company.reference_type.list";
const REFERENCE_CREATE: &str = "core.company.reference_type.create";
const REFERENCE_UPDATE: &str = "core.company.reference_type.update";
const REFERENCE_TOGGLE: &str = "core.company.reference_type.toggle";
const REFERENCE_DELETE: &str = "core.company.reference_type.delete";
const DEPARTMENT_LIST: &str = "core.company.department.list";
const DEPARTMENT_CREATE: &str = "core.company.department.create";
const DEPARTMENT_STATUS: &str = "core.company.department.change_status";
const DEPARTMENT_HEAD: &str = "core.company.department.set_head";
const DEPARTMENT_DELETE: &str = "core.company.department.delete";
const PRIMARY_DESIGNATE: &str = "core.company.primary.designate";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company administration parity walkthrough";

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

fn result(envelope: &Value) -> Value {
    if envelope["results"].is_array() {
        envelope["results"][0]["result"]["result"].clone()
    } else {
        envelope["result"].clone()
    }
}

async fn ai_write(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value, Error> {
    let operations = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let preview = plans.preview(db, agent, &operations).await?;
    if preview["valid"] != true {
        return Err(format!("{key} AI preview failed: {preview}").into());
    }
    Ok(result(&plans.commit(db, scope, agent, &operations).await?))
}

async fn browser_write(
    db: &mut Db,
    pages: &PageContracts,
    scope: &Scope,
    credential: &str,
    event: &'static str,
    key: &'static str,
    input: Value,
) -> Result<Value, Error> {
    Ok(result(
        &pages
            .submit(
                db,
                &Call {
                    scope,
                    credential,
                    service: SERVICE,
                    event,
                    contract: key,
                },
                input,
            )
            .await?,
    ))
}

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    kind: &str,
    id: i64,
) -> Result<Vec<(Value, Value)>, Error> {
    Ok(client
        .query(
            "SELECT old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type=$2 AND auditable_id=$3 ORDER BY id",
            &[&tenant, &kind, &id.to_string()],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

fn replace_id(value: &mut Value, from: i64) {
    match value {
        Value::Number(number) if number.as_i64() == Some(from) => *value = json!(0),
        Value::Array(values) => values.iter_mut().for_each(|value| replace_id(value, from)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| replace_id(value, from)),
        _ => {}
    }
}

fn replace_text(value: &mut Value, from: &str) {
    match value {
        Value::String(text) if text == from => *text = "PARITY".into(),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| replace_text(value, from)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| replace_text(value, from)),
        _ => {}
    }
}

fn same_history(
    mut browser: Vec<(Value, Value)>,
    browser_ids: &[i64],
    browser_texts: &[&str],
    mut agent: Vec<(Value, Value)>,
    agent_ids: &[i64],
    agent_texts: &[&str],
) -> bool {
    for (old, new) in &mut browser {
        for id in browser_ids {
            replace_id(old, *id);
            replace_id(new, *id);
        }
        for text in browser_texts {
            replace_text(old, text);
            replace_text(new, text);
        }
    }
    for (old, new) in &mut agent {
        for id in agent_ids {
            replace_id(old, *id);
            replace_id(new, *id);
        }
        for text in agent_texts {
            replace_text(old, text);
            replace_text(new, text);
        }
    }
    browser == agent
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35577")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let manager_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;
    let tenant = manager.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    client
        .batch_execute(
            "INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING;
             DELETE FROM company_departments WHERE department_type_id IN
               (SELECT id FROM company_department_types WHERE code LIKE 'PARITY_%');
             DELETE FROM company_department_types WHERE code LIKE 'PARITY_%';
             DELETE FROM company_legal_entity_types WHERE code LIKE 'PARITY_%';",
        )
        .await?;
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;

    let browser_type = browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "create_reference_type",
        REFERENCE_CREATE,
        json!({"kind":"department_type","code":"PARITY_BROWSER","name":"Parity Browser","category":"operational"}),
    )
    .await?;
    let agent_type = ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        REFERENCE_CREATE,
        json!({"kind":"department_type","code":"PARITY_AGENT","name":"Parity Agent","category":"operational"}),
    )
    .await?;
    let browser_type_id = browser_type["record"]["id"]
        .as_i64()
        .ok_or("browser type id")?;
    let agent_type_id = agent_type["record"]["id"].as_i64().ok_or("agent type id")?;
    let browser_type_version = browser_type["record"]["version"]
        .as_i64()
        .ok_or("browser type version")?;
    let agent_type_version = agent_type["record"]["version"]
        .as_i64()
        .ok_or("agent type version")?;

    browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "update_reference_type",
        REFERENCE_UPDATE,
        json!({"kind":"department_type","id":browser_type_id,"version":browser_type_version,"name":"Parity renamed","category":"administrative","description":"Shared history"}),
    )
    .await?;
    ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        REFERENCE_UPDATE,
        json!({"kind":"department_type","id":agent_type_id,"version":agent_type_version,"name":"Parity renamed","category":"administrative","description":"Shared history"}),
    )
    .await?;
    let browser_department = browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "create_department",
        DEPARTMENT_CREATE,
        json!({"company_id":1,"department_type_id":browser_type_id,"status":"active"}),
    )
    .await?;
    let agent_department = ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        DEPARTMENT_CREATE,
        json!({"company_id":1,"department_type_id":agent_type_id,"status":"active"}),
    )
    .await?;
    let browser_department_id = browser_department["id"]
        .as_i64()
        .ok_or("browser department id")?;
    let agent_department_id = agent_department["id"]
        .as_i64()
        .ok_or("agent department id")?;
    let browser_department_version = browser_department["version"]
        .as_i64()
        .ok_or("browser department version")?;
    let agent_department_version = agent_department["version"]
        .as_i64()
        .ok_or("agent department version")?;
    browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "toggle_active",
        REFERENCE_TOGGLE,
        json!({"kind":"department_type","id":browser_type_id}),
    )
    .await?;
    ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        REFERENCE_TOGGLE,
        json!({"kind":"department_type","id":agent_type_id}),
    )
    .await?;
    let browser_department = browser_write(db, &pages, &manager, &manager_login.token, "suspend", DEPARTMENT_STATUS, json!({"company_id":1,"department_id":browser_department_id,"version":browser_department_version,"status":"suspended"})).await?;
    let agent_department = ai_write(db, &plans, &agent, &agent_scope, DEPARTMENT_STATUS, json!({"company_id":1,"department_id":agent_department_id,"version":agent_department_version,"status":"suspended"})).await?;
    browser_write(db, &pages, &manager, &manager_login.token, "save_head", DEPARTMENT_HEAD, json!({"company_id":1,"department_id":browser_department_id,"version":browser_department["version"],"head_affiliation_id":null})).await?;
    ai_write(db, &plans, &agent, &agent_scope, DEPARTMENT_HEAD, json!({"company_id":1,"department_id":agent_department_id,"version":agent_department["version"],"head_affiliation_id":null})).await?;

    let browser_read = pages
        .read(db, &manager, DEPARTMENT_LIST, &json!({"company_id":1}))
        .await?;
    let agent_read = registry
        .read(db, &agent_scope, DEPARTMENT_LIST, &json!({"company_id":1}))
        .await?;
    if browser_read != agent_read {
        return Err("department list differed between browser and AI Connect".into());
    }
    let browser_refs = pages
        .read(
            db,
            &manager,
            REFERENCE_LIST,
            &json!({"kind":"department_type"}),
        )
        .await?;
    let agent_refs = registry
        .read(
            db,
            &agent_scope,
            REFERENCE_LIST,
            &json!({"kind":"department_type"}),
        )
        .await?;
    if browser_refs != agent_refs {
        return Err("reference type list differed between browser and AI Connect".into());
    }

    browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "delete",
        DEPARTMENT_DELETE,
        json!({"company_id":1,"department_id":browser_department_id}),
    )
    .await?;
    ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        DEPARTMENT_DELETE,
        json!({"company_id":1,"department_id":agent_department_id}),
    )
    .await?;
    if !same_history(
        history(&client, tenant, "company.department", browser_department_id).await?,
        &[browser_department_id, browser_type_id],
        &[],
        history(&client, tenant, "company.department", agent_department_id).await?,
        &[agent_department_id, agent_type_id],
        &[],
    ) {
        return Err("department browser and AI history differed".into());
    }
    browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "delete",
        REFERENCE_DELETE,
        json!({"kind":"department_type","id":browser_type_id}),
    )
    .await?;
    ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        REFERENCE_DELETE,
        json!({"kind":"department_type","id":agent_type_id}),
    )
    .await?;
    let browser_type_history =
        history(&client, tenant, "company.department_type", browser_type_id).await?;
    let agent_type_history =
        history(&client, tenant, "company.department_type", agent_type_id).await?;
    if !same_history(
        browser_type_history.clone(),
        &[browser_type_id],
        &["PARITY_BROWSER", "Parity Browser"],
        agent_type_history.clone(),
        &[agent_type_id],
        &["PARITY_AGENT", "Parity Agent"],
    ) {
        return Err(format!(
            "reference type browser and AI history differed: browser={browser_type_history:?} agent={agent_type_history:?}"
        )
        .into());
    }

    client
        .execute(
            "DELETE FROM tenant_primary_companies WHERE tenant_id=$1",
            &[&tenant],
        )
        .await?;
    ai_write(
        db,
        &plans,
        &agent,
        &agent_scope,
        PRIMARY_DESIGNATE,
        json!({"company_id":1}),
    )
    .await?;
    client
        .execute(
            "DELETE FROM tenant_primary_companies WHERE tenant_id=$1",
            &[&tenant],
        )
        .await?;
    browser_write(
        db,
        &pages,
        &manager,
        &manager_login.token,
        "designate",
        PRIMARY_DESIGNATE,
        json!({"company_id":2}),
    )
    .await?;
    let browser_primary = history(&client, tenant, "company.primary", 2).await?;
    let agent_primary = history(&client, tenant, "company.primary", 1).await?;
    if !matches!(browser_primary.as_slice(), [(old, new)]
        if old == &json!({"tenant_id":tenant,"company_id":null})
            && new == &json!({"tenant_id":tenant,"company_id":2}))
        || !matches!(agent_primary.as_slice(), [(old, new)]
            if old == &json!({"tenant_id":tenant,"company_id":null})
                && new == &json!({"tenant_id":tenant,"company_id":1}))
    {
        return Err("primary-company browser and AI history differed".into());
    }

    let (denied, _) = Agent::connect(&access, db, &viewer).await?;
    let denied_operation = [PlannedOperation {
        key: REFERENCE_CREATE.into(),
        input: json!({"kind":"department_type","code":"PARITY_DENIED","name":"Denied","category":"operational"}),
    }];
    let denied_review = plans.preview(db, &denied, &denied_operation).await?;
    if denied_review["valid"] != false {
        return Err("AI Connect kept Company administration access after a live refusal".into());
    }

    println!(
        "Company administration browser and AI paths, history and permission refusal verified"
    );
    Ok(())
}
