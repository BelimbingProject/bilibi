//! Saving a role's permissions changes only what the person ticked or
//! unticked, proved through the live role page on a disposable database. Each
//! save posts exactly what the rendered form holds, as a browser does.
use bilibi_agent_api::{
    page::PageContracts,
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_authz::grants::Grants;
use bilibi_database::{page_write, Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
/// A role's stored permissions, each with its reach.
type Stored = BTreeMap<String, String>;

const PAGE_SERVICE: &str = "base/authz.pages";
const UPDATE: &str = "base.authz_agent.role.update";
/// Sam Staff, who may change roles but holds only some permissions.
const EDITOR: i64 = 3;

/// Held by the editor on all records, so the picker offers them.
const OFFERED: &str = "admin.company.view";
const OFFERED_TEAM: &str = "core.activity.all.view";
const OFFERED_UNUSED: &str = "admin.company.list";
const OFFERED_LATER: &str = "admin.company.update";
/// The editor holds this one on their own records only.
const HELD_NARROWLY: &str = "core.activity.all.manage";
/// The editor does not hold this one.
const NOT_HELD: &str = "admin.audit.log.list";
/// Granted by a module that is no longer installed.
const RETIRED: &str = "retired.module.view";

/// Prints every check and remembers whether one failed, so one run shows all.
#[derive(Default)]
struct Checks(usize);
impl Checks {
    fn check(&mut self, label: &str, ok: bool) {
        println!("{label}: {}", if ok { "ok" } else { "FAILED" });
        self.0 += usize::from(!ok);
    }
    fn same(&mut self, label: &str, stored: &Stored, expected: &Stored) {
        self.check(label, stored == expected);
        if stored != expected {
            println!("  stored   {stored:?}\n  expected {expected:?}");
        }
    }
}

struct Identity(Scope);
impl PlanAuthority for Identity {
    fn verify<'a>(&'a self, _tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.0.clone(),
                credential_binding: "role-permissions-walkthrough".into(),
            })
        })
    }
}

/// The permission form as the browser holds it: its ticks and the other
/// values it posts.
#[derive(Clone)]
struct Form {
    offered: BTreeSet<String>,
    ticked: BTreeSet<String>,
    hidden: BTreeMap<String, String>,
}
impl Form {
    fn read(html: &str) -> Outcome<Self> {
        let form = html
            .split_once("id=\"role-permissions-form\"")
            .and_then(|(_, rest)| rest.split_once("</form>"))
            .ok_or("the page has no permission form")?
            .0;
        let mut read = Self {
            offered: BTreeSet::new(),
            ticked: BTreeSet::new(),
            hidden: BTreeMap::new(),
        };
        for input in form.split("<input ").skip(1) {
            let tag = input.split_once('>').map_or(input, |(tag, _)| tag);
            let value = |name: &str| {
                tag.split_once(&format!("{name}=\""))
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(value, _)| value.to_owned())
                    .unwrap_or_default()
            };
            match value("type").as_str() {
                "checkbox" => {
                    read.offered.insert(value("value"));
                    if tag.contains(" checked") {
                        read.ticked.insert(value("value"));
                    }
                }
                "hidden" if !value("name").ends_with("[]") => {
                    read.hidden.insert(value("name"), value("value"));
                }
                _ => {}
            }
        }
        Ok(read)
    }
    fn post(&self, event: &str) -> Value {
        let mut value = json!({"type": event, "capability_keys[]": [""]});
        let keys = self.ticked.iter().map(|key| json!(key));
        if let Some(posted) = value["capability_keys[]"].as_array_mut() {
            posted.extend(keys);
        }
        for (name, held) in &self.hidden {
            value[name] = json!(held);
        }
        value
    }
}

struct Browser<'a> {
    pages: &'a PageService<Scope, Error>,
    contracts: &'a PageContracts,
    scope: &'a Scope,
    token: &'a str,
}
impl Browser<'_> {
    /// Opens the role page, as a new visit does.
    async fn open(
        &self,
        db: &mut Db,
        role: i64,
    ) -> Outcome<(Box<dyn LiveState<Scope, Error>>, Form)> {
        let path: HashMap<String, String> = [("id".to_owned(), role.to_string())].into();
        let mut page = self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation: "role",
                scope: Some(self.scope),
                path: &path,
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("missing role page")?;
        let body = page
            .update(LiveRequest {
                db,
                scope: self.scope,
                credential: self.token,
                input: LiveInput::Refresh,
            })
            .await?;
        db.release();
        Ok((page, Form::read(&body.html)?))
    }
    async fn send(
        &self,
        db: &mut Db,
        page: &mut dyn LiveState<Scope, Error>,
        value: Value,
    ) -> Outcome<LiveBody> {
        let name = value["type"].as_str().ok_or("an event needs a type")?;
        let body = page_write::during(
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
        .await?;
        db.release();
        if let Some((_, message)) = &body.notice {
            println!("  page says: {message}");
        }
        Ok(body)
    }
}

async fn stored(db: &Db, role: i64) -> Outcome<Stored> {
    Ok(db
        .get()
        .await?
        .query(
            "SELECT capability,reach FROM role_capabilities WHERE role_id=$1",
            &[&role],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// Puts the role's permissions back to the starting set.
async fn arrange(db: &Db, role: i64, permissions: &Stored) -> Outcome {
    let client = db.get().await?;
    client
        .execute("DELETE FROM role_capabilities WHERE role_id=$1", &[&role])
        .await?;
    for (key, reach) in permissions {
        grant(db, role, key, reach).await?;
    }
    Ok(())
}

async fn grant(db: &Db, role: i64, key: &str, reach: &str) -> Outcome {
    db.get()
        .await?
        .execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability,reach) VALUES(1,$1,$2,$3)",
            &[&role, &key, &reach],
        )
        .await?;
    Ok(())
}

/// Sets the reach of one of the editor's own allows.
async fn hold(db: &Db, key: &str, reach: &str) -> Outcome {
    db.get()
        .await?
        .execute(
            "UPDATE principal_capabilities SET reach=$3 WHERE user_id=$1 AND capability=$2",
            &[&EDITOR, &key, &reach],
        )
        .await?;
    Ok(())
}

/// Whether the editor may change roles.
async fn may_update(db: &Db, allowed: bool) -> Outcome {
    db.get()
        .await?
        .execute(
            "UPDATE principal_capabilities SET is_allowed=$2 WHERE user_id=$1 AND capability='admin.authz.role.update'",
            &[&EDITOR, &allowed],
        )
        .await?;
    Ok(())
}

/// Every account's own allows and denies, which a role save never touches.
async fn direct(db: &Db) -> Outcome<Vec<(i64, String, bool, String)>> {
    Ok(db
        .get()
        .await?
        .query(
            "SELECT user_id,capability,is_allowed,reach FROM principal_capabilities ORDER BY 1,2",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_ROLE_PERMISSIONS").as_deref() != Ok("yes") {
        return Err(
            "Use a disposable migrated database and set BILIBI_DISPOSABLE_ROLE_PERMISSIONS=yes"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    let app = bilibi_web::App::new(&pool, "https://role-permissions.localhost")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(&mut db)
        .await?;
    let role: i64 = {
        let client = db.get().await?;
        for (key, reach) in [
            ("admin.authz.role.list", "all"),
            ("admin.authz.role.view", "all"),
            ("admin.authz.role.update", "all"),
            (OFFERED, "all"),
            (OFFERED_TEAM, "all"),
            (OFFERED_UNUSED, "all"),
            (OFFERED_LATER, "all"),
            (HELD_NARROWLY, "own"),
        ] {
            client
                .execute(
                    "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES(1,$1,$2,true,$3)",
                    &[&EDITOR, &key, &reach],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,$1,$2,false)",
                &[&EDITOR, &NOT_HELD],
            )
            .await?;
        client
            .query_one(
                "INSERT INTO roles(tenant_id,name,code) VALUES(1,'Page role','page_role') RETURNING id",
                &[],
            )
            .await?
            .get(0)
    };
    db.release();
    let login = app
        .user
        .login(
            &mut db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let editor = app.security.guard(&db, &login.token).await?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>(PAGE_SERVICE)?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let browser = Browser {
        pages: &pages,
        contracts: &contracts,
        scope: &editor,
        token: &login.token,
    };
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let identity = Identity(editor.clone());
    let start: Stored = [
        (OFFERED, "all"),
        (OFFERED_TEAM, "team"),
        (HELD_NARROWLY, "team"),
        (NOT_HELD, "all"),
        (RETIRED, "all"),
    ]
    .map(|(key, reach)| (key.to_owned(), reach.to_owned()))
    .into();
    let accounts = direct(&db).await?;
    let mut checks = Checks::default();

    println!("== The picker offers the permissions the editor holds on all records");
    arrange(&db, role, &start).await?;
    let (mut page, form) = browser.open(&mut db, role).await?;
    checks.check(
        "offered permissions are in the picker and the rest are not",
        [OFFERED, OFFERED_TEAM, OFFERED_UNUSED]
            .iter()
            .all(|key| form.offered.contains(*key))
            && [HELD_NARROWLY, NOT_HELD, RETIRED]
                .iter()
                .all(|key| !form.offered.contains(*key)),
    );

    println!("== Saving without a change");
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    checks.same(
        "a save without a change keeps every permission and its reach",
        &stored(&db, role).await?,
        &start,
    );

    println!("== Ticking one permission");
    arrange(&db, role, &start).await?;
    let (mut page, mut form) = browser.open(&mut db, role).await?;
    form.ticked.insert(OFFERED_UNUSED.into());
    let body = browser
        .send(&mut db, &mut *page, form.post("role-permissions-change"))
        .await?;
    let form = Form::read(&body.html)?;
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.insert(OFFERED_UNUSED.into(), "all".into());
    checks.same(
        "a tick adds that permission and keeps the rest",
        &stored(&db, role).await?,
        &expected,
    );

    println!("== Unticking one permission");
    arrange(&db, role, &start).await?;
    let (mut page, mut form) = browser.open(&mut db, role).await?;
    form.ticked.remove(OFFERED);
    let body = browser
        .send(&mut db, &mut *page, form.post("role-permissions-change"))
        .await?;
    let form = Form::read(&body.html)?;
    let body = browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.remove(OFFERED);
    checks.same(
        "an untick removes that permission and keeps the rest",
        &stored(&db, role).await?,
        &expected,
    );

    println!("== Saving again from the same open page");
    let mut form = Form::read(&body.html)?;
    form.ticked.insert(OFFERED.into());
    form.ticked.remove(OFFERED_TEAM);
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.remove(OFFERED_TEAM);
    checks.same(
        "a second save applies its own ticks to what the first one left",
        &stored(&db, role).await?,
        &expected,
    );

    println!("== Someone else changes the role while the form is open");
    arrange(&db, role, &start).await?;
    let (mut page, mut form) = browser.open(&mut db, role).await?;
    grant(&db, role, OFFERED_LATER, "all").await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM role_capabilities WHERE role_id=$1 AND capability=$2",
            &[&role, &OFFERED_TEAM],
        )
        .await?;
    form.ticked.insert(OFFERED_UNUSED.into());
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.remove(OFFERED_TEAM);
    expected.insert(OFFERED_LATER.into(), "all".into());
    expected.insert(OFFERED_UNUSED.into(), "all".into());
    checks.same(
        "the other person's changes stay beside this one",
        &stored(&db, role).await?,
        &expected,
    );

    println!("== The editor loses a permission while the form is open");
    arrange(&db, role, &start).await?;
    let (mut page, mut form) = browser.open(&mut db, role).await?;
    form.ticked.insert(OFFERED_UNUSED.into());
    let body = browser
        .send(&mut db, &mut *page, form.post("role-permissions-change"))
        .await?;
    let form = Form::read(&body.html)?;
    hold(&db, OFFERED_TEAM, "own").await?;
    let body = browser
        .send(&mut db, &mut *page, form.post("role-permissions-change"))
        .await?;
    let form = Form::read(&body.html)?;
    checks.check(
        "the picker stops offering it",
        !form.offered.contains(OFFERED_TEAM),
    );
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.insert(OFFERED_UNUSED.into(), "all".into());
    checks.same(
        "it stays on the role at its reach beside the new tick",
        &stored(&db, role).await?,
        &expected,
    );
    hold(&db, OFFERED_TEAM, "all").await?;

    println!("== The editor may not change roles for a moment");
    arrange(&db, role, &start).await?;
    let (mut page, mut form) = browser.open(&mut db, role).await?;
    form.ticked.insert(OFFERED_UNUSED.into());
    form.ticked.remove(OFFERED);
    may_update(&db, false).await?;
    browser
        .send(&mut db, &mut *page, form.post("save-role-permissions"))
        .await?;
    checks.same(
        "the save is refused and changes nothing",
        &stored(&db, role).await?,
        &start,
    );
    may_update(&db, true).await?;
    let body = browser
        .send(&mut db, &mut *page, json!({"type": "grid"}))
        .await?;
    let redrawn = Form::read(&body.html)?;
    checks.check(
        "the same page keeps their ticks and unticks",
        redrawn.ticked == form.ticked,
    );
    browser
        .send(&mut db, &mut *page, redrawn.post("save-role-permissions"))
        .await?;
    let mut expected = start.clone();
    expected.remove(OFFERED);
    expected.insert(OFFERED_UNUSED.into(), "all".into());
    checks.same(
        "saving again applies them",
        &stored(&db, role).await?,
        &expected,
    );

    println!("== A permission the editor may not give");
    arrange(&db, role, &start).await?;
    let refused = [NOT_HELD, HELD_NARROWLY, "another.unknown.view"];
    db.get()
        .await?
        .execute(
            "DELETE FROM role_capabilities WHERE role_id=$1 AND capability=ANY($2)",
            &[&role, &refused.as_slice()],
        )
        .await?;
    let before = stored(&db, role).await?;
    for key in refused {
        let (mut page, mut form) = browser.open(&mut db, role).await?;
        form.ticked.insert(key.into());
        browser
            .send(&mut db, &mut *page, form.post("save-role-permissions"))
            .await?;
        checks.same(
            &format!("posting {key}, which the picker does not offer, is refused"),
            &stored(&db, role).await?,
            &before,
        );
    }

    println!("== The same contract from AI Connect");
    arrange(&db, role, &start).await?;
    let mut listed: Vec<&str> = start.keys().map(String::as_str).collect();
    listed.push(OFFERED_UNUSED);
    let operation = |capabilities: &[&str]| {
        [PlannedOperation {
            key: UPDATE.into(),
            input: json!({"role_id": role, "capabilities": capabilities}),
        }]
    };
    let operations = operation(&listed);
    let review = plans.preview(&mut db, &identity, &operations).await?;
    let shown = &review["results"][0]["preview"]["result"];
    checks.check(
        "a complete list may name what the role already holds",
        review["valid"] == true
            && shown["capabilities_added"] == json!([OFFERED_UNUSED])
            && shown["capabilities_removed"] == json!([]),
    );
    if review["valid"] == true {
        plans
            .commit(&mut db, &editor, &identity, &operations)
            .await?;
    }
    let mut expected = start.clone();
    expected.insert(OFFERED_UNUSED.into(), "all".into());
    checks.same(
        "the listed permissions are kept at their reach",
        &stored(&db, role).await?,
        &expected,
    );
    listed.push("another.unknown.view");
    checks.check(
        "a permission that is neither installed nor held by the role is refused",
        plans
            .preview(&mut db, &identity, &operation(&listed))
            .await?["valid"]
            == false,
    );

    checks.check(
        "no account's own allows or denies changed",
        direct(&db).await? == accounts,
    );
    if checks.0 > 0 {
        return Err(format!("{} checks failed", checks.0).into());
    }
    println!("A role save changes only what was ticked or unticked.");
    Ok(())
}
