//! Manual walkthrough of bulk updates (issue 133) against an explicitly
//! supplied disposable DB. No test harness or assertions; it prints outcomes
//! to inspect. Updates start through the reviewed-plan service as an agent
//! (or the Contacts page) starts them, and a real Queue executor in this
//! process works them, so every record goes through `core.person.update`.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_bulk_data::{BulkData, UpdateRun, UpdateState, SERVICE};
use bilibi_database::{Db, Error};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};
use tokio_postgres::Transaction;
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
    async fn update(&self, db: &Db, id: i64) -> Result<UpdateRun, Error> {
        let client = db.get().await?;
        self.bulk.update(&**client, &self.scope, id).await
    }
    /// Starts an update, or prints why it was refused.
    async fn start(&self, db: &mut Db, label: &str, input: Value) -> Option<i64> {
        let mut input = input;
        input["record_type"] = json!("core/person.contacts");
        match self.write(db, "base.bulk_data.update.start", input).await {
            Ok(value) => value["id"].as_i64(),
            Err(error) => {
                println!("{label}: refused — {error}");
                None
            }
        }
    }
    /// Waits until the update's job has ended it (or its job stopped).
    async fn settle(&self, db: &Db, id: i64) -> UpdateRun {
        for _ in 0..2400 {
            let run = self.update(db, id).await.expect("update");
            if !run.state.working() || run.stopped {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("update {id} did not settle");
    }
    /// Waits until at least `done` records are done.
    async fn until(&self, db: &Db, id: i64, done: i32) -> UpdateRun {
        for _ in 0..6000 {
            let run = self.update(db, id).await.expect("update");
            if run.progress >= done || !run.state.working() {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("update {id} did not reach {done}");
    }
    fn report(&self, label: &str, run: &UpdateRun) {
        println!(
            "{label}: update {} {} records={:?} done={} updated={} already set={} not updated={}{}",
            run.id,
            run.state.as_str(),
            run.records,
            run.progress,
            run.counts.update,
            run.counts.skip,
            run.counts.error,
            run.error
                .as_deref()
                .map(|why| format!(" — {why}"))
                .unwrap_or_default()
        );
    }
    /// Distinct messages of the records not updated, with how many each.
    async fn reasons(&self, db: &Db, id: i64) {
        let client = db.get().await.expect("client");
        for row in client
            .query(
                "SELECT message, count(*)::bigint FROM base_bulk_data_update_rows WHERE update_id=$1 AND outcome<>'update' GROUP BY message ORDER BY 2 DESC",
                &[&id],
            )
            .await
            .expect("reasons")
        {
            println!(
                "  {} × {}",
                row.get::<_, i64>(1),
                row.get::<_, Option<String>>(0).unwrap_or_default()
            );
        }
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
            // Short, so a stopped worker's lease is recovered quickly.
            lease_seconds: 3,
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
        bulk: &bulk,
        browser: Browser {
            app: &app,
            token: &sessions[index].0,
        },
        scope: sessions[index].1.clone(),
    };
    let (manager, viewer, other) = (person(0), person(1), person(2));
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let ids = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let sql = &sql;
        async move {
            sql.query(
                "SELECT id::text FROM persons WHERE name = ANY($1) ORDER BY id",
                &[&names],
            )
            .await
            .expect("ids")
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
        }
    };
    let (stop, worker) = start(&pool, &app)?;

    // 500 contacts to change, imported as a person imports them: no ANALYZE
    // here, as the import refreshes the planner's statistics itself (#719).
    // Without that the planner takes `persons` for one row until autovacuum
    // gets there, and the searches below run for minutes (#717).
    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO NOTHING", &[&json!(root)]).await?;
    let mut contacts = String::from("Name,Kind,E-mail\n");
    for n in 1..=500 {
        contacts.push_str(&format!("Bulk {n:03},human,bulk{n}@bulk.test\n"));
    }
    let import = bulk
        .upload(
            db,
            &manager.scope,
            "core/person.contacts",
            "contacts.csv",
            contacts.as_bytes(),
        )
        .await??;
    let mapping = json!({"fields": [
        {"field": "name", "column": "Name"}, {"field": "kind", "column": "Kind"},
        {"field": "email", "column": "E-mail"}
    ]});
    for key in [
        "base.bulk_data.import.preview",
        "base.bulk_data.import.start",
    ] {
        let version = bulk.run(&**sql, &manager.scope, import).await?.version;
        manager
            .write(
                db,
                key,
                json!({"run_id": import, "version": version, "mapping": mapping}),
            )
            .await?;
        while bulk
            .run(&**sql, &manager.scope, import)
            .await?
            .state
            .working()
        {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let imported: i64 = sql
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=1 AND email LIKE 'bulk%@bulk.test'",
            &[],
        )
        .await?
        .get(0);
    if imported != 500 {
        return Err(format!("the import created {imported} of the 500 contacts").into());
    }
    println!("imported the 500 contacts to change");
    // Another tenant's contact named alike.
    sql.execute(
        "INSERT INTO persons(tenant_id,code,name,kind) VALUES (2,'bulk_other_tenant','Bulk Other Tenant','human')",
        &[],
    )
    .await?;

    println!("== refused before it starts");
    viewer
        .start(
            db,
            "the viewer, without the bulk-update capability",
            json!({"field": "kind", "value": "agent", "filter": "{}"}),
        )
        .await;
    manager
        .start(
            db,
            "a field the type does not offer in bulk",
            json!({"field": "name", "value": "X", "filter": "{}"}),
        )
        .await;
    manager
        .start(
            db,
            "a value outside the field's choices",
            json!({"field": "kind", "value": "robot", "filter": "{}"}),
        )
        .await;
    manager
        .start(
            db,
            "no value",
            json!({"field": "kind", "value": " ", "filter": "{}"}),
        )
        .await;
    manager
        .start(
            db,
            "a page set by hand",
            json!({"field": "kind", "value": "agent", "filter": "{\"page\":2}"}),
        )
        .await;
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('bulk_data.update_max_records',0,'global',0,'2',false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value='2'", &[]).await?;
    let three = ids(&["Bulk 001", "Bulk 002", "Bulk 003"]).await;
    manager
        .start(
            db,
            "three ticked with a limit of 2",
            json!({"field": "kind", "value": "agent", "ids": three}),
        )
        .await;
    if let Some(id) = manager
        .start(
            db,
            "every match with a limit of 2",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
    {
        manager.report(
            "every match with a limit of 2",
            &manager.settle(db, id).await,
        );
    }
    // Unticked records are left out before the limit counts: 9 match,
    // 7 are unticked, the 2 left are within the limit of 2.
    let unticked = ids(&[
        "Bulk 003", "Bulk 004", "Bulk 005", "Bulk 006", "Bulk 007", "Bulk 008", "Bulk 009",
    ])
    .await;
    if let Some(id) = manager
        .start(db,
            "9 matching, 7 unticked, with a limit of 2",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk 00\"}", "except_ids": unticked}),
        )
        .await
    {
        manager.report(
            "9 matching, 7 unticked, with a limit of 2",
            &manager.settle(db, id).await,
        );
    }
    sql.execute(
        "DELETE FROM base_settings WHERE key='bulk_data.update_max_records'",
        &[],
    )
    .await?;
    manager
        .start(
            db,
            "neither ticked ids nor filters",
            json!({"field": "kind", "value": "agent"}),
        )
        .await;
    manager
        .start(
            db,
            "ticked ids and filters both",
            json!({"field": "kind", "value": "agent", "ids": ["1"], "filter": "{}"}),
        )
        .await;

    println!("\n== ticked records, one of them another tenant's");
    let mut ticked = ids(&["Bulk 001", "Bulk 002", "Bulk Other Tenant"]).await;
    ticked.sort();
    if let Some(id) = manager
        .start(
            db,
            "two contacts and another tenant's",
            json!({"field": "kind", "value": "agent", "ids": ticked}),
        )
        .await
    {
        let run = manager.settle(db, id).await;
        manager.report("ticked", &run);
        manager.reasons(db, id).await;
        let other_kind: String = sql
            .query_one(
                "SELECT kind FROM persons WHERE name='Bulk Other Tenant'",
                &[],
            )
            .await?
            .get(0);
        println!("  the other tenant's contact is still {other_kind}");
    }

    println!("\n== every contact the filters match: 500, with one edited meanwhile");
    let before: i64 = sql
        .query_one(
            "SELECT coalesce(sum(version),0)::bigint FROM persons WHERE tenant_id=1 AND name LIKE 'Bulk %'",
            &[],
        )
        .await?
        .get(0);
    let id = manager
        .start(db,
            "500 to agent",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\",\"sort\":\"name\"}"}),
        )
        .await
        .expect("started");
    let run = manager.until(db, id, 20).await;
    // Someone edits Bulk 500 after the records were found.
    sql.execute(
        "UPDATE persons SET name='Bulk 500 (edited)', version=version+1 WHERE tenant_id=1 AND name='Bulk 500'",
        &[],
    )
    .await?;
    println!("  edited Bulk 500 when {} were done", run.progress);
    let run = manager.settle(db, id).await;
    manager.report("500 to agent", &run);
    manager.reasons(db, id).await;
    let row: (String, String) = sql
        .query_one(
            "SELECT name, kind FROM persons WHERE tenant_id=1 AND name LIKE 'Bulk 500%'",
            &[],
        )
        .await
        .map(|row| (row.get(0), row.get(1)))?;
    println!("  the edited contact kept its edit: {} is {}", row.0, row.1);
    let after: i64 = sql
        .query_one(
            "SELECT coalesce(sum(version),0)::bigint FROM persons WHERE tenant_id=1 AND name LIKE 'Bulk %'",
            &[],
        )
        .await?
        .get(0);
    println!(
        "  versions rose by {} (two ticked already agent are left as they were, one edited by hand)",
        after - before
    );
    let trace = run.trace_id.clone().unwrap_or_default();
    let audited: (i64, i64) = sql
        .query_one(
            "SELECT count(*) FILTER (WHERE auditable_type='person')::bigint, count(*) FILTER (WHERE auditable_type='base/bulk_data.update_row')::bigint FROM base_audit_mutations WHERE trace_id::text=$1",
            &[&trace],
        )
        .await
        .map(|row| (row.get(0), row.get(1)))?;
    println!(
        "  audit under the update's trace: {} person changes, {} record results",
        audited.0, audited.1
    );

    println!("\n== every match but two unticked");
    let unticked = ids(&["Bulk 010", "Bulk 011"]).await;
    if let Some(id) = manager
        .start(db,
            "498 back to human",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk\"}", "except_ids": unticked}),
        )
        .await
    {
        manager.report("every match but two", &manager.settle(db, id).await);
        let kinds: Vec<String> = sql
            .query(
                "SELECT kind FROM persons WHERE tenant_id=1 AND name IN ('Bulk 010','Bulk 011') ORDER BY name",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        println!("  the two left out are still {kinds:?}");
    }
    // Back to agent for the sections that follow.
    if let Some(id) = manager
        .start(
            db,
            "back to agent",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
    {
        manager.settle(db, id).await;
    }

    println!("\n== the same again: already set");
    if let Some(id) = manager
        .start(
            db,
            "500 to agent again",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
    {
        manager.report("again", &manager.settle(db, id).await);
    }

    println!("\n== a grant revoked mid-run");
    let id = manager
        .start(
            db,
            "500 back to human",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
        .expect("started");
    let run = manager.until(db, id, 60).await;
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.person.bulk-update'",
        &[],
    )
    .await?;
    println!(
        "  revoked admin.person.bulk-update when {} were done",
        run.progress
    );
    let run = manager.settle(db, id).await;
    manager.report("revoked", &run);
    manager.reasons(db, id).await;
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.person.bulk-update')",
        &[],
    )
    .await?;

    println!("\n== cancelled mid-run");
    let id = manager
        .start(
            db,
            "500 to human",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
        .expect("started");
    let run = manager.until(db, id, 30).await;
    let cancelled = manager
        .write(
            db,
            "base.bulk_data.update.cancel",
            json!({"update_id": id, "version": run.version}),
        )
        .await;
    let stale = manager
        .write(
            db,
            "base.bulk_data.update.cancel",
            json!({"update_id": id, "version": run.version}),
        )
        .await;
    println!(
        "  cancel: {}; again with the old version: {}",
        cancelled.map_or_else(|e| e, |v| v["state"].to_string()),
        stale.err().unwrap_or_default()
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let run = manager.update(db, id).await?;
    manager.report("cancelled", &run);

    println!("\n== a worker stopped mid-run");
    let id = manager
        .start(db,
            "the rest to human",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk\",\"kind\":\"agent\"}"}),
        )
        .await
        .expect("started");
    let run = manager.until(db, id, 80).await;
    let _ = stop.send(true);
    let _ = worker.await;
    let paused = manager.update(db, id).await?;
    println!(
        "  worker stopped when {} were done (records {:?})",
        paused.progress, run.records
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (stop, worker) = start(&pool, &app)?;
    let run = manager.settle(db, id).await;
    manager.report("after a new worker", &run);
    let twice: i64 = sql
        .query_one(
            "SELECT count(*) FROM (SELECT record_id FROM base_bulk_data_update_rows WHERE update_id=$1 GROUP BY record_id HAVING count(*)>1) t",
            &[&id],
        )
        .await?
        .get(0);
    let person_writes: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='person' AND trace_id::text=$1",
            &[&run.trace_id.clone().unwrap_or_default()],
        )
        .await?
        .get(0);
    println!(
        "  records recorded twice: {twice}; person changes under its trace: {person_writes} for {} updated",
        run.counts.update
    );

    println!("\n== another tenant");
    match other.update(db, id).await {
        Ok(run) => println!("other tenant reads update {id}: {}", run.state.as_str()),
        Err(error) => println!("other tenant reads update {id}: refused — {error}"),
    }
    println!(
        "other tenant cancels it: {:?}",
        other
            .write(
                db,
                "base.bulk_data.update.cancel",
                json!({"update_id": id, "version": run.version}),
            )
            .await
            .err()
    );

    println!("\n== a busy list: one contact edited every few milliseconds while it resolves");
    let (busy_stop, busy_flag) = watch::channel(false);
    let busy_db = pool.open();
    let busy = tokio::spawn(async move {
        let client = busy_db.get().await.expect("client");
        let mut edits = 0_u64;
        while !*busy_flag.borrow() {
            client
                .execute(
                    "UPDATE persons SET version=version+1 WHERE tenant_id=1 AND name='Bulk 250'",
                    &[],
                )
                .await
                .expect("edit");
            edits += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        edits
    });
    if let Some(busy_id) = manager
        .start(
            db,
            "500 to agent while busy",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
    {
        let run = manager.settle(db, busy_id).await;
        let _ = busy_stop.send(true);
        println!("  {} edits to Bulk 250 meanwhile", busy.await?);
        manager.report("busy list", &run);
        manager.reasons(db, busy_id).await;
    }

    println!("\n== a desk was taken away before the job ran");
    // Contacts belong to the whole tenant, so their update captures no desk
    // and still runs once the desk it was started from is gone.
    let _ = stop.send(true);
    let _ = worker.await;
    let moved_id = manager
        .start(
            db,
            "500 to human, then desk removed",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
        .expect("started");
    sql.execute(
        "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=1 AND company_id=1",
        &[],
    )
    .await?;
    let (stop, worker) = start(&pool, &app)?;
    let run = manager.settle(db, moved_id).await;
    manager.report("moved", &run);
    sql.execute(
        "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,1,1) ON CONFLICT(tenant_id,user_id,company_id) DO NOTHING",
        &[],
    )
    .await?;
    if run.stopped || run.state != UpdateState::Completed {
        return Err("a tenant-wide update stopped when its person lost a desk".into());
    }

    println!("\n== the person's account was disabled before the job ran");
    let _ = stop.send(true);
    let _ = worker.await;
    let stranded_id = manager
        .start(
            db,
            "500 to agent, then account disabled",
            json!({"field": "kind", "value": "agent", "filter": "{\"search\":\"Bulk\"}"}),
        )
        .await
        .expect("started");
    sql.execute(
        "UPDATE users SET status='disabled' WHERE tenant_id=1 AND id=1",
        &[],
    )
    .await?;
    let (stop, worker) = start(&pool, &app)?;
    let run = manager.settle(db, stranded_id).await;
    manager.report("stranded", &run);
    println!("  stopped: {}", run.stopped);
    let changed: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='person' AND trace_id::text=$1",
            &[&run.trace_id.clone().unwrap_or_default()],
        )
        .await?
        .get(0);
    println!("  person changes under its trace: {changed}");
    sql.execute(
        "UPDATE users SET status='active' WHERE tenant_id=1 AND id=1",
        &[],
    )
    .await?;
    if !run.stopped || changed != 0 {
        return Err("a disabled account's update still ran".into());
    }

    println!(
        "\n== an update whose job ended before it found its records is finished by the next one"
    );
    // Issue 600: Queue ended that job without running it, so the update is
    // still resolving and still keeps its filter.
    let left = sql
        .query_one(
            "SELECT state, filter IS NOT NULL FROM base_bulk_data_updates WHERE id=$1",
            &[&stranded_id],
        )
        .await?;
    println!(
        "  left by its job: state {}, filter kept {}",
        left.get::<_, String>(0),
        left.get::<_, bool>(1)
    );
    let next = manager
        .start(
            db,
            "the company's next update",
            json!({"field": "kind", "value": "human", "filter": "{\"search\":\"Bulk 25\"}"}),
        )
        .await
        .expect("started");
    let run = manager.settle(db, next).await;
    manager.report("the next update", &run);
    let after = sql
        .query_one(
            "SELECT state, filter IS NULL AND ids IS NULL AND except_ids IS NULL, coalesce(error, '') FROM base_bulk_data_updates WHERE id=$1",
            &[&stranded_id],
        )
        .await?;
    let told: i64 = sql
        .query_one(
            "SELECT count(*) FROM notifications WHERE user_id=1 AND type='bulk_data.update' AND url=$1",
            &[&format!("/updates/{stranded_id}")],
        )
        .await?
        .get(0);
    let (state, dropped): (String, bool) = (after.get(0), after.get(1));
    println!(
        "  after the next update started: state {state}, filter and ids dropped {dropped}, its person told {told} — {}",
        after.get::<_, String>(2)
    );
    if state != "failed" || !dropped || told == 0 {
        return Err("the stranded update kept its filter".into());
    }

    println!("\n== audit and notices");
    for row in sql
        .query(
            "SELECT auditable_type, count(*)::bigint FROM base_audit_mutations WHERE auditable_type IN ('base/bulk_data.update','base/bulk_data.update_row') GROUP BY 1 ORDER BY 1",
            &[],
        )
        .await?
    {
        println!(
            "audit {}: {}",
            row.get::<_, String>(0),
            row.get::<_, i64>(1)
        );
    }
    let leaked: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type LIKE 'base/bulk_data.update%' AND (old_values::text LIKE '%search%' OR new_values::text LIKE '%search%')",
            &[],
        )
        .await?
        .get(0);
    let kept: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_bulk_data_updates WHERE filter IS NOT NULL AND state NOT IN ('resolving')",
            &[],
        )
        .await?
        .get(0);
    println!("audit rows quoting a filter: {leaked}; updates still keeping a filter after resolving: {kept}");
    let notices: i64 = sql
        .query_one(
            "SELECT count(*) FROM notifications WHERE user_id=1 AND type='bulk_data.update'",
            &[],
        )
        .await?
        .get(0);
    println!("bulk update notices for the manager: {notices}");
    let state = manager.update(db, id).await?.state;
    println!("last update ends {}", state == UpdateState::Completed);

    // A page number past the end, as a stale link or Back would bring, shows
    // the last page of the update's record results.
    let done: i64 = sql
        .query_one(
            "SELECT count(*) FROM base_bulk_data_update_rows WHERE update_id=$1",
            &[&id],
        )
        .await?
        .get(0);
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/bulk_data.pages")?;
    let html = pages
        .0
        .render(PageRequest {
            db,
            operation: "update",
            scope: Some(&manager.scope),
            path: &HashMap::from([("id".to_owned(), id.to_string())]),
            query: &HashMap::from([("page".to_owned(), "99".to_owned())]),
            body: &[],
            framed: false,
        })
        .await?
        .html;
    // Each row once, by its own id; its cells carry longer ids.
    let shown = html
        .split("id=\"bulk-update-row-")
        .skip(1)
        .filter(|rest| {
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            digits > 0 && rest[digits..].starts_with('"')
        })
        .count() as i64;
    let expected = (done - 1) % 25 + 1;
    println!(
        "/updates/{{id}}?page=99 shows {shown} of {done} record results (expected {expected})"
    );
    if done == 0 || shown != expected {
        return Err("the update's results did not move to the last page".into());
    }

    let _ = stop.send(true);
    let _ = worker.await;
    Ok(())
}
