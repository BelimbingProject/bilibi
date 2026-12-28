//! Browser and AI Connect parity for editing, unlinking and removing workspace members.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_USER_DEMO=disposable cargo run -p bilibi-user --example account-administration-parity --locked
//! ```
use bilibi_agent_api::{
    plans::{CredentialHold, PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error as ContractError, Registry,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error as DbError};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::{
    inline::InlineRead,
    page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService},
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error + Send + Sync>;
type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;
const READ: &str = "core.user.account.read";
const UPDATE: &str = "core.user.account.update";
const REMOVE: &str = "core.user.membership.remove";
const LINK: &str = "core.user.sso.link";
const UNLINK: &str = "core.user.sso.unlink";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}

struct AgentRequest<'a> {
    access: &'a AgentAccess,
    claims: &'a AgentClaims,
    trace: String,
}

impl AgentRequest<'_> {
    async fn scope(&self, db: &mut Db) -> Result<Scope, Error> {
        Ok(self.access.seal(db, self.claims, &self.trace, None).await?)
    }
}

impl Agent<'_> {
    const NAME: &str = "Account administration parity walkthrough";

    async fn connect<'a>(
        access: &'a AgentAccess,
        db: &mut Db,
        browser: &Scope,
    ) -> Result<Agent<'a>, Error> {
        let device = access.start_device(db, CLIENT_ID, Self::NAME).await?;
        access
            .decide(db, browser, &device.user_code, Decision::Approve)
            .await?;
        tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        let claims = access.authenticate(db, &tokens.access_token, None).await?;
        Ok(Agent { access, claims })
    }

    fn request(&self) -> AgentRequest<'_> {
        AgentRequest {
            access: self.access,
            claims: &self.claims,
            trace: uuid::Uuid::new_v4().to_string(),
        }
    }
}

impl AgentRequest<'_> {
    fn verify_with<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        lock: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, self.claims, lock, &self.trace, None)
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

impl PlanAuthority for AgentRequest<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(&self, _identity: &PlanIdentity) -> Option<CredentialHold> {
        Some(CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

#[derive(Clone)]
struct OwnedAuthority {
    access: Arc<AgentAccess>,
    claims: AgentClaims,
    trace: String,
}

impl OwnedAuthority {
    fn verify_with<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        lock: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, lock, &self.trace, None)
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

impl PlanAuthority for OwnedAuthority {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(&self, _identity: &PlanIdentity) -> Option<CredentialHold> {
        Some(CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

async fn lock_waits(db: &Db, blocker: i32, count: i64) -> Result<(), Error> {
    for _ in 0..200 {
        let waiting: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname=current_database() AND wait_event_type='Lock' AND pid<>$1",
                &[&blocker],
            )
            .await?
            .get(0);
        if waiting >= count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(format!("expected {count} lock waiters behind backend {blocker}").into())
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
) -> Result<bilibi_ui::page::LiveBody, Error> {
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(&event),
        })
        .await?)
}

async fn commit(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    key: &str,
    input: Value,
) -> Result<Value, Error> {
    let operations = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let preview = plans.preview(db, &agent.request(), &operations).await?;
    if preview["valid"] != true {
        return Err(format!("invalid preview: {preview}").into());
    }
    let request = agent.request();
    let scope = request.scope(db).await?;
    let result = plans.commit(db, &scope, &request, &operations).await?;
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
    replacement: i64,
    email: &str,
) -> Vec<(Option<String>, Value, Value)> {
    let linked = json!({"person_id":person});
    let unlinked = json!({"person_id":null});
    let replacement = json!({"person_id":replacement});
    [
        (UPDATE, json!({"name":original_name}), json!({"name":name})),
        (UPDATE, linked.clone(), unlinked.clone()),
        (UPDATE, unlinked.clone(), linked.clone()),
        (UPDATE, linked, replacement.clone()),
        (UPDATE, replacement, unlinked),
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
    let admin_pages = app
        .services
        .get::<Pages>("core/user.administration-pages")?;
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
    let agent = Agent::connect(&access, db, &browser).await?;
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
        plans.preview(db, &agent.request(), &denied_update).await?["valid"],
        true
    );
    deny(&client, tenant, browser.user(), "admin.user.update").await?;
    send(db, &mut page, &browser, &login.token, json!({"type":"save_field","field":"name","id":"2","value":"Must not save","version":member_version.to_string()})).await?;
    let request = agent.request();
    let scope = request.scope(db).await?;
    let denied = plans.commit(db, &scope, &request, &denied_update).await;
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
        plans.preview(db, &agent.request(), &denied_remove).await?["valid"],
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
    let request = agent.request();
    let scope = request.scope(db).await?;
    let denied = plans.commit(db, &scope, &request, &denied_remove).await;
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
                &agent.request(),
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
    let agent_scope = agent.request().scope(db).await?;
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

    let listed = registry
        .read(
            db,
            &agent_scope,
            "core.user.account.list",
            &json!({"search": "Lee Viewer"}),
        )
        .await?;
    checks.check(
        "AI lists a staff account with its id, name, email and Person link",
        listed["result"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries.len() == 1
                    && entries[0]["user_id"] == json!(2)
                    && entries[0]["name"] == json!("Lee Viewer")
                    && entries[0]["email"].is_string()
                    && entries[0].get("person_id").is_some()
                    && entries[0].get("version").is_none()
            }),
        &listed,
    );

    let assign = [PlannedOperation {
        key: UPDATE.into(),
        input: json!({"user_id":2,"version":member_version,"person_id":201}),
    }];
    assert_eq!(
        plans.preview(db, &agent.request(), &assign).await?["valid"],
        true
    );
    deny(&client, tenant, browser.user(), "admin.person.list").await?;
    let preview = plans.preview(db, &agent.request(), &assign).await?;
    let request = agent.request();
    let scope = request.scope(db).await?;
    let denied = plans.commit(db, &scope, &request, &assign).await;
    checks.check(
        "Person assignment preview and commit require permission to list Contacts",
        preview["results"][0]["error"]["code"] == "missing_capability"
            && matches!(&denied, Err(ContractError::PlanRejected(result))
                if result[0]["error"]["code"] == "missing_capability")
            && version(&client, tenant, 2).await? == member_version,
        (&preview, &denied),
    );
    allow_again(&client, tenant, browser.user(), "admin.person.list").await?;

    let accounts = [
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":2,"version":member_version,"name":"Reviewed name"}),
        },
        PlannedOperation {
            key: REMOVE.into(),
            input: json!({"user_id":3}),
        },
    ];
    checks.check(
        "one plan can combine account updates and membership removals",
        plans.preview(db, &agent.request(), &accounts).await?["valid"] == true,
        (),
    );
    for account in accounts {
        let mixed = [
            PlannedOperation {
                key: "core.person.create".into(),
                input: json!({"name":"New Contact","kind":"human"}),
            },
            account,
        ];
        let preview = plans.preview(db, &agent.request(), &mixed).await;
        let request = agent.request();
        let scope = request.scope(db).await?;
        let saved = plans.commit(db, &scope, &request, &mixed).await;
        checks.check(
            "account operations reject plans containing unrelated writes",
            matches!(&preview, Err(ContractError::InvalidInput(fields)) if fields.contains_key("operations"))
                && matches!(&saved, Err(ContractError::InvalidInput(fields)) if fields.contains_key("operations")),
            (&preview, &saved),
        );
    }

    // Repeated operations on the same member must be refused at preview and commit.
    for repeated in [
        [
            PlannedOperation {
                key: UPDATE.into(),
                input: json!({"user_id":2,"version":member_version,"name":"First edit"}),
            },
            PlannedOperation {
                key: UPDATE.into(),
                input: json!({"user_id":2,"version":member_version,"person_id":201}),
            },
        ],
        [
            PlannedOperation {
                key: UPDATE.into(),
                input: json!({"user_id":2,"version":member_version,"name":"First edit"}),
            },
            PlannedOperation {
                key: REMOVE.into(),
                input: json!({"user_id":2}),
            },
        ],
        [
            PlannedOperation {
                key: REMOVE.into(),
                input: json!({"user_id":2}),
            },
            PlannedOperation {
                key: UPDATE.into(),
                input: json!({"user_id":2,"version":member_version,"name":"After remove"}),
            },
        ],
    ] {
        let preview = plans.preview(db, &agent.request(), &repeated).await?;
        let request = agent.request();
        let scope = request.scope(db).await?;
        let saved = plans.commit(db, &scope, &request, &repeated).await;
        checks.check(
            "repeated member targets in one plan are refused at preview and commit",
            preview["valid"] == false
                && preview["results"][0]["valid"] == true
                && preview["results"][1]["error"]["code"] == "invalid_input"
                && preview["results"][1]["error"]["fields"]["user_id"].is_array()
                && matches!(&saved, Err(ContractError::PlanRejected(results))
                    if results[1]["error"]["code"] == "invalid_input"
                        && results[1]["error"]["fields"]["user_id"].is_array()),
            (&preview, &saved),
        );
    }

    // Outranked removal is refused as a field error on user_id inside a multi-entry review,
    // while keeping the browser refusal wording on both /users/{id} and /users.
    let outranked_plan = [
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":2,"version":member_version,"name":"Allowed entry"}),
        },
        PlannedOperation {
            key: REMOVE.into(),
            input: json!({"user_id":4}),
        },
    ];
    let preview = plans.preview(db, &agent.request(), &outranked_plan).await?;
    checks.check(
        "outranked removal refuses only its user_id entry without aborting the review",
        preview["valid"] == false
            && preview["results"][0]["valid"] == true
            && preview["results"][1]["valid"] == false
            && preview["results"][1]["error"]["code"] == "invalid_input"
            && preview["results"][1]["error"]["fields"]["user_id"][0]
                == "This account has permissions you do not have",
        &preview,
    );
    let mut outranked_detail = mount(db, &pages, &browser, "detail", 4).await?;
    send(
        db,
        &mut outranked_detail,
        &browser,
        &login.token,
        json!({"type":"request_delete"}),
    )
    .await?;
    let detail_outcome = send(
        db,
        &mut outranked_detail,
        &browser,
        &login.token,
        json!({"type":"delete"}),
    )
    .await?;
    let mut users_index = mount(db, &admin_pages, &browser, "index", 1).await?;
    users_index
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    send(
        db,
        &mut users_index,
        &browser,
        &login.token,
        json!({"type":"request_delete","id":"4"}),
    )
    .await?;
    let index_outcome = send(
        db,
        &mut users_index,
        &browser,
        &login.token,
        json!({"type":"delete"}),
    )
    .await?;
    let admin_status: String = client
        .query_one(
            "SELECT status FROM users WHERE tenant_id=$1 AND id=4",
            &[&tenant],
        )
        .await?
        .get(0);
    let reason = "This account has permissions you do not have";
    checks.check(
        "browser outranked removal keeps the member active and shows the owner reason",
        admin_status == "active"
            && detail_outcome.html.contains(reason)
            && index_outcome.html.contains(reason),
        (
            admin_status,
            detail_outcome.html.contains(reason),
            index_outcome.html.contains(reason),
        ),
    );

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
    let linked_version = version(&client, tenant, 2).await?;
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"open_person"}),
    )
    .await?;
    let searched = send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"search_person","person[search]":"Agent Member"}),
    )
    .await?;
    checks.check(
        "searching the Person picker offers matching Contacts",
        searched.html.contains("user-person-input-option-201")
            && !searched.html.contains("user-person-input-option-200"),
        (),
    );
    send(
        db,
        &mut page,
        &browser,
        &login.token,
        json!({"type":"pick_person","record":"201"}),
    )
    .await?;
    let outcome = send(
        db,
        &mut panel,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    let replacement: Option<i64> = client
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=$1 AND id=2",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "a stale Contact confirmation reports a conflict and leaves the replacement link intact",
        replacement == Some(201)
            && version(&client, tenant, 2).await? == linked_version + 1
            && outcome.html.contains(bilibi_ui::stale_record()),
        replacement,
    );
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
    let agent_scope = agent.request().scope(db).await?;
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
        UPDATE,
        json!({"user_id":3,"version":read_version,"name":"Agent parity member"}),
    )
    .await?;
    for person in [None, Some(201), Some(200), None] {
        let agent_scope = agent.request().scope(db).await?;
        let read = registry
            .read(db, &agent_scope, READ, &json!({"user_id":3}))
            .await?;
        commit(
            db,
            &plans,
            &agent,
            UPDATE,
            json!({"user_id":3,"version":read["result"]["version"],"person_id":person}),
        )
        .await?;
    }
    commit(db, &plans, &agent, REMOVE, json!({"user_id":3})).await?;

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
                201,
                "viewer@example.test",
            )
            && agent_history
                == expected_history(
                    "Sam Staff",
                    "Agent parity member",
                    201,
                    200,
                    "staff@example.test",
                ),
        (&browser_history, &agent_history),
    );

    // Provision four disposable staff accounts and two extra contacts for Contact link,
    // readonly inline clear, batch commit and concurrent race proofs.
    client
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES
             (202,1,'batch_first_p','Batch First Contact','human'),
             (203,1,'batch_second_p','Batch Second Contact','human') ON CONFLICT DO NOTHING;
             INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE VALUES
             (101,'staff','batch1@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (102,'staff','batch2@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (103,'staff','race1@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (104,'staff','race2@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1)
             ON CONFLICT DO NOTHING;
             INSERT INTO users(id,tenant_id,identity_id,name,person_id) OVERRIDING SYSTEM VALUE VALUES
             (101,1,101,'Batch First',200),
             (102,1,102,'Batch Second',NULL),
             (103,1,103,'Race First',202),
             (104,1,104,'Race Second',203)
             ON CONFLICT DO NOTHING;",
        )
        .await?;

    // Linking from an already-viewable Contact does not require admin.person.list,
    // while AI Connect still requires admin.person.list.
    deny(&client, tenant, browser.user(), "admin.person.list").await?;
    let mut contact_panel = mount(db, &pages, &browser, "person_accounts", 200).await?;
    let contact_view = contact_panel
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    send(
        db,
        &mut contact_panel,
        &browser,
        &login.token,
        json!({"type":"link_account","link[user_id]":"102"}),
    )
    .await?;
    let linked_member: Option<i64> = client
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=$1 AND id=102",
            &[&tenant],
        )
        .await?
        .get(0);
    send(
        db,
        &mut contact_panel,
        &browser,
        &login.token,
        json!({"type":"request_unlink","id":"102"}),
    )
    .await?;
    send(
        db,
        &mut contact_panel,
        &browser,
        &login.token,
        json!({"type":"unlink"}),
    )
    .await?;
    let unlinked_member: Option<i64> = client
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=$1 AND id=102",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "linking from a viewable Contact works without admin.person.list",
        contact_view.html.contains("Link account")
            && linked_member == Some(200)
            && unlinked_member.is_none(),
        (linked_member, unlinked_member),
    );
    allow_again(&client, tenant, browser.user(), "admin.person.list").await?;

    // Dashboard panels render the read-only company projection without account versions.
    let mut stats_panel = pages
        .0
        .mount(PageRequest {
            db,
            operation: "dashboard_users",
            scope: Some(&browser),
            path: &HashMap::from([("entry".into(), "users".into())]),
            query: &HashMap::from([
                ("editing".into(), "false".into()),
                ("refresh".into(), "0".into()),
            ]),
            body: &[],
            framed: true,
        })
        .await?
        .ok_or(bilibi_database::Error::Internal)?;
    let mut people_panel = pages
        .0
        .mount(PageRequest {
            db,
            operation: "dashboard_people",
            scope: Some(&browser),
            path: &HashMap::from([("entry".into(), "people".into())]),
            query: &HashMap::from([
                ("editing".into(), "false".into()),
                ("refresh".into(), "0".into()),
            ]),
            body: &[],
            framed: true,
        })
        .await?
        .ok_or(bilibi_database::Error::Internal)?;
    let stats_body = stats_panel
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    let people_body = people_panel
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    checks.check(
        "dashboard summary and people panels render without account version",
        stats_body.html.contains("Users") && people_body.html.contains("People in this workspace"),
        (),
    );

    println!("== multi-member batch commit, concurrent races, and readonly inline clear");

    // Stale picker save after permission refresh must not overwrite a replacement Person.
    let mut page_101 = mount(db, &pages, &browser, "detail", 101).await?;
    let v101_before = version(&client, tenant, 101).await?;
    send(
        db,
        &mut page_101,
        &browser,
        &login.token,
        json!({"type":"open_person"}),
    )
    .await?;
    commit(
        db,
        &plans,
        &agent,
        UPDATE,
        json!({"user_id":101,"version":v101_before,"person_id":201}),
    )
    .await?;
    let v101_after = version(&client, tenant, 101).await?;
    let (conflict_body, conflict_read) = InlineRead {
        fact: "user-name".into(),
        id: "101".into(),
        field: "name".into(),
        event: "save_field".into(),
        original: "Previous Batch First".into(),
        ..InlineRead::default()
    }
    .during(page_101.update(LiveRequest {
        db,
        scope: &browser,
        credential: &login.token,
        input: LiveInput::Refresh,
    }))
    .await;
    // The maintainer's wording for an edit another person overtook (PR #1800 follow-up).
    checks.check(
        "editable inline conflict shows the new value and says how to retry",
        conflict_read.conflict
            && conflict_body?
                .html
                .contains(". Edit it again if you still want to change it."),
        conflict_read.conflict,
    );
    deny(&client, tenant, browser.user(), "admin.person.list").await?;
    let readonly_body = page_101
        .update(LiveRequest {
            db,
            scope: &browser,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    let stale_pick = send(
        db,
        &mut page_101,
        &browser,
        &login.token,
        json!({"type":"pick_person","record":"200"}),
    )
    .await?;
    let closed_reopen = send(
        db,
        &mut page_101,
        &browser,
        &login.token,
        json!({"type":"open_person"}),
    )
    .await?;
    let kept_replacement: Option<i64> = client
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=$1 AND id=101",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check(
        "readonly Person picker refuses stale pick and leaves replacement Person intact",
        readonly_body.html.contains("data-hook=\"InlinePicker\"")
            && !readonly_body.html.contains("data-hook=\"InlineChoice\"")
            && !readonly_body.html.contains("id=\"user-person-display\"")
            && !readonly_body.html.contains("id=\"user-person-editor\"")
            && readonly_body.html.contains("href=\"/contacts/201\"")
            && stale_pick.html.contains(bilibi_ui::stale_record())
            && !closed_reopen.html.contains("id=\"user-person-editor\"")
            && kept_replacement == Some(201)
            && version(&client, tenant, 101).await? == v101_after,
        kept_replacement,
    );
    allow_again(&client, tenant, browser.user(), "admin.person.list").await?;

    // Commit a combined multi-member batch and verify both state changes and both action keys.
    let combined = [
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":101,"version":v101_after,"name":"Combined Batch Member"}),
        },
        PlannedOperation {
            key: REMOVE.into(),
            input: json!({"user_id":102}),
        },
    ];
    let preview = plans.preview(db, &agent.request(), &combined).await?;
    assert_eq!(preview["valid"], true);
    let request = agent.request();
    let scope = request.scope(db).await?;
    plans.commit(db, &scope, &request, &combined).await?;
    let combined_101: (String, i64) = {
        let row = client
            .query_one(
                "SELECT name, version FROM users WHERE tenant_id=$1 AND id=101",
                &[&tenant],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    let combined_102: String = client
        .query_one(
            "SELECT status FROM users WHERE tenant_id=$1 AND id=102",
            &[&tenant],
        )
        .await?
        .get(0);
    let m101 = client
        .query_one(
            "SELECT trace_id, old_values, new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='user' AND auditable_id='101'
             ORDER BY id DESC LIMIT 1",
            &[&tenant],
        )
        .await?;
    let m102 = client
        .query_one(
            "SELECT trace_id, old_values, new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='user' AND auditable_id='102'
             ORDER BY id DESC LIMIT 1",
            &[&tenant],
        )
        .await?;
    let batch_trace: String = m101.get(0);
    let batch_actions: Vec<String> = client
        .query(
            "SELECT event FROM base_audit_actions WHERE tenant_id=$1 AND trace_id=$2 ORDER BY id",
            &[&tenant, &batch_trace],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    checks.check(
        "combined multi-member batch records both state changes and both action keys",
        combined_101 == ("Combined Batch Member".into(), v101_after + 1)
            && combined_102 == "deleted"
            && m102.get::<_, String>(0) == batch_trace
            && m101.get::<_, Value>(1) == json!({"name":"Batch First"})
            && m101.get::<_, Value>(2) == json!({"name":"Combined Batch Member"})
            && m102.get::<_, Value>(1) == json!({"email":"batch2@example.test","deleted_at":null})
            && m102.get::<_, Value>(2) == json!({"email":"batch2@example.test","deleted_at":"now"})
            && batch_actions == vec![UPDATE.to_owned(), REMOVE.to_owned()],
        (combined_101, combined_102, batch_actions),
    );

    // Concurrent opposite-order multi-member batches must serialize without deadlocking.
    let v103 = version(&client, tenant, 103).await?;
    let v104 = version(&client, tenant, 104).await?;
    let (locked_tx, pid_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut blocker_unit = pool.open();
    let blocker = tokio::spawn(async move {
        let sql_client = blocker_unit.get_mut().await?;
        let pid: i32 = sql_client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = sql_client.transaction().await?;
        hold.query(
            "SELECT 1 FROM persons WHERE tenant_id=$1 AND id=200 FOR UPDATE",
            &[&tenant],
        )
        .await?;
        let _ = locked_tx.send(pid);
        let _ = release_rx.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let pid = pid_rx.await?;
    let agent_scope = agent.request().scope(db).await?;
    let spawn_batch = |ops: Vec<PlannedOperation>| {
        let (mut unit, plans, scope) = (pool.open(), plans.clone(), agent_scope.clone());
        let auth = OwnedAuthority {
            access: access.clone(),
            claims: agent.claims.clone(),
            trace: uuid::Uuid::new_v4().to_string(),
        };
        tokio::spawn(async move { plans.commit(&mut unit, &scope, &auth, &ops).await })
    };
    let batch_a = spawn_batch(vec![
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":103,"version":v103,"person_id":201}),
        },
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":104,"version":v104,"person_id":200}),
        },
    ]);
    let batch_b = spawn_batch(vec![
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":104,"version":v104,"person_id":200}),
        },
        PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":103,"version":v103,"person_id":201}),
        },
    ]);
    lock_waits(db, pid, 2).await?;
    let _ = release_tx.send(());
    blocker.await??;
    let (res_a, res_b) = (batch_a.await?, batch_b.await?);
    let is_conflict = |res: &Result<Value, ContractError>| {
        matches!(res, Err(error) if error.is_conflict())
            || matches!(res, Err(ContractError::PlanRejected(r)) if r[0]["error"]["reason"] == "record_changed")
    };
    let one_won = (res_a.is_ok() && is_conflict(&res_b)) || (res_b.is_ok() && is_conflict(&res_a));
    checks.check(
        "opposite-order member batches lock consistently without deadlocking",
        one_won
            && version(&client, tenant, 103).await? == v103 + 1
            && version(&client, tenant, 104).await? == v104 + 1,
        (&res_a, &res_b),
    );

    println!("== self-change and tenant-wide access");
    let user = browser.user();
    let own_version = version(&client, tenant, user).await?;
    for person in [None, Some(200)] {
        let operations = [PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":user,"version":own_version,"person_id":person}),
        }];
        let preview = plans.preview(db, &agent.request(), &operations).await?;
        let request = agent.request();
        let scope = request.scope(db).await?;
        let saved = plans.commit(db, &scope, &request, &operations).await;
        let refusal = json!(
            "Change the Person for your own account on the Users or Contacts page in Bilibi."
        );
        checks.check(
            "AI redirects self-link and self-unlink to the browser",
            preview["valid"] == false
                && preview["results"][0]["error"]["fields"]["person_id"][0] == refusal
                && matches!(&saved, Err(ContractError::PlanRejected(result))
                    if result[0]["error"]["fields"]["person_id"][0] == refusal)
                && version(&client, tenant, user).await? == own_version,
            (&preview, &saved),
        );
    }

    let mut own_page = mount(db, &pages, &browser, "detail", user).await?;
    // Concurrent AI write on the acting member (holding core_agent_connections FOR SHARE)
    // and browser self-unlink (locking credentials before user) must not deadlock.
    let (u_locked_tx, u_pid_rx) = tokio::sync::oneshot::channel();
    let (u_release_tx, u_release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut u_blocker_unit = pool.open();
    let u_blocker = tokio::spawn(async move {
        let sql_client = u_blocker_unit.get_mut().await?;
        let pid: i32 = sql_client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = sql_client.transaction().await?;
        hold.query(
            "SELECT 1 FROM users WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&tenant, &user],
        )
        .await?;
        let _ = u_locked_tx.send(pid);
        let _ = u_release_rx.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let u_pid = u_pid_rx.await?;
    let ai_write_task = {
        let (mut unit, plans) = (pool.open(), plans.clone());
        let auth = OwnedAuthority {
            access: access.clone(),
            claims: agent.claims.clone(),
            trace: uuid::Uuid::new_v4().to_string(),
        };
        let scope = agent.request().scope(db).await?;
        tokio::spawn(async move {
            plans
                .commit(
                    &mut unit,
                    &scope,
                    &auth,
                    &[PlannedOperation {
                        key: UPDATE.into(),
                        input: json!({"user_id":user,"version":own_version,"name":"Concurrent AI Manager"}),
                    }],
                )
                .await
        })
    };
    lock_waits(db, u_pid, 1).await?;
    let browser_unlink_task = {
        let mut unit = pool.open();
        let browser_clone = browser.clone();
        let token = login.token.clone();
        tokio::spawn(async move {
            send(
                &mut unit,
                &mut own_page,
                &browser_clone,
                &token,
                json!({"type":"request_unlink"}),
            )
            .await?;
            let outcome = send(
                &mut unit,
                &mut own_page,
                &browser_clone,
                &token,
                json!({"type":"unlink_self"}),
            )
            .await?;
            Ok::<_, Error>((own_page, outcome))
        })
    };
    lock_waits(db, u_pid, 2).await?;
    let _ = u_release_tx.send(());
    u_blocker.await??;
    let ai_write_res = ai_write_task.await?;
    let (mut own_page, browser_race_outcome) = browser_unlink_task.await??;
    checks.check(
        "concurrent AI credential hold and browser self-unlink serialize without deadlocking",
        ai_write_res.is_ok()
            && browser_race_outcome
                .html
                .contains("was not unlinked. Reload the page and try again.")
            && version(&client, tenant, user).await? == own_version + 1,
        (&ai_write_res, version(&client, tenant, user).await?),
    );
    let own_version = version(&client, tenant, user).await?;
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
        json!({"type":"unlink_self"}),
    )
    .await?;
    checks.check(
        "browser self-unlink ends the submitting session",
        matches!(
            app.security.guard(db, &login.token).await,
            Err(DbError::Unauthorized)
        ) && version(&client, tenant, user).await? == own_version + 1,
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
    // Unlinking the contact ends the session and clears the person. The desk
    // stays on the account, so the next sign-in still has a company.
    assert!(browser.actor().person().is_none() && browser.current_company().is_some());
    let agent = Agent::connect(&access, db, &browser).await?;
    let own_version = version(&client, tenant, user).await?;
    commit(
        db,
        &plans,
        &agent,
        UPDATE,
        json!({"user_id":user,"version":own_version,"name":"Deskless manager"}),
    )
    .await?;
    checks.check(
        "AI can rename a member after unlinking their contact",
        version(&client, tenant, user).await? == own_version + 1,
        (),
    );

    println!("== concurrent mutual-admin caller hold vs target credentials");
    let admin_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND grant_all ORDER BY id LIMIT 1",
            &[&tenant],
        )
        .await?
        .get(0);
    client
        .batch_execute(&format!(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES
             (204,1,'admin_p_105','Admin 105','human'),
             (205,1,'admin_p_106','Admin 106','human'),
             (206,1,'admin_p_107','Admin 107','human'),
             (207,1,'admin_p_108','Admin 108','human'),
             (208,1,'admin_p_109','Admin 109','human'),
             (209,1,'admin_p_110','Admin 110','human') ON CONFLICT DO NOTHING;
             INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE VALUES
             (105,'staff','admin105@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (106,'staff','admin106@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (107,'staff','admin107@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (108,'staff','admin108@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (109,'staff','admin109@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1),
             (110,'staff','admin110@example.test','$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0',1)
             ON CONFLICT DO NOTHING;
             INSERT INTO users(id,tenant_id,identity_id,name,person_id) OVERRIDING SYSTEM VALUE VALUES
             (105,1,105,'Admin 105',204),
             (106,1,106,'Admin 106',205),
             (107,1,107,'Admin 107',206),
             (108,1,108,'Admin 108',207),
             (109,1,109,'Admin 109',208),
             (110,1,110,'Admin 110',209)
             ON CONFLICT DO NOTHING;
             INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES
             (1,105,{admin_role}),(1,106,{admin_role}),(1,107,{admin_role}),
             (1,108,{admin_role}),(1,109,{admin_role}),(1,110,{admin_role})
             ON CONFLICT DO NOTHING;"
        ))
        .await?;

    // 1. Two AI admins concurrently modifying each other via Plans::commit_on.
    let login_105 = app
        .user
        .login(
            db,
            "admin105@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_105 = app.security.guard(db, &login_105.token).await?;
    let agent_105 = Agent::connect(&access, db, &scope_105).await?;
    let login_106 = app
        .user
        .login(
            db,
            "admin106@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_106 = app.security.guard(db, &login_106.token).await?;
    let agent_106 = Agent::connect(&access, db, &scope_106).await?;
    let v105 = version(&client, tenant, 105).await?;
    let v106 = version(&client, tenant, 106).await?;
    let max_conn = agent_105.claims.connection.max(agent_106.claims.connection);
    let (ai_locked_tx, ai_pid_rx) = tokio::sync::oneshot::channel();
    let (ai_release_tx, ai_release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut ai_blocker_unit = pool.open();
    let ai_blocker = tokio::spawn(async move {
        let sql_client = ai_blocker_unit.get_mut().await?;
        let pid: i32 = sql_client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = sql_client.transaction().await?;
        hold.query(
            "SELECT 1 FROM core_agent_connections WHERE id=$1 FOR UPDATE",
            &[&max_conn],
        )
        .await?;
        let _ = ai_locked_tx.send(pid);
        let _ = ai_release_rx.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let ai_pid = ai_pid_rx.await?;
    let spawn_ai_plan = |claims: AgentClaims, ops: Vec<PlannedOperation>, scope: Scope| {
        let (mut unit, plans) = (pool.open(), plans.clone());
        let auth = OwnedAuthority {
            access: access.clone(),
            claims,
            trace: uuid::Uuid::new_v4().to_string(),
        };
        tokio::spawn(async move { plans.commit(&mut unit, &scope, &auth, &ops).await })
    };
    let ai_scope_105 = agent_105.request().scope(db).await?;
    let ai_scope_106 = agent_106.request().scope(db).await?;
    let ai_task_a = spawn_ai_plan(
        agent_105.claims.clone(),
        vec![PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":106,"version":v106,"person_id":null}),
        }],
        ai_scope_105,
    );
    lock_waits(db, ai_pid, 1).await?;
    let ai_task_b = spawn_ai_plan(
        agent_106.claims.clone(),
        vec![PlannedOperation {
            key: UPDATE.into(),
            input: json!({"user_id":105,"version":v105,"person_id":null}),
        }],
        ai_scope_106,
    );
    lock_waits(db, ai_pid, 2).await?;
    let _ = ai_release_tx.send(());
    ai_blocker.await??;
    let (ai_res_a, ai_res_b) = (ai_task_a.await?, ai_task_b.await?);
    let is_unauth_or_conflict = |res: &Result<Value, ContractError>| {
        matches!(
            res,
            Err(ContractError::Backend(
                DbError::Unauthorized | DbError::Conflict
            ))
        )
    };
    let ai_mutual_ok = (ai_res_a.is_ok() && is_unauth_or_conflict(&ai_res_b))
        || (ai_res_b.is_ok() && is_unauth_or_conflict(&ai_res_a));
    checks.check(
        "two AI admins concurrently unlinking each other serialize without deadlocking",
        ai_mutual_ok,
        (&ai_res_a, &ai_res_b),
    );

    // 2. Two browser admins concurrently acting on each other via PageContracts::submit (Plans::submit_on).
    let login_107 = app
        .user
        .login(
            db,
            "admin107@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_107 = app.security.guard(db, &login_107.token).await?;
    let login_108 = app
        .user
        .login(
            db,
            "admin108@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_108 = app.security.guard(db, &login_108.token).await?;
    let sid_107 = bilibi_session::session_id(&login_107.token);
    let sid_108 = bilibi_session::session_id(&login_108.token);
    let max_sid = if sid_107 >= sid_108 {
        sid_107.clone()
    } else {
        sid_108.clone()
    };
    let mut page_107_targets_108 = mount(db, &pages, &scope_107, "detail", 108).await?;
    let mut page_108_targets_107 = mount(db, &pages, &scope_108, "detail", 107).await?;
    send(
        db,
        &mut page_107_targets_108,
        &scope_107,
        &login_107.token,
        json!({"type":"request_unlink"}),
    )
    .await?;
    send(
        db,
        &mut page_108_targets_107,
        &scope_108,
        &login_108.token,
        json!({"type":"request_unlink"}),
    )
    .await?;
    let (br_locked_tx, br_pid_rx) = tokio::sync::oneshot::channel();
    let (br_release_tx, br_release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut br_blocker_unit = pool.open();
    let br_blocker = tokio::spawn(async move {
        let sql_client = br_blocker_unit.get_mut().await?;
        let pid: i32 = sql_client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = sql_client.transaction().await?;
        hold.query("SELECT 1 FROM sessions WHERE id=$1 FOR UPDATE", &[&max_sid])
            .await?;
        let _ = br_locked_tx.send(pid);
        let _ = br_release_rx.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let br_pid = br_pid_rx.await?;
    let br_task_a = {
        let mut unit = pool.open();
        let scope = scope_107.clone();
        let token = login_107.token.clone();
        tokio::spawn(async move {
            page_107_targets_108
                .update(LiveRequest {
                    db: &mut unit,
                    scope: &scope,
                    credential: &token,
                    input: LiveInput::Event(&json!({"type":"unlink"})),
                })
                .await
        })
    };
    lock_waits(db, br_pid, 1).await?;
    let br_task_b = {
        let mut unit = pool.open();
        let scope = scope_108.clone();
        let token = login_108.token.clone();
        tokio::spawn(async move {
            page_108_targets_107
                .update(LiveRequest {
                    db: &mut unit,
                    scope: &scope,
                    credential: &token,
                    input: LiveInput::Event(&json!({"type":"unlink"})),
                })
                .await
        })
    };
    lock_waits(db, br_pid, 2).await?;
    let _ = br_release_tx.send(());
    br_blocker.await??;
    let (br_res_a, br_res_b) = (br_task_a.await?, br_task_b.await?);
    let br_mutual_ok = (br_res_a.is_ok() && matches!(br_res_b, Err(DbError::Unauthorized)))
        || (br_res_b.is_ok() && matches!(br_res_a, Err(DbError::Unauthorized)));
    checks.check(
        "two browser admins concurrently unlinking each other serialize without deadlocking",
        br_mutual_ok,
        (br_res_a.is_ok(), br_res_b.is_ok()),
    );

    // 3. Browser admin targeting AI admin (Plans::submit_on) while AI admin targets browser admin (Plans::commit_on).
    let login_109 = app
        .user
        .login(
            db,
            "admin109@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_109 = app.security.guard(db, &login_109.token).await?;
    let login_110 = app
        .user
        .login(
            db,
            "admin110@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope_110 = app.security.guard(db, &login_110.token).await?;
    let agent_110 = Agent::connect(&access, db, &scope_110).await?;
    let ai_scope_110 = agent_110.request().scope(db).await?;
    let v109 = version(&client, tenant, 109).await?;
    let v110 = version(&client, tenant, 110).await?;
    let sid_109 = bilibi_session::session_id(&login_109.token);
    let mut page_109_targets_110 = mount(db, &pages, &scope_109, "detail", 110).await?;
    send(
        db,
        &mut page_109_targets_110,
        &scope_109,
        &login_109.token,
        json!({"type":"request_unlink"}),
    )
    .await?;
    let (mix_locked_tx, mix_pid_rx) = tokio::sync::oneshot::channel();
    let (mix_release_tx, mix_release_rx) = tokio::sync::oneshot::channel::<()>();
    let mut mix_blocker_unit = pool.open();
    let mix_blocker = tokio::spawn(async move {
        let sql_client = mix_blocker_unit.get_mut().await?;
        let pid: i32 = sql_client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let hold = sql_client.transaction().await?;
        hold.query("SELECT 1 FROM sessions WHERE id=$1 FOR UPDATE", &[&sid_109])
            .await?;
        let _ = mix_locked_tx.send(pid);
        let _ = mix_release_rx.await;
        hold.commit().await?;
        Ok::<_, Error>(())
    });
    let mix_pid = mix_pid_rx.await?;
    let mix_ai_task = spawn_ai_plan(
        agent_110.claims.clone(),
        vec![PlannedOperation {
            key: REMOVE.into(),
            input: json!({"user_id":109}),
        }],
        ai_scope_110,
    );
    lock_waits(db, mix_pid, 1).await?;
    let mix_browser_task = {
        let mut unit = pool.open();
        let scope = scope_109.clone();
        let token = login_109.token.clone();
        tokio::spawn(async move {
            page_109_targets_110
                .update(LiveRequest {
                    db: &mut unit,
                    scope: &scope,
                    credential: &token,
                    input: LiveInput::Event(&json!({"type":"unlink"})),
                })
                .await
        })
    };
    lock_waits(db, mix_pid, 2).await?;
    let _ = mix_release_tx.send(());
    mix_blocker.await??;
    let (mix_ai_res, mix_browser_res) = (mix_ai_task.await?, mix_browser_task.await?);
    let mix_ok = mix_ai_res.is_ok()
        && matches!(mix_browser_res, Err(DbError::Unauthorized))
        && version(&client, tenant, 109).await? == v109 + 1
        && version(&client, tenant, 110).await? == v110;
    checks.check(
        "concurrent browser admin and AI admin targeting each other serialize without deadlocking",
        mix_ok,
        (&mix_ai_res, mix_browser_res.is_ok()),
    );

    println!("== company sign-in links follow the rank rule");
    client
        .batch_execute(&format!(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES
             (301,1,'link_plain','Link Plain','human'),
             (302,1,'link_admin','Link Admin','human');
             INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
             SELECT n,'staff','link'||n||'@example.test',i.password_hash,1 FROM user_identities i, generate_series(301,302) n WHERE i.id=1;
             INSERT INTO users(id,tenant_id,identity_id,name,person_id) OVERRIDING SYSTEM VALUE VALUES
             (301,1,301,'Link Plain',301),(302,1,302,'Link Admin',302);
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,301,1),(1,302,1);
             INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,302,{admin_role});
             INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES
             (1,{user},'admin.user.sso.manage',true),(1,{user},'admin.authz.role.update',true),(1,{user},'admin.authz.role.list',true)
             ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true;"
        ))
        .await?;
    // A development installation asks for no second factor.
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let issuer = "https://identity.example.test";
    let (_, provider) = app
        .user
        .save_identity_configuration(
            db,
            &browser,
            1,
            None,
            bilibi_user::IdentityConfiguration {
                label: "Rank rule".into(),
                protocol: json!({"issuer":issuer,"client_id":"bilibi"}),
                ..Default::default()
            },
            None,
        )
        .await?;
    app.user
        .link_external_identity(db, &browser, &provider, 301, issuer, "plain")
        .await?;
    app.user
        .unlink_external_identity(db, &browser, &provider, 301)
        .await?;
    checks.check(
        "an administrator links and unlinks an account whose permissions they hold",
        true,
        (),
    );
    let link = app
        .user
        .link_external_identity(db, &browser, &provider, 302, issuer, "admin")
        .await;
    // The link the administrator account made for itself, as `/settings/sso` stores it.
    client
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) SELECT 1,id,1,302,$2,'admin' FROM user_identity_providers WHERE public_id=$1",
            &[&provider, &issuer],
        )
        .await?;
    let unlink = app
        .user
        .unlink_external_identity(db, &browser, &provider, 302)
        .await;
    let kept: i64 = client
        .query_one(
            "SELECT count(*) FROM user_external_identities WHERE tenant_id=1 AND user_id=302",
            &[],
        )
        .await?
        .get(0);
    let outranked = |result: &bilibi_database::Result<()>| {
        matches!(result, Err(DbError::Refused(why))
            if why.starts_with("This account has permissions you do not have."))
    };
    checks.check(
        "linking and unlinking an account with more permissions is refused",
        outranked(&link) && outranked(&unlink) && kept == 1,
        (&link, &unlink, kept),
    );
    for (key, input) in [
        (
            LINK,
            json!({"provider":provider,"user_id":302,"issuer":issuer,"subject":"other"}),
        ),
        (UNLINK, json!({"provider":provider,"user_id":302})),
    ] {
        let operations = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let preview = plans.preview(db, &agent.request(), &operations).await?;
        checks.check(
            "AI Connect refuses the same link change at preview",
            preview["valid"] == false
                && preview["results"][0]["error"]
                    .to_string()
                    .contains("This account has permissions you do not have."),
            &preview,
        );
    }

    if checks.0 != 0 {
        return Err(format!("{} account parity check(s) failed", checks.0).into());
    }
    println!(
        "Browser and AI member administration paths, history and permission refusals verified"
    );
    Ok(())
}
