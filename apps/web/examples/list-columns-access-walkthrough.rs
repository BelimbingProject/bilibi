//! What the table tab offers a reader follows what that reader may see, on
//! the render that decides it.
//!
//! It mounts real pages on a disposable database and reads what each table
//! offers and shows: a tenant's setup page offers facts of its own rows and no
//! linked record, also when the browser asks for one it was not offered; a
//! list shown under another permission offers its records' columns only to a
//! reader who may view those records; and a column whose permission is taken
//! away leaves the table on the next render, heading and values together.
//!
//! ```sh
//! BILIBI_LIST_COLUMNS_DEMO=disposable DATABASE_URL=... \
//!   cargo run -p bilibi-web --example list-columns-access-walkthrough --locked
//! ```
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;
type Live = Box<dyn LiveState<Scope, Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

/// The reader whose permissions this walkthrough changes.
const VIEWER: i64 = 2;
/// The fixture's business facts of tenant 2's company, none of which setup shows.
const PRIVATE: [&str; 3] = ["private@example.test", "private phone", "987654321"];

#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}
impl Checks {
    fn check(&mut self, label: &str, ok: bool) {
        println!("  [{}] {label}", if ok { "ok" } else { "FAILED" });
        if !ok {
            self.failed.push(label.to_owned());
        }
    }
}

/// Whether the table tab has a switch for the column.
fn offers(html: &str, table: &str, column: &str) -> bool {
    html.contains(&format!("id=\"{table}-show-{column}\""))
}
/// The table tab's linked columns, as the browser reads them; empty without any.
fn linked<'a>(html: &'a str, table: &str) -> &'a str {
    html.split_once(&format!("id=\"{table}-linked\""))
        .and_then(|(_, rest)| rest.split_once("data-choices=\""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map_or("", |(choices, _)| choices)
}
/// Whether a table on the page draws the column now.
fn draws(html: &str, spec: &str) -> bool {
    html.contains(&format!("data-header=\"{spec}\""))
}

async fn mount(
    app: &bilibi_web::App,
    db: &mut Db,
    scope: &Scope,
    (service, operation): (&str, &'static str),
    path: &[(&str, &str)],
) -> AnyResult<Live> {
    let path: HashMap<String, String> = path
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let query = HashMap::new();
    let pages = app.services.get::<PageService<Scope, Error>>(service)?;
    let live = pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?;
    Ok(live.ok_or("the page did not mount")?)
}

/// One render of a mounted page: after `event`, or a plain refresh.
async fn render(
    live: &mut Live,
    db: &mut Db,
    scope: &Scope,
    event: Option<Value>,
) -> AnyResult<String> {
    let input = event.as_ref().map_or(LiveInput::Refresh, LiveInput::Event);
    Ok(live
        .update(LiveRequest {
            db,
            scope,
            credential: "walkthrough",
            input,
        })
        .await?
        .html)
}

fn add(event: &str, spec: &str) -> Option<Value> {
    Some(json!({"type": event, "op": "add", "spec": spec}))
}

async fn allow(db: &Db, capability: &str, allowed: bool) -> AnyResult<()> {
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,$1,$2,$3) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed",
            &[&VIEWER, &capability, &allowed],
        )
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    if std::env::var("BILIBI_LIST_COLUMNS_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_LIST_COLUMNS_DEMO=disposable and DATABASE_URL to a disposable database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_module_registry::discover()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind,phone) VALUES(950,1,'columns_contact','Columns Contact','human','+60123456789'); \
             INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(951,2,'other_manager','Other Manager','human'); \
             UPDATE users SET person_id=951 WHERE tenant_id=2 AND id=5; \
             UPDATE roles SET company_id=100 WHERE tenant_id=2 AND id=5; \
             INSERT INTO core_agent_connections(tenant_id,user_id,agent_id,handle,person_id) VALUES(1,2,'columns-agent','columns',950);",
        )
        .await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35577")?;
    app.services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?
        .set_enforced(false);
    let mut checks = Checks::default();
    let password = bilibi_walkthrough_fixture::PASSWORD;

    println!("== 1. a tenant's setup page offers no linked record");
    let login = app.user.login(db, "admin@example.test", password).await?;
    let operator = app.security.guard(db, &login.token).await?;
    let mut setup = mount(
        &app,
        db,
        &operator,
        ("core/tenant.setup-pages", "tenant"),
        &[("id", "2")],
    )
    .await?;
    let first = render(&mut setup, db, &operator, None).await?;
    for (table, own) in [
        ("tenant-setup-owner", "email"),
        ("tenant-setup-members", "email"),
        ("tenant-setup-roles", "holders"),
        ("tenant-setup-companies", "tax_id"),
    ] {
        checks.check(
            &format!("{table} has its own columns and no linked ones"),
            offers(&first, table, own) && linked(&first, table).is_empty(),
        );
    }
    for (table, column) in [
        ("tenant-setup-members", "organisation_id"),
        ("tenant-setup-members", "person_id"),
        ("tenant-setup-members", "last_desk_id"),
        ("tenant-setup-roles", "company_id"),
        ("tenant-setup-companies", "email"),
        ("tenant-setup-companies", "phone"),
    ] {
        checks.check(
            &format!("{table} does not offer {column}"),
            !offers(&first, table, column),
        );
    }

    println!("== 2. setup ignores a column it did not offer");
    for (event, reference) in [
        ("owner_grid", "organisation_id"),
        ("members_grid", "organisation_id"),
        ("roles_grid", "company_id"),
    ] {
        for field in ["email", "phone", "revenue"] {
            let asked = format!("{reference}.{field}");
            let html = render(&mut setup, db, &operator, add(event, &asked)).await?;
            checks.check(
                &format!("{event} {asked} adds nothing"),
                !draws(&html, &asked) && !PRIVATE.iter().any(|value| html.contains(value)),
            );
        }
    }
    let html = render(&mut setup, db, &operator, add("companies_grid", "phone")).await?;
    checks.check(
        "companies_grid phone adds nothing",
        !draws(&html, "phone") && !PRIVATE.iter().any(|value| html.contains(value)),
    );

    println!("== 3. customer accounts offer account columns only with account access");
    let login = app.user.login(db, "viewer@example.test", password).await?;
    let viewer = app.security.guard(db, &login.token).await?;
    allow(db, "admin.portal.view", true).await?;
    allow(db, "admin.user.view", false).await?;
    allow(db, "admin.user.list", false).await?;
    let portal = ("core/portal.pages", "portal");
    let mut page = mount(&app, db, &viewer, portal, &[]).await?;
    let html = render(&mut page, db, &viewer, None).await?;
    checks.check(
        "without it, the page still lists accounts and offers nothing more",
        offers(&html, "customer-accounts", "email")
            && !offers(&html, "customer-accounts", "created_at")
            && linked(&html, "customer-accounts").is_empty(),
    );
    let html = render(&mut page, db, &viewer, add("accounts_grid", "created_at")).await?;
    checks.check(
        "a column it did not offer is ignored",
        !offers(&html, "customer-accounts", "created_at"),
    );
    allow(db, "admin.user.view", true).await?;
    let html = render(&mut page, db, &viewer, None).await?;
    checks.check(
        "with it, the account's columns are offered",
        offers(&html, "customer-accounts", "created_at"),
    );

    println!("== 4. a withdrawn permission takes its column away on the next render");
    // Invitations offer the company's columns, connections the person's.
    for (label, page, table, event, capability, spec) in [
        (
            "customer invitations",
            portal,
            "customer-invitations",
            "grid",
            "admin.company.list",
            "organisation_id.website",
        ),
        (
            "AI connections",
            ("core/agent.pages", "connections"),
            "agent-connections",
            "grid",
            "admin.person.list",
            "person_id.phone",
        ),
    ] {
        allow(db, capability, true).await?;
        let mut live = mount(&app, db, &viewer, page, &[]).await?;
        let offered = render(&mut live, db, &viewer, None).await?;
        checks.check(
            &format!("{label}: {spec} is offered"),
            linked(&offered, table).contains(spec),
        );
        let shown = render(&mut live, db, &viewer, add(event, spec)).await?;
        checks.check(
            &format!("{label}: the reader adds {spec}"),
            draws(&shown, spec),
        );
        allow(db, capability, false).await?;
        let gone = render(&mut live, db, &viewer, None).await?;
        checks.check(
            &format!("{label}: it is gone with the permission"),
            !draws(&gone, spec) && !linked(&gone, table).contains(spec),
        );
    }

    if checks.failed.is_empty() {
        println!("== every check passed");
        return Ok(());
    }
    Err(format!(
        "{} check(s) failed: {:?}",
        checks.failed.len(),
        checks.failed
    )
    .into())
}
