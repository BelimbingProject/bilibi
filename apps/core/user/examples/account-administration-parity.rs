//! Browser and AI Connect parity for editing, unlinking and removing workspace members.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_USER_DEMO=disposable cargo run -p bilibi-user --example account-administration-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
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
const UPDATE: &str = "core.user.account.update";
const REMOVE: &str = "core.user.membership.remove";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}

impl Agent<'_> {
    const NAME: &str = "Account administration parity walkthrough";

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

async fn commit(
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
        return Err(format!("invalid preview: {preview}").into());
    }
    let result = plans.commit(db, scope, agent, &operations).await?;
    Ok(result)
}

async fn version(client: &tokio_postgres::Client, tenant: i64, user: i64) -> Result<i64, Error> {
    Ok(client
        .query_one(
            "SELECT version FROM users WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &user],
        )
        .await?
        .get(0))
}

async fn history_shape(
    client: &tokio_postgres::Client,
    tenant: i64,
    user: i64,
) -> Result<Vec<(Vec<String>, Vec<String>)>, Error> {
    let id = user.to_string();
    Ok(client
        .query(
            "SELECT old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='user' AND auditable_id=$2 ORDER BY id",
            &[&tenant, &id],
        )
        .await?
        .into_iter()
        .map(|row| {
            let old: Value = row.get(0);
            let new: Value = row.get(1);
            let keys = |value: Value| {
                let mut keys = value
                    .as_object()
                    .map(|object| object.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                keys.sort();
                keys
            };
            (keys(old), keys(new))
        })
        .collect())
}

async fn deny(
    client: &tokio_postgres::Client,
    tenant: i64,
    user: i64,
    capability: &str,
) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             VALUES($1,$2,$3,false)
             ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&tenant, &user, &capability],
        )
        .await?;
    Ok(())
}

async fn allow_again(
    client: &tokio_postgres::Client,
    tenant: i64,
    user: i64,
    capability: &str,
) -> Result<(), Error> {
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &user, &capability],
        )
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_USER_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_USER_DEMO=disposable for this walkthrough".into());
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
    let pages = app.services.get::<Pages>("core/user.pages")?;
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
    let browser = app.security.guard(db, &login.token).await?;
    let tenant = browser.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    let (agent, agent_scope) = Agent::connect(&access, db, &browser).await?;
    let mut checks = Checks::default();

    // Give two initially unlinked fixture users equivalent Person links.
    client
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES
             (200,1,'browser_member','Browser Member','human'),
             (201,1,'agent_member','Agent Member','human') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=200 WHERE tenant_id=1 AND id=2;
             UPDATE users SET person_id=201 WHERE tenant_id=1 AND id=3;",
        )
        .await?;

    println!("== browser path");
    let mut page = mount(db, &pages, &browser, 2).await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"save_field","field":"name","id":"2","value":"Browser parity member","version":version(&client,tenant,2).await?.to_string()}),
    )
    .await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"request_unlink"}),
    )
    .await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"request_delete"}),
    )
    .await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"delete"}),
    )
    .await?;

    println!("== AI Connect path");
    commit(db, &plans, &agent, &agent_scope, UPDATE, json!({"user_id":3,"version":version(&client,tenant,3).await?,"name":"Agent parity member"})).await?;
    commit(
        db,
        &plans,
        &agent,
        &agent_scope,
        UPDATE,
        json!({"user_id":3,"version":version(&client,tenant,3).await?,"person_id":null}),
    )
    .await?;
    commit(
        db,
        &plans,
        &agent,
        &agent_scope,
        REMOVE,
        json!({"user_id":3}),
    )
    .await?;

    let rows = client
        .query(
            "SELECT id,name,person_id,status FROM users WHERE tenant_id=$1 AND id IN (2,3) ORDER BY id",
            &[&tenant],
        )
        .await?;
    let outcomes = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, i64>(0),
                row.get::<_, String>(1),
                row.get::<_, Option<i64>>(2),
                row.get::<_, String>(3),
            )
        })
        .collect::<Vec<_>>();
    checks.check(
        "browser and AI rename, unlink and remove members alike",
        outcomes
            == vec![
                (2, "Browser parity member".into(), None, "deleted".into()),
                (3, "Agent parity member".into(), None, "deleted".into()),
            ],
        &outcomes,
    );
    let browser_history = history_shape(&client, tenant, 2).await?;
    let agent_history = history_shape(&client, tenant, 3).await?;
    checks.check(
        "browser and AI retain the same member history shape",
        browser_history == agent_history && browser_history.len() == 3,
        (&browser_history, &agent_history),
    );

    println!("== live update permission refusal");
    let mut denied_page = mount(db, &pages, &browser, 4).await?;
    let before_name: String = client
        .query_one(
            "SELECT name FROM users WHERE tenant_id=$1 AND id=4",
            &[&tenant],
        )
        .await?
        .get(0);
    deny(&client, tenant, browser.user(), "admin.user.update").await?;
    send(db, &mut denied_page, &browser, &login.token, json!({"type":"save_field","field":"name","id":"4","value":"Must not save","version":version(&client,tenant,4).await?.to_string()})).await?;
    let denied_update = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({"user_id":4,"version":version(&client,tenant,4).await?,"name":"Must not save"}),
    }];
    let preview = plans.preview(db, &agent, &denied_update).await?;
    let after_name: String = client
        .query_one(
            "SELECT name FROM users WHERE tenant_id=$1 AND id=4",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "browser and AI recheck a live update denial",
        preview["valid"] == false && before_name == after_name,
        (preview, before_name, after_name),
    );
    allow_again(&client, tenant, browser.user(), "admin.user.update").await?;

    println!("== live removal permission refusal");
    deny(&client, tenant, browser.user(), "admin.user.delete").await?;
    send(
        db,
        &mut denied_page,
        &browser,
        &login.token,
        json!({"type":"request_delete"}),
    )
    .await?;
    send(
        db,
        &mut denied_page,
        &browser,
        &login.token,
        json!({"type":"delete"}),
    )
    .await?;
    let denied_remove = [PlannedOperation {
        key: REMOVE.into(),
        input: json!({"user_id":4}),
    }];
    let preview = plans.preview(db, &agent, &denied_remove).await?;
    let status: String = client
        .query_one(
            "SELECT status FROM users WHERE tenant_id=$1 AND id=4",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "browser and AI recheck a live removal denial",
        preview["valid"] == false && status == "active",
        (preview, status),
    );
    allow_again(&client, tenant, browser.user(), "admin.user.delete").await?;

    if checks.0 != 0 {
        return Err(format!("{} account parity check(s) failed", checks.0).into());
    }
    println!(
        "Browser and AI member administration paths, history and permission refusals verified"
    );
    Ok(())
}
