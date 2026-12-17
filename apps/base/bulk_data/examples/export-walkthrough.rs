//! Manual walkthrough of CSV export (issue 133), of a list's filters and of
//! ticked records, against an explicitly supplied disposable DB. No test
//! harness. It prints outcomes and checks the saved CSV access rules. Exports start
//! through the reviewed-plan service as an agent (or the Contacts page)
//! starts them, and a real Queue executor in this process makes the files.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_bulk_data::{BulkData, ExportRun, ExportState, SERVICE};
use bilibi_database::{Db, Error};
use bilibi_grid::{DerivedColumn, Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, os::unix::fs::DirBuilderExt, time::Duration};
use tokio::{sync::watch, task::JoinHandle};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const JOINED_CONTACTS: &str = "core/person.walkthrough_joined_contacts";
const JOINED_TABLE: &str = "walkthrough_joined_contacts";

static JOINED_GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[TableDecl::new(
        JOINED_TABLE,
        "Contacts with work email",
        "admin.person.list",
        Source::tenant(
            "SELECT p.id, (SELECT max(a.work_email) FROM person_affiliations a WHERE a.tenant_id=p.tenant_id AND a.person_id=p.id) AS work_email FROM persons p WHERE p.tenant_id=$1",
        )
        .reads(&["person_affiliations"])
        .derives(&[DerivedColumn::new(
            "work_email",
            "person_affiliations",
            "work_email",
        )]),
        "id",
        &[
            Field::new("id", "ID", FieldType::Integer).protected(),
            Field::new("work_email", "Work email", FieldType::String),
        ],
    )],
    links: &[],
};
bilibi_grid::contribute!(
    "core/person",
    "person.walkthrough_joined_grid",
    &JOINED_GRID
);
inventory::submit! {
    Contribution::new(
        bilibi_bulk_data::RECORD_TYPES,
        JOINED_CONTACTS,
        Provenance { module: "core/person", source: file!(), line: line!() },
        &bilibi_bulk_data::RecordType {
            label: "Contacts with work email",
            table: JOINED_TABLE,
            path: None,
            id: "id",
            import: None,
            export: Some(bilibi_bulk_data::Export {
                capability: "admin.person.export",
                list: "core.person.list",
            }),
            bulk_update: None,
        },
    )
}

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
    async fn export(&self, db: &mut Db, id: i64) -> Result<ExportRun, Error> {
        let client = db.get_mut().await?;
        self.bulk.export(client, &self.scope, id).await
    }
    /// Waits until the export's job has finished it.
    async fn settle(&self, db: &mut Db, id: i64) -> ExportRun {
        for _ in 0..600 {
            let run = self.export(db, id).await.expect("export");
            if run.state != ExportState::Running {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("export {id} did not settle");
    }
    /// Starts an export and waits for it; prints the outcome and the file.
    async fn exports(
        &self,
        db: &mut Db,
        label: &str,
        filter: Value,
        columns: &[&str],
    ) -> Option<i64> {
        let started = self
            .write(db,
                "base.bulk_data.export.start",
                json!({"record_type": "core/person.contacts", "filter": filter.to_string(), "columns": columns}),
            )
            .await;
        let id = match started {
            Ok(value) => value["id"].as_i64()?,
            Err(error) => {
                println!("{label}: refused — {error}");
                return None;
            }
        };
        let run = self.settle(db, id).await;
        println!(
            "{label}: export {id} {} rows={:?}{}",
            run.state.as_str(),
            run.row_count,
            run.error
                .as_deref()
                .map(|why| format!(" — {why}"))
                .unwrap_or_default()
        );
        if run.state == ExportState::Completed {
            match self.bulk.export_file(db, &self.scope, id).await {
                Ok((name, bytes)) => {
                    println!(
                        "  file {name}: {} bytes, starts with a byte-order mark: {}",
                        bytes.len(),
                        bytes.starts_with(b"\xEF\xBB\xBF")
                    );
                    let text = String::from_utf8_lossy(&bytes);
                    let lines: Vec<&str> = text.trim_start_matches('\u{FEFF}').lines().collect();
                    for line in lines.iter().take(6) {
                        println!("  | {line}");
                    }
                    if lines.len() > 6 {
                        println!("  | … {} more lines", lines.len() - 6);
                    }
                }
                Err(error) => println!("  file: refused — {error}"),
            }
        }
        Some(id)
    }
}

fn start(
    pool: &bilibi_database_pool::Pool,
    app: &bilibi_web::App,
) -> Result<(watch::Sender<bool>, JoinHandle<()>), Failure> {
    let executor = Executor::from_services(
        &app.services,
        pool,
        Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(100),
            lease_seconds: 30,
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
    // Tenant 2’s manager gets an explicit desk for the export.
    db.get()
        .await?
        .batch_execute(
            "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) VALUES(2,'other_manager','Other Manager','human') RETURNING id), u AS (UPDATE users SET person_id=p.id FROM p,user_identities i WHERE users.identity_id=i.id AND users.tenant_id=2 AND i.email='manager@other.example.test' RETURNING users.person_id) INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 2,person_id,100 FROM u ON CONFLICT DO NOTHING",
        )
        .await?;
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
    let (manager, viewer, other) = (person(0), person(1), person(2));
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO NOTHING", &[&json!(root)]).await?;
    // Contacts to export: five humans and an agent named "Exp …", one of
    // them retired, one whose name a spreadsheet would run as a formula, and
    // Alice working at Company 001; and another tenant's contact by the same
    // name.
    sql.batch_execute(
        "INSERT INTO persons(tenant_id,code,name,kind,email,phone) VALUES
           (1,'exp_alice','Exp Alice','human','alice@exp.test','+60 12-000 0001'),
           (1,'exp_bob','Exp Bob','human','bob@exp.test','+60 12-000 0002'),
           (1,'exp_carol','Exp Carol','human','carol@exp.test',NULL),
           (1,'exp_click','=HYPERLINK(\"http://evil.test\",\"Exp Click\")','human','click@exp.test',NULL),
           (1,'exp_agent','Exp Agent','agent',NULL,NULL),
           (2,'exp_other_tenant','Exp Other Tenant','human','other@exp.test',NULL);
         INSERT INTO persons(tenant_id,code,name,kind,email,retired_at) VALUES(1,'exp_retired','Exp Retired','human','retired@exp.test',now());
         INSERT INTO person_affiliations(tenant_id,person_id,organisation_id,work_email)
           SELECT 1,id,1,'alice@work.exp.test' FROM persons WHERE tenant_id=1 AND name='Exp Alice';",
    )
    .await?;
    let offered = manager.read(db, "base.bulk_data.types", json!({})).await?;
    if offered
        .as_array()
        .ok_or("types are not an array")?
        .iter()
        .any(|item| item["key"] == JOINED_CONTACTS)
    {
        return Err("export-only type was offered for import".into());
    }
    if bulk.upload(db, &manager.scope, JOINED_CONTACTS, "records.csv", b"name\nAlice\n").await.is_ok()
        || bulk.mappings(&**sql, &manager.scope, JOINED_CONTACTS, None).await.is_ok()
        || manager.write(db, "base.bulk_data.mapping.save", json!({"record_type": JOINED_CONTACTS, "name": "No import", "mapping": {"fields": []}})).await.is_ok()
    {
        return Err("export-only type accepted an import or mapping".into());
    }
    println!("export-only type is absent from import choices and rejects imports and mappings");
    let (stop, worker) = start(&pool, &app)?;

    println!("== the filtered rows and the shown columns");
    manager
        .exports(
            db,
            "humans named Exp, by name",
            json!({"search": "Exp", "kind": "human", "sort": "name"}),
            &["name", "email", "phone"],
        )
        .await;
    manager
        .exports(
            db,
            "every kind, retired too, two columns",
            json!({"search": "Exp", "include_retired": true}),
            &["email", "name"],
        )
        .await;
    manager
        .exports(
            db,
            "a column reached through a link",
            json!({"search": "Exp Alice"}),
            &["name", "work.company.name:list"],
        )
        .await;

    println!("\n== a field restriction invalidates linked and declared source files");
    let linked = manager
        .exports(
            db,
            "name and linked work email",
            json!({"search": "Exp Alice"}),
            &["name", "work.work_email:list"],
        )
        .await
        .ok_or("linked export was not started")?;
    let alice: String = sql
        .query_one(
            "SELECT id::text FROM persons WHERE tenant_id=1 AND name='Exp Alice'",
            &[],
        )
        .await?
        .get(0);
    let declared_input = json!({
        "record_type": JOINED_CONTACTS,
        "ids": [alice],
        "columns": ["work_email"]
    });
    let declared = manager
        .write(db, "base.bulk_data.export.start", declared_input.clone())
        .await?["id"]
        .as_i64()
        .ok_or("declared source export was not started")?;
    manager.settle(db, declared).await;
    for id in [linked, declared] {
        let (_, bytes) = bulk.export_file(db, &manager.scope, id).await?;
        if !std::str::from_utf8(&bytes)?.contains("alice@work.exp.test") {
            return Err(format!("export {id} did not contain Alice's work email").into());
        }
    }
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id,mode) VALUES(1,1,'person_affiliations','work_email','mask')",
        &[],
    )
    .await?;
    for id in [linked, declared] {
        let run = manager.export(db, id).await?;
        let file = bulk.export_file(db, &manager.scope, id).await;
        if run.downloadable || !matches!(file, Err(Error::Forbidden)) {
            return Err(
                format!("the work email restriction did not invalidate export {id}").into(),
            );
        }
        println!("work email restriction invalidated export {id}");
    }
    let masked = manager
        .exports(
            db,
            "name and masked linked work email",
            json!({"search": "Exp Alice"}),
            &["name", "work.work_email:list"],
        )
        .await
        .ok_or("linked export under mask was not started")?;
    bulk.export_file(db, &manager.scope, masked).await?;
    for mode in ["mask", "withhold"] {
        sql.execute(
            "UPDATE field_restrictions SET mode=$1 WHERE tenant_id=1 AND role_id=1 AND table_id='person_affiliations' AND field_id='work_email'",
            &[&mode],
        )
        .await?;
        let projection = bilibi_grid::project(
            db,
            &manager.scope,
            JOINED_TABLE,
            &[json!(alice.clone())],
            &["work_email"],
        )
        .await;
        if !matches!(
            projection,
            Err(bilibi_grid::QueryError::Column(
                _,
                bilibi_grid::column::ColumnError::UnknownSegment { .. }
            ))
        ) {
            return Err(format!(
                "the projection did not withhold the derived work email under {mode}"
            )
            .into());
        }
        let withheld = manager
            .write(db, "base.bulk_data.export.start", declared_input.clone())
            .await?["id"]
            .as_i64()
            .ok_or("restricted declared source export was not started")?;
        let run = manager.settle(db, withheld).await;
        if run.state != ExportState::Failed
            || run
                .error
                .as_deref()
                .is_none_or(|error| !error.contains("None of the shown columns can be read"))
        {
            return Err(format!(
                "the fresh declared source export did not withhold the work email under {mode}"
            )
            .into());
        }
    }
    if manager.export(db, masked).await?.downloadable
        || !matches!(
            bulk.export_file(db, &manager.scope, masked).await,
            Err(Error::Forbidden)
        )
    {
        return Err(
            "changing work email from mask to withhold did not invalidate the export".into(),
        );
    }
    let replacement = manager
        .exports(
            db,
            "new export after the linked work email restriction",
            json!({"search": "Exp Alice"}),
            &["name", "work.work_email:list"],
        )
        .await
        .ok_or("replacement linked export was not started")?;
    let (_, bytes) = bulk.export_file(db, &manager.scope, replacement).await?;
    let csv = std::str::from_utf8(&bytes)?;
    if !csv.lines().any(|line| line == "Exp Alice,") || csv.contains("alice@work.exp.test") {
        return Err("the replacement did not retain Alice with a blank work email".into());
    }
    sql.execute(
        "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='person_affiliations' AND field_id='work_email'",
        &[],
    )
    .await?;
    bulk.export_file(db, &manager.scope, declared).await?;
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id,mode) VALUES(1,1,'persons','work_email','withhold')",
        &[],
    )
    .await?;
    if manager.export(db, declared).await?.downloadable
        || !matches!(
            bulk.export_file(db, &manager.scope, declared).await,
            Err(Error::Forbidden)
        )
    {
        return Err(
            "the Contacts work email restriction did not invalidate the declared source export"
                .into(),
        );
    }
    sql.execute(
        "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='persons' AND field_id='work_email'",
        &[],
    )
    .await?;

    let searched = manager
        .exports(
            db,
            "name selected by work email",
            json!({"search": "alice@work.exp.test"}),
            &["name"],
        )
        .await
        .ok_or("work email search export was not started")?;
    let (_, bytes) = bulk.export_file(db, &manager.scope, searched).await?;
    if !std::str::from_utf8(&bytes)?
        .lines()
        .any(|line| line == "Exp Alice")
    {
        return Err("the work email search did not select Alice".into());
    }
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id,mode) VALUES(1,1,'person_affiliations','work_email','withhold')",
        &[],
    )
    .await?;
    if manager.export(db, searched).await?.downloadable
        || !matches!(
            bulk.export_file(db, &manager.scope, searched).await,
            Err(Error::Forbidden)
        )
    {
        return Err("the search field restriction did not invalidate the name-only export".into());
    }
    sql.execute(
        "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='person_affiliations' AND field_id='work_email'",
        &[],
    )
    .await?;

    println!("\n== ticked records only");
    let ticked: Vec<String> = sql
        .query(
            "SELECT id::text FROM persons WHERE name IN ('Exp Bob','Exp Alice','Exp Other Tenant') ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    match manager
        .write(db,
            "base.bulk_data.export.start",
            json!({"record_type": "core/person.contacts", "ids": ticked, "columns": ["name", "email"]}),
        )
        .await
    {
        Ok(value) => {
            let id = value["id"].as_i64().unwrap_or_default();
            let run = manager.settle(db, id).await;
            println!(
                "Alice, Bob and another tenant's contact ticked: export {id} {} rows={:?} selected={:?}",
                run.state.as_str(),
                run.row_count,
                run.selected
            );
            if let Ok((_, bytes)) = bulk.export_file(db, &manager.scope, id).await {
                for line in String::from_utf8_lossy(&bytes).trim_start_matches('\u{FEFF}').lines() {
                    println!("  | {line}");
                }
            }
        }
        Err(error) => println!("ticked export refused — {error}"),
    }
    println!(
        "ids with filters too: {:?}",
        manager
            .write(db,
                "base.bulk_data.export.start",
                json!({"record_type": "core/person.contacts", "ids": ["1"], "filter": "{\"search\":\"x\"}", "columns": ["name"]}),
            )
            .await
            .err()
    );

    println!("\n== a field restricted for the person comes out blank");
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id) VALUES(1,1,'persons','phone')",
        &[],
    )
    .await?;
    manager
        .exports(
            db,
            "phone withheld from the manager",
            json!({"search": "Exp", "kind": "human"}),
            &["name", "phone"],
        )
        .await;
    sql.execute(
        "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='persons' AND field_id='phone'",
        &[],
    )
    .await?;

    println!("\n== refused before it starts");
    manager
        .exports(
            db,
            "a column the list does not have",
            json!({}),
            &["name", "salary"],
        )
        .await;
    manager
        .exports(
            db,
            "a filter the list does not take",
            json!({"colour": "red"}),
            &["name"],
        )
        .await;
    manager
        .exports(db, "a page set by hand", json!({"page": 2}), &["name"])
        .await;
    viewer
        .exports(
            db,
            "the viewer, without the export capability",
            json!({}),
            &["name"],
        )
        .await;

    println!("\n== the row limit fails it in words, nothing cut off");
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('bulk_data.export_max_rows',0,'global',0,'2',false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value='2'", &[]).await?;
    manager
        .exports(
            db,
            "more rows than the limit of 2",
            json!({"search": "Exp"}),
            &["name"],
        )
        .await;
    sql.execute(
        "DELETE FROM base_settings WHERE key='bulk_data.export_max_rows'",
        &[],
    )
    .await?;

    println!("\n== a grant revoked before the job runs");
    let _ = stop.send(true);
    let _ = worker.await;
    let revoked = manager
        .write(db,
            "base.bulk_data.export.start",
            json!({"record_type": "core/person.contacts", "filter": json!({"search": "Exp"}).to_string(), "columns": ["name"]}),
        )
        .await?;
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.person.export'",
        &[],
    )
    .await?;
    let (stop, worker) = start(&pool, &app)?;
    let id = revoked["id"].as_i64().unwrap_or_default();
    let run = manager.settle(db, id).await;
    println!(
        "export {id} after the revoke: {} — {}",
        run.state.as_str(),
        run.error.unwrap_or_default()
    );
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.person.export')",
        &[],
    )
    .await?;

    println!("\n== another tenant");
    let first = manager
        .exports(
            db,
            "the manager again",
            json!({"search": "Exp Bob"}),
            &["name"],
        )
        .await
        .unwrap_or_default();
    match other.export(db, first).await {
        Ok(run) => println!("other tenant reads export {first}: {}", run.state.as_str()),
        Err(error) => println!("other tenant reads export {first}: refused — {error}"),
    }
    match bulk.export_file(db, &other.scope, first).await {
        Ok(_) => println!("other tenant downloads export {first}: ok"),
        Err(error) => println!("other tenant downloads export {first}: refused — {error}"),
    }
    println!(
        "other tenant's own export: {:?}",
        other
            .read(db, "base.bulk_data.export.get", json!({"export_id": first}),)
            .await
            .err()
    );

    println!("\n== a file made before what the person may see changed is refused");
    let made = manager
        .exports(
            db,
            "name and phone",
            json!({"search": "Exp Bob"}),
            &["name", "phone"],
        )
        .await
        .unwrap_or_default();
    let check = async |db: &mut Db, label: &'static str| {
        let (manager, bulk) = (&manager, &bulk);
        {
            let run = manager.export(db, made).await.expect("export");
            let file = bulk.export_file(db, &manager.scope, made).await;
            println!(
                "{label}: downloadable {} — download {}",
                run.downloadable,
                file.map_or_else(|error| format!("refused ({error})"), |_| "ok".into())
            );
        }
    };
    check(db, "as made").await;
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id) VALUES(1,1,'persons','phone')",
        &[],
    )
    .await?;
    check(db, "phone restricted since").await;
    manager
        .exports(
            db,
            "only the restricted phone",
            json!({"search": "Exp Bob"}),
            &["phone"],
        )
        .await;
    sql.execute(
        "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='persons' AND field_id='phone'",
        &[],
    )
    .await?;
    check(db, "restriction lifted").await;
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.person.export'",
        &[],
    )
    .await?;
    check(db, "export capability revoked").await;
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.person.export')",
        &[],
    )
    .await?;
    check(db, "granted again").await;

    println!("\n== a read refused after the Imports pages closed keeps its denial");
    // The page's route check passed before the revoke; each read decides
    // again in its own snapshot, and its denial must stay in the decision log.
    let denials = || {
        let (sql, user) = (&sql, manager.scope.user());
        async move {
            sql.query_one(
                "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=$1 AND capability='admin.export.view' AND NOT allowed AND reason='denied_missing_capability'",
                &[&user],
            )
            .await
            .map(|row| row.get::<_, i64>(0))
        }
    };
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.export.view'",
        &[],
    )
    .await?;
    let before = denials().await?;
    let read = manager.export(db, made).await.err();
    let one = denials().await?;
    let listed = {
        let client = db.get_mut().await?;
        bulk.exports(client, &manager.scope, 20).await.err()
    };
    let list = denials().await?;
    let file = bulk.export_file(db, &manager.scope, made).await.err();
    let download = denials().await?;
    println!(
        "export {made} read: {read:?}, denials recorded {}; exports list: {listed:?}, {}; download: {file:?}, {}",
        one - before,
        list - one,
        download - list
    );
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.export.view')",
        &[],
    )
    .await?;
    let refused = |error: &Option<Error>| matches!(error, Some(Error::Forbidden));
    if !(refused(&read) && refused(&listed) && refused(&file))
        || (one - before, list - one, download - list) != (1, 1, 1)
    {
        return Err("a refused export read did not leave exactly one denial each".into());
    }
    check(db, "Imports pages open again").await;

    println!("\n== expired files are purged before the next export");
    let stored = sql
        .query_one(
            "SELECT public_id, storage_root FROM base_artifacts WHERE owner_id='base.bulk_data' AND subject=$1",
            &[&format!("export:{made}")],
        )
        .await?;
    let path = std::path::Path::new(&stored.get::<_, String>(1)).join(stored.get::<_, String>(0));
    println!("file of export {made} on disk: {}", path.exists());
    sql.execute(
        "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond' WHERE public_id=$1",
        &[&stored.get::<_, String>(0)],
    )
    .await?;
    // The export carries its file's expiry, as Artifacts gave it.
    sql.execute(
        "UPDATE base_bulk_data_exports SET expires_at=clock_timestamp() WHERE id=$1",
        &[&made],
    )
    .await?;
    let removed = sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.import.view'",
        &[],
    ).await?;
    if removed != 1 {
        return Err("the export fixture must start with the Imports grant".into());
    }
    manager
        .exports(
            db,
            "the next export",
            json!({"search": "Exp Carol"}),
            &["name"],
        )
        .await;
    let purged: bool = sql
        .query_one(
            "SELECT purged_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
            &[&stored.get::<_, String>(0)],
        )
        .await?
        .get(0);
    println!(
        "expired file purged: {purged}; still on disk: {}",
        path.exists()
    );
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.import.view')",
        &[],
    ).await?;
    if !purged || path.exists() {
        return Err("the Exports grant alone did not purge the expired CSV".into());
    }
    check(db, "export of the expired file").await;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let listed = bulk
        .exports(&mut client, &manager.scope, 50)
        .await?
        .into_iter()
        .find(|run| run.id == made)
        .map(|run| (run.expired, run.downloadable));
    println!("the Imports list shows it (expired, downloadable): {listed:?}");

    println!("\n== a tenant that refuses the sweeper never starves another tenant's files");
    // Tenant 2 denies the sweeper its standing grant (what
    // `Grants::set_system(.., Some(false))` stores), and its expired file is
    // the oldest; batches of one file.
    let theirs = other
        .exports(
            db,
            "tenant 2's file",
            json!({"search": "Exp Other"}),
            &["name"],
        )
        .await
        .unwrap_or_default();
    let ours = manager
        .exports(
            db,
            "tenant 1's file",
            json!({"search": "Exp Bob"}),
            &["name"],
        )
        .await
        .unwrap_or_default();
    let file_of = |export: i64| {
        let sql = &sql;
        async move {
            sql.query_one(
                "SELECT public_id FROM base_artifacts WHERE owner_id='base.bulk_data' AND subject=$1",
                &[&format!("export:{export}")],
            )
            .await
            .map(|row| row.get::<_, String>(0))
        }
    };
    let (their_file, our_file) = (file_of(theirs).await?, file_of(ours).await?);
    sql.batch_execute(
        "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed) VALUES(2,'artifacts-sweeper','artifacts.document.purge',false) \
         ON CONFLICT (tenant_id,principal,capability) DO UPDATE SET is_allowed=false; \
         INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.purge_batch_size',0,'global',0,'1',false) \
         ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value='1'",
    )
    .await?;
    for public in [&their_file, &our_file] {
        sql.execute(
            "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond' WHERE public_id=$1",
            &[public],
        )
        .await?;
    }
    let artifacts = app
        .services
        .get::<bilibi_artifacts::Artifacts>("base/artifacts.store")?;
    for run in 1..=2 {
        let report = artifacts
            .sweep_expired(db, &bilibi_bulk_data::FILES)
            .await?;
        let state = |public: &String| {
            let (sql, public) = (&sql, public.clone());
            async move {
                sql.query_one(
                    "SELECT purged_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
                    &[&public],
                )
                .await
                .map(|row| row.get::<_, bool>(0))
            }
        };
        println!(
            "sweep run {run} (batch 1): {} purged, {} refused or failed; tenant 2's older file purged {}, tenant 1's file purged {}",
            report.purged.len(),
            report.failed.len(),
            state(&their_file).await?,
            state(&our_file).await?
        );
    }
    sql.batch_execute(
        "DELETE FROM authz_system_grants WHERE tenant_id=2 AND principal='artifacts-sweeper'; \
         DELETE FROM base_settings WHERE key='artifacts.purge_batch_size' AND scope_type='global'",
    )
    .await?;
    let report = artifacts
        .sweep_expired(db, &bilibi_bulk_data::FILES)
        .await?;
    println!(
        "tenant 2 allows the sweeper again: next run purged {}",
        report.purged.len()
    );

    println!("\n== the scheduled sweep purges expired files with no later export");
    let swept_export = manager
        .exports(
            db,
            "a file to expire",
            json!({"search": "Exp Carol"}),
            &["name"],
        )
        .await
        .unwrap_or_default();
    let stored = sql
        .query_one(
            "SELECT public_id, storage_root FROM base_artifacts WHERE owner_id='base.bulk_data' AND subject=$1",
            &[&format!("export:{swept_export}")],
        )
        .await?;
    let (public, root): (String, String) = (stored.get(0), stored.get(1));
    let path = std::path::Path::new(&root).join(&public);
    sql.execute(
        "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond' WHERE public_id=$1",
        &[&public],
    )
    .await?;
    // What the hourly `base/bulk_data-file-sweep` task runs, with no upload
    // or export in between.
    let artifacts = app
        .services
        .get::<bilibi_artifacts::Artifacts>("base/artifacts.store")?;
    let report = artifacts
        .sweep_expired(db, &bilibi_bulk_data::FILES)
        .await?;
    let purged: bool = sql
        .query_one(
            "SELECT purged_at IS NOT NULL FROM base_artifacts WHERE public_id=$1",
            &[&public],
        )
        .await?
        .get(0);
    println!(
        "sweep: {} purged, {} failed; this file purged {purged}, still on disk {}",
        report.purged.len(),
        report.failed.len(),
        path.exists()
    );
    for row in sql
        .query(
            "SELECT event, actor_type, coalesce(system_principal, '') FROM base_audit_actions WHERE event IN ('artifacts.delete','artifacts.purge') AND payload->>'artifact_id'=$1 ORDER BY id",
            &[&public],
        )
        .await?
    {
        println!(
            "  audit {} by {} {}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2)
        );
    }

    println!("\n== an export whose job ends before it runs is finished by the next one");
    let _ = stop.send(true);
    let _ = worker.await;
    let stranded = manager
        .write(db,
            "base.bulk_data.export.start",
            json!({"record_type": "core/person.contacts", "filter": json!({"search": "alice@exp.test"}).to_string(), "columns": ["name"]}),
        )
        .await?["id"]
        .as_i64()
        .unwrap_or_default();
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.export.view'",
        &[],
    )
    .await?;
    let (stop, worker) = start(&pool, &app)?;
    let mut job = String::new();
    for _ in 0..100 {
        let row = sql
            .query_one(
                "SELECT j.state::text, coalesce(j.failure_code, '') FROM base_queue_jobs j JOIN base_bulk_data_exports e ON e.job_id=j.id WHERE e.id=$1",
                &[&stranded],
            )
            .await?;
        job = format!("{} {}", row.get::<_, String>(0), row.get::<_, String>(1));
        if !job.starts_with("available")
            && !job.starts_with("running")
            && !job.starts_with("scheduled")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let shown = |label: &'static str| {
        let sql = &sql;
        async move {
            let row = sql
                .query_one(
                    "SELECT state, filter::text, coalesce(error, '') FROM base_bulk_data_exports WHERE id=$1",
                    &[&stranded],
                )
                .await
                .expect("export");
            println!(
                "{label}: state {}, filter {}, {}",
                row.get::<_, String>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2)
            );
        }
    };
    println!("job of export {stranded} after admin.export.view was revoked: {job}");
    shown("left by its job").await;
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.export.view')",
        &[],
    )
    .await?;
    manager
        .exports(
            db,
            "the company's next export",
            json!({"search": "Exp Bob"}),
            &["name"],
        )
        .await;
    shown("after the next export started").await;
    let told: i64 = sql
        .query_one(
            "SELECT count(*) FROM notifications WHERE user_id=1 AND type='bulk_data.export' AND url=$1",
            &[&format!("/exports/{stranded}")],
        )
        .await?
        .get(0);
    println!("its person was told: {told} notice");

    println!("\n== the file stops at the private-document size limit");
    let largest = sql
        .query_opt(
            "SELECT value FROM base_settings WHERE key='artifacts.max_bytes'",
            &[],
        )
        .await?
        .map(|row| row.get::<_, Value>(0));
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.max_bytes',0,'global',0,'100',false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value='100'", &[]).await?;
    manager
        .exports(
            db,
            "every Exp contact with a 100-byte limit",
            json!({"search": "Exp", "include_retired": true}),
            &["name", "email"],
        )
        .await;
    match largest {
        Some(value) => {
            sql.execute(
                "UPDATE base_settings SET value=$1 WHERE key='artifacts.max_bytes'",
                &[&value],
            )
            .await?;
        }
        None => {
            sql.execute(
                "DELETE FROM base_settings WHERE key='artifacts.max_bytes'",
                &[],
            )
            .await?;
        }
    }

    println!("\n== a list that moves while it is read is never read with a gap");
    sql.batch_execute(
        "INSERT INTO persons(tenant_id,code,name,kind) SELECT 1, 'churn_' || n, 'Churn ' || lpad(n::text, 3, '0'), 'human' FROM generate_series(1,250) n; ANALYZE persons",
    )
    .await?; // ANALYZE as autovacuum would, or the searches below run for minutes (#717)
    let quiet = manager
        .exports(
            db,
            "250 contacts, nothing moving",
            json!({"search": "Churn", "sort": "name"}),
            &["name"],
        )
        .await;
    let _ = quiet;
    // Renames keep moving contacts across page boundaries while it reads.
    let churn = {
        tokio::spawn({
            let db = pool.open();
            async move {
                let sql = db.get().await.expect("client");
                for round in 0..4000 {
                    let _ = sql
                    .execute(
                        "UPDATE persons SET name = CASE WHEN name LIKE 'Churn 0%' THEN 'Churn 9' || substr(name, 8) ELSE 'Churn 0' || substr(name, 8) END, version=version+1 WHERE tenant_id=1 AND name LIKE 'Churn%' AND id % 7 = $1",
                        &[&(round % 7)],
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        })
    };
    manager
        .exports(
            db,
            "250 contacts renamed while read",
            json!({"search": "Churn", "sort": "name"}),
            &["name"],
        )
        .await;
    churn.abort();
    let rows: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND name LIKE 'Churn%'",
            &[],
        )
        .await?
        .get(0);
    println!(
        "contacts named Churn: {rows} (a completed export holds them all, or it fails in words)"
    );

    println!("\n== audit and retention");
    for row in sql
        .query(
            "SELECT event, count(*)::bigint FROM base_audit_actions WHERE event IN ('artifacts.read','artifacts.create') GROUP BY event ORDER BY event",
            &[],
        )
        .await?
    {
        println!("audit action {}: {}", row.get::<_, String>(0), row.get::<_, i64>(1));
    }
    for row in sql
        .query(
            "SELECT count(*)::bigint, count(DISTINCT trace_id)::bigint FROM base_audit_mutations WHERE auditable_type='base/bulk_data.export'",
            &[],
        )
        .await?
    {
        println!(
            "export audit rows: {} across {} traces",
            row.get::<_, i64>(0),
            row.get::<_, i64>(1)
        );
    }
    for row in sql
        .query(
            "SELECT kind, round(extract(epoch FROM expires_at-created_at)/86400)::bigint FROM base_artifacts WHERE owner_id='base.bulk_data' ORDER BY id DESC LIMIT 1",
            &[],
        )
        .await?
    {
        println!(
            "newest export file ({}): expires after {} days",
            row.get::<_, String>(0),
            row.get::<_, i64>(1)
        );
    }
    let notices: i64 = sql
        .query_one(
            "SELECT count(*) FROM notifications WHERE user_id=1 AND type='bulk_data.export'",
            &[],
        )
        .await?
        .get(0);
    println!("export notices for the manager: {notices}");

    // No mounted exportable type is company-scoped here, so /exports hides the
    // Company column (zero empty-column noise).
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/bulk_data.pages")?;
    let empty = HashMap::new();
    let exports_html = pages
        .0
        .render(PageRequest {
            db,
            operation: "exports",
            scope: Some(&manager.scope),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .html;
    assert!(
        exports_html.contains("id=\"exports-card\"")
            && !exports_html.contains("id=\"exports-head-company\""),
        "expected /exports to hide Company column when no exportable type is company-scoped"
    );
    println!("/exports hides Company column when no exportable type is company-scoped");

    // Paging the history: thirty more failed exports, then 50 rows per page
    // and a page number past the end, as a stale link or Back would bring.
    sql.execute(
        "INSERT INTO base_bulk_data_exports(tenant_id,company_id,record_type,started_by,filter,columns,state,error,finished_at)
         SELECT tenant_id,company_id,record_type,started_by,filter,columns,'failed','Paging walkthrough',clock_timestamp()
         FROM base_bulk_data_exports, generate_series(1,30)
         WHERE id=(SELECT max(id) FROM base_bulk_data_exports WHERE tenant_id=1 AND started_by=1)",
        &[],
    )
    .await?;
    // The whole history, not one read's rows: a read returns at most 100.
    let listed: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_bulk_data_exports WHERE tenant_id=$1 AND started_by=$2",
            &[&manager.scope.tenant(), &manager.scope.user()],
        )
        .await?
        .get(0);
    let listed = usize::try_from(listed)?;
    // Each row once, by its own id.
    let shown = |html: &str| {
        html.split("id=\"exports-")
            .skip(1)
            .filter(|rest| {
                let digits =
                    rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                digits > 0 && rest[digits..].starts_with('"')
            })
            .count()
    };
    let mut live = pages
        .0
        .mount(PageRequest {
            db,
            operation: "exports",
            scope: Some(&manager.scope),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the exports page did not mount")?;
    let wider = live
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: "",
            input: LiveInput::Event(&json!({"type": "filters", "filters[perPage]": "50"})),
        })
        .await
        .map_err(|error| format!("/exports refused 50 rows per page: {error:?}"))?;
    println!(
        "/exports at 50 rows per page: {} of {listed} rows, per_page={:?}",
        shown(&wider.html),
        wider.query.get("per_page")
    );
    if shown(&wider.html) != listed.min(50)
        || wider.query.get("per_page").map(String::as_str) != Some("50")
    {
        return Err("/exports did not show 50 rows per page".into());
    }
    let stale = HashMap::from([("page".to_owned(), "99".to_owned())]);
    let last = pages
        .0
        .render(PageRequest {
            db,
            operation: "exports",
            scope: Some(&manager.scope),
            path: &empty,
            query: &stale,
            body: &[],
            framed: false,
        })
        .await?
        .html;
    let expected = (listed - 1) % 25 + 1;
    println!(
        "/exports?page=99 shows {} rows of the last page (expected {expected})",
        shown(&last)
    );
    if shown(&last) != expected {
        return Err("/exports?page=99 did not move to the last page".into());
    }

    let _ = stop.send(true);
    let _ = worker.await;
    Ok(())
}
