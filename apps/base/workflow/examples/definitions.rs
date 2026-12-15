//! Manual walkthrough of tenant definitions (ADR 44) on a disposable database:
//! copy a code default, edit its draft, publish, run the published version,
//! restore an older one, and the refusals. Run with a migrated, empty
//! `DATABASE_URL` and `BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes`.
#[expect(
    dead_code,
    reason = "the shared reference module serves several walkthroughs, and each uses a different part of it"
)]
mod reference;

use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_workflow::{ClaimOptions, Engine, StartOptions, SERVICE};
use serde_json::{json, Value};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

const LIST: &str = "base.workflow.definitions.list";
const GET: &str = "base.workflow.definitions.get";
const VALIDATE: &str = "base.workflow.definitions.validate";
const DIFF: &str = "base.workflow.definitions.diff";
const SAVE: &str = "base.workflow.definitions.draft.save";
const PUBLISH: &str = "base.workflow.definitions.publish";
const RESTORE: &str = "base.workflow.definitions.restore";
const COPY: &str = "base.workflow.definitions.copy";

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: String,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, &self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

struct Person<'a> {
    browser: Browser<'a>,
    scope: Scope,
}
impl<'a> Person<'a> {
    async fn sign_in(app: &'a bilibi_web::App, db: &mut Db, email: &str) -> Outcome<Person<'a>> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok(Person {
            browser: Browser {
                app,
                token: login.token,
            },
            scope,
        })
    }
    /// A reviewed write: the preview, then the commit of what it showed.
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, String> {
        let app = self.browser.app;
        let plans = app
            .services
            .get::<Plans>("base/agent_api.plans")
            .map_err(|error| error.to_string())?;
        let ops = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let plan = plans
            .preview(db, &self.browser, &ops)
            .await
            .map_err(|error| format!("{error:?}"))?;
        if plan["valid"] != json!(true) {
            return Err(plan["results"][0]["error"].to_string());
        }
        plans
            .commit(db, &self.scope, &self.browser, &ops)
            .await
            .map(|result| result["results"][0]["result"]["result"].clone())
            .map_err(|error| format!("{error:?}"))
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Outcome<Value> {
        let registry = self
            .browser
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry.read(db, &self.scope, key, &input).await?["result"].clone())
    }
    async fn get(&self, db: &mut Db, id: i64) -> Outcome<Value> {
        self.read(db, GET, json!({"definition_id": id})).await
    }
    /// Saves `document` as the draft over the one just read, then publishes it.
    async fn publish(&self, db: &mut Db, id: i64, document: &Value) -> Result<Value, String> {
        let fence = |value: &Value| value["draft_version"].clone();
        let read = self.get(db, id).await.map_err(|error| error.to_string())?;
        let saved = self
            .write(
                db,
                SAVE,
                json!({"definition_id": id, "draft_version": fence(&read), "document": document}),
            )
            .await?;
        self.write(
            db,
            PUBLISH,
            json!({"definition_id": id, "draft_version": fence(&saved)}),
        )
        .await
    }
}

fn check(label: &str, condition: bool) -> Outcome {
    println!("{label}: {}", if condition { "ok" } else { "FAILED" });
    if condition {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}

/// The document with one step's setting changed.
fn with_setting(document: &Value, step: &str, name: &str, value: Value) -> Value {
    let mut document = document.clone();
    if let Some(steps) = document["steps"].as_array_mut() {
        for entry in steps.iter_mut().filter(|entry| entry["key"] == step) {
            entry["settings"][name] = value.clone();
        }
    }
    document
}

/// The document with `step` reached from `source` when that completes.
fn with_path(document: &Value, step: &str, source: &str) -> Value {
    let mut document = document.clone();
    if let Some(steps) = document["steps"].as_array_mut() {
        for entry in steps.iter_mut().filter(|entry| entry["key"] == step) {
            entry["depends_on"] = json!([{"step": source, "outcomes": ["completed"]}]);
        }
    }
    document
}

/// The document with one step taken out.
fn without_step(document: &Value, step: &str) -> Value {
    let mut document = document.clone();
    if let Some(steps) = document["steps"].as_array_mut() {
        steps.retain(|entry| entry["key"] != step);
    }
    document
}

async fn fingerprint(db: &mut Db, id: i64, version: i32) -> Outcome<String> {
    let found = db
        .get()
        .await?
        .query_one(
            "SELECT fingerprint FROM base_workflow_definition_versions WHERE definition_id=$1 AND version=$2",
            &[&id, &version],
        )
        .await?
        .get(0);
    db.release();
    Ok(found)
}

#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_WORKFLOW_DEMO").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes against a disposable database.".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_web::migrate(&mut db).await?;
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO workflow_reference_records(id,tenant_id) SELECT n,1 FROM generate_series(1,3) n ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    db.release();
    let app = bilibi_web::App::new(&pool, "https://definitions-walkthrough.localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(&mut db)
        .await?;
    let admin = Person::sign_in(&app, &mut db, "admin@example.test").await?;
    let viewer = Person::sign_in(&app, &mut db, "viewer@example.test").await?;
    let engine = app.services.get::<Engine>(SERVICE)?;

    let listed = admin.read(&mut db, LIST, json!({})).await?;
    check(
        "the list offers the code process as a default to copy",
        listed.as_array().is_some_and(|all| {
            all.iter()
                .any(|d| d["key"] == "reference.worker" && d["definition_id"].is_null())
        }),
    )?;
    let refused = viewer
        .write(&mut db, COPY, json!({"key": "reference.worker"}))
        .await;
    check(
        "a person without the capability cannot copy a default",
        refused.is_err(),
    )?;
    let copied = admin
        .write(&mut db, COPY, json!({"key": "reference.worker"}))
        .await?;
    let id = copied["definition_id"].as_i64().ok_or("no definition id")?;
    let read = admin.get(&mut db, id).await?;
    let document = read["draft"].clone();
    check(
        "the copy is a draft with the four steps of the code process",
        document["steps"].as_array().map(Vec::len) == Some(4) && read["published"].is_null(),
    )?;

    // The code process has a second step with no path to it; a definition
    // has one first step, so the copy says what to connect.
    let unconnected = admin
        .read(
            &mut db,
            VALIDATE,
            json!({"definition_id": id, "document": document}),
        )
        .await?;
    check(
        "validate names a step no path reaches",
        unconnected["problems"][0]["step"] == "notify",
    )?;
    let connected = with_path(&document, "notify", "publish");
    let edited = with_setting(&connected, "fetch", "batch", json!(10));
    let saved = admin
        .write(
            &mut db,
            SAVE,
            json!({"definition_id": id, "draft_version": read["draft_version"], "document": edited}),
        )
        .await?;
    let stale = admin
        .write(
            &mut db,
            SAVE,
            json!({"definition_id": id, "draft_version": read["draft_version"], "document": document}),
        )
        .await;
    check("a save over a draft that moved is refused", stale.is_err())?;
    let broken = with_setting(&edited, "fetch", "batch", json!(0));
    let validated = admin
        .read(
            &mut db,
            VALIDATE,
            json!({"definition_id": id, "document": broken}),
        )
        .await?;
    check(
        "validate names the step and field that are wrong",
        validated["valid"] == false
            && validated["problems"][0]["step"] == "fetch"
            && validated["problems"][0]["field"] == "batch",
    )?;
    let compared = admin
        .read(&mut db, DIFF, json!({"definition_id": id}))
        .await?;
    println!("changes: {}", compared["changes"]);

    let before = engine
        .start_run(
            &mut db,
            &admin.scope,
            "reference.worker",
            "reference.record",
            1,
            StartOptions::new("before"),
        )
        .await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "production").await?;
    let proof = admin
        .write(
            &mut db,
            PUBLISH,
            json!({"definition_id": id, "draft_version": saved["draft_version"]}),
        )
        .await;
    check(
        "publishing a step that sends outside asks for 2FA",
        proof.is_err_and(|error| error.contains("step_up") || error.contains("StepUp")),
    )?;
    // Without the step that sends outside there is no real risk to guard.
    let quiet = with_path(&without_step(&edited, "publish"), "notify", "render");
    let published = admin.publish(&mut db, id, &quiet).await?;
    check(
        "publishing without it asks for nothing and is version 1",
        published["published_version"] == 1,
    )?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;

    let first = fingerprint(&mut db, id, 1).await?;
    let run = engine
        .start_run(
            &mut db,
            &admin.scope,
            "reference.worker",
            "reference.record",
            2,
            StartOptions::new("after"),
        )
        .await?;
    check(
        "a run started before the publish keeps the code process",
        before.definition_fingerprint != first,
    )?;
    check(
        "a run started after it pins the published version",
        run.definition_version == 1 && run.definition_fingerprint == first,
    )?;
    let claimed = engine
        .claim_work(
            &mut db,
            &admin.scope,
            "walkthrough",
            ClaimOptions {
                executor_keys: Some(vec!["reference.fetch".into()]),
                run_ids: Some(vec![run.id]),
                ..ClaimOptions::default()
            },
        )
        .await?
        .ok_or("nothing to claim")?;
    check(
        "a worker reads the step's settings",
        claimed.work_item.input == json!({"batch": 10}),
    )?;

    let second = with_setting(&edited, "fetch", "batch", json!(20));
    let published = admin.publish(&mut db, id, &second).await?;
    check(
        "a second publish is version 2",
        published["published_version"] == 2,
    )?;
    check(
        "the first run still reads version 1",
        engine
            .get_run(&mut db, &admin.scope, run.id)
            .await?
            .run
            .definition_version
            == 1,
    )?;
    let read = admin.get(&mut db, id).await?;
    let restored = admin
        .write(
            &mut db,
            RESTORE,
            json!({"definition_id": id, "draft_version": read["draft_version"], "version": 1}),
        )
        .await?;
    let read = admin.get(&mut db, id).await?;
    check(
        "restore copies version 1 into the draft",
        read["draft"] == quiet && read["published"] == second,
    )?;
    let published = admin
        .write(
            &mut db,
            PUBLISH,
            json!({"definition_id": id, "draft_version": restored["draft_version"]}),
        )
        .await?;
    check(
        "publishing it is version 3 with version 1's fingerprint",
        published["published_version"] == 3 && fingerprint(&mut db, id, 3).await? == first,
    )?;

    let client = db.get().await?;
    let immutable = client
        .execute(
            "UPDATE base_workflow_definition_versions SET document='{}' WHERE definition_id=$1",
            &[&id],
        )
        .await;
    check("a published version cannot be changed", immutable.is_err())?;
    let recorded: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/workflow.definition' AND auditable_id=$1",
            &[&id.to_string()],
        )
        .await?
        .get(0);
    db.release();
    check(
        "the history holds every change to the definition",
        recorded >= 7,
    )?;
    println!("workflow definitions walkthrough passed");
    Ok(())
}
