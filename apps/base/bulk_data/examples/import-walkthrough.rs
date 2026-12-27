//! Manual walkthrough of CSV import (issue 133) against an explicitly
//! supplied disposable DB. No test harness or assertions; it prints outcomes
//! to inspect. Files arrive through the facade the Imports page calls; every
//! other write goes through the reviewed-plan service as an agent calls it,
//! and rows are written by a real Queue executor in this process.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_bulk_data::{BulkData, Pass, Run, SERVICE};
use bilibi_database::Db;
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, os::unix::fs::DirBuilderExt, time::Duration};
use tokio::{sync::watch, task::JoinHandle};
use tokio_postgres::Transaction;

#[path = "support/discovered_import.rs"]
mod discovered_import;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

struct Person<'a> {
    plans: &'a Plans,
    registry: &'a Registry,
    bulk: &'a BulkData,
    browser: Browser<'a>,
    scope: Scope,
}
impl Person<'_> {
    /// Preview, then commit, one reviewed write.
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, String> {
        let ops = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let plan = self
            .plans
            .preview(db, &self.browser, &ops)
            .await
            .map_err(|error| error.to_string())?;
        if plan["valid"] != json!(true) {
            return Err(plan["results"][0]["error"].to_string());
        }
        self.plans
            .commit(db, &self.scope, &self.browser, &ops)
            .await
            .map(|result| result["results"][0]["result"]["result"].clone())
            .map_err(|error| error.to_string())
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, String> {
        self.registry
            .read(db, &self.scope, key, &input)
            .await
            .map(|out| out["result"].clone())
            .map_err(|error| error.to_string())
    }
    async fn upload(
        &self,
        db: &mut Db,
        kind: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<i64, String> {
        match self.bulk.upload(db, &self.scope, kind, name, bytes).await {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(why)) => Err(why),
            Err(error) => Err(error.to_string()),
        }
    }
    async fn run(&self, db: &mut Db, id: i64) -> Run {
        let client = db.get().await.expect("database");
        let run = self
            .bulk
            .run(&**client, &self.scope, id)
            .await
            .expect("run");
        db.release();
        run
    }
    /// Waits until no job works on the run.
    async fn settle(&self, db: &mut Db, id: i64) -> Run {
        for _ in 0..1200 {
            let run = self.run(db, id).await;
            if !run.state.working() || run.stopped {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("run {id} did not settle");
    }
    async fn pass(&self, db: &mut Db, key: &str, id: i64, mapping: &Value) -> Result<Run, String> {
        let version = self.run(db, id).await.version;
        self.write(
            db,
            key,
            json!({"run_id": id, "version": version, "mapping": mapping}),
        )
        .await?;
        Ok(self.settle(db, id).await)
    }
    async fn errors(&self, db: &mut Db, id: i64, pass: &str, limit: usize) {
        let rows = self
            .read(
                db,
                "base.bulk_data.import.rows",
                json!({"run_id": id, "pass": pass, "outcome": "error", "page_size": 100}),
            )
            .await
            .unwrap_or_default();
        for row in rows.as_array().into_iter().flatten().take(limit) {
            println!(
                "    row {:>4}: {}",
                row["row"],
                row["message"].as_str().unwrap_or("")
            );
        }
    }
}

fn show(label: &str, result: Result<Value, String>) {
    match result {
        Ok(value) => println!("{label}: ok {}", summary(&value)),
        Err(error) => println!("{label}: refused — {error}"),
    }
}
fn summary(value: &Value) -> String {
    match value.get("state") {
        Some(state) => format!("state {state}, version {}", value["version"]),
        None => value.to_string(),
    }
}
fn counts(label: &str, run: &Run) {
    let (preview, real) = (run.preview, run.run);
    println!(
        "{label}: {} — check: {} create, {} update, {} skip, {} error; import: {} create, {} update, {} skip, {} error",
        if run.stopped { "stopped" } else { run.state.as_str() },
        preview.create, preview.update, preview.skip, preview.error,
        real.create, real.update, real.skip, real.error
    );
}
fn csv(header: &str, rows: impl IntoIterator<Item = String>) -> Vec<u8> {
    let mut text = format!("{header}\r\n");
    for row in rows {
        text.push_str(&row);
        text.push_str("\r\n");
    }
    text.into_bytes()
}

async fn detail(
    pages: &PageService<Scope, bilibi_database::Error>,
    db: &mut Db,
    scope: &Scope,
    id: i64,
    (name, value): (&str, &str),
) -> Result<String, Failure> {
    Ok(pages
        .0
        .render(PageRequest {
            db,
            operation: "detail",
            scope: Some(scope),
            path: &HashMap::from([("id".to_owned(), id.to_string())]),
            query: &HashMap::from([(name.to_owned(), value.to_owned())]),
            body: &[],
            framed: false,
        })
        .await?
        .html)
}
/// Each row once, by its own id; its cells carry longer ids.
fn rows_shown(html: &str) -> i64 {
    html.split("id=\"import-row-")
        .skip(1)
        .filter(|rest| {
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            digits > 0 && rest[digits..].starts_with('"')
        })
        .count() as i64
}

fn start(
    pool: &bilibi_database_pool::Pool,
    app: &bilibi_web::App,
    lease: i32,
) -> Result<(watch::Sender<bool>, JoinHandle<()>), Failure> {
    let executor = Executor::from_services(
        &app.services,
        pool,
        Config {
            concurrency: 4,
            poll_interval: Duration::from_millis(100),
            lease_seconds: lease,
            max_runtime: Duration::from_secs(600),
        },
    )?;
    let (stop, receiver) = watch::channel(false);
    let handle = tokio::spawn(async move {
        let _ = executor.run(receiver).await;
    });
    Ok((stop, handle))
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_BULK_DATA_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_BULK_DATA_DEMO=disposable and a disposable DATABASE_URL".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let bulk = app.services.get::<BulkData>(SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let mut sessions = Vec::new();
    for email in [
        "manager@example.test",
        "viewer@example.test",
        "manager@other.example.test",
    ] {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        sessions.push((
            login.token.clone(),
            app.security.guard(db, &login.token).await?,
        ));
    }
    let person = |index: usize| Person {
        plans: &plans,
        registry: &registry,
        bulk: &bulk,
        browser: Browser {
            app: &app,
            token: &sessions[index].0,
        },
        scope: sessions[index].1.clone(),
    };
    let (admin, viewer, other) = (person(0), person(1), person(2));
    let company = admin
        .scope
        .current_company()
        .ok_or("the manager has no current workplace")?
        .get();
    println!("the manager files under workplace {company}");
    let sql = bilibi_walkthrough_fixture::checking().await?;
    // An unseeded database names no private document folder: keep the
    // uploads under this directory, as a local checkout's seed would.
    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO NOTHING", &[&json!(root)]).await?;

    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let administrator = app.security.guard(db, &login.token).await?;
    let restricted =
        discovered_import::queue_restricted_company(&admin, &administrator, db, &sql).await?;
    let (mut stop, mut worker) = start(&pool, &app, 30)?;
    discovered_import::check_restricted_company(&admin, db, &sql, restricted).await?;
    discovered_import::walk(&admin, db, &sql).await?;
    let administrator = Person {
        plans: &plans,
        registry: &registry,
        bulk: &bulk,
        browser: Browser {
            app: &app,
            token: &login.token,
        },
        scope: administrator,
    };
    discovered_import::structured(&admin, &administrator, db, &sql).await?;
    discovered_import::contracts(&admin, &viewer, &administrator, db, &sql).await?;

    println!("\n== record types the manager may import");
    let types = admin.read(db, "base.bulk_data.types", json!({})).await?;
    for kind in types.as_array().into_iter().flatten() {
        let fields: Vec<String> = kind["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                format!(
                    "{}{}",
                    f["name"].as_str().unwrap_or(""),
                    if f["required"] == json!(true) {
                        "*"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        println!(
            "  {} ({}): {} — matched on {}",
            kind["label"].as_str().unwrap_or(""),
            kind["key"].as_str().unwrap_or(""),
            fields.join(", "),
            kind["matches"]
        );
    }
    println!(
        "viewer: {:?}",
        viewer
            .read(db, "base.bulk_data.types", json!({}))
            .await
            .map(|types| types.as_array().map_or(0, Vec::len))
    );

    println!("\n== files refused at upload");
    let header = "Ref,Full name,Kind,E-mail,Phone";
    let latin1: Vec<u8> = b"Ref,Full name\r\n1,Ren\xe9\r\n".to_vec();
    for (label, bytes) in [
        ("Latin-1 text", latin1),
        ("a PNG", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec()),
        ("only a header", csv(header, [])),
        ("a repeated column", csv("Name,name", ["a,b".into()])),
        ("a row wider than the header", csv("Name", ["a,b".into()])),
        ("an unclosed quote", csv("Name", ["\"open".into()])),
    ] {
        println!(
            "  {label}: {:?}",
            admin
                .upload(db, "core/person.contacts", "bad.csv", &bytes)
                .await
        );
    }
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('bulk_data.import_max_rows',0,'global',0,'50',false),('bulk_data.import_max_bytes',0,'global',0,'2048',false)", &[]).await?;
    println!(
        "  60 rows over a 50-row limit: {:?}",
        admin
            .upload(
                db,
                "core/person.contacts",
                "long.csv",
                &csv("Name", (0..60).map(|n| format!("n{n}")))
            )
            .await
    );
    println!(
        "  3 KB over a 2 KB limit: {:?}",
        admin
            .upload(
                db,
                "core/person.contacts",
                "big.csv",
                &csv("Name", (0..30).map(|n| format!("name number {n:0>80}")))
            )
            .await
    );
    sql.execute("DELETE FROM base_settings WHERE tenant_id=0 AND key IN ('bulk_data.import_max_rows','bulk_data.import_max_bytes')", &[]).await?;
    println!(
        "  viewer, without the capability: {:?}",
        viewer
            .upload(
                db,
                "core/person.contacts",
                "x.csv",
                &csv(header, ["1,A,human,,".into()])
            )
            .await
    );

    println!("\n== 1,000 contacts: a byte-order mark, a few bad rows, one existing contact");
    show("an existing contact", admin.write(db, "core.person.create", json!({"name": "Existing Contact", "kind": "human", "email": "existing@import.test"})).await);
    let rows = (1..=1000).map(|n| match n {
        17 => format!("C{n},Bad Email {n},human,not-an-email,"),
        42 => format!("C{n},,human,missing.name.{n}@import.test,"),
        99 => format!("C{n},Robot {n},robot,robot.{n}@import.test,"),
        123 => format!("C{n},\"=HYPERLINK(\"\"http://evil.test\"\")\",,formula.{n}@import.test,"),
        500 => format!("C{n},\"Existing, Renamed\",human,existing@import.test,"),
        n => format!(
            "C{n},Import Person {n},{},import.{n}@import.test,+60 3-{n:04}",
            if n % 10 == 0 { "Agent" } else { "Human" }
        ),
    });
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend(csv(header, rows));
    let first = admin
        .upload(db, "core/person.contacts", "contacts.csv", &bytes)
        .await?;
    let run = admin.run(db, first).await;
    println!(
        "uploaded run {first}: {} rows, columns {:?}, state {}",
        run.row_count,
        run.header,
        run.state.as_str()
    );
    let mapping = json!({"fields": [
        {"field": "name", "column": "Full name"}, {"field": "kind", "column": "Kind"},
        {"field": "email", "column": "E-mail"}, {"field": "phone", "column": "Phone"}
    ], "source_key": "Ref", "duplicates": "skip"});
    show("a mapping naming a missing column", admin.write(db, "base.bulk_data.import.preview", json!({"run_id": first, "version": run.version, "mapping": {"fields": [{"field": "name", "column": "Nope"}, {"field": "kind", "value": "human"}]}})).await);
    show("a mapping leaving the required name out", admin.write(db, "base.bulk_data.import.preview", json!({"run_id": first, "version": run.version, "mapping": {"fields": [{"field": "kind", "column": "Kind"}]}})).await);
    show("save the mapping as \"CRM contacts\"", admin.write(db, "base.bulk_data.mapping.save", json!({"record_type": "core/person.contacts", "name": "CRM contacts", "mapping": mapping})).await);

    println!("\n-- the dry run");
    let before: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND email LIKE '%@import.test'",
            &[],
        )
        .await?
        .get(0);
    let checked = admin
        .pass(db, "base.bulk_data.import.preview", first, &mapping)
        .await?;
    counts("checked", &checked);
    admin.errors(db, first, "preview", 10).await;
    let after: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND email LIKE '%@import.test'",
            &[],
        )
        .await?
        .get(0);
    println!("contacts at @import.test before and after the check: {before} and {after}");

    println!("\n-- the real run");
    let imported = admin
        .pass(db, "base.bulk_data.import.start", first, &mapping)
        .await?;
    counts("imported", &imported);
    admin.errors(db, first, "run", 10).await;
    let created: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND email LIKE 'import.%@import.test'",
            &[],
        )
        .await?
        .get(0);
    println!(
        "contacts the run created: {created}; rows recorded: {}",
        sql.query_one(
            "SELECT count(*) FROM base_bulk_data_rows WHERE run_id=$1 AND pass='run'",
            &[&first]
        )
        .await?
        .get::<_, i64>(0)
    );
    let notice = sql.query_opt("SELECT title, body, url FROM notifications WHERE tenant_id=1 AND user_id=$1 ORDER BY id DESC LIMIT 1", &[&admin.scope.user()]).await?;
    if let Some(notice) = notice {
        println!(
            "notice: {} — {} ({})",
            notice.get::<_, String>(0),
            notice.get::<_, String>(1),
            notice.get::<_, Option<String>>(2).unwrap_or_default()
        );
    }
    let (name, file, _) = bulk.failed_rows(db, &admin.scope, first, Pass::Run).await?;
    let text = String::from_utf8(file)?;
    println!(
        "{name}: {} lines, byte-order mark {}",
        text.lines().count(),
        text.starts_with('\u{FEFF}')
    );
    for line in text.lines() {
        println!("    {line}");
    }
    println!(
        "trace {}: audit rows by kind",
        imported.trace_id.clone().unwrap_or_default()
    );
    for row in sql.query("SELECT auditable_type, count(*) FROM base_audit_mutations WHERE trace_id=$1 GROUP BY 1 ORDER BY 1", &[&imported.trace_id]).await? {
        println!("    {:<28} {}", row.get::<_, String>(0), row.get::<_, i64>(1));
    }

    println!("\n== the saved mapping is offered for a second file with the same header");
    let second = admin
        .upload(
            db,
            "core/person.contacts",
            "contacts-2.csv",
            &csv(
                header,
                [
                    "D1,Existing Again,human,existing@import.test,".into(),
                    "D2,Twice Matched,human,import.1@import.test,+60 3-0002".into(),
                    "D3,New From Second,human,second.3@import.test,".into(),
                ],
            ),
        )
        .await?;
    let offered = admin
        .read(db, "base.bulk_data.import.get", json!({"run_id": second}))
        .await?;
    println!("offered: {}", offered["saved_mappings"]);
    let saved = admin
        .read(
            db,
            "base.bulk_data.mapping.list",
            json!({"record_type": "core/person.contacts"}),
        )
        .await?;
    let reused = saved[0]["mapping"].clone();
    for policy in ["skip", "update", "create"] {
        let mut mapping = reused.clone();
        mapping["duplicates"] = json!(policy);
        admin
            .pass(db, "base.bulk_data.import.preview", second, &mapping)
            .await?;
        println!("duplicates = {policy}:");
        let rows = admin
            .read(
                db,
                "base.bulk_data.import.rows",
                json!({"run_id": second, "pass": "preview"}),
            )
            .await?;
        for row in rows.as_array().into_iter().flatten() {
            println!(
                "    row {} {:<6} {}",
                row["row"],
                row["outcome"].as_str().unwrap_or(""),
                row["message"].as_str().unwrap_or("")
            );
        }
    }
    let mut update = reused.clone();
    update["duplicates"] = json!("update");
    counts(
        "imported with update",
        &admin
            .pass(db, "base.bulk_data.import.start", second, &update)
            .await?,
    );
    println!("existing contact now: {:?}", sql.query_one("SELECT name, version FROM persons WHERE tenant_id=1 AND email='existing@import.test' ORDER BY id LIMIT 1", &[]).await.map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)))?);

    println!(
        "\n== parent then child: affiliations find their contacts by the contacts import's Ref"
    );
    let children = admin
        .upload(
            db,
            "core/affiliation.affiliations",
            "affiliations.csv",
            &csv(
                "Person ref,Role,Email",
                [
                    "C1,Buyer,".into(),
                    "C2,Planner,".into(),
                    "C17,Unknown,".into(),
                    "C9999,Missing,".into(),
                    ",By email,import.3@import.test".into(),
                ],
            ),
        )
        .await?;
    let child = json!({"fields": [
        {"field": "person_id", "column": "Person ref", "parent_run": first},
        {"field": "organisation_id", "value": company.to_string()},
        {"field": "title", "column": "Role"}
    ]});
    let version = admin.run(db, children).await.version;
    show("a parent that is not one of the person's completed contacts imports", admin.write(db, "base.bulk_data.import.preview", json!({"run_id": children, "version": version, "mapping": {"fields": [{"field": "person_id", "column": "Person ref", "parent_run": children}, {"field": "organisation_id", "value": company.to_string()}]}})).await);
    counts(
        "affiliations",
        &admin
            .pass(db, "base.bulk_data.import.start", children, &child)
            .await?,
    );
    for row in admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": children}),
        )
        .await?
        .as_array()
        .into_iter()
        .flatten()
    {
        println!(
            "    row {} {:<6} record {} {}",
            row["row"],
            row["outcome"].as_str().unwrap_or(""),
            row["record_id"],
            row["message"].as_str().unwrap_or("")
        );
    }

    println!("\n== a skipped duplicate keeps no source key, so a child import finds one row");
    let repeated = admin
        .upload(
            db,
            "core/person.contacts",
            "repeated.csv",
            &csv(
                header,
                [
                    "K1,Keyed Person,human,keyed@import.test,".into(),
                    "K1,Keyed Again,human,keyed@import.test,".into(),
                ],
            ),
        )
        .await?;
    counts(
        "repeated contacts",
        &admin
            .pass(db, "base.bulk_data.import.start", repeated, &mapping)
            .await?,
    );
    let rows = admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": repeated, "pass": "run"}),
        )
        .await?;
    let keys: Vec<&str> = rows
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["source_key"].as_str())
        .collect();
    if keys != ["K1"] {
        return Err(format!("only the imported row may keep its source key, got {keys:?}").into());
    }
    let keyed_child = admin
        .upload(
            db,
            "core/affiliation.affiliations",
            "keyed-child.csv",
            &csv("Person ref,Role", ["K1,Buyer".into()]),
        )
        .await?;
    let finished = admin
        .pass(
            db,
            "base.bulk_data.import.start",
            keyed_child,
            &json!({"fields": [
                {"field": "person_id", "column": "Person ref", "parent_run": repeated},
                {"field": "organisation_id", "value": company.to_string()},
                {"field": "title", "column": "Role"}
            ]}),
        )
        .await?;
    counts("a child of the skipped key", &finished);
    if finished.run.create != 1 {
        return Err("the child row must find exactly one parent row".into());
    }

    println!("\n== a re-import skipped for existing contacts keeps its source key");
    let reimport = admin
        .upload(
            db,
            "core/person.contacts",
            "reimport.csv",
            &csv(header, ["K1,Keyed Person,human,keyed@import.test,".into()]),
        )
        .await?;
    counts(
        "re-imported contacts",
        &admin
            .pass(db, "base.bulk_data.import.start", reimport, &mapping)
            .await?,
    );
    let reimport_child = admin
        .upload(
            db,
            "core/affiliation.affiliations",
            "reimport-child.csv",
            &csv("Person ref,Role", ["K1,Advisor".into()]),
        )
        .await?;
    let finished = admin
        .pass(
            db,
            "base.bulk_data.import.start",
            reimport_child,
            &json!({"fields": [
                {"field": "person_id", "column": "Person ref", "parent_run": reimport},
                {"field": "organisation_id", "value": company.to_string()},
                {"field": "title", "column": "Role"}
            ]}),
        )
        .await?;
    counts("a child of the re-import", &finished);
    if finished.run.create != 1 {
        return Err("a child of a skipped re-import must find its parent row".into());
    }

    let by_email = admin
        .upload(
            db,
            "core/affiliation.affiliations",
            "by-email.csv",
            &csv(
                "Email,Role",
                [
                    "import.3@import.test,Looked up".into(),
                    "nobody@import.test,Nobody".into(),
                ],
            ),
        )
        .await?;
    counts("affiliations by email", &admin.pass(db, "base.bulk_data.import.start", by_email, &json!({"fields": [{"field": "person_id", "column": "Email"}, {"field": "organisation_id", "value": company.to_string()}, {"field": "title", "column": "Role"}]})).await?);
    admin.errors(db, by_email, "run", 5).await;
    show(
        "an exact-lookup company",
        admin
            .write(
                db,
                "core.company.create",
                json!({"name": "Exact Lookup Sdn Bhd", "registration_number": "2024999888"}),
            )
            .await,
    );
    for (label, value) in [
        ("by company name", "Exact Lookup Sdn Bhd"),
        ("by registration number", "2024999888"),
        ("by a company that does not exist", "Nowhere Holdings"),
    ] {
        let run = admin
            .upload(
                db,
                "core/affiliation.affiliations",
                "by-company.csv",
                &csv("Email,Company", [format!("import.3@import.test,{value}")]),
            )
            .await?;
        let finished = admin
            .pass(
                db,
                "base.bulk_data.import.start",
                run,
                &json!({"fields": [
                    {"field": "person_id", "column": "Email"},
                    {"field": "company", "column": "Company"}
                ]}),
            )
            .await?;
        counts(label, &finished);
        admin.errors(db, run, "run", 2).await;
        let expected = i64::from(value.starts_with("Nowhere"));
        if finished.run.create != 1 - expected || finished.run.error != expected {
            return Err(format!("{label} did not create one affiliation, or refuse one").into());
        }
    }

    println!("\n== a contacts file with a company column creates the affiliation too");
    let employed = admin
        .upload(
            db,
            "core/person.contacts",
            "employed.csv",
            &csv(
                "Contact Name,Company Name",
                [
                    "Employed Person,EXACT LOOKUP SDN. BHD.".into(),
                    "Free Person,".into(),
                    "Unlinked Person,Nowhere Holdings".into(),
                ],
            ),
        )
        .await?;
    let employed_run = admin
        .pass(
            db,
            "base.bulk_data.import.start",
            employed,
            &json!({"fields": [
                {"field": "name", "column": "Contact Name"},
                {"field": "company", "column": "Company Name"}
            ]}),
        )
        .await?;
    counts("contacts with a company", &employed_run);
    admin.errors(db, employed, "run", 5).await;
    let linked: i64 = sql
        .query_one(
            "SELECT count(*) FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id WHERE a.tenant_id=1 AND p.name='Employed Person'",
            &[],
        )
        .await?
        .get(0);
    if employed_run.run.create != 2 || employed_run.run.error != 1 || linked != 1 {
        return Err(
            "contacts must link the found company, keep a blank one and refuse a missing one"
                .into(),
        );
    }

    println!("\n== likely duplicate companies are skipped, in the dry run and the run");
    let twins = admin
        .upload(
            db,
            "core.company.create",
            "twins.csv",
            &csv(
                "Company Name,Reg No",
                [
                    "Tan & Sons Hardware Sdn Bhd,".into(),
                    "TAN & SONS HARDWARE SDN. BHD.,".into(),
                    "Exact lookup Sendirian Berhad,".into(),
                    "Another Name,2024-999-888".into(),
                ],
            ),
        )
        .await?;
    let twin_mapping = json!({"fields": [
        {"field": "name", "column": "Company Name"},
        {"field": "registration_number", "column": "Reg No"}
    ]});
    for action in [
        "base.bulk_data.import.preview",
        "base.bulk_data.import.start",
    ] {
        let finished = admin.pass(db, action, twins, &twin_mapping).await?;
        counts(action, &finished);
        let pass = if action.ends_with("preview") {
            finished.preview
        } else {
            finished.run
        };
        if pass.create != 1 || pass.skip != 3 {
            return Err(format!("{action} must create one company and skip three").into());
        }
    }

    println!("\n== a grant revoked mid-run refuses the remaining rows");
    let revoked = admin
        .upload(
            db,
            "core/person.contacts",
            "revoked.csv",
            &csv(
                header,
                (1..=400)
                    .map(|n| format!("R{n},Revoked Person {n},human,revoked.{n}@import.test,")),
            ),
        )
        .await?;
    let version = admin.run(db, revoked).await.version;
    admin
        .write(
            db,
            "base.bulk_data.import.start",
            json!({"run_id": revoked, "version": version, "mapping": mapping}),
        )
        .await?;
    while admin.run(db, revoked).await.progress() < 60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sql.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,$1,'admin.person.import',false)", &[&admin.scope.user()]).await?;
    let run = admin.settle(db, revoked).await;
    counts("revoked mid-run", &run);
    admin.errors(db, revoked, "run", 2).await;
    sql.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=$1 AND capability='admin.person.import'", &[&admin.scope.user()]).await?;

    println!("\n== losing the import capability itself stops the job");
    let stopped = admin
        .upload(
            db,
            "core/person.contacts",
            "stopped.csv",
            &csv(
                header,
                (1..=400)
                    .map(|n| format!("S{n},Stopped Person {n},human,stopped.{n}@import.test,")),
            ),
        )
        .await?;
    let version = admin.run(db, stopped).await.version;
    admin
        .write(
            db,
            "base.bulk_data.import.start",
            json!({"run_id": stopped, "version": version, "mapping": mapping}),
        )
        .await?;
    while admin.run(db, stopped).await.progress() < 60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sql.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,$1,'admin.import.create',false)", &[&admin.scope.user()]).await?;
    let run = admin.settle(db, stopped).await;
    counts("after admin.import.create was denied", &run);
    println!(
        "    rows written before it stopped: {} of {}",
        run.progress(),
        run.row_count
    );
    sql.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=$1 AND capability='admin.import.create'", &[&admin.scope.user()]).await?;
    show(
        "cancel the stopped run",
        admin
            .write(
                db,
                "base.bulk_data.import.cancel",
                json!({"run_id": stopped, "version": run.version}),
            )
            .await,
    );

    println!("\n== a worker stopped mid-run: the next one finishes without writing a row twice");
    let restarted = admin
        .upload(
            db,
            "core/person.contacts",
            "restart.csv",
            &csv(
                header,
                (1..=600)
                    .map(|n| format!("W{n},Restart Person {n},human,restart.{n}@import.test,")),
            ),
        )
        .await?;
    let version = admin.run(db, restarted).await.version;
    admin
        .write(
            db,
            "base.bulk_data.import.start",
            json!({"run_id": restarted, "version": version, "mapping": mapping}),
        )
        .await?;
    while admin.run(db, restarted).await.progress() < 150 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = stop.send(true);
    worker.await?;
    let at = admin.run(db, restarted).await.progress();
    println!("worker stopped after {at} rows; starting another after the lease expires");
    tokio::time::sleep(Duration::from_secs(31)).await;
    (stop, worker) = start(&pool, &app, 30)?;
    let run = admin.settle(db, restarted).await;
    counts("restarted", &run);
    let twice: i64 = sql.query_one("SELECT count(*) FROM (SELECT email FROM persons WHERE tenant_id=1 AND email LIKE 'restart.%' GROUP BY email HAVING count(*)>1) twice", &[]).await?.get(0);
    let written: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND email LIKE 'restart.%'",
            &[],
        )
        .await?
        .get(0);
    println!("contacts written {written}, emails written twice {twice}");

    println!("\n== tenants and people stay apart");
    println!(
        "another tenant reads run {first}: {:?}",
        other
            .read(db, "base.bulk_data.import.get", json!({"run_id": first}))
            .await
            .map(|_| "visible")
    );
    println!(
        "another tenant checks run {first}: {:?}",
        other
            .write(
                db,
                "base.bulk_data.import.preview",
                json!({"run_id": first, "version": 1, "mapping": mapping})
            )
            .await
            .map(|_| "accepted")
    );
    println!(
        "the viewer lists imports: {:?}",
        viewer
            .read(db, "base.bulk_data.import.list", json!({}))
            .await
            .map(|runs| runs.as_array().map_or(0, Vec::len))
    );
    show("another tenant's contact", other.write(db, "core.person.create", json!({"name": "Other Tenant Contact", "kind": "human", "email": "shared@import.test"})).await);
    let shared = admin
        .upload(
            db,
            "core/person.contacts",
            "shared.csv",
            &csv(header, ["X1,Shared Email,human,shared@import.test,".into()]),
        )
        .await?;
    let run = admin
        .pass(db, "base.bulk_data.import.preview", shared, &mapping)
        .await?;
    counts("a row whose email only another tenant has", &run);

    println!("\n== a file Bilibi exported imports back as it was");
    // An export writes '+60… so a spreadsheet does not run it; the import
    // drops that apostrophe again (an apostrophe before other text stays).
    let round = admin
        .upload(
            db,
            "core/person.contacts",
            "round-trip.csv",
            &csv(
                header,
                [
                    "R1,Round Trip,human,round.trip@import.test,'+60 12-345 6789".into(),
                    "R2,O'Brien,human,obrien@import.test,".into(),
                ],
            ),
        )
        .await?;
    let run = admin
        .pass(db, "base.bulk_data.import.start", round, &mapping)
        .await?;
    counts("the round-trip file", &run);
    for row in sql
        .query(
            "SELECT name, coalesce(phone, '') FROM persons WHERE email IN ('round.trip@import.test','obrien@import.test') ORDER BY email DESC",
            &[],
        )
        .await?
    {
        println!(
            "  {} — phone {:?}",
            row.get::<_, String>(0),
            row.get::<_, String>(1)
        );
    }

    println!("\n== undo removes only untouched records the import created");
    let undo_run = admin
        .upload(
            db,
            "core/person.contacts",
            "undo.csv",
            &csv(
                header,
                [
                    "U1,Undo One,human,undo.one@import.test,".into(),
                    "U2,Undo Two,human,undo.two@import.test,".into(),
                    "U3,Undo Three,human,undo.three@import.test,".into(),
                ],
            ),
        )
        .await
        .map_err(|error| format!("undo scenario upload: {error}"))?;
    let imported = admin
        .pass(db, "base.bulk_data.import.start", undo_run, &mapping)
        .await
        .map_err(|error| format!("undo scenario import: {error}"))?;
    let changed = sql
        .query_one(
            "SELECT id,version FROM persons WHERE tenant_id=1 AND email='undo.two@import.test'",
            &[],
        )
        .await
        .map_err(|error| format!("undo scenario edit: {error}"))?;
    admin
        .write(db,
            "core.person.update",
            json!({
                "person_id": changed.get::<_, i64>(0),
                "version": changed.get::<_, i64>(1),
                "identity": {"name":"Undo Two, edited", "kind":"human", "email":"undo.two@import.test"}
            }),
        )
        .await
        .map_err(|error| format!("undo scenario edit: {error}"))?;
    admin
        .write(
            db,
            "base.bulk_data.import.undo",
            json!({"run_id":undo_run,"version":imported.version}),
        )
        .await
        .map_err(|error| format!("undo scenario start: {error}"))?;
    let undone = admin.settle(db, undo_run).await;
    println!(
        "undo: state {}, {} removed, {} edited, {} other errors",
        undone.state.as_str(),
        undone.undo.removed,
        undone.undo.edited,
        undone.undo.error
    );
    let left: Vec<String> = sql
        .query(
            "SELECT email FROM persons WHERE tenant_id=1 AND email LIKE 'undo.%@import.test' ORDER BY email",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let listed = admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":undo_run,"pass":"run","undo":"left","page_size":100}),
        )
        .await?;
    println!("records left: {left:?}; listed undo refusals: {listed}");
    if undone.state != bilibi_bulk_data::RunState::Undone
        || undone.undo.removed != 2
        || undone.undo.edited != 1
        || undone.undo.error != 0
        || left != ["undo.two@import.test"]
        || listed.as_array().is_none_or(|rows| rows.len() != 1)
    {
        return Err("import undo removed or reported the wrong records".into());
    }

    let expired = admin
        .upload(
            db,
            "core/person.contacts",
            "expired-undo.csv",
            &csv(
                header,
                ["E1,Expired Undo,human,expired.undo@import.test,".into()],
            ),
        )
        .await?;
    let expired_run = admin
        .pass(db, "base.bulk_data.import.start", expired, &mapping)
        .await?;
    sql.execute(
        "UPDATE base_bulk_data_runs SET finished_at=clock_timestamp()-interval '8 days' WHERE tenant_id=1 AND id=$1",
        &[&expired],
    )
    .await?;
    let refused = admin
        .write(
            db,
            "base.bulk_data.import.undo",
            json!({"run_id":expired,"version":expired_run.version}),
        )
        .await;
    println!("expired undo: {refused:?}");
    if refused.is_ok() {
        return Err("an import was undone after the configured period".into());
    }

    println!("\n== a check cancelled and started again: the first job records nothing more");
    // Issue 600: the first check's job is still working through the file
    // when the check is cancelled and started again with another mapping.
    // It must stop, not record rows planned with the mapping it began with.
    let again = admin
        .upload(
            db,
            "core/person.contacts",
            "again.csv",
            &csv(
                header,
                (1..=1000).map(|n| format!("G{n},Again Person {n},human,again.{n}@import.test,")),
            ),
        )
        .await?;
    let version = admin.run(db, again).await.version;
    admin
        .write(
            db,
            "base.bulk_data.import.preview",
            json!({"run_id": again, "version": version, "mapping": mapping}),
        )
        .await?;
    while admin.run(db, again).await.progress() < 50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let version = admin.run(db, again).await.version;
    admin
        .write(
            db,
            "base.bulk_data.import.cancel",
            json!({"run_id": again, "version": version}),
        )
        .await?;
    // Every row of the second mapping fails: its email is the name column.
    let failing = json!({"fields": [
        {"field": "name", "column": "Full name"}, {"field": "kind", "column": "Kind"},
        {"field": "email", "column": "Full name"}
    ], "duplicates": "skip"});
    let run = admin
        .pass(db, "base.bulk_data.import.preview", again, &failing)
        .await?;
    counts("checked again with a mapping whose every row fails", &run);
    if run.preview.error != i64::from(run.row_count) || run.preview.create != 0 {
        return Err("the cancelled check's job recorded rows into the new check".into());
    }

    // A page number past the end, as a stale link or Back would bring, shows
    // the last page of the check's rows.
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/bulk_data.pages")?;
    let html = detail(&pages, db, &admin.scope, again, ("page", "99")).await?;
    let shown = rows_shown(&html);
    let checked = run.preview.error;
    let expected = (checked - 1) % 25 + 1;
    // A full last page has as many rows as any other, so the last row proves
    // it is the last.
    let last = html.contains(&format!("id=\"import-row-{checked}\""));
    println!(
        "/imports/{{id}}?page=99 shows {shown} of {checked} checked rows (expected {expected}), row {checked} shown: {last}"
    );
    if checked == 0 || shown != expected || !last {
        return Err("the import's rows did not move to the last page".into());
    }

    // Choosing the import step before any import used to hide the results with
    // the filter that switches back to the check.
    let html = detail(&pages, db, &admin.scope, again, ("pass", "run")).await?;
    let shown = rows_shown(&html);
    let filter = html.contains("id=\"import-results-pass\"");
    println!(
        "/imports/{{id}}?pass=run before any import shows {shown} rows, filter shown: {filter}"
    );
    if run.run.done() != 0 || shown != 0 || !filter {
        return Err("choosing the import step before any import lost the filter".into());
    }

    let _ = stop.send(true);
    worker.await?;
    Ok(())
}
