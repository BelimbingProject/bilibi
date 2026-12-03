//! Browser and AI Connect parity for editing, unlinking and removing workspace members.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_USER_DEMO=disposable cargo run -p bilibi-user --example account-administration-parity --locked
//! ```
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error as ContractError, Registry,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error as DbError};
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
const READ: &str = "core.user.account.read";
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

async fn mount(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    operation: &'static str,
    id: i64,
) -> Result<State, Error> {
    pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &HashMap::from([
                ("id".into(), id.to_string()),
                ("panel".into(), "person-accounts".into()),
            ]),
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

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    user: i64,
) -> Result<Vec<(Option<String>, Value, Value)>, Error> {
    Ok(client
        .query(
            "SELECT a.event,m.old_values,m.new_values FROM base_audit_mutations m
             LEFT JOIN base_audit_actions a ON a.tenant_id=m.tenant_id AND a.trace_id=m.trace_id
             WHERE m.tenant_id=$1 AND m.auditable_type='user' AND m.auditable_id=$2 ORDER BY m.id",
            &[&tenant, &user.to_string()],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

fn expected_history(
    original_name: &str,
    name: &str,
    person: i64,
    email: &str,
) -> Vec<(Option<String>, Value, Value)> {
    let linked = json!({"person_id":person});
    let unlinked = json!({"person_id":null});
    [
        (UPDATE, json!({"name":original_name}), json!({"name":name})),
        (UPDATE, linked.clone(), unlinked.clone()),
        (UPDATE, unlinked.clone(), linked.clone()),
        (UPDATE, linked, unlinked),
        (
            REMOVE,
            json!({"email":email,"deleted_at":null}),
            json!({"email":email,"deleted_at":"now"}),
        ),
    ]
    .into_iter()
    .map(|(key, old, new)| (Some(key.to_owned()), old, new))
    .collect()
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
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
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

    let mut page = mount(db, &pages, &browser, "detail", 2).await?;
    let member_version = version(&client, tenant, 2).await?;
    let denied_update = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({"user_id":2,"version":member_version,"name":"Must not save"}),
    }];
    assert_eq!(
        plans.preview(db, &agent, &denied_update).await?["valid"],
        true
    );
    deny(&client, tenant, browser.user(), "admin.user.update").await?;
    send(db, &mut page, &browser, &login.token, json!({"type":"save_field","field":"name","id":"2","value":"Must not save","version":member_version.to_string()})).await?;
    let denied = plans.commit(db, &agent_scope, &agent, &denied_update).await;
    checks.check(
        "browser and AI recheck update permission when saving",
        matches!(&denied, Err(ContractError::PlanRejected(reasons))
            if reasons[0]["error"]["code"] == "missing_capability")
            && version(&client, tenant, 2).await? == member_version,
        &denied,
    );
    allow_again(&client, tenant, browser.user(), "admin.user.update").await?;

    let denied_remove = [PlannedOperation {
        key: REMOVE.into(),
        input: json!({"user_id":2}),
    }];
    assert_eq!(
        plans.preview(db, &agent, &denied_remove).await?["valid"],
        true
    );
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"request_delete"}),
    )
    .await?;
    deny(&client, tenant, browser.user(), "admin.user.delete").await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"delete"}),
    )
    .await?;
    let denied = plans.commit(db, &agent_scope, &agent, &denied_remove).await;
    let status: String = client
        .query_one(
            "SELECT status FROM users WHERE tenant_id=$1 AND id=2",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "browser and AI recheck removal permission after confirmation opens",
        matches!(&denied, Err(ContractError::PlanRejected(reasons))
            if reasons[0]["error"]["code"] == "missing_capability")
            && status == "active",
        (&denied, status),
    );
    allow_again(&client, tenant, browser.user(), "admin.user.delete").await?;

    deny(&client, tenant, 2, "admin.user.view").await?;
    deny(&client, tenant, browser.user(), "admin.user.view").await?;
    for (key, input, summary) in [
        (
            UPDATE,
            json!({"user_id":2,"version":member_version,"name":"New name"}),
            "Rename member 2 to New name",
        ),
        (
            UPDATE,
            json!({"user_id":2,"version":member_version,"person_id":201}),
            "Link member 2 to Person 201",
        ),
        (
            UPDATE,
            json!({"user_id":2,"version":member_version,"person_id":null}),
            "Unlink the Person from member 2",
        ),
        (
            REMOVE,
            json!({"user_id":2}),
            "Remove member 2 from this workspace",
        ),
    ] {
        let preview = plans
            .preview(
                db,
                &agent,
                &[PlannedOperation {
                    key: key.into(),
                    input,
                }],
            )
            .await?;
        let result = &preview["results"][0]["preview"]["result"];
        checks.check(
            "a write preview identifies the member by ID without view permission",
            preview["valid"] == true
                && result["summary"] == summary
                && result.get("name") != Some(&json!("Lee Viewer")),
            &preview,
        );
    }
    let read = registry
        .read(db, &agent_scope, READ, &json!({"user_id":2}))
        .await;
    checks.check(
        "version readback requires view permission",
        matches!(
            read,
            Err(ContractError::Forbidden | ContractError::Backend(DbError::Forbidden))
        ),
        (),
    );
    allow_again(&client, tenant, browser.user(), "admin.user.view").await?;
    allow_again(&client, tenant, 2, "admin.user.view").await?;

    println!("== browser path");
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"save_field","field":"name","id":"2","value":"Browser parity member","version":member_version.to_string()}),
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
    let mut panel = mount(db, &pages, &browser, "person_accounts", 200).await?;
    panel
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"request_unlink","id":"2"}),
    )
    .await?;
    send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"link_account","link[user_id]":"2"}),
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
    let current: Option<i64> = client
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=$1 AND id=2",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "a stale unlink confirmation leaves a newer link intact",
        current == Some(200),
        current,
    );
    send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"request_unlink","id":"2"}),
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
    let unlinked_version = version(&client, tenant, 2).await?;
    send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    checks.check(
        "a stale Contact confirmation leaves the account version intact",
        version(&client, tenant, 2).await? == unlinked_version,
        unlinked_version,
    );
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
    let read = registry
        .read(db, &agent_scope, READ, &json!({"user_id":3}))
        .await?;
    let read_version = &read["result"]["version"];
    checks.check(
        "AI reads the version needed to update the member",
        read_version == version(&client, tenant, 3).await?,
        &read,
    );
    commit(
        db,
        &plans,
        &agent,
        &agent_scope,
        UPDATE,
        json!({"user_id":3,"version":read_version,"name":"Agent parity member"}),
    )
    .await?;
    for person in [None, Some(201), None] {
        let read = registry
            .read(db, &agent_scope, READ, &json!({"user_id":3}))
            .await?;
        commit(
            db,
            &plans,
            &agent,
            &agent_scope,
            UPDATE,
            json!({"user_id":3,"version":read["result"]["version"],"person_id":person}),
        )
        .await?;
    }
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
    let browser_history = history(&client, tenant, 2).await?;
    let agent_history = history(&client, tenant, 3).await?;
    checks.check(
        "browser and AI record the operation key and changed values",
        browser_history
            == expected_history(
                "Lee Viewer",
                "Browser parity member",
                200,
                "viewer@example.test",
            )
            && agent_history
                == expected_history(
                    "Sam Staff",
                    "Agent parity member",
                    201,
                    "staff@example.test",
                ),
        (&browser_history, &agent_history),
    );

    println!("== self-change and tenant-wide access");
    let user = browser.user();
    let mut own_page = mount(db, &pages, &browser, "detail", user).await?;
    send(
        db,
        &mut own_page,
        &browser,
        &login.token,
        json!({"type":"request_unlink"}),
    )
    .await?;
    send(
        db,
        &mut own_page,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    checks.check(
        "browser self-unlink ends the submitting session",
        matches!(
            app.security.guard(db, &login.token).await,
            Err(DbError::Unauthorized)
        ),
        (),
    );
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    assert!(browser.actor().person().is_none() && browser.current_company().is_none());
    let (agent, agent_scope) = Agent::connect(&access, db, &browser).await?;
    let own_version = version(&client, tenant, user).await?;
    commit(
        db,
        &plans,
        &agent,
        &agent_scope,
        UPDATE,
        json!({"user_id":user,"version":own_version,"person_id":1}),
    )
    .await?;
    checks.check(
        "AI self-link works without a desk and ends the submitting connection",
        matches!(
            agent
                .access
                .seal(db, &agent.claims, Agent::NAME, None)
                .await,
            Err(OAuthError::InvalidToken)
        ) && version(&client, tenant, user).await? == own_version + 1,
        (),
    );

    if checks.0 != 0 {
        return Err(format!("{} account parity check(s) failed", checks.0).into());
    }
    println!(
        "Browser and AI member administration paths, history and permission refusals verified"
    );
    Ok(())
}
