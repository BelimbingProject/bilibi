//! Role, field restriction and 2FA policy parity on a disposable database.
use bilibi_agent_api::{
    page::PageContracts,
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_authz::{
    grants::{Direct, Grants},
    restrictions::FieldRestrictions,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{page_write, Db, Error, MutationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::{
    inline::InlineRead,
    page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService},
};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "authz-parity", None)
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
fn check(label: &str, ok: bool) -> Outcome {
    println!("{label}: {}", if ok { "ok" } else { "FAILED" });
    if ok {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}
async fn wait_for_policy_lock(holder: &Transaction<'_>, waiter: i32) -> Outcome {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = holder
                .query_one(
                    "SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))",
                    &[&waiter],
                )
                .await?
                .get(0);
            if blocked {
                return Ok::<(), tokio_postgres::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}
const PAGE_SERVICE: &str = "base/authz.pages";

struct Browser<'a> {
    pages: &'a PageService<Scope, Error>,
    contracts: &'a PageContracts,
    scope: &'a Scope,
    token: &'a str,
}

impl Browser<'_> {
    async fn mount(
        &self,
        db: &mut Db,
        operation: &'static str,
        query: HashMap<String, String>,
    ) -> Outcome<Box<dyn LiveState<Scope, Error>>> {
        Ok(self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(self.scope),
                path: &Default::default(),
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("missing authorization page")?)
    }

    async fn event(
        &self,
        db: &mut Db,
        page: &mut dyn LiveState<Scope, Error>,
        value: Value,
    ) -> Result<LiveBody, Error> {
        let name = value["type"].as_str().ok_or(Error::Invalid)?;
        page_write::during(
            page_write::Event {
                service: PAGE_SERVICE,
                name: name.to_owned(),
                permit: self.contracts.permit(PAGE_SERVICE, name),
            },
            page.update(LiveRequest {
                db,
                scope: self.scope,
                credential: self.token,
                input: LiveInput::Event(&value),
            }),
        )
        .await
    }

    async fn version(
        &self,
        db: &mut Db,
        page: &mut dyn LiveState<Scope, Error>,
        field: &str,
        original: i64,
    ) -> Outcome<String> {
        let id = format!("step-up-{}", field.replace('_', "-"));
        let (body, read) = InlineRead {
            fact: id.clone(),
            id,
            field: field.into(),
            event: "save_field".into(),
            original: original.to_string(),
            ..InlineRead::default()
        }
        .during(page.update(LiveRequest {
            db,
            scope: self.scope,
            credential: self.token,
            input: LiveInput::Refresh,
        }))
        .await;
        body?;
        check(
            "inline editor sees the expected original value",
            !read.conflict,
        )?;
        Ok(read.version.ok_or("missing inline editor version")?)
    }

    async fn save_window(
        &self,
        db: &mut Db,
        page: &mut dyn LiveState<Scope, Error>,
        field: &str,
        original: i64,
        value: i64,
    ) -> Outcome {
        let version = self.version(db, page, field, original).await?;
        self.event(
            db,
            page,
            json!({
                "type":"save_field","field":field,"value":value.to_string(),"version":version,
            }),
        )
        .await?;
        Ok(())
    }
}

async fn agent(
    plans: &Plans,
    db: &mut Db,
    scope: &Scope,
    authority: &AgentAuthority<'_>,
    key: &str,
    input: Value,
) -> Outcome<Value> {
    let operations = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let reviewed = plans.preview(db, authority, &operations).await?;
    check("agent preview accepted", reviewed["valid"] == true)?;
    Ok(plans.commit(db, scope, authority, &operations).await?)
}
#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_AUTHZ_PARITY").as_deref() != Ok("yes") {
        return Err(
            "Use a disposable migrated database and set BILIBI_DISPOSABLE_AUTHZ_PARITY=yes".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    let app = bilibi_web::App::new(&pool, "https://ai-parity-c.localhost")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(&mut db).await?;
    let login = app
        .user
        .login(&mut db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let human = app.security.guard(&db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(&db, CLIENT_ID, "Authz parity walkthrough")
        .await?;
    access
        .decide(&mut db, &human, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    db.release();
    let tokens = access
        .exchange(&mut db, CLIENT_ID, &device.device_code)
        .await?;
    let claims = access.authenticate(&db, &tokens.access_token, None).await?;
    let scope = access.seal(&mut db, &claims, "authz-parity", None).await?;
    let authority = AgentAuthority {
        access: &access,
        claims,
    };
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let authz_pages = app
        .services
        .get::<PageService<Scope, Error>>(PAGE_SERVICE)?;
    let browser = Browser {
        pages: &authz_pages,
        contracts: &pages,
        scope: &human,
        token: &login.token,
    };
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let field_catalog = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.field_restriction.read",
            &json!({}),
        )
        .await?;
    check(
        "agent discovers restrictable fields",
        field_catalog["result"]["catalog"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
    )?;
    let policy = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.step_up_policy.read",
            &json!({}),
        )
        .await?;
    check(
        "agent reads 2FA requirements",
        policy["result"]["operations"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
    )?;
    let restrictions = app
        .services
        .get::<FieldRestrictions>("base/authz.field_restrictions")?;
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    const ROLE: &str = "base.authz_agent.role.create";
    const FIELD: &str = "base.authz_agent.field_restriction.set";
    const REMOVE: &str = "base.authz_agent.field_restriction.remove";
    const POLICY: &str = "base.authz_agent.step_up_policy.set";
    let read_window = &policy["result"]["window"];
    check(
        "tenant administrator reads the tenant window and a version only",
        read_window
            .as_object()
            .is_some_and(|window| window.len() == 3)
            && read_window["tenant_window_minutes"] == 30
            && read_window["tenant_cap_hours"] == 6
            && read_window["version"].is_string(),
    )?;
    let mut settings = browser
        .mount(
            &mut db,
            "step-up",
            [("tab".into(), "settings".into())].into(),
        )
        .await?;
    browser
        .save_window(&mut db, &mut *settings, "window_minutes", 30, 25)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "browser saves the tenant window and preserves the other value",
        window.tenant_window_minutes == 25 && window.tenant_cap_hours == 6,
    )?;
    browser
        .save_window(&mut db, &mut *settings, "cap_hours", 6, 5)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "browser saves the tenant cap and preserves the window",
        window.tenant_window_minutes == 25 && window.tenant_cap_hours == 5,
    )?;
    let expected = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.step_up_policy.read",
            &json!({}),
        )
        .await?["result"]["window"]
        .clone();
    let operations = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"window","minutes":20,"hours":4,"expected":expected}),
    }];
    let review = plans.preview(&mut db, &authority, &operations).await?;
    check(
        "tenant administrator reviews only the tenant window",
        review["valid"] == true && review["results"][0]["preview"]["result"]["before"] == expected,
    )?;
    check(
        "review refuses two writes to the same window",
        plans
            .preview(
                &mut db,
                &authority,
                &[operations[0].clone(), operations[0].clone()],
            )
            .await?["results"][1]["error"]["code"]
            == "invalid_input",
    )?;
    plans
        .commit(&mut db, &scope, &authority, &operations)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "agent saves the tenant window",
        window.tenant_window_minutes == 20 && window.tenant_cap_hours == 4,
    )?;
    let sql = db.get().await?;
    sql.execute(
        "UPDATE base_settings SET value='60'::jsonb WHERE tenant_id=$1 AND scope_type='tenant' AND key='step_up.window_minutes'",
        &[&human.tenant()],
    ).await?;
    sql.execute(
        "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES ('step_up.window_limit_minutes',0,'global',0,'30'::jsonb,false)",
        &[],
    ).await?;
    db.release();
    let before = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.step_up_policy.read",
            &json!({}),
        )
        .await?["result"]["window"]
        .clone();
    let version = browser
        .version(&mut db, &mut *settings, "cap_hours", 4)
        .await?;
    let stale = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"window","minutes":30,"hours":5,"expected":before}),
    }];
    check(
        "review accepts the window before its installation limit changes",
        plans.preview(&mut db, &authority, &stale).await?["valid"] == true,
    )?;
    db.get().await?.execute(
        "UPDATE base_settings SET value='60'::jsonb WHERE tenant_id=0 AND scope_type='global' AND key='step_up.window_limit_minutes'",
        &[],
    ).await?;
    db.release();
    check(
        "a changed installation limit refuses the reviewed agent window",
        matches!(plans.commit(&mut db, &scope, &authority, &stale).await,
            Err(bilibi_agent_api::Error::PlanRejected(ref results))
            if results[0]["error"]["reason"] == "record_changed"),
    )?;
    browser
        .event(
            &mut db,
            &mut *settings,
            json!({
                "type":"save_field","field":"cap_hours","value":"5","version":version,
            }),
        )
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "a changed installation limit leaves both reviewed tenant values intact",
        window.tenant_window_minutes == 60 && window.tenant_cap_hours == 4,
    )?;
    let sql = db.get().await?;
    sql.execute(
        "UPDATE base_settings SET value='20'::jsonb WHERE tenant_id=$1 AND scope_type='tenant' AND key='step_up.window_minutes'",
        &[&human.tenant()],
    ).await?;
    sql.execute(
        "DELETE FROM base_settings WHERE tenant_id=0 AND scope_type='global' AND key='step_up.window_limit_minutes'",
        &[],
    ).await?;
    db.release();
    db.get().await?.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) SELECT 1,t.name,c.name,c.code,i.email,t.id,u.id,c.id,now() FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id AND o.singleton JOIN tenant_primary_companies pc ON pc.tenant_id=t.id JOIN companies c ON c.tenant_id=t.id AND c.id=pc.company_id JOIN users u ON u.tenant_id=t.id AND u.id=$1 JOIN user_identities i ON i.id=u.identity_id", &[&human.user()]).await?;
    db.release();
    let mut roles_page = browser
        .mount(&mut db, "role-create", HashMap::new())
        .await?;
    let created = browser.event(&mut db, &mut *roles_page, json!({
        "type":"create-role","role[name]":"Browser parity role","role[company_id]":"company:1",
    })).await?;
    let role_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND name=$2",
            &[&human.tenant(), &"Browser parity role"],
        )
        .await?
        .get(0);
    db.release();
    let role_agent = agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        ROLE,
        json!({"name":"Agent parity role","company_id":1,"capabilities":[]}),
    )
    .await?;
    let agent_role_id = role_agent["results"][0]["result"]["result"]["role_id"]
        .as_i64()
        .ok_or("missing agent role ID")?;
    check(
        "browser and agent create roles",
        created.redirect.as_deref() == Some(format!("/authz/roles/{role_id}").as_str())
            && agent_role_id != role_id,
    )?;
    let catalog = {
        let client = db.get().await?;
        bilibi_authz::field_catalog::tenant_catalog(&**client, &human).await?
    };
    let seeded = restrictions.list(&db, &human).await?;
    db.release();
    let fields: Vec<(String, String)> = catalog
        .tables()
        .iter()
        .flat_map(|t| {
            t.fields
                .iter()
                .map(move |f| (t.id.to_owned(), f.id.to_string()))
        })
        .filter(|(table, field)| {
            !seeded
                .iter()
                .any(|row| &row.table_id == table && &row.field_id == field)
        })
        .take(2)
        .collect();
    check("two restrictable fields available", fields.len() == 2)?;
    let mut fields_page = browser
        .mount(&mut db, "field-restrictions", HashMap::new())
        .await?;
    let browser_field = format!("{}.{}", fields[0].0, fields[0].1);
    for event in [
        json!({"type":"new"}),
        json!({
            "type":"validate","restriction[role_ids][]":role_id.to_string(),
            "restriction[table_ids][]":fields[0].0,"restriction[field_keys][]":browser_field,
            "restriction[mode]":"withhold",
        }),
        json!({"type":"restrict"}),
    ] {
        browser.event(&mut db, &mut *fields_page, event).await?;
    }
    let selected = vec![fields[1].clone()];
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let field_input = json!({
        "fields":selected,"roles":[role_id],"mode":"withhold","expected":expected,
    });
    let field_step = PlannedOperation {
        key: FIELD.into(),
        input: field_input.clone(),
    };
    let repeated_field = [field_step.clone(), field_step];
    check(
        "review refuses overlapping field restriction writes",
        plans.preview(&mut db, &authority, &repeated_field).await?["results"][1]["error"]["code"]
            == "invalid_input",
    )?;
    agent(&plans, &mut db, &scope, &authority, FIELD, field_input).await?;
    let rows = restrictions.list(&db, &human).await?;
    check(
        "both paths persist field restrictions",
        fields.iter().all(|(table, field)| {
            rows.iter().any(|row| {
                &row.table_id == table && &row.field_id == field && row.role_ids == [role_id]
            })
        }),
    )?;
    db.release();
    for event in [
        json!({"type":"edit","key":browser_field}),
        json!({"type":"validate","restriction[role_ids][]":agent_role_id.to_string()}),
        json!({"type":"save_roles"}),
    ] {
        browser.event(&mut db, &mut *fields_page, event).await?;
    }
    let rows = restrictions.list(&db, &human).await?;
    check(
        "browser edits the selected restriction",
        rows.iter().any(|row| {
            row.table_id == fields[0].0
                && row.field_id == fields[0].1
                && row.role_ids == [agent_role_id]
        }),
    )?;
    db.release();
    browser
        .event(
            &mut db,
            &mut *fields_page,
            json!({
                "type":"request_remove","key":browser_field,
            }),
        )
        .await?;
    browser
        .event(&mut db, &mut *fields_page, json!({"type":"remove"}))
        .await?;
    let rows = restrictions.list(&db, &human).await?;
    check(
        "browser removes its selected field restriction",
        !rows
            .iter()
            .any(|row| row.table_id == fields[0].0 && row.field_id == fields[0].1),
    )?;
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        REMOVE,
        json!({
            "fields":selected,"expected":expected,
        }),
    )
    .await?;
    check(
        "agent removes its selected field restriction",
        !restrictions
            .list(&db, &human)
            .await?
            .iter()
            .any(|row| row.table_id == fields[1].0 && row.field_id == fields[1].1),
    )?;
    db.release();
    let mut policy_page = browser
        .mount(
            &mut db,
            "step-up",
            [("tab".into(), "actions".into())].into(),
        )
        .await?;
    browser
        .event(
            &mut db,
            &mut *policy_page,
            json!({
                "type":"request_every_time","key":"base.authz.principal_role.set",
            }),
        )
        .await?;
    browser
        .event(&mut db, &mut *policy_page, json!({"type":"confirm"}))
        .await?;
    let key = "base.authz.role_capability.set";
    let expected = {
        let client = db.get().await?;
        step_up.policy_snapshot_on(&**client, &human, key).await?
    };
    db.release();
    agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        POLICY,
        json!({
            "kind":"mode","key":key,"mode":"every_time","expected":expected,
        }),
    )
    .await?;
    let modes = step_up.rules(&human).await?;
    check(
        "both paths save 2FA operation policies",
        modes
            .iter()
            .filter(|r| {
                [
                    "base.authz.principal_role.set",
                    "base.authz.role_capability.set",
                ]
                .contains(&r.declared.operation.key)
                    && r.choice == Some(bilibi_step_up::Mode::EveryTime)
            })
            .count()
            == 2,
    )?;
    for (label, floor) in [("browser", true), ("agent", false)] {
        let key = "core.agent.connection.approve";
        let expected = {
            let client = db.get().await?;
            step_up.policy_snapshot_on(&**client, &human, key).await?
        };
        db.release();
        let input = json!({"kind":"floor","key":key,"floor":floor,"expected":expected});
        if label == "browser" {
            let overlap = [
                PlannedOperation {
                    key: POLICY.into(),
                    input: json!({
                        "kind":"mode","key":key,"mode":"every_time","expected":expected,
                    }),
                },
                PlannedOperation {
                    key: POLICY.into(),
                    input: input.clone(),
                },
            ];
            let review = plans.preview(&mut db, &authority, &overlap).await?;
            check(
                "review refuses overlapping mode and floor changes",
                review["results"][0]["valid"] == true
                    && review["results"][1]["error"]["code"] == "invalid_input",
            )?;
            browser
                .event(
                    &mut db,
                    &mut *policy_page,
                    json!({
                        "type":"request_lock","key":key,
                    }),
                )
                .await?;
            browser
                .event(&mut db, &mut *policy_page, json!({"type":"confirm"}))
                .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, POLICY, input).await?;
        }
        let saved = {
            let client = db.get().await?;
            step_up.policy_snapshot_on(&**client, &human, key).await?
        };
        db.release();
        check(
            &format!("{label} saves the installation floor"),
            saved["floor"] == floor,
        )?;
    }
    browser
        .save_window(&mut db, &mut *settings, "window_limit_minutes", 720, 600)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "browser saves the installation limit and preserves the other value",
        window.window_limit_minutes == 600 && window.cap_limit_hours == 24,
    )?;
    browser
        .save_window(&mut db, &mut *settings, "cap_limit_hours", 24, 21)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "browser saves the installation cap and preserves the window limit",
        window.window_limit_minutes == 600 && window.cap_limit_hours == 21,
    )?;
    let policy = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.step_up_policy.read",
            &json!({}),
        )
        .await?;
    let expected = &policy["result"]["window"];
    check(
        "installation owner reads both limits",
        expected["window_limit_minutes"] == 600 && expected["cap_limit_hours"] == 21,
    )?;
    let limits_input = json!({"kind":"limits","minutes":500,"hours":18,"expected":expected});
    let window_input = json!({"kind":"window","minutes":18,"hours":4,"expected":expected});
    let overlap = [
        PlannedOperation {
            key: POLICY.into(),
            input: limits_input.clone(),
        },
        PlannedOperation {
            key: POLICY.into(),
            input: window_input,
        },
    ];
    let review = plans.preview(&mut db, &authority, &overlap).await?;
    check(
        "review refuses overlapping installation and tenant window changes",
        review["results"][0]["valid"] == true
            && review["results"][1]["error"]["code"] == "invalid_input",
    )?;
    agent(&plans, &mut db, &scope, &authority, POLICY, limits_input).await?;
    let window = step_up.window(&human).await?;
    check(
        "agent saves both installation limits",
        window.window_limit_minutes == 500 && window.cap_limit_hours == 18,
    )?;
    let expected_events = [
        ("authz.field_restriction.removed", 1, 1),
        ("authz.field_restriction.set", 2, 1),
        ("authz.role.create", 1, 1),
        ("base.step_up.policy.update", 6, 4),
    ];
    let keys: Vec<_> = expected_events.iter().map(|(event, _, _)| *event).collect();
    let events: Vec<(String, i64, i64)> = db
        .get()
        .await?
        .query(
            "SELECT event,count(*) FILTER (WHERE payload->>'agent_connection' IS NULL),count(*) FILTER (WHERE payload->>'agent_connection' IS NOT NULL) FROM base_audit_actions WHERE tenant_id=$1 AND actor_id=$2 AND event=ANY($3) GROUP BY event ORDER BY event",
            &[&human.tenant(), &human.user(), &keys],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    check(
        "each channel records the original audit events",
        events
            .iter()
            .map(|(event, browser, agent)| (event.as_str(), *browser, *agent))
            .eq(expected_events),
    )?;
    db.release();
    db.get().await?.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id) VALUES($1,$2,'retired_table','retired_field')",
        &[&human.tenant(), &role_id],
    ).await?;
    db.release();
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.role.list",
            Some(Direct::Deny),
        )
        .await?;
    let inventory = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.field_restriction.read",
            &json!({}),
        )
        .await?;
    check(
        "field managers discover stale restrictions and role choices without role list access",
        inventory["result"]["restrictions"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["table_id"] == "retired_table"
                        && row["field_id"] == "retired_field"
                        && row["restrictable"] == false
                        && row["role_ids"] == json!([role_id])
                })
            })
            && inventory["result"]["roles"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["id"] == role_id && row["name"] == "Browser parity role")
            }),
    )?;
    let selected = json!([["retired_table", "retired_field"]]);
    let stale = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.field_restriction.read",
            &json!({"fields":selected}),
        )
        .await?;
    agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        REMOVE,
        json!({
            "fields":selected,"expected":stale["result"]["snapshot"],
        }),
    )
    .await?;
    check(
        "agent removes the discovered stale restriction",
        !restrictions
            .list(&db, &human)
            .await?
            .iter()
            .any(|row| row.table_id == "retired_table" && row.field_id == "retired_field"),
    )?;
    db.release();
    grants
        .set_direct(&mut db, &human, human.user(), "admin.authz.role.list", None)
        .await?;
    let selected = vec![fields[0].clone()];
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let op = [PlannedOperation {
        key: FIELD.into(),
        input: json!({"fields":selected,"roles":[role_id],"mode":"withhold","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &op).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked field permission refuses the agent read",
        registry
            .read(
                &mut db,
                &scope,
                "base.authz_agent.field_restriction.read",
                &json!({}),
            )
            .await
            .is_err(),
    )?;
    check(
        "permission revoked after review refuses the field write",
        matches!(plans.commit(&mut db, &scope, &authority, &op).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            None,
        )
        .await?;
    let denied_role = [PlannedOperation {
        key: ROLE.into(),
        input: json!({"name":"Refused role","company_id":1,"capabilities":[]}),
    }];
    plans.preview(&mut db, &authority, &denied_role).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.role.create",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked role-create permission refuses the reviewed write",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_role).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.role.create",
            None,
        )
        .await?;
    let expected = {
        let client = db.get().await?;
        step_up
            .policy_snapshot_on(&**client, &human, "base.authz.principal_role.set")
            .await?
    };
    db.release();
    let denied_policy = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"mode","key":"base.authz.principal_role.set","mode":"on","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &denied_policy).await?;
    {
        let waiting_pid: i32 = db
            .get()
            .await?
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let boundary = app
            .services
            .get::<MutationBoundary>("base/database.mutations")?;
        let mut editor = bilibi_walkthrough_fixture::checking().await?;
        let hold = boundary
            .begin(
                &mut editor,
                human.mutation_context(bilibi_step_up::POLICY_UPDATE),
            )
            .await?;
        step_up.lock_policy_in(&hold, &human).await?;
        let saving = plans.commit(&mut db, &scope, &authority, &denied_policy);
        tokio::pin!(saving);
        tokio::select! {
            _ = &mut saving => return Err("policy write finished before its lock was released".into()),
            blocked = wait_for_policy_lock(hold.sql(), waiting_pid) => blocked?,
        }
        let revocation = tokio::spawn({
            let mut db = pool.open();
            let grants = grants.clone();
            let human = human.clone();
            async move {
                grants
                    .set_direct(
                        &mut db,
                        &human,
                        human.user(),
                        "admin.authz.step-up.manage",
                        Some(Direct::Deny),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), revocation).await???;
        hold.rollback().await?;
        check(
            "permission revoked while a policy save waits refuses the write",
            matches!(
                saving.await,
                Err(bilibi_agent_api::Error::Backend(Error::Forbidden))
            ),
        )?;
    }
    check(
        "revoked 2FA permission refuses the agent read",
        registry
            .read(
                &mut db,
                &scope,
                "base.authz_agent.step_up_policy.read",
                &json!({}),
            )
            .await
            .is_err(),
    )?;
    check(
        "revoked 2FA-management permission refuses the reviewed policy",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_policy).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.step-up.manage",
            None,
        )
        .await?;
    let selected = vec![fields[0].clone()];
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let stale_input =
        json!({"fields":selected,"roles":[role_id],"mode":"withhold","expected":expected});
    agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        FIELD,
        stale_input.clone(),
    )
    .await?;
    let stale = [PlannedOperation {
        key: FIELD.into(),
        input: stale_input,
    }];
    check(
        "changed field snapshot refuses a stale review",
        plans.preview(&mut db, &authority, &stale).await?["valid"] == false,
    )?;
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let denied_remove = [PlannedOperation {
        key: REMOVE.into(),
        input: json!({"fields":selected,"expected":expected}),
    }];
    plans.preview(&mut db, &authority, &denied_remove).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked field permission refuses the reviewed removal",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_remove).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            None,
        )
        .await?;
    let after = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    check(
        "refused removal leaves the restriction intact",
        after == expected,
    )?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "production").await?;
    let expected = {
        let client = db.get().await?;
        step_up
            .policy_snapshot_on(&**client, &human, "base.authz.principal_role.set")
            .await?
    };
    db.release();
    let protected = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"mode","key":"base.authz.principal_role.set","mode":"on","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &protected).await?;
    {
        let waiting_pid: i32 = db
            .get()
            .await?
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let boundary = app
            .services
            .get::<MutationBoundary>("base/database.mutations")?;
        let mut editor = bilibi_walkthrough_fixture::checking().await?;
        let mut edit = boundary
            .begin(
                &mut editor,
                human.mutation_context("base.step_up.policy.update"),
            )
            .await?;
        step_up
            .set_mode(
                &mut edit,
                &human,
                bilibi_step_up::POLICY_UPDATE,
                Some(bilibi_step_up::Mode::EveryTime),
            )
            .await?;
        let saving = plans.commit(&mut db, &scope, &authority, &protected);
        tokio::pin!(saving);
        tokio::select! {
            _ = &mut saving => return Err("policy write checked 2FA before the concurrent edit committed".into()),
            blocked = wait_for_policy_lock(edit.sql(), waiting_pid) => blocked?,
        }
        edit.commit().await?;
        check(
            "policy write waits for the concurrent edit and requires 2FA",
            matches!(
                saving.await,
                Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired {
                    operation: bilibi_step_up::POLICY_UPDATE,
                    ..
                }))
            ),
        )?;
    }
    let mode: String = db.get().await?.query_one(
        "SELECT payload->>'mode' FROM base_audit_actions WHERE tenant_id=$1 AND actor_id=$2 AND event='step_up.refused' AND payload->>'operation'=$3 ORDER BY id DESC LIMIT 1",
        &[&human.tenant(), &human.user(), &bilibi_step_up::POLICY_UPDATE],
    ).await?.get(0);
    check(
        "2FA refusal uses the newly committed policy",
        mode == "every_time",
    )?;
    let protected_role = [PlannedOperation {
        key: ROLE.into(),
        input: json!({"name":"Protected agent role","company_id":1,"capabilities":["admin.company.view"]}),
    }];
    plans.preview(&mut db, &authority, &protected_role).await?;
    check(
        "role creation with permissions requires 2FA for the agent",
        matches!(
            plans
                .commit(&mut db, &scope, &authority, &protected_role)
                .await,
            Err(bilibi_agent_api::Error::Backend(
                Error::StepUpRequired { .. }
            ))
        ),
    )?;
    let mut roles_page = browser
        .mount(&mut db, "role-create", HashMap::new())
        .await?;
    check(
        "role creation with permissions requires 2FA on the browser path",
        matches!(browser.event(&mut db, &mut *roles_page, json!({
            "type":"create-role","role[name]":"Protected browser role","role[company_id]":"company:1",
            "capability_keys[]":["admin.company.view"],
        })).await, Err(Error::StepUpRequired { .. })),
    )?;
    println!("Authorization parity walkthrough complete.");
    Ok(())
}
