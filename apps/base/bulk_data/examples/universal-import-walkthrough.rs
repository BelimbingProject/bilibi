//! Manual walkthrough of universal contract-driven imports, AI Connect fast load
//! (Tabular JSON, JSONL, CSV), live Pause/Continue/Cancel, and expanded ImportUndo
//! (ADR 39, issue #1072) against an explicitly supplied disposable DB.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_bulk_data::{BulkData, Format, Pass, Run, RunState, UploadOptions, SERVICE};
use bilibi_database::Db;
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::{os::unix::fs::DirBuilderExt, time::Duration};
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

struct RejectAfterDraft<'a>(&'a Browser<'a>);
impl PlanAuthority for RejectAfterDraft<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            if tx.query_opt(
                "SELECT 1 FROM base_bulk_data_runs WHERE tenant_id=1 AND file_name='revoked.jsonl'",
                &[],
            ).await?.is_some() {
                return Err(bilibi_database::Error::Unauthorized);
            }
            self.0.verify(tx).await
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
    async fn settle(&self, db: &mut Db, id: i64) -> Run {
        for _ in 0..1200 {
            let run = self.run(db, id).await;
            if !run.state.working() || run.stopped {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("run {id} did not settle");
    }
}

async fn at_product_checkpoint(
    admin: &Person<'_>,
    db: &mut Db,
    sql: &tokio_postgres::Client,
    run_id: i64,
    lock: i64,
    operation: &str,
    written: i64,
) -> Result<Run, Failure> {
    for _ in 0..200 {
        let blocked: bool = sql.query_one(
            "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)) AND wait_event='advisory')",
            &[],
        ).await?.get(0);
        if blocked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let run = admin.run(db, run_id).await;
    if run.state != RunState::Running || run.run.create != written {
        return Err(format!("run {run_id} did not reach its {written}-record checkpoint").into());
    }
    let control = async {
        admin
            .write(
                db,
                operation,
                json!({"run_id": run_id, "version": run.version}),
            )
            .await
            .map_err(Failure::from)
    };
    let release = async {
        for _ in 0..200 {
            let waiting: bool = sql
                .query_one(
                    "SELECT EXISTS (
                    SELECT FROM pg_stat_activity AS worker, pg_stat_activity AS control
                    WHERE pg_backend_pid() = ANY(pg_blocking_pids(worker.pid))
                      AND worker.wait_event='advisory'
                      AND worker.pid = ANY(pg_blocking_pids(control.pid))
                      AND control.query LIKE '%base_bulk_data_runs%FOR UPDATE%')",
                    &[],
                )
                .await?
                .get(0);
            if waiting {
                sql.execute("SELECT pg_advisory_unlock($1)", &[&lock])
                    .await?;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err::<(), Failure>("import control did not reach the held row".into())
    };
    tokio::try_join!(control, release)?;
    for _ in 0..200 {
        if bilibi_queue::states(
            sql,
            admin.scope.tenant(),
            &[run.job_id.ok_or("missing import job")?],
        )
        .await?
        .into_iter()
        .any(|job| job.state.terminal())
        {
            return Ok(admin.run(db, run_id).await);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err("the original import job did not end at the checkpoint".into())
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
            poll_interval: Duration::from_millis(50),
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
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let admin = Person {
        plans: &plans,
        registry: &registry,
        bulk: &bulk,
        browser: Browser {
            app: &app,
            token: &login.token,
        },
        scope,
    };
    let (stop, worker) = start(&pool, &app)?;
    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    sql.execute(
        "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO NOTHING",
        &[&json!(root)],
    )
    .await?;

    println!("== 1. Universal discovery & live capability filtering (base.bulk_data.types)");
    let before_types = admin.read(db, "base.bulk_data.types", json!({})).await?;
    let before_keys: Vec<&str> = before_types
        .as_array()
        .ok_or("before types must be an array")?
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect();
    if !before_keys.contains(&"core.company.create") || before_keys.contains(&"core.product.create")
    {
        return Err(format!("capability filtering mismatch before grant: {before_keys:?}").into());
    }
    // Grant products.view + products.manage to manager role (role 1) and verify live discovery.
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'products.view'),(1,1,'products.manage'),(1,1,'admin.portal.manage') ON CONFLICT DO NOTHING",
        &[],
    )
    .await?;
    let types = admin.read(db, "base.bulk_data.types", json!({})).await?;
    let list = types.as_array().ok_or("types must be an array")?;
    let keys: Vec<&str> = list
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect();
    let mut labels: Vec<&str> = list
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    labels.sort_unstable();
    if let Some(pair) = labels.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(format!("the picker shows {} twice", pair[0]).into());
    }
    println!("  discovered {} import targets: {keys:?}", keys.len());
    if !keys.contains(&"core/person.contacts")
        || !keys.contains(&"core.company.create")
        || !keys.contains(&"core.product.create")
    {
        return Err(format!("missing expected targets in {keys:?}").into());
    }
    if keys.contains(&"core.person.create") {
        return Err("explicit core/person.contacts should supersede core.person.create".into());
    }
    let portal = "core.portal.invitation.create";
    registry
        .describe(&**db.get().await?, &admin.scope, portal)
        .await
        .map_err(|error| format!("{portal} must be a write the manager may call: {error}"))?;
    let by_key = admin
        .read(db, "base.bulk_data.schema", json!({"record_type": portal}))
        .await;
    if keys.contains(&portal) || by_key.is_ok() {
        return Err(format!("{portal} must not be an import target: {by_key:?}").into());
    }
    // The picker names each record in the glossary's words, plural, not its operation title.
    for (key, label) in [
        ("core.address.create", "Addresses"),
        ("core.company.create", "Companies"),
        (
            "core.address.company.create_and_attach",
            "Company addresses",
        ),
        ("core.affiliation.contact.create", "Company contacts"),
        ("core.address.person.create_and_attach", "Contact addresses"),
        ("core.product.create", "Products"),
        (
            "core.company.relationship_role.create",
            "Relationship roles",
        ),
    ] {
        let shown = list
            .iter()
            .find(|item| item["key"] == json!(key))
            .and_then(|item| item["label"].as_str());
        if shown != Some(label) {
            return Err(format!("{key} should be named {label}, not {shown:?}").into());
        }
    }

    println!("\n== 2. Live schema + CSV template (base.bulk_data.schema)");
    let prod_schema = admin
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type": "core.product.create"}),
        )
        .await?;
    if prod_schema["undo"] != json!(true)
        || prod_schema["input_schema"]["properties"]["name"].is_null()
        || prod_schema["limits"]["max_rows"].as_i64().unwrap_or(0) <= 0
    {
        return Err(format!("unexpected product schema: {prod_schema}").into());
    }
    let client = db.get().await?;
    let (template_name, template_bytes) = bulk
        .csv_template(&**client, &admin.scope, "core.product.create")
        .await?;
    db.release();
    let template_text = String::from_utf8(template_bytes)?;
    println!("  template {template_name} -> {}", template_text.trim());
    if !template_text.contains("Name") || !template_text.contains("Base unit") {
        return Err("product CSV template missing required headers".into());
    }

    println!("\n== 3. Fast AI Connect load with Tabular JSON (Products) + failed JSONL download");
    let loaded = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.product.create",
                "file_name": "ai-products.jsonl",
                "columns": ["code", "name", "kind", "base_unit", "_error", "category"],
                "source_key": "_error",
                "rows": [
                    ["TAB-001", "Tabular Bolt", "goods", "pcs", "vendor-40", "Hardware"],
                    ["TAB-002", "Tabular Service", "service", "hr"],
                    ["TAB-BAD", "Invalid Kind", "not-a-kind", "pcs", "vendor-42", null]
                ]
            }),
        )
        .await?;
    let run_id = loaded["id"].as_i64().ok_or("load must return id")?;
    if loaded["path"] != json!(format!("/imports/{run_id}")) {
        return Err(format!("unexpected path in load response: {loaded}").into());
    }
    let finished = admin.settle(db, run_id).await;
    println!(
        "  tabular load run {run_id}: state={} create={} error={}",
        finished.state.as_str(),
        finished.run.create,
        finished.run.error
    );
    if finished.state != RunState::Completed || finished.run.create != 2 || finished.run.error != 1
    {
        return Err("tabular product load counts did not match expected 2 create, 1 error".into());
    }
    let (failed_name, failed_bytes, failed_ct) = bulk
        .failed_rows(db, &admin.scope, run_id, Pass::Run)
        .await?;
    let failed_text = String::from_utf8(failed_bytes)?;
    println!(
        "  failed download {failed_name} ({failed_ct}, {} bytes)",
        failed_text.len()
    );
    let failed: Value = serde_json::from_str(&failed_text)?;
    if !failed_name.ends_with(".jsonl")
        || failed["row"]["code"] != "TAB-BAD"
        || failed["row"]["_error"] != "vendor-42"
        || failed["error"].as_str().is_none_or(str::is_empty)
    {
        return Err(format!("unexpected failed JSONL payload: {failed_text}").into());
    }

    let source: String = sql
        .query_one(
            "SELECT source_artifact FROM base_bulk_data_runs WHERE tenant_id=1 AND id=$1",
            &[&run_id],
        )
        .await?
        .get::<_, Option<String>>(0)
        .ok_or("missing source")?;

    let snapshots: i64 = sql.query_one(
        "SELECT count(*) FROM base_bulk_data_rows WHERE tenant_id=1 AND run_id=$1 AND row_data IS NOT NULL",
        &[&run_id],
    ).await?.get(0);
    if snapshots != 3 {
        return Err("expected three retained row snapshots before expiry".into());
    }
    let expired_draft = bulk
        .upload_raw(
            db,
            &admin.scope,
            UploadOptions {
                record_type: "core.product.create",
                format: Format::Jsonl,
                file_name: "expired-draft.jsonl",
                start_immediately: false,
                dry_run: false,
                duplicates: None,
                source_key: None,
                company: None,
            },
            br#"{"name":"Expired draft","kind":"goods","base_unit":"pcs"}"#,
            None,
        )
        .await?
        .map_err(|message| format!("draft upload refused: {message}"))?;
    sql.execute(
        "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond' WHERE tenant_id=1 AND public_id=$1",
        &[&source],
    ).await?;
    let live_rows = admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": run_id, "pass": "run"}),
        )
        .await?;
    let live_rows = live_rows.as_array().ok_or("expected import rows")?;
    if live_rows.len() != 3
        || live_rows
            .iter()
            .any(|row| !row["data"].is_null() || !row["source_key"].is_null())
    {
        return Err("expired snapshots or source keys were visible before the sweep".into());
    }
    sql.execute(
        "UPDATE base_artifacts SET expires_at=created_at+interval '1 microsecond'
         WHERE tenant_id=1 AND owner_id='base.bulk_data' AND kind='import-source' AND subject=$1",
        &[&expired_draft.id.to_string()],
    )
    .await?;
    for operation in [
        "base.bulk_data.import.preview",
        "base.bulk_data.import.start",
    ] {
        if admin.write(db, operation, json!({
            "run_id":expired_draft.id,"version":expired_draft.version,"mapping":{"fields":[]}
        })).await.is_ok() {
            return Err("an expired draft accepted a pass before the sweep".into());
        }
    }
    let artifacts = app
        .services
        .get::<bilibi_artifacts::Artifacts>("base/artifacts.store")?;
    let swept = artifacts
        .sweep_expired(db, &bilibi_bulk_data::FILES)
        .await?;
    let expired = admin.run(db, run_id).await;
    let retained: i64 = sql.query_one(
        "SELECT count(*) FROM base_bulk_data_rows WHERE tenant_id=1 AND run_id=$1 AND row_data IS NOT NULL",
        &[&run_id],
    ).await?.get(0);
    if !swept.purged.iter().any(|id| id == &source)
        || retained != 0
        || !matches!(
            bulk.failed_rows(db, &admin.scope, run_id, Pass::Run).await,
            Err(bilibi_database::Error::NotFound)
        )
        || expired.state != RunState::Completed
        || expired.run.create != 2
        || expired.run.error != 1
    {
        return Err("source expiry did not clear snapshots while preserving outcomes".into());
    }

    println!("\n== 4. Pause -> Continue -> Complete (zero duplicates)");
    sql.batch_execute(
        "CREATE FUNCTION walkthrough_product_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.code = 'PAUSE-004' THEN
                 PERFORM pg_advisory_xact_lock(107204::bigint);
             ELSIF NEW.code = 'UP-3' THEN
                 PERFORM pg_advisory_xact_lock(107205::bigint);
             END IF;
             RETURN NEW;
         END; $$;
         CREATE TRIGGER walkthrough_product_checkpoint BEFORE INSERT ON core_products
         FOR EACH ROW EXECUTE FUNCTION walkthrough_product_checkpoint()",
    )
    .await?;
    sql.execute("SELECT pg_advisory_lock(107204::bigint)", &[])
        .await?;
    let batch_rows: Vec<Value> = (1..=60)
        .map(|n| {
            json!([
                format!("PAUSE-{n:03}"),
                format!("Paused Product {n}"),
                "goods",
                "pcs"
            ])
        })
        .collect();
    let pause_load = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.product.create",
                "file_name": "pause-resume.jsonl",
                "columns": ["code", "name", "kind", "base_unit"],
                "rows": batch_rows
            }),
        )
        .await?;
    let pause_id = pause_load["id"].as_i64().ok_or("pause id")?;
    let paused = at_product_checkpoint(
        &admin,
        db,
        &sql,
        pause_id,
        107204,
        "base.bulk_data.import.pause",
        3,
    )
    .await?;
    if paused.state != RunState::Paused || paused.progress() != 4 || paused.run.create != 4 {
        return Err("pause did not leave exactly four products at the checkpoint".into());
    }
    admin
        .write(
            db,
            "base.bulk_data.import.resume",
            json!({"run_id": pause_id, "version": paused.version}),
        )
        .await?;
    let resumed = admin.settle(db, pause_id).await;
    let db_count: i64 = sql
        .query_one(
            "SELECT count(*) FROM core_products WHERE tenant_id=1 AND code LIKE 'PAUSE-%'",
            &[],
        )
        .await?
        .get(0);
    println!(
        "  completed run {pause_id} after pausing: state={} create={} db_count={db_count}",
        resumed.state.as_str(),
        resumed.run.create
    );
    if resumed.state != RunState::Completed || resumed.run.create != 60 || db_count != 60 {
        return Err("pause/resume product load did not produce exact 60 unique records".into());
    }

    println!("\n== 5. Cancel -> Undo on core.product.create (edited product preserved)");
    sql.execute("SELECT pg_advisory_lock(107205::bigint)", &[])
        .await?;
    let undo_prod_load = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.product.create",
                "file_name": "cancel-undo-products.jsonl",
                "columns": ["code", "name", "kind", "base_unit"],
                "rows": [
                    ["UP-1", "Undo Prod 1", "goods", "pcs"],
                    ["UP-2", "Undo Prod 2", "goods", "pcs"],
                    ["UP-3", "Undo Prod 3", "service", "hr"],
                    ["UP-4", "Undo Prod 4", "goods", "pcs"]
                ]
            }),
        )
        .await?;
    let up_id = undo_prod_load["id"].as_i64().ok_or("up_id")?;
    let up_cancelled = at_product_checkpoint(
        &admin,
        db,
        &sql,
        up_id,
        107205,
        "base.bulk_data.import.cancel",
        2,
    )
    .await?;
    if up_cancelled.state != RunState::Cancelled
        || up_cancelled.progress() != 3
        || up_cancelled.run.create != 3
    {
        return Err("cancel did not stop the import after exactly three products".into());
    }
    sql.batch_execute(
        "DROP TRIGGER walkthrough_product_checkpoint ON core_products;
         DROP FUNCTION walkthrough_product_checkpoint()",
    )
    .await?;
    sql.batch_execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES
         (1,1,'core.document.manage'),(1,1,'core.document.view') ON CONFLICT DO NOTHING",
    )
    .await?;
    bilibi_picklists::provision_deployment(&**sql, 1).await?;
    let linked_product: i64 = sql
        .query_one(
            "SELECT id FROM core_products WHERE tenant_id=1 AND code='UP-1'",
            &[],
        )
        .await?
        .get(0);
    admin.write(db, "core.document.create", json!({
        "name": "Import undo reference", "source": "external", "external_url": "https://example.test/import-undo",
        "related": [{"kind":"product","id": linked_product.to_string()}]
    })).await?;
    // Edit UP-2 so its version bumps to 2 and Undo must leave it alone.
    let edited_prod = sql
        .query_one(
            "SELECT id, version FROM core_products WHERE tenant_id=1 AND code='UP-2'",
            &[],
        )
        .await?;
    admin
        .write(
            db,
            "core.product.update",
            json!({
                "id": edited_prod.get::<_, i64>(0),
                "version": edited_prod.get::<_, i64>(1),
                "patch": {"name": "Undo Prod 2 (Edited)"}
            }),
        )
        .await?;
    admin
        .write(
            db,
            "base.bulk_data.import.undo",
            json!({"run_id": up_id, "version": up_cancelled.version}),
        )
        .await?;
    let up_undone = admin.settle(db, up_id).await;
    let remaining_prods: Vec<String> = sql
        .query(
            "SELECT code FROM core_products WHERE tenant_id=1 AND code LIKE 'UP-%' ORDER BY code",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    println!(
        "  cancelled product run undo: state={} removed={} edited={} remaining={remaining_prods:?} (prior create={})",
        up_undone.state.as_str(),
        up_undone.undo.removed,
        up_undone.undo.edited,
        up_cancelled.run.create
    );
    if up_undone.state != RunState::Undone
        || up_undone.undo.removed != 1
        || up_undone.undo.edited != 1
        || up_undone.undo.error != 1
        || remaining_prods != ["UP-1", "UP-2"]
    {
        return Err("cancelled product undo did not remove exactly untouched products".into());
    }

    println!(
        "\n== 6. JSONL load + null cells + Undo on core.company.create (/record/version pointer)"
    );
    let tabular_check = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.company.create", "dry_run": true,
                "columns": ["name", "status"],
                "rows": [
                    ["Company with null status", null],
                    ["Company with omitted status"],
                    [null, "active"]
                ]
            }),
        )
        .await?;
    let checked = admin
        .settle(db, tabular_check["id"].as_i64().ok_or("missing check id")?)
        .await;
    if checked.state != RunState::Previewed
        || checked.preview.create != 2
        || checked.preview.error != 1
    {
        return Err(
            "tabular preview did not treat null optional cells as absent while rejecting null required name"
                .into(),
        );
    }
    let co_jsonl = [
        json!({"name": "Alpha Universal Co", "code": "UNIVCO1", "status": "active"}).to_string(),
        json!({"name": "Beta Universal Co", "code": "UNIVCO2", "status": "active"}).to_string(),
        json!({"name": "Gamma Universal Co", "code": "UNIVCO3", "status": "pending"}).to_string(),
        json!({"name": "Null Status Co", "code": "UNIVCO4", "status": null}).to_string(),
        json!({"name": "Bad Status Co", "code": "UNIVCO5", "status": "bogus"}).to_string(),
    ]
    .join("\n");
    if admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({"record_type": "core.company.create", "jsonl": co_jsonl, "source_key": "missing"}),
        )
        .await
        .is_ok()
    {
        return Err("JSONL load accepted a source key absent from the payload".into());
    }
    let co_load = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.company.create",
                "file_name": "companies.jsonl",
                "jsonl": co_jsonl
            }),
        )
        .await?;
    let co_run_id = co_load["id"].as_i64().ok_or("co_run_id")?;
    let co_done = admin.settle(db, co_run_id).await;
    println!(
        "  company JSONL load: state={} create={} error={}",
        co_done.state.as_str(),
        co_done.run.create,
        co_done.run.error
    );
    if co_done.state != RunState::Completed || co_done.run.create != 4 || co_done.run.error != 1 {
        return Err(
            "company JSONL load did not accept null status and reject invalid status".into(),
        );
    }
    let linked_company: i64 = sql
        .query_one(
            "SELECT id FROM companies WHERE tenant_id=1 AND code='UNIVCO1'",
            &[],
        )
        .await?
        .get(0);
    sql.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'core.activity.manage') ON CONFLICT DO NOTHING",
        &[],
    ).await?;
    admin
        .write(
            db,
            "core.activity.create",
            json!({
                "tags": ["note"], "title": "Keep the linked company", "related": {"kind":"company","id": linked_company.to_string()}
            }),
        )
        .await?;
    let edited_co = sql
        .query_one(
            "SELECT id, version FROM companies WHERE tenant_id=1 AND code='UNIVCO2'",
            &[],
        )
        .await?;
    admin
        .write(
            db,
            "core.company.update",
            json!({
                "company_id": edited_co.get::<_, i64>(0),
                "version": edited_co.get::<_, i64>(1),
                "fields": {"name": "Beta Universal Co (Edited)"}
            }),
        )
        .await?;
    admin
        .write(
            db,
            "base.bulk_data.import.undo",
            json!({"run_id": co_run_id, "version": co_done.version}),
        )
        .await?;
    let co_undone = admin.settle(db, co_run_id).await;
    let remaining_cos: Vec<String> = sql
        .query(
            "SELECT code FROM companies WHERE tenant_id=1 AND code LIKE 'UNIVCO%' ORDER BY code",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    println!(
        "  company undo: state={} removed={} edited={} remaining={remaining_cos:?}",
        co_undone.state.as_str(),
        co_undone.undo.removed,
        co_undone.undo.edited
    );
    if co_undone.state != RunState::Undone
        || co_undone.undo.removed != 2
        || co_undone.undo.edited != 1
        || co_undone.undo.error != 1
        || remaining_cos != ["UNIVCO1", "UNIVCO2"]
    {
        return Err("company undo did not remove exactly untouched companies".into());
    }

    let duplicate_rows = [
        json!({"name":"Ada Manager","email":"ada@example.test","kind":"human","code":"bad\0code"}).to_string(),
        json!({"name":"Ada Manager","email":"ada@example.test","kind":"human","code":"ada_manager"}).to_string(),
        json!({"name":"Ada Manager","email":"ada@example.test","kind":"human","code":"erased-example"}).to_string(),
    ].join("\n");
    for dry_run in [false, true] {
        let matched = admin
            .write(
                db,
                "base.bulk_data.import.load",
                json!({
                    "record_type": "core/person.contacts", "jsonl": duplicate_rows,
                    "duplicates": "skip", "dry_run": dry_run,
                }),
            )
            .await?;
        let run = admin
            .settle(db, matched["id"].as_i64().ok_or("missing duplicate run")?)
            .await;
        let counts = if dry_run { run.preview } else { run.run };
        if counts.skip != 1 || counts.error != 2 || counts.create != 0 {
            return Err(
                "the NUL and reserved codes must fail while the valid matching row is skipped"
                    .into(),
            );
        }
    }

    println!("\n== 6b. Messy headers auto-map, and an unmapped Kind defaults to human");
    let messy_csv =
        "Contact Name,Mobile,E-mail\nAuto Mapped Person,+60 3-1234 5678,auto.mapped@import.test\n";
    let messy = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core/person.contacts",
                "file_name": "messy-contacts.csv",
                "csv": messy_csv,
            }),
        )
        .await?;
    let messy_run = admin
        .settle(db, messy["id"].as_i64().ok_or("missing messy run")?)
        .await;
    println!(
        "  contacts: state={} create={} error={}",
        messy_run.state.as_str(),
        messy_run.run.create,
        messy_run.run.error
    );
    if messy_run.run.create != 1 || messy_run.run.error != 0 {
        return Err("plain headers and the default Kind must import one contact".into());
    }
    let kind: String = sql
        .query_one(
            "SELECT kind FROM persons WHERE tenant_id=1 AND email='auto.mapped@import.test'",
            &[],
        )
        .await?
        .get(0);
    if kind != "human" {
        return Err(format!("an unmapped Kind must default to human, not {kind}").into());
    }
    let messy_company_csv =
        "Company Name,Reg No,Phone\nAuto Mapped Company Sdn Bhd,202401234567,+60 3-2222 3333\n";
    let messy_company = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core.company.create",
                "file_name": "messy-companies.csv",
                "csv": messy_company_csv,
            }),
        )
        .await?;
    let company_run = admin
        .settle(
            db,
            messy_company["id"].as_i64().ok_or("missing company run")?,
        )
        .await;
    println!(
        "  companies: state={} create={} error={}",
        company_run.state.as_str(),
        company_run.run.create,
        company_run.run.error
    );
    if company_run.run.create != 1 || company_run.run.error != 0 {
        return Err("plain company headers must import one company".into());
    }
    let (registration, phone): (Option<String>, Option<String>) = sql
        .query_one(
            "SELECT registration_number,phone FROM companies WHERE tenant_id=1 AND name='Auto Mapped Company Sdn Bhd'",
            &[],
        )
        .await
        .map(|row| (row.get(0), row.get(1)))?;
    if registration.as_deref() != Some("202401234567")
        || phone.as_deref() != Some("+60 3-2222 3333")
    {
        return Err(format!("company headers mapped to {registration:?} and {phone:?}").into());
    }

    println!("\n== 6c. Company Name is the company, Contact Name the person; undo removes both");
    let employed = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core/person.contacts",
                "file_name": "employed-contacts.csv",
                "csv": "Company Name,Contact Name,Mobile\nAUTO MAPPED COMPANY SDN. BHD.,Employed Contact,+60 12-000 0001\n",
            }),
        )
        .await?;
    let employed_id = employed["id"].as_i64().ok_or("missing employed run")?;
    let employed_run = admin.settle(db, employed_id).await;
    let linked = "SELECT count(*) FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id JOIN companies c ON c.tenant_id=a.tenant_id AND c.id=a.organisation_id WHERE a.tenant_id=1 AND p.name='Employed Contact' AND c.name='Auto Mapped Company Sdn Bhd'";
    let links: i64 = sql.query_one(linked, &[]).await?.get(0);
    println!(
        "  create={} error={} links={links}",
        employed_run.run.create, employed_run.run.error
    );
    if employed_run.run.create != 1 || links != 1 {
        return Err("a company column must create one contact and one affiliation".into());
    }
    admin
        .write(
            db,
            "base.bulk_data.import.undo",
            json!({"run_id": employed_id, "version": employed_run.version}),
        )
        .await?;
    let undone = admin.settle(db, employed_id).await;
    println!("  undo removed={}", undone.undo.removed);
    if undone.undo.removed != 1 {
        return Err("undo must remove the contact with its affiliation".into());
    }

    println!("\n== 6d. Updating matches keeps an unmapped Kind, and updates a company");
    sql.execute(
        "UPDATE persons SET kind='agent' WHERE tenant_id=1 AND email='auto.mapped@import.test'",
        &[],
    )
    .await?;
    for (record_type, csv) in [
        (
            "core/person.contacts",
            "Name,Email\nRenamed Person,auto.mapped@import.test\n",
        ),
        (
            "core.company.create",
            "Company Name,Status,Phone\nAUTO MAPPED COMPANY SDN BHD,active,+60 3-9999 0000\n",
        ),
    ] {
        let update = admin
            .write(
                db,
                "base.bulk_data.import.load",
                json!({"record_type": record_type, "csv": csv, "duplicates": "update"}),
            )
            .await?;
        let id = update["id"].as_i64().ok_or("missing update run")?;
        let run = admin.settle(db, id).await;
        println!(
            "  {record_type}: update={} error={}",
            run.run.update, run.run.error
        );
        if run.run.update != 1 {
            return Err(format!("{record_type} must update its match").into());
        }
        if record_type == "core.company.create" {
            let row = sql
                .query_one(
                    "SELECT record_id,message FROM base_bulk_data_rows WHERE tenant_id=1 AND run_id=$1 AND pass='run'",
                    &[&id],
                )
                .await?;
            let record: Option<String> = row.get(0);
            let message: Option<String> = row.get(1);
            if record.is_none() {
                return Err("a company update row must keep its record id".into());
            }
            if !message
                .as_ref()
                .is_some_and(|message| message.contains("Not applied by this update: Status"))
            {
                return Err(format!(
                    "a company update must name the columns it did not apply, got {message:?}"
                )
                .into());
            }
        }
    }
    let kind: String = sql
        .query_one(
            "SELECT kind FROM persons WHERE tenant_id=1 AND email='auto.mapped@import.test'",
            &[],
        )
        .await?
        .get(0);
    if kind != "agent" {
        return Err(format!("an unmapped Kind must not overwrite {kind}").into());
    }

    println!("\n== 6e. A matched contact's Company: linked once on update, named on skip");
    for (duplicates, company, updated, skipped, errors) in [
        ("skip", "Auto Mapped Company Sdn Bhd", 0, 1, 0),
        ("update", "Nowhere Holdings", 0, 0, 1),
        ("update", "Auto Mapped Company Sdn Bhd", 1, 0, 0),
        ("update", "Auto Mapped Company Sdn Bhd", 1, 0, 0),
    ] {
        let csv = format!("Name,Email,Company\nRenamed Person,auto.mapped@import.test,{company}\n");
        let load = admin
            .write(
                db,
                "base.bulk_data.import.load",
                json!({"record_type": "core/person.contacts", "csv": csv, "duplicates": duplicates}),
            )
            .await?;
        let id = load["id"].as_i64().ok_or("missing run")?;
        let run = admin.settle(db, id).await;
        let message: Option<String> = sql
            .query_one(
                "SELECT message FROM base_bulk_data_rows WHERE tenant_id=1 AND run_id=$1 AND pass='run'",
                &[&id],
            )
            .await?
            .get(0);
        println!("  {duplicates} {company}: {message:?}");
        if (run.run.update, run.run.skip, run.run.error) != (updated, skipped, errors) {
            return Err(format!("{duplicates} {company} recorded the wrong outcome").into());
        }
        if skipped == 1
            && !message.is_some_and(|message| message.contains("Company was not applied"))
        {
            return Err("a skipped row must say the company was not applied".into());
        }
    }
    let links: i64 = sql
        .query_one(
            "SELECT count(*) FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id WHERE a.tenant_id=1 AND p.email='auto.mapped@import.test'",
            &[],
        )
        .await?
        .get(0);
    if links != 1 {
        return Err(format!("updating twice must leave one affiliation, not {links}").into());
    }

    println!("\n== 6f. A row repeating an earlier row is checked as the run checks it");
    for (duplicates, name, expected) in [
        ("update", "Repeated Row", (1, 0, 0, 1)),
        ("skip", "Skipped Row", (1, 0, 1, 0)),
    ] {
        // The second row's email is bad: an update refuses it, a skip never reads it.
        let csv = format!(
            "Company Name,Email\n{name} Sdn Bhd,ok@import.test\n{name} SDN. BHD.,not-an-email\n"
        );
        let load = admin
            .write(
                db,
                "base.bulk_data.import.load",
                json!({"record_type": "core.company.create", "csv": csv, "duplicates": duplicates, "dry_run": true}),
            )
            .await?;
        let id = load["id"].as_i64().ok_or("missing run")?;
        let checked = admin.settle(db, id).await;
        let mapping = json!({"duplicates": duplicates, "fields": [
            {"field": "name", "column": "Company Name"},
            {"field": "email", "column": "Email"}
        ]});
        admin
            .write(
                db,
                "base.bulk_data.import.start",
                json!({"run_id": id, "version": checked.version, "mapping": mapping}),
            )
            .await?;
        let run = admin.settle(db, id).await;
        for (pass, counts) in [("preview", checked.preview), ("run", run.run)] {
            let counts = (counts.create, counts.update, counts.skip, counts.error);
            println!("  {duplicates} {pass}: create, update, skip, error = {counts:?}");
            if counts != expected {
                return Err(format!("{duplicates} {pass} must record {expected:?}").into());
            }
        }
    }

    println!(
        "\n== 6g. Contact sharing an email with a different person is reported clearly (#1209 2c)"
    );
    // Under skip, sharing an existing contact's email under a different name is a clear row error.
    for dry_run in [true, false] {
        let collision = admin
            .write(
                db,
                "base.bulk_data.import.load",
                json!({
                    "record_type": "core/person.contacts",
                    "duplicates": "skip",
                    "dry_run": dry_run,
                    "columns": ["name", "email", "phone", "company", "code"],
                    "rows": [["Different Person", "auto.mapped@import.test", null, null, null]]
                }),
            )
            .await?;
        let cid = collision["id"].as_i64().ok_or("missing collision run")?;
        let run = admin.settle(db, cid).await;
        let counts = if dry_run { run.preview } else { run.run };
        let pass_name = if dry_run { "preview" } else { "run" };
        let rows = admin
            .read(
                db,
                "base.bulk_data.import.rows",
                json!({"id": cid, "pass": pass_name}),
            )
            .await?;
        let message = rows[0]["message"].as_str().unwrap_or("");
        if counts.error != 1
            || counts.skip != 0
            || counts.update != 0
            || !message.contains("auto.mapped@import.test")
            || !message.contains("Renamed Person")
        {
            return Err(format!(
                "contact email conflict (skip, dry_run={dry_run}) must fail clearly, got counts={counts:?} message={message:?}"
            )
            .into());
        }
    }
    // Under update, an existing DB contact matched by email can still be renamed.
    let rename_existing = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core/person.contacts",
                "duplicates": "update",
                "columns": ["name", "email", "phone"],
                "rows": [["Renamed Again", "auto.mapped@import.test", null]]
            }),
        )
        .await?;
    let renamed_run = admin
        .settle(
            db,
            rename_existing["id"].as_i64().ok_or("missing rename run")?,
        )
        .await;
    let renamed_name: String = sql
        .query_one(
            "SELECT name FROM persons WHERE tenant_id=1 AND email='auto.mapped@import.test'",
            &[],
        )
        .await?
        .get(0);
    if renamed_run.run.update != 1 || renamed_run.run.error != 0 || renamed_name != "Renamed Again"
    {
        return Err(format!(
            "duplicates=update must still rename an existing DB contact, got counts={:?} name={renamed_name}",
            renamed_run.run
        )
        .into());
    }
    // Two different names sharing an email in the same file fail clearly under BOTH skip and update.
    for (duplicates, email) in [
        ("skip", "shared.skip@import.test"),
        ("update", "shared.update@import.test"),
    ] {
        for dry_run in [true, false] {
            let in_file = admin
                .write(
                    db,
                    "base.bulk_data.import.load",
                    json!({
                        "record_type": "core/person.contacts",
                        "duplicates": duplicates,
                        "dry_run": dry_run,
                        "columns": ["name", "email", "phone"],
                        "rows": [
                            ["Alice Shared", email, null],
                            ["Bob Shared", email.to_ascii_uppercase(), null]
                        ]
                    }),
                )
                .await?;
            let fid = in_file["id"]
                .as_i64()
                .ok_or("missing in-file conflict run")?;
            let run = admin.settle(db, fid).await;
            let counts = if dry_run { run.preview } else { run.run };
            let pass_name = if dry_run { "preview" } else { "run" };
            let rows = admin
                .read(
                    db,
                    "base.bulk_data.import.rows",
                    json!({"id": fid, "pass": pass_name}),
                )
                .await?;
            let second_message = rows[1]["message"].as_str().unwrap_or("");
            if counts.create != 1
                || counts.error != 1
                || counts.skip != 0
                || counts.update != 0
                || !second_message.contains("Alice Shared")
            {
                return Err(format!(
                    "in-file contact email collision ({duplicates}, dry_run={dry_run}) must create first and fail second, got counts={counts:?} msg={second_message:?}"
                )
                .into());
            }
        }
    }
    let create_anyway = admin
        .write(
            db,
            "base.bulk_data.import.load",
            json!({
                "record_type": "core/person.contacts",
                "duplicates": "create",
                "columns": ["name", "email", "phone", "company"],
                "rows": [["Bob Shared", "shared.skip@import.test", null, null]]
            }),
        )
        .await?;
    let ca_run = admin
        .settle(db, create_anyway["id"].as_i64().ok_or("missing ca run")?)
        .await;
    if ca_run.run.create != 1 || ca_run.run.error != 0 {
        return Err("duplicates=create must allow creating a contact sharing an email".into());
    }

    println!("\n== 6h. Search ranks import guide #1, guide covers key rules, and id aliases run_id (#1209 3b/3c/3d)");
    let (import_hits, guide) = {
        let client = db.get().await?;
        let hits = admin
            .registry
            .search(
                &**client,
                &admin.scope,
                "import",
                bilibi_agent_api::SearchOptions::default(),
            )
            .await?;
        let guide = admin
            .registry
            .guide(&**client, &admin.scope, "base.bulk_data")
            .await?;
        (hits, guide)
    };
    if import_hits.first().and_then(|hit| hit["type"].as_str()) != Some("guide")
        || import_hits.first().and_then(|hit| hit["key"].as_str()) != Some("base.bulk_data")
    {
        return Err(format!(
            "searching 'import' must rank base.bulk_data guide #1, got {:?}",
            import_hits.first()
        )
        .into());
    }
    let guide_body = guide["body"].as_str().unwrap_or("");
    for needle in [
        "No desk needed",
        "review_entries",
        "core.company.relationship.assign",
        "company",
        "duplicates",
        "different person",
        "null",
    ] {
        if !guide_body.contains(needle) {
            return Err(format!("import guide missing guidance for {needle:?}").into());
        }
    }
    let by_alias = admin
        .read(db, "base.bulk_data.import.get", json!({"id": co_run_id}))
        .await?;
    if by_alias["id"] != co_run_id {
        return Err("base.bulk_data.import.get must accept id as alias for run_id".into());
    }
    if admin
        .read(
            db,
            "base.bulk_data.import.get",
            json!({"run_id": co_run_id, "id": co_run_id + 1}),
        )
        .await
        .is_ok()
    {
        return Err("conflicting run_id and id must be refused".into());
    }
    if admin
        .read(db, "base.bulk_data.import.get", json!({}))
        .await
        .is_ok()
    {
        return Err("omitting both run_id and id must be refused".into());
    }
    // mapping.save intentionally does not alias id -> run_id (id reads as mapping ID).
    if admin
        .write(
            db,
            "base.bulk_data.mapping.save",
            json!({
                "id": co_run_id,
                "record_type": "core/person.contacts",
                "name": "Bad Alias",
                "mapping": {"fields": [{"field": "name", "column": "Name"}]}
            }),
        )
        .await
        .is_ok()
    {
        return Err("base.bulk_data.mapping.save must not accept id as alias for run_id".into());
    }

    println!("\n== 7. Raw upload (upload_raw, powers POST /api/v1/bulk-data/uploads)");
    let raw_jsonl = [
        json!({"code": "RAW-001", "name": "Raw Upload Item", "kind": "goods", "base_unit": "box"})
            .to_string(),
    ]
    .join("\n");
    let raw_options = UploadOptions {
        record_type: "core.product.create",
        format: Format::Jsonl,
        file_name: "raw-upload.jsonl",
        start_immediately: true,
        dry_run: false,
        duplicates: None,
        source_key: None,
        company: None,
    };
    let limit = raw_jsonl.len() as i64;
    sql.execute(
        "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
         VALUES('artifacts.max_bytes',0,'global',0,$1,false)",
        &[&json!(limit)],
    )
    .await?;
    let live_schema = admin
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.product.create"}),
        )
        .await?;
    let live_types = admin.read(db, "base.bulk_data.types", json!({})).await?;
    let product = live_types
        .as_array()
        .and_then(|types| {
            types
                .iter()
                .find(|entry| entry["key"] == "core.product.create")
        })
        .ok_or("missing Product import type")?;
    if live_schema["limits"]["max_bytes"] != limit || product["limits"]["max_bytes"] != limit {
        return Err("live import discovery did not report the lower Artifacts limit".into());
    }
    let refused = bulk
        .upload_raw(
            db,
            &admin.scope,
            raw_options.clone(),
            raw_jsonl.as_bytes(),
            None,
        )
        .await?;
    let staged: i64 = sql.query_one(
        "SELECT count(*) FROM base_bulk_data_runs WHERE tenant_id=1 AND file_name='raw-upload.jsonl'",
        &[],
    ).await?.get(0);
    if refused.is_ok() || staged != 0 {
        return Err(
            "JSONL normalization crossed the effective limit without an early refusal".into(),
        );
    }
    sql.execute(
        "UPDATE base_settings SET value=$1 WHERE key='artifacts.max_bytes' AND tenant_id=0 AND scope_type='global' AND scope_id=0",
        &[&json!(limit + 1)],
    ).await?;
    let raw_run = bulk
        .upload_raw(db, &admin.scope, raw_options, raw_jsonl.as_bytes(), None)
        .await?
        .map_err(|why| format!("raw upload refused at the exact normalized limit: {why}"))?;
    sql.execute("DELETE FROM base_settings WHERE key='artifacts.max_bytes' AND tenant_id=0 AND scope_type='global' AND scope_id=0", &[]).await?;
    let raw_done = admin.settle(db, raw_run.id).await;
    println!(
        "  raw upload run {}: state={} create={}",
        raw_done.id,
        raw_done.state.as_str(),
        raw_done.run.create
    );
    if raw_done.state != RunState::Completed || raw_done.run.create != 1 {
        return Err("raw JSONL upload did not create expected product".into());
    }

    let revoked = admin.plans.commit(db, &admin.scope, &RejectAfterDraft(&admin.browser), &[PlannedOperation {
        key: "base.bulk_data.import.load".into(),
        input: json!({"record_type":"core.product.create", "file_name":"revoked.jsonl", "jsonl":raw_jsonl}),
    }]).await;
    let (drafts, artifacts): (i64, i64) = {
        let row = sql.query_one(
            "SELECT count(DISTINCT r.id), count(a.id) FROM base_bulk_data_runs r
             LEFT JOIN base_artifacts a ON a.tenant_id=r.tenant_id AND a.owner_id='base.bulk_data' AND a.kind='import-source' AND a.subject=r.id::text
             WHERE r.tenant_id=1 AND r.file_name='revoked.jsonl'",
            &[],
        ).await?;
        (row.get(0), row.get(1))
    };
    if !matches!(
        revoked,
        Err(bilibi_agent_api::Error::Backend(
            bilibi_database::Error::Unauthorized
        ))
    ) || drafts != 1
        || artifacts != 0
    {
        return Err(
            "credential revocation between draft and artifact reservation did not stop staging"
                .into(),
        );
    }

    println!("\n== 8. Each Bulk data history requires its own capability");
    let histories = [
        ("admin.import.view", "base.bulk_data.import.list"),
        ("admin.export.view", "base.bulk_data.export.list"),
        ("admin.bulk-update.view", "base.bulk_data.update.list"),
    ];
    for (capability, denied) in histories {
        let removed = sql
            .execute(
                "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1",
                &[&capability],
            )
            .await?;
        if removed != 1 {
            return Err(format!("fixture does not grant {capability}").into());
        }
        for (_, key) in histories {
            let readable = admin.read(db, key, json!({})).await.is_ok();
            if readable != (key != denied) {
                return Err(format!("{key} access was wrong when {capability} was removed").into());
            }
        }
        let client = db.get().await?;
        let offers = bulk
            .offers(
                &**client,
                &admin.scope,
                "core/person.contacts",
                &Default::default(),
            )
            .await?;
        db.release();
        if offers.export != (capability != "admin.export.view")
            || offers.fields.is_empty() != (capability == "admin.bulk-update.view")
        {
            return Err(
                format!("record list actions were wrong when {capability} was removed").into(),
            );
        }
        sql.execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1)",
            &[&capability],
        )
        .await?;
    }

    let _ = stop.send(true);
    worker.await?;
    println!("\n== 9. Import history is the tenant's and needs no desk");
    let owner = admin.scope.user();
    sql.execute(
        "DELETE FROM user_desks WHERE tenant_id=1 AND person_id=(SELECT person_id FROM users WHERE tenant_id=1 AND id=$1)",
        &[&owner],
    ).await?;
    let no_desk = app.security.guard(db, &login.token).await?;
    if no_desk.current_company().is_some() {
        return Err("fixture unexpectedly has a current company".into());
    }
    let wrong_tenant: i64 = sql.query_one(
        "INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,format,header,row_count)
         VALUES(2,100,'core.product.create',$1,'other-tenant.csv','csv','[]',123) RETURNING id",
        &[&owner],
    ).await?.get(0);
    let colleague: i64 = sql.query_one(
        "INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,format,header,row_count)
         VALUES(1,1,'core.product.create',$1,'other-person.csv','csv','[]',124) RETURNING id",
        &[&(owner + 1000)],
    ).await?.get(0);
    let overview = registry
        .read(
            db,
            &no_desk,
            "base.bulk_data.import.list",
            &json!({"page_size": 100}),
        )
        .await?;
    let runs = overview["result"]
        .as_array()
        .ok_or("import history is not a list")?;
    let listed = |id: i64| runs.iter().any(|row| row["id"] == id);
    if !listed(run_id)
        || !listed(colleague)
        || listed(wrong_tenant)
        || runs
            .iter()
            .any(|row| row.get("summary_only").is_some() || row["file_name"].is_null())
    {
        return Err(
            "deskless history must list every run of the tenant, in full, and no other tenant's"
                .into(),
        );
    }
    registry
        .read(
            db,
            &no_desk,
            "base.bulk_data.import.get",
            &json!({"run_id":run_id}),
        )
        .await?;
    registry
        .read(
            db,
            &no_desk,
            "base.bulk_data.import.rows",
            &json!({"run_id":run_id}),
        )
        .await?;
    if registry
        .read(
            db,
            &no_desk,
            "base.bulk_data.import.get",
            &json!({"run_id":wrong_tenant}),
        )
        .await
        .is_ok()
    {
        return Err("deskless history opened another tenant's run".into());
    }
    println!("A person with no desk sees every run of the tenant, a colleague's included, and opens its rows");
    sql.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability='admin.import.view'",
        &[],
    ).await?;
    if registry
        .read(db, &no_desk, "base.bulk_data.import.list", &json!({}))
        .await
        .is_ok()
    {
        return Err("deskless history did not enforce import view permission".into());
    }
    println!("\nAll universal AI bulk import checks passed.");
    Ok(())
}
