//! Walkthrough for the Companies list on a tenant with thousands of partners:
//! a person finds the group's own companies, and its customers and vendors, in
//! one step, on the page and in `core.company.list`, and sees nothing more
//! than before. It checks the filters, the relationship column, the links that
//! do not count (ended, unlinked, not yet started, from a partner), the
//! agent operation and the refusal for someone with no company access, and
//! exits non-zero when a check fails. Never point it at a shared database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example own-vs-partners-walkthrough --locked
//! ```
use bilibi_agent_api::Registry;
use bilibi_company::{Params, SearchQuery};
use bilibi_database::Db;
use bilibi_tenancy::{Authentication, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;
/// Partners the tenant trades with, none of them its own.
const PARTNERS: i64 = 20_000;

#[derive(Default)]
struct Checks {
    failed: usize,
}
impl Checks {
    fn check(&mut self, label: &str, passed: bool, detail: impl std::fmt::Debug) {
        if passed {
            println!("PASS {label}");
        } else {
            self.failed += 1;
            println!("FAIL {label}: {detail:?}");
        }
    }
}

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

/// Mounts the list page from an address.
async fn mount(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    query: &[(&str, &str)],
) -> Result<Box<dyn LiveState<Scope, bilibi_database::Error>>, Error> {
    let path = HashMap::new();
    let query: HashMap<String, String> = query
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    Ok(pages
        .0
        .mount(PageRequest {
            db,
            operation: "list",
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the list page did not mount")?)
}

/// The list page as a person opens it from an address.
async fn page_body(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    query: &[(&str, &str)],
) -> Result<LiveBody, Error> {
    let mut state = mount(db, pages, scope, query).await?;
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential: "",
            input: LiveInput::Refresh,
        })
        .await?)
}

async fn page(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    query: &[(&str, &str)],
) -> Result<String, Error> {
    Ok(page_body(db, pages, scope, query).await?.html)
}

/// 20,006 as the page writes a count.
fn thousands(value: i64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn total(value: &Value) -> Option<u64> {
    value["meta"]["page"]["total"].as_u64()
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
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let pages = app.services.get::<Pages>("core/company.pages")?;
    let manager = login(db, &app, "manager@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let staff = login(db, &app, "staff@example.test").await?;
    let tenant = manager.tenant();
    let checking = bilibi_walkthrough_fixture::checking().await?;
    let sql: &tokio_postgres::Client = &checking;

    println!("== a group with {PARTNERS} partners");
    sql.batch_execute("DELETE FROM company_relationships WHERE source_organisation_id IN (SELECT id FROM companies WHERE code LIKE 'ownvs\\_%') OR target_organisation_id IN (SELECT id FROM companies WHERE code LIKE 'ownvs\\_%'); DELETE FROM companies WHERE code LIKE 'ownvs\\_%'").await?;
    let primary = bilibi_company::primary_company(sql, tenant)
        .await?
        .ok_or("the tenant has no primary company")?;
    let primary = primary.id.get();
    // Two subsidiaries of the primary company are own companies too.
    sql.execute(
        "INSERT INTO companies(id,tenant_id,name,code,status,parent_id) SELECT 3000000+n,$1,'Own Subsidiary '||n,'ownvs_sub_'||n,'active',$2 FROM generate_series(1,2) n",
        &[&tenant, &primary],
    )
    .await?;
    sql.execute(
        "INSERT INTO companies(id,tenant_id,name,code,status) SELECT 4000000+n,$1,'Partner '||lpad(n::text,5,'0'),'ownvs_p_'||n,'active' FROM generate_series(1,$2::bigint) n",
        &[&tenant, &PARTNERS],
    )
    .await?;
    let role = |code: &'static str| async move {
        sql.query_one(
            "SELECT id FROM company_relationship_roles WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &code],
        )
        .await
        .map(|row| row.get::<_, i64>(0))
    };
    let (customer, vendor) = (role("customer").await?, role("vendor").await?);
    // Every third partner is a customer, the next a vendor, the rest only
    // contacts with no link. Every fifteenth customer is also a vendor.
    sql.execute(
        "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id,effective_from) SELECT $1,$2,4000000+n,$3,'2026-01-01' FROM generate_series(1,$4::bigint) n WHERE n%3=0",
        &[&tenant, &primary, &customer, &PARTNERS],
    )
    .await?;
    sql.execute(
        "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id,effective_from) SELECT $1,$2,4000000+n,$3,'2026-01-01' FROM generate_series(1,$4::bigint) n WHERE n%3=1 OR n%15=0",
        &[&tenant, &primary, &vendor, &PARTNERS],
    )
    .await?;
    // Links that do not make a customer: ended (3), unlinked (6), not yet
    // started (9). A link from a partner (not an own company) gives no role
    // either: partner 2 "supplies" partner 5.
    sql.batch_execute(&format!(
        "UPDATE company_relationships SET effective_from='2019-01-01', effective_to='2020-01-01' WHERE tenant_id={tenant} AND target_organisation_id=4000003 AND role_id={customer};
         UPDATE company_relationships SET unlinked_at=now() WHERE tenant_id={tenant} AND target_organisation_id=4000006 AND role_id={customer};
         UPDATE company_relationships SET effective_from='2999-01-01' WHERE tenant_id={tenant} AND target_organisation_id=4000009 AND role_id={customer};
         INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) VALUES ({tenant},4000002,4000005,{vendor});
         "
    ))
    .await?;
    sql.batch_execute("VACUUM ANALYZE companies").await?;
    sql.batch_execute("VACUUM ANALYZE company_relationships")
        .await?;
    let all: i64 = sql
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL",
            &[&tenant],
        )
        .await?
        .get(0);
    let customers = (1..=PARTNERS).filter(|n| n % 3 == 0).count() as u64 - 3;
    let vendors = (1..=PARTNERS).filter(|n| n % 3 == 1 || n % 15 == 0).count() as u64;
    let own: Vec<i64> = bilibi_company::tenant_own(sql, &manager).await?;
    let own_set: HashSet<i64> = own.iter().copied().collect();
    let mut checks = Checks::default();
    checks.check(
        "the own companies are the primary company and its subsidiaries",
        own_set.contains(&primary) && own_set.contains(&3_000_001) && own_set.contains(&3_000_002),
        &own,
    );

    println!("== the list, as the page and the library read it");
    let mut companies = bilibi_walkthrough_fixture::checking().await?;
    let client: &mut tokio_postgres::Client = &mut companies;
    let read = |own: Option<bool>, relationship: &str| Params {
        own,
        relationship: relationship.into(),
        size: 300,
        ..Params::default()
    };
    let everyone = bilibi_company::list(client, &manager, &read(None, "")).await?;
    checks.check(
        "with no filter the list still holds every company",
        everyone.total == all,
        (everyone.total, all),
    );
    let mine = bilibi_company::list(client, &manager, &read(Some(true), "")).await?;
    let mine_ids: HashSet<i64> = mine.rows.iter().map(|row| row.id).collect();
    checks.check(
        "Own companies lists exactly the own companies",
        mine.total == own.len() as i64 && mine_ids == own_set,
        (mine.total, &mine_ids),
    );
    let others = bilibi_company::list(client, &manager, &read(Some(false), "")).await?;
    checks.check(
        "Other companies lists everything else",
        others.total == all - own.len() as i64
            && others.rows.iter().all(|row| !own_set.contains(&row.id)),
        others.total,
    );
    let buyers = bilibi_company::list(client, &manager, &read(None, "customer")).await?;
    checks.check(
        "Customer lists the current customers: not ended, unlinked, future or partner links",
        buyers.total == customers as i64,
        (buyers.total, customers),
    );
    let suppliers = bilibi_company::list(client, &manager, &read(None, "vendor")).await?;
    checks.check(
        "Vendor lists the current vendors",
        suppliers.total == vendors as i64,
        (suppliers.total, vendors),
    );
    let both = bilibi_company::list(client, &manager, &read(Some(true), "customer")).await?;
    checks.check(
        "Own companies and Customer together narrow further",
        both.total == 0,
        both.total,
    );
    let unknown = bilibi_company::list(client, &manager, &read(None, "nonesuch")).await?;
    checks.check(
        "a role nobody holds lists nothing",
        unknown.total == 0,
        unknown.total,
    );
    let first = buyers
        .rows
        .iter()
        .find(|row| row.id == 4_000_015)
        .and_then(|row| buyers.standing.as_ref()?.get(&row.id))
        .map(|standing| {
            (
                standing.own,
                standing
                    .roles
                    .iter()
                    .map(|role| role.name.clone())
                    .collect::<Vec<_>>(),
            )
        });
    checks.check(
        "a partner that is both customer and vendor shows both roles",
        first == Some((false, vec!["Customer".into(), "Vendor".into()])),
        first,
    );
    let head = mine
        .standing
        .as_ref()
        .and_then(|standing| standing.get(&primary));
    checks.check(
        "an own company is marked own",
        head.is_some_and(|standing| standing.own),
        head,
    );

    println!("== the same questions to core.company.list");
    let ask = async |db: &mut Db, scope: &Scope, input: Value| {
        registry.read(db, scope, "core.company.list", &input).await
    };
    let found = ask(db, &manager, json!({"own": true, "page_size": 100})).await?;
    checks.check(
        "own: true returns the own companies, each flagged own",
        total(&found) == Some(own.len() as u64)
            && found["result"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|row| row["own"] == true)),
        &found,
    );
    let found = ask(
        db,
        &manager,
        json!({"relationship": "vendor", "page_size": 5}),
    )
    .await?;
    checks.check(
        "relationship: vendor counts every current vendor and names the roles",
        total(&found) == Some(vendors)
            && found["result"][0]["relationships"][0]["code"] == "vendor",
        &found["result"][0],
    );
    let found = ask(
        db,
        &manager,
        json!({"own": false, "relationship": "customer", "search": "partner 00015"}),
    )
    .await?;
    checks.check(
        "filters combine with words",
        total(&found) == Some(1),
        total(&found),
    );
    let page_query = SearchQuery {
        own: Some(true),
        ..SearchQuery::default()
    };
    let direct = bilibi_company::search(sql, &manager, &page_query).await?;
    checks.check(
        "the library search reads the same own companies",
        direct.total == own.len() as i64,
        direct.total,
    );
    let shown = viewer_sees(db, &registry, &viewer).await?;
    checks.check(
        "a viewer sees the same companies and the same roles",
        shown == (all as u64, vendors),
        shown,
    );
    // Sam may list companies but, after this deny, not view them: the list
    // stays as it was, with no own flag, no roles and no filter on either.
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,3,'admin.company.view',false,'all') ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
        &[&tenant],
    )
    .await?;
    let plain = ask(db, &staff, json!({"page_size": 5})).await?;
    checks.check(
        "a reader without company view still lists the companies, with no own flag or roles",
        total(&plain) == Some(all as u64)
            && plain["result"].as_array().is_some_and(|rows| {
                rows.iter()
                    .all(|row| row.get("own").is_none() && row.get("relationships").is_none())
            }),
        &plain["result"][0],
    );
    for input in [json!({"own": true}), json!({"relationship": "vendor"})] {
        let refused = ask(db, &staff, input.clone()).await;
        checks.check(
            "and may not filter by either",
            refused.is_err(),
            (input, refused.map(|value| total(&value))),
        );
    }
    let hidden = page(
        db,
        &pages,
        &staff,
        &[("own", "own"), ("relationship", "vendor")],
    )
    .await?;
    checks.check(
        "their page offers no filter and no column, and an old link's filters are dropped",
        !hidden.contains("companies-own-filter")
            && !hidden.contains("companies-relationship-filter")
            && !hidden.contains("Own company"),
        (),
    );
    checks.check(
        "their page still lists every company",
        hidden.contains(&format!("of {all}")) || hidden.contains(&thousands(all)),
        thousands(all),
    );
    let staff_fields = registry
        .read(
            db,
            &staff,
            "base.grid.view.fields",
            &json!({"page": "companies"}),
        )
        .await?;
    let staff_has_relationship = staff_fields["result"]["columns"]
        .as_array()
        .is_some_and(|cols| cols.iter().any(|col| col["spec"] == "relationship"));
    checks.check(
        "base.grid.view.fields hides the relationship column without company view",
        !staff_has_relationship,
        &staff_fields["result"]["columns"],
    );
    let manager_fields = registry
        .read(
            db,
            &manager,
            "base.grid.view.fields",
            &json!({"page": "companies"}),
        )
        .await?;
    let manager_has_relationship = manager_fields["result"]["columns"]
        .as_array()
        .is_some_and(|cols| cols.iter().any(|col| col["spec"] == "relationship"));
    checks.check(
        "base.grid.view.fields offers the relationship column with company view",
        manager_has_relationship,
        &manager_fields["result"]["columns"],
    );
    sql.execute(
        "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=3 AND capability='admin.company.view'",
        &[&tenant],
    )
    .await?;

    println!("== tenant-setup scope stays bounded to own companies");
    sql.execute(
        "INSERT INTO companies(id,tenant_id,name,code,status) VALUES(5000001,2,'Tenant Two Partner','ownvs_t2_partner','active')",
        &[],
    )
    .await?;
    let operator = login(db, &app, "admin@example.test").await?;
    let authentication = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let setup = {
        let conn = db.get().await?;
        authentication
            .for_tenant_setup(&**conn, &operator, 2)
            .await?
    };
    let setup_list = bilibi_company::list(client, &setup, &read(None, "")).await?;
    checks.check(
        "setup_operator list returns only the tenant's own companies",
        setup_list.total == 1 && setup_list.rows.iter().all(|row| row.id == 100),
        (
            setup_list.total,
            setup_list.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        ),
    );
    let setup_other = bilibi_company::list(client, &setup, &read(Some(false), "")).await?;
    checks.check(
        "setup_operator list with own=false never discloses partner companies",
        setup_other.total == 0 && setup_other.rows.is_empty(),
        setup_other.total,
    );
    let setup_role = bilibi_company::list(client, &setup, &read(None, "customer")).await;
    checks.check(
        "setup_operator list refuses a relationship filter",
        setup_role.is_err(),
        setup_role.map(|p| p.total),
    );
    let setup_agent = ask(db, &setup, json!({"page_size": 25})).await?;
    checks.check(
        "core.company.list omits relationships for setup_operator and returns only own companies",
        total(&setup_agent) == Some(1)
            && setup_agent["result"].as_array().is_some_and(|rows| {
                rows.len() == 1
                    && rows[0]["id"] == 100
                    && rows[0]["own"] == true
                    && rows[0].get("relationships").is_none()
            }),
        &setup_agent["result"],
    );
    let setup_page = page(db, &pages, &setup, &[]).await?;
    checks.check(
        "setup_operator page lists only own companies, offers Own filter and hides Relationship filter",
        setup_page.contains("Private other-tenant company")
            && !setup_page.contains("Tenant Two Partner")
            && setup_page.contains("companies-own-filter")
            && !setup_page.contains("companies-relationship-filter"),
        (),
    );
    let viewer_setup = {
        let conn = db.get().await?;
        authentication
            .for_tenant_setup(&**conn, &viewer, 2)
            .await?
    };
    let viewer_setup_list = bilibi_company::list(client, &viewer_setup, &read(None, "")).await;
    checks.check(
        "a setup scope without admin.tenancy.tenant.setup.manage is refused on list",
        viewer_setup_list.is_err(),
        viewer_setup_list.map(|p| p.total),
    );
    let viewer_setup_page = page(db, &pages, &viewer_setup, &[]).await;
    checks.check(
        "a setup scope without admin.tenancy.tenant.setup.manage is refused on the page",
        viewer_setup_page.is_err(),
        viewer_setup_page.is_ok(),
    );

    println!("== the page");
    let html = page(db, &pages, &manager, &[]).await?;
    checks.check(
        "the toolbar offers Own companies and Relationship",
        html.contains("companies-own-filter") && html.contains("companies-relationship-filter"),
        (),
    );
    checks.check(
        "the Relationship column is on by default",
        html.contains("Relationship"),
        (),
    );
    let html = page(db, &pages, &manager, &[("own", "own")]).await?;
    checks.check(
        "an own-companies link opens on the own companies",
        html.contains("Own company") && html.contains(&format!("of {}", own.len())),
        (),
    );
    let html = page(db, &pages, &manager, &[("relationship", "customer")]).await?;
    checks.check(
        "a relationship link opens on its customers",
        html.contains(&format!("of {customers}")) || html.contains(&thousands(customers as i64)),
        (),
    );
    let ignored_aliases = page_body(
        db,
        &pages,
        &manager,
        &[("own_filter", "own"), ("relationship_filter", "customer")],
    )
    .await?;
    checks.check(
        "own_filter and relationship_filter URL aliases are ignored",
        (ignored_aliases.html.contains(&format!("of {all}"))
            || ignored_aliases.html.contains(&thousands(all)))
            && !ignored_aliases.query.contains_key("own")
            && !ignored_aliases.query.contains_key("relationship"),
        &ignored_aliases.query,
    );
    let mut live = mount(db, &pages, &manager, &[]).await?;
    let live_own = live
        .update(LiveRequest {
            db,
            scope: &manager,
            credential: "",
            input: LiveInput::Event(&json!({
                "type": "filters",
                "filters[own_filter]": "own"
            })),
        })
        .await?;
    checks.check(
        "live filters[own_filter] narrows the list to own companies",
        live_own.html.contains("Own company")
            && live_own.html.contains(&format!("of {}", own.len()))
            && live_own.query.get("own").map(String::as_str) == Some("own"),
        &live_own.query,
    );
    let live_rel = live
        .update(LiveRequest {
            db,
            scope: &manager,
            credential: "",
            input: LiveInput::Event(&json!({
                "type": "filters",
                "filters[own_filter]": "",
                "filters[relationship_filter]": "customer"
            })),
        })
        .await?;
    checks.check(
        "live filters[relationship_filter] narrows the list to customers",
        (live_rel.html.contains(&format!("of {customers}"))
            || live_rel.html.contains(&thousands(customers as i64)))
            && !live_rel.query.contains_key("own")
            && live_rel.query.get("relationship").map(String::as_str) == Some("customer"),
        &live_rel.query,
    );
    let long_role = "r".repeat(80);
    let long_param = page_body(db, &pages, &manager, &[("relationship", &long_role)]).await?;
    checks.check(
        "an overlong relationship query param falls back cleanly instead of failing",
        (long_param.html.contains(&format!("of {all}"))
            || long_param.html.contains(&thousands(all)))
            && !long_param.query.contains_key("relationship"),
        &long_param.query,
    );
    let unknown_param = page_body(db, &pages, &manager, &[("relationship", "nonesuch")]).await?;
    checks.check(
        "an unknown relationship query param drops cleanly so select and table stay in sync",
        (unknown_param.html.contains(&format!("of {all}"))
            || unknown_param.html.contains(&thousands(all)))
            && !unknown_param.query.contains_key("relationship"),
        &unknown_param.query,
    );
    let live_long_rel = live
        .update(LiveRequest {
            db,
            scope: &manager,
            credential: "",
            input: LiveInput::Event(&json!({
                "type": "filters",
                "filters[relationship_filter]": long_role
            })),
        })
        .await?;
    checks.check(
        "an overlong live filters[relationship_filter] drops cleanly",
        (live_long_rel.html.contains(&format!("of {all}"))
            || live_long_rel.html.contains(&thousands(all)))
            && !live_long_rel.query.contains_key("relationship"),
        &live_long_rel.query,
    );

    println!("{} check(s) failed", checks.failed);
    if checks.failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// What a viewer gets from the list: every company, and every current vendor.
async fn viewer_sees(
    db: &mut Db,
    registry: &Registry,
    viewer: &Scope,
) -> Result<(u64, u64), Error> {
    let all = registry
        .read(db, viewer, "core.company.list", &json!({"page_size": 1}))
        .await?;
    let vendors = registry
        .read(
            db,
            viewer,
            "core.company.list",
            &json!({"relationship": "vendor", "page_size": 1}),
        )
        .await?;
    Ok((total(&all).unwrap_or(0), total(&vendors).unwrap_or(0)))
}
