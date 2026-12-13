//! A person's own desk, driven through the Tenant page. Their first desk is
//! written by the narrow self path, while the reviewed write still refuses any
//! change to the identity that authorized it. Nobody removes their own desk.
//!
//! BILIBI_OWN_DESK_DEMO=disposable and a migrated disposable DATABASE_URL.
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::page_write;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_user::UserService;
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;

const OWN_REMOVAL: &str = "You cannot remove your own desk; ask another desk manager.";

/// Mounts the Tenant page, or company 1's Access panel, and sends the events,
/// answering the last HTML.
async fn page(
    db: &mut bilibi_database::Db,
    pages: &Pages,
    contracts: &PageContracts,
    scope: &Scope,
    token: &str,
    operation: &'static str,
    events: &[Value],
) -> Result<String, Error> {
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &HashMap::from([
                ("id".into(), "1".into()),
                ("panel".into(), "company-desks".into()),
            ]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the Tenant page did not mount")?;
    let mut html = String::new();
    for event in events {
        // The permit the host dispatches this event under, so a write the
        // page's declaration does not cover is refused here too.
        let name = event["type"].as_str().ok_or("an event has no type")?;
        let permit = contracts.permit("core/user.pages", name);
        html = page_write::during(
            page_write::Event {
                service: "core/user.pages",
                name: name.into(),
                permit,
            },
            state.update(LiveRequest {
                db,
                scope,
                credential: token,
                input: LiveInput::Event(event),
            }),
        )
        .await?
        .html
        .to_string();
    }
    Ok(html)
}

fn assign(company: i64) -> Vec<Value> {
    vec![
        json!({"type":"tenant_open_assign_for","id":"1"}),
        // A posted Person or account is not an input of the write.
        json!({"type":"tenant_assign_own","company_id":company.to_string(),"person_id":"2","user_id":"7"}),
    ]
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_OWN_DESK_DEMO").as_deref() != Ok("disposable") {
        return Err("use BILIBI_OWN_DESK_DEMO=disposable and a disposable DATABASE_URL".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let pages = app.services.get::<Pages>("core/user.pages")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let desks = |person: i64| {
        let sql = &sql;
        async move {
            sql.query_one(
                "SELECT ARRAY(SELECT company_id FROM user_desks WHERE person_id=$1 ORDER BY company_id)",
                &[&person],
            )
            .await
            .map(|row| row.get::<_, Vec<i64>>(0))
        }
    };

    // The manager (account 1, Person 1) takes the fixture's grant-all admin role
    // and has desks in both companies.
    sql.execute(
        "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,1,4) ON CONFLICT DO NOTHING",
        &[],
    )
    .await?;
    let login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &login.token).await?;
    users.set_desk(db, &manager, 2, 1, true).await?;
    for company in [1, 2] {
        let refused = users.set_desk(db, &manager, company, 1, false).await;
        assert!(
            matches!(&refused, Err(bilibi_database::Error::Refused(reason)) if reason == OWN_REMOVAL),
            "removing one's own desk at {company}: {refused:?}"
        );
    }
    let html = page(
        db,
        &pages,
        &contracts,
        &manager,
        &login.token,
        "tenant_desks",
        &[
            json!({"type":"tenant_request_remove","id":"1-2"}),
            json!({"type":"tenant_confirm_remove"}),
        ],
    )
    .await?;
    assert!(html.contains(OWN_REMOVAL), "the page gave no reason");
    assert_eq!(desks(1).await?, [1, 2]);
    app.security.guard(db, &login.token).await?;
    println!("PASS: nobody removes their own desk, the page says why, the session stays");

    sql.execute("DELETE FROM user_desks WHERE person_id=1", &[])
        .await?;
    let login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let deskless = app.security.guard(db, &login.token).await?;
    assert!(deskless.current_company().is_none());

    let reviewed = contracts
        .submit(
            db,
            &Call {
                scope: &deskless,
                credential: &login.token,
                service: "core/user.pages",
                event: "tenant_assign",
                contract: "core.user.desk.set",
            },
            json!({"company_id":1,"person_id":1,"assigned":true}),
        )
        .await;
    assert!(
        matches!(
            reviewed,
            Err(bilibi_agent_api::Error::Backend(
                bilibi_database::Error::Unauthorized
            ))
        ),
        "a reviewed write changed its own identity: {reviewed:?}"
    );
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    println!("PASS: the reviewed write still refuses to change the caller's identity");

    // Company 100 belongs to another tenant.
    let html = page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "tenant_desks",
        &assign(100),
    )
    .await?;
    assert!(!html.contains("Desk given."));
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    println!("PASS: no first desk at another tenant's company");

    let html = page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "tenant_desks",
        &assign(1),
    )
    .await?;
    assert!(html.contains("Desk given."), "the first desk was not given");
    assert_eq!(desks(1).await?, [1]);
    assert_eq!(desks(2).await?, [2], "another account's desks changed");
    let audited: bool = sql
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_audit_actions WHERE tenant_id=1 AND actor_id=1 AND event='user.desk.set')",
            &[],
        )
        .await?
        .get(0);
    assert!(audited, "the first desk left no audited action");
    println!("PASS: a deskless desk manager takes their own first desk, audited");

    // The company Access panel's Add staff takes the same path, on its own.
    sql.execute("DELETE FROM user_desks WHERE person_id=1", &[])
        .await?;
    let add = |event: &str, ids: Value| {
        [
            json!({"type":"desk_open_add"}),
            json!({"type":event,"selected_ids[]":ids}),
        ]
    };
    let html = page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "company_desks",
        &add("desk_assign_many", json!(["1", "3"])),
    )
    .await?;
    assert!(html.contains("Add your own first desk by itself, then add the rest."));
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "company_desks",
        &[
            json!({"type":"desk_open_add"}),
            json!({"type":"desk_picker_pick","value":"1"}),
        ],
    )
    .await
    .and_then(|html| {
        // Picking oneself alone turns the dialog's submit into the self path.
        if html.contains("desk_add_own") {
            Ok(())
        } else {
            Err("Add staff did not offer one's own first desk".into())
        }
    })?;
    page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "company_desks",
        &add("desk_add_own", json!(["1"])),
    )
    .await?;
    assert_eq!(desks(1).await?, [1]);
    println!("PASS: Add staff takes one's own first desk by itself");

    // Without tenant-wide company management, a deskless desk manager reaches
    // no company.
    sql.execute("DELETE FROM user_desks WHERE person_id=1", &[])
        .await?;
    sql.execute(
        "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=1",
        &[],
    )
    .await?;
    for capability in [
        "tenancy.tenant.view",
        "admin.user.view",
        "admin.user.desk.manage",
    ] {
        sql.execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,$1,true)",
            &[&capability],
        )
        .await?;
    }
    let login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let limited = app.security.guard(db, &login.token).await?;
    let html = page(
        db,
        &pages,
        &contracts,
        &limited,
        &login.token,
        "tenant_desks",
        &assign(1),
    )
    .await;
    assert!(!html.is_ok_and(|html| html.contains("Desk given.")));
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    println!("PASS: no first desk at a company the caller may not manage");
    Ok(())
}
