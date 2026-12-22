//! A person's own desk, driven through the Staff & Desks page. Their first desk is
//! the same reviewed write as any other, in a plan of its own: their session
//! and AI connections stay, and their account's other sessions end when it also
//! creates their Person. Nobody removes their own desk.
//!
//! BILIBI_OWN_DESK_DEMO=disposable and a migrated disposable DATABASE_URL.
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::page_write;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_user::UserService;
use serde_json::{json, Value};
use std::collections::HashMap;

#[path = "own-desk/connections.rs"]
mod connections;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;

const OWN_REMOVAL: &str = "You cannot remove your own desk; ask another desk manager.";

/// Mounts the Staff & Desks page, or company 1's Access panel, and sends the events,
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
    page_for(db, pages, contracts, scope, token, (operation, 1), events).await
}

/// [`page`] for an operation on another record.
async fn page_for(
    db: &mut bilibi_database::Db,
    pages: &Pages,
    contracts: &PageContracts,
    scope: &Scope,
    token: &str,
    (operation, record): (&'static str, i64),
    events: &[Value],
) -> Result<String, Error> {
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &HashMap::from([
                ("id".into(), record.to_string()),
                ("panel".into(), "company-desks".into()),
            ]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the Staff & Desks page did not mount")?;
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
        json!({"type":"tenant_assign","company_id":company.to_string(),"person_id":"2","user_id":"7"}),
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

    // Sharing the plan with another step would run that step as someone with a
    // workplace its review did not have.
    let shared = contracts
        .submit_many(
            db,
            &Call {
                scope: &deskless,
                credential: &login.token,
                service: "core/user.pages",
                event: "desk_assign_many",
                contract: "core.user.desk.set",
            },
            vec![
                json!({"company_id":1,"person_id":1,"assigned":true}),
                json!({"company_id":1,"person_id":3,"assigned":true}),
            ],
        )
        .await;
    assert!(
        matches!(
            &shared,
            Err(bilibi_agent_api::Error::Backend(
                bilibi_database::Error::Refused(reason)
            )) if reason.contains("a plan of its own")
        ),
        "a first desk shared its plan: {shared:?}"
    );
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    println!("PASS: one's own first desk cannot share a plan, and nothing is written");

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
    assert!(!html.contains("Desk assigned."));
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
    assert!(
        html.contains("Desk assigned."),
        "the first desk was not assigned"
    );
    assert_eq!(desks(1).await?, [1]);
    assert_eq!(desks(2).await?, [2], "another account's desks changed");
    let audited: bool = sql
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_audit_actions WHERE tenant_id=1 AND actor_id=1 AND event='core.user.desk.set')",
            &[],
        )
        .await?
        .get(0);
    assert!(audited, "the first desk left no audited action");
    println!("PASS: a deskless desk manager takes their own first desk, audited");

    // The company Desks panel's Add desks takes the same path, on its own.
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
        &add("desk_assign_many", json!(["1", "6"])),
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
        if html.contains("desk_assign_many") {
            Ok(())
        } else {
            Err("Add desks did not offer one's own first desk".into())
        }
    })?;
    page(
        db,
        &pages,
        &contracts,
        &deskless,
        &login.token,
        "company_desks",
        &add("desk_assign_many", json!(["1"])),
    )
    .await?;
    assert_eq!(desks(1).await?, [1]);
    println!("PASS: Add desks takes one's own first desk by itself");

    // With no Person yet, the same write creates one. The session that asked
    // stays signed in and the account's other sessions end.
    sql.execute("DELETE FROM user_desks WHERE person_id=1", &[])
        .await?;
    sql.execute("UPDATE users SET person_id=NULL WHERE id=1", &[])
        .await?;
    let sign_in = async |db: &mut bilibi_database::Db| {
        users
            .login(
                db,
                "manager@example.test",
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await
    };
    let (asking, other) = (sign_in(db).await?, sign_in(db).await?);
    let unlinked = app.security.guard(db, &asking.token).await?;
    assert!(unlinked.actor().person().is_none());
    let html = page(
        db,
        &pages,
        &contracts,
        &unlinked,
        &asking.token,
        "tenant_desks",
        &assign(1),
    )
    .await?;
    assert!(
        html.contains("Desk assigned."),
        "an unlinked manager's first desk"
    );
    let seated = app.security.guard(db, &asking.token).await?;
    let own = seated
        .actor()
        .person()
        .ok_or("no Person was created")?
        .get();
    assert_ne!(own, 1, "an existing contact was claimed");
    assert_eq!(desks(own).await?, [1]);
    assert!(
        app.security.guard(db, &other.token).await.is_err(),
        "another session outlived the new Person link"
    );
    println!("PASS: a first desk creates the missing Person, keeps this session, ends the others");
    sql.execute("DELETE FROM user_desks WHERE person_id=$1", &[&own])
        .await?;
    sql.execute("UPDATE users SET person_id=1 WHERE id=1", &[])
        .await?;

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
    assert!(!html.is_ok_and(|html| html.contains("Desk assigned.")));
    assert_eq!(desks(1).await?, Vec::<i64>::new());
    println!("PASS: no first desk at a company the caller may not manage");

    // Unified /tenant table proof (#1600):
    // - No separate "Staff without a desk" table; wrapped in ui::page (data-shared-ui).
    // - Deskless staff without a linked Person appear with "No desk".
    // - Giving them a desk auto-links an email-matched unlinked Person (no duplicate)
    //   or creates a new Person when none matches, and refuses trading partners.
    // - Unauthorized callers cannot give desks or trigger Person auto-creation.
    sql.execute(
        "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,1,4) ON CONFLICT DO NOTHING",
        &[],
    )
    .await?;
    sql.execute(
        "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,1,1) ON CONFLICT DO NOTHING",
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

    // Create two deskless staff accounts with person_id = NULL:
    // 910 has no matching Person; 911 shares an email with a pre-existing unlinked
    // Person 911 that holds a dormant desk in company 2 (must NOT be claimed!).
    sql.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 910, kind, 'autocreate@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(910,1,910,'Auto Create Staff'); \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 911, kind, 'automatch@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(911,1,911,'Shared Email Staff'); \
         INSERT INTO persons(id,tenant_id,name,kind,email,code) OVERRIDING SYSTEM VALUE \
         VALUES(911,1,'Dormant Contact','human','automatch@example.test','dormant-contact'); \
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,911,2); \
         INSERT INTO companies(id,tenant_id,name,code,status) OVERRIDING SYSTEM VALUE \
         VALUES(9100,1,'Trading Partner Co','tp_co','active'); \
         INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) \
         SELECT 1, 1, 9100, id FROM company_relationship_roles WHERE tenant_id=1 AND code='customer';",
    )
    .await?;

    // Render /tenant and verify unified table, ui::page, No desk badge, and absence of old second table.
    let unified_html = page(
        db,
        &pages,
        &contracts,
        &manager,
        &login.token,
        "tenant_desks",
        &[json!({"type":"tenant_clear_notice"})],
    )
    .await?;
    assert!(
        unified_html.contains("data-shared-ui"),
        "/tenant must wrap output in ui::page"
    );
    assert!(
        unified_html.contains("Staff &#38; Desks")
            || unified_html.contains("Staff &amp; Desks")
            || unified_html.contains("Staff & Desks"),
        "/tenant must show unified Staff & Desks heading, saw: {}",
        &unified_html[..unified_html.len().min(600)]
    );
    assert!(
        !unified_html.contains("Staff without a desk")
            && !unified_html.contains("tenant-deskless-table"),
        "/tenant must not render the separate Staff without a desk table"
    );
    assert!(
        unified_html.contains("Auto Create Staff")
            && unified_html.contains("Shared Email Staff")
            && unified_html.contains("No desk"),
        "/tenant unified table must show deskless staff with No desk"
    );
    println!("PASS: unified /tenant table shows seated and No desk staff with ui::page and no second table");

    // Trading partner is refused as a desk target.
    let partner_refused = contracts
        .submit(
            db,
            &Call {
                scope: &manager,
                credential: &login.token,
                service: "core/user.pages",
                event: "tenant_assign",
                contract: "core.user.desk.set",
            },
            json!({"company_id":9100,"user_id":910,"assigned":true}),
        )
        .await;
    assert!(
        partner_refused.is_err(),
        "trading partner must be refused as a desk target: {partner_refused:?}"
    );
    println!("PASS: trading partner is refused as a desk target");

    // Unauthorized caller (viewer@example.test) cannot give desks or trigger Person provisioning.
    let viewer_login = users
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_scope = app.security.guard(db, &viewer_login.token).await?;
    let unauth = contracts
        .submit(
            db,
            &Call {
                scope: &viewer_scope,
                credential: &viewer_login.token,
                service: "core/user.pages",
                event: "tenant_assign",
                contract: "core.user.desk.set",
            },
            json!({"company_id":1,"user_id":910,"assigned":true}),
        )
        .await;
    assert!(
        unauth.is_err(),
        "unauthorized caller must not give a desk or provision Person: {unauth:?}"
    );
    let still_unlinked: Option<i64> = sql
        .query_one("SELECT person_id FROM users WHERE id=910", &[])
        .await?
        .get(0);
    assert!(
        still_unlinked.is_none(),
        "unauthorized call must not create or link a Person"
    );
    println!("PASS: unauthorized caller cannot give desks or trigger Person provisioning");

    // Give desk to 910 (no existing Person -> provisions fresh Person + assigns desk).
    let html = page(
        db,
        &pages,
        &contracts,
        &manager,
        &login.token,
        "tenant_desks",
        &[
            json!({"type":"tenant_open_assign_for","id":"910"}),
            json!({"type":"tenant_assign","company_id":"1"}),
        ],
    )
    .await?;
    assert!(
        html.contains("Desk assigned."),
        "assigning desk to 910 failed"
    );
    let created_person: Option<i64> = sql
        .query_one("SELECT person_id FROM users WHERE id=910", &[])
        .await?
        .get(0);
    let created_pid = created_person.expect("Person was not provisioned for user 910");
    assert_eq!(desks(created_pid).await?, [1]);
    println!("PASS: Add desk provisions fresh Person and assigns desk for unlinked staff");

    // Give desk to 911 (shares email with unlinked Person 911 who holds dormant desk at company 2):
    // must NOT claim Person 911 or reactivate company 2's desk; provisions a fresh Person with ONLY company 1.
    let html = page(
        db,
        &pages,
        &contracts,
        &manager,
        &login.token,
        "tenant_desks",
        &[
            json!({"type":"tenant_open_assign_for","id":"911"}),
            json!({"type":"tenant_assign","company_id":"1"}),
        ],
    )
    .await?;
    assert!(
        html.contains("Desk assigned."),
        "assigning desk to 911 failed"
    );
    let fresh_911: i64 = sql
        .query_one("SELECT person_id FROM users WHERE id=911", &[])
        .await?
        .get::<_, Option<i64>>(0)
        .expect("Person was not provisioned for user 911");
    assert_ne!(
        fresh_911, 911,
        "must not claim pre-existing unlinked Person 911 by email"
    );
    assert_eq!(
        desks(fresh_911).await?,
        [1],
        "fresh Person must receive only the reviewed desk, never dormant desks"
    );
    println!("PASS: Add desk provisions a fresh Person and never claims a stale contact or dormant desks by email");

    // Standard Tenant Admin (lacks admin.person.create!) can give a desk to an unlinked staff account.
    sql.batch_execute(
        "INSERT INTO persons(id,tenant_id,name,kind,email,code) OVERRIDING SYSTEM VALUE \
         VALUES(912,1,'Tenant Admin','human','tadmin@example.test','tadmin'); \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 912, kind, 'tadmin@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,person_id,name) OVERRIDING SYSTEM VALUE \
         VALUES(912,1,912,912,'Tenant Admin'); \
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,912,1); \
         INSERT INTO principal_roles(tenant_id,user_id,role_id) \
         SELECT 1, 912, id FROM roles WHERE tenant_id=1 AND code='tenant_admin' AND is_system; \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 913, kind, 'ta-target@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) OVERRIDING SYSTEM VALUE VALUES(913,1,913,'TA Target Staff');",
    )
    .await?;
    let ta_login = users
        .login(
            db,
            "tadmin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let ta_scope = app.security.guard(db, &ta_login.token).await?;
    {
        let raw = db.get().await?;
        assert!(
            matches!(
                bilibi_authz::authorize_key(&**raw, &ta_scope, "admin.person.create").await,
                Err(bilibi_database::Error::Forbidden)
            ),
            "standard Tenant Admin must not hold admin.person.create"
        );
    }
    let ta_html = page(
        db,
        &pages,
        &contracts,
        &ta_scope,
        &ta_login.token,
        "tenant_desks",
        &[
            json!({"type":"tenant_open_assign_for","id":"913"}),
            json!({"type":"tenant_assign","company_id":"1"}),
        ],
    )
    .await?;
    assert!(
        ta_html.contains("Desk assigned."),
        "standard Tenant Admin must be able to give a desk to an unlinked staff member"
    );
    let ta_person: i64 = sql
        .query_one("SELECT person_id FROM users WHERE id=913", &[])
        .await?
        .get::<_, Option<i64>>(0)
        .expect("Tenant Admin desk grant did not provision Person");
    assert_eq!(desks(ta_person).await?, [1]);
    println!(
        "PASS: standard Tenant Admin (without admin.person.create) gives a desk to unlinked staff"
    );

    // Per-company Remove button gating: a single-company desk manager (company 1 only,
    // no tenant-wide company management) sees Remove on company 1 rows, not company 2 rows.
    sql.batch_execute(
        "INSERT INTO persons(id,tenant_id,name,kind,email,code) OVERRIDING SYSTEM VALUE \
         VALUES(914,1,'Single Co Manager','human','sc-mgr@example.test','sc-mgr'); \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 914, kind, 'sc-mgr@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,person_id,name) OVERRIDING SYSTEM VALUE \
         VALUES(914,1,914,914,'Single Co Manager'); \
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,914,1); \
         INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) \
         VALUES(1,914,'tenancy.tenant.view',true),(1,914,'admin.user.view',true),(1,914,'admin.user.update',true),(1,914,'admin.user.desk.manage',true);",
    )
    .await?;
    let sc_login = users
        .login(
            db,
            "sc-mgr@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let sc_scope = app.security.guard(db, &sc_login.token).await?;
    let sc_html = page(
        db,
        &pages,
        &contracts,
        &sc_scope,
        &sc_login.token,
        "tenant_desks",
        &[json!({"type":"tenant_clear_notice"})],
    )
    .await?;
    // Person 2 has a desk in company 2 (id "2-2"); Manager (Person 1) has a desk in company 1 (id "1-1").
    assert!(
        sc_html.contains("value=\"1-1\"") && !sc_html.contains("value=\"2-2\""),
        "single-company desk manager must see Remove on company 1 rows only, not company 2 rows"
    );
    println!("PASS: /tenant gates row-level Remove action by company reach");

    // Unauthorized company reach (sc-mgr trying to assign company 2) must be refused
    // before provisioning any Person for an unlinked target account.
    sql.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 915, kind, 'oor-target@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) OVERRIDING SYSTEM VALUE VALUES(915,1,915,'Out Of Reach Staff');",
    )
    .await?;
    let persons_before: i64 = sql
        .query_one("SELECT count(*) FROM persons WHERE tenant_id=1", &[])
        .await?
        .get(0);
    let oor_html = page(
        db,
        &pages,
        &contracts,
        &sc_scope,
        &sc_login.token,
        "tenant_desks",
        &[
            json!({"type":"tenant_open_assign_for","id":"915"}),
            json!({"type":"tenant_assign","company_id":"2"}),
        ],
    )
    .await?;
    assert!(
        !oor_html.contains("Desk assigned."),
        "single-company desk manager must not give a desk in an out-of-reach company"
    );
    let persons_after: i64 = sql
        .query_one("SELECT count(*) FROM persons WHERE tenant_id=1", &[])
        .await?
        .get(0);
    let oor_person: Option<i64> = sql
        .query_one("SELECT person_id FROM users WHERE id=915", &[])
        .await?
        .get(0);
    assert_eq!(
        persons_before, persons_after,
        "refused desk grant must not provision a Person"
    );
    assert_eq!(oor_person, None);
    println!("PASS: out-of-reach desk grant is refused before provisioning any Person");

    // 1-click quick assign in a single-operating-company tenant (tenant 2 has only company 100).
    sql.batch_execute(
        "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 2, 5, id FROM roles WHERE tenant_id=2 AND code='tenant_owner' ON CONFLICT DO NOTHING; \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 920, kind, 'oneclick@other.example.test', password_hash, 2 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(920,2,920,'One Click Staff');",
    )
    .await?;
    let t2_login = users
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let t2_manager = app.security.guard(db, &t2_login.token).await?;
    let quick_html = page(
        db,
        &pages,
        &contracts,
        &t2_manager,
        &t2_login.token,
        "tenant_desks",
        &[json!({"type":"tenant_quick_assign","id":"920"})],
    )
    .await?;
    assert!(
        quick_html.contains("Desk assigned."),
        "1-click quick assign failed"
    );
    let t2_person: Option<i64> = sql
        .query_one(
            "SELECT person_id FROM users WHERE tenant_id=2 AND id=920",
            &[],
        )
        .await?
        .get(0);
    let t2_pid = t2_person.expect("1-click quick assign did not auto-create Person");
    assert_eq!(desks(t2_pid).await?, [100]);
    println!("PASS: 1-click Add desk in single-company tenant provisions fresh Person and assigns sole operating company desk");

    connections::Check {
        app: &app,
        users: &users,
        pages: &pages,
        contracts: &contracts,
        sql: &sql,
    }
    .run(db)
    .await?;

    // Unlinked staff accounts (person_id IS NULL) are searchable and seatable
    // from Company Desks (Add desks modal + drag-drop) and /users/{id}.
    sql.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 921, kind, 'modal.unlinked@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(921,1,921,'Modal Unlinked'); \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 922, kind, 'drop.unlinked@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(922,1,922,'Drop Unlinked'); \
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
         SELECT 923, kind, 'detail.unlinked@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
         INSERT INTO users(id,tenant_id,identity_id,name) VALUES(923,1,923,'Detail Unlinked');",
    )
    .await?;
    let admin_login = users
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin_scope = app.security.guard(db, &admin_login.token).await?;
    let modal_html = page(
        db,
        &pages,
        &contracts,
        &admin_scope,
        &admin_login.token,
        "company_desks",
        &[
            json!({"type":"desk_open_add"}),
            json!({"type":"desk_picker_search","query":"modal.unlinked"}),
        ],
    )
    .await?;
    assert!(
        modal_html.contains("data-value=\"921\"") && !modal_html.contains("Only contacts linked"),
        "Company Add desks did not surface unlinked staff 921"
    );
    let seated_modal = page(
        db,
        &pages,
        &contracts,
        &admin_scope,
        &admin_login.token,
        "company_desks",
        &[
            json!({"type":"desk_open_add"}),
            json!({"type":"desk_picker_pick","value":"921"}),
            json!({"type":"desk_assign_many"}),
        ],
    )
    .await?;
    assert!(
        seated_modal.contains("Desk assigned."),
        "Company Add desks failed to seat unlinked staff 921"
    );
    let pid_921: i64 = sql
        .query_one("SELECT person_id FROM users WHERE id=921", &[])
        .await?
        .get::<_, Option<i64>>(0)
        .expect("Company Add desks did not provision Person for 921");
    assert_eq!(desks(pid_921).await?, [1]);
    println!("PASS: Company Add desks searches and seats unlinked staff, provisioning Person");

    let drop_html = page(
        db,
        &pages,
        &contracts,
        &admin_scope,
        &admin_login.token,
        "company_desks",
        &[
            json!({"type":"drop_records","records":"user:922"}),
            json!({"type":"desk_assign_many"}),
        ],
    )
    .await?;
    assert!(
        drop_html.contains("Desk assigned."),
        "Company Desks drop did not accept and seat unlinked staff 922"
    );
    let pid_922: i64 = sql
        .query_one("SELECT person_id FROM users WHERE id=922", &[])
        .await?
        .get::<_, Option<i64>>(0)
        .expect("Company Desks drop did not provision Person for 922");
    assert_eq!(desks(pid_922).await?, [1]);
    println!("PASS: Company Desks drag-drop accepts and seats unlinked staff");

    let mut detail_state = pages
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(&admin_scope),
            path: &HashMap::from([("id".into(), "923".into())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("detail page did not mount")?;
    let initial_detail = detail_state
        .update(LiveRequest {
            db,
            scope: &admin_scope,
            credential: &admin_login.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    assert!(
        initial_detail.contains("user-desks-card") && initial_detail.contains("user-open-add-desk"),
        "/users/923 did not render unlinked Desks card with guided Add desk action"
    );
    for event in [
        json!({"type":"open_add_desk"}),
        json!({"type":"assign_first_desk","company_id":"1"}),
    ] {
        let name = event["type"].as_str().unwrap_or_default();
        let permit = contracts.permit("core/user.pages", name);
        let reply = page_write::during(
            page_write::Event {
                service: "core/user.pages",
                name: name.into(),
                permit,
            },
            detail_state.update(LiveRequest {
                db,
                scope: &admin_scope,
                credential: &admin_login.token,
                input: LiveInput::Event(&event),
            }),
        )
        .await?
        .html;
        if name == "assign_first_desk" {
            assert!(
                reply.contains("Desk assigned.") && reply.contains("user-desks-slot"),
                "/users/923 assign_first_desk did not seat user and mount live Desks panel"
            );
        }
    }
    let pid_923: i64 = sql
        .query_one("SELECT person_id FROM users WHERE id=923", &[])
        .await?
        .get::<_, Option<i64>>(0)
        .expect("/users/923 assign_first_desk did not provision Person for 923");
    assert_eq!(desks(pid_923).await?, [1]);
    println!(
        "PASS: /users/{{id}} guided Add desk seats unlinked staff and mounts live Desks panel"
    );

    Ok(())
}
