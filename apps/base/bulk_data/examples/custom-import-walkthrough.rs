//! Custom-field CSV import through real operations and Queue, on a disposable
//! database. Fails on a wrong result; no source inspection or test harness.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_bulk_data::{BulkData, Run};
use bilibi_database::Db;
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{os::unix::fs::DirBuilderExt, time::Duration};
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
    app: &'a bilibi_web::App,
    token: &'a str,
    scope: Scope,
}
impl Person<'_> {
    async fn page(
        &self,
        db: &mut Db,
        id: i64,
    ) -> Result<Box<dyn LiveState<Scope, bilibi_database::Error>>, Failure> {
        let service = self
            .app
            .services
            .get::<PageService<Scope, bilibi_database::Error>>("base/bulk_data.pages")?;
        let mut page = service
            .0
            .mount(PageRequest {
                db,
                operation: "detail",
                scope: Some(&self.scope),
                path: &std::collections::HashMap::from([("id".into(), id.to_string())]),
                query: &std::collections::HashMap::new(),
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("import page did not mount")?;
        page.update(LiveRequest {
            db,
            scope: &self.scope,
            credential: self.token,
            input: LiveInput::Refresh,
        })
        .await?;
        Ok(page)
    }
    /// Renders New import as opened from `/imports/new?record_type=<key>`.
    async fn new_import(&self, db: &mut Db, record_type: &str) -> Result<String, Failure> {
        let service = self
            .app
            .services
            .get::<PageService<Scope, bilibi_database::Error>>("base/bulk_data.pages")?;
        let query = std::collections::HashMap::from([("record_type".into(), record_type.into())]);
        let mut page = service
            .0
            .mount(PageRequest {
                db,
                operation: "new",
                scope: Some(&self.scope),
                path: &std::collections::HashMap::new(),
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("new import page did not mount")?;
        Ok(page
            .update(LiveRequest {
                db,
                scope: &self.scope,
                credential: self.token,
                input: LiveInput::Refresh,
            })
            .await?
            .html)
    }
    async fn event(
        &self,
        db: &mut Db,
        page: &mut dyn LiveState<Scope, bilibi_database::Error>,
        event: Value,
    ) -> Result<LiveBody, Failure> {
        Ok(page
            .update(LiveRequest {
                db,
                scope: &self.scope,
                credential: self.token,
                input: LiveInput::Event(&event),
            })
            .await?)
    }
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, Failure> {
        let plans = self.app.services.get::<Plans>("base/agent_api.plans")?;
        let browser = Browser {
            app: self.app,
            token: self.token,
        };
        let ops = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let preview = plans.preview(db, &browser, &ops).await?;
        if preview["valid"] != true {
            return Err(format!("{key}: {preview}").into());
        }
        Ok(
            plans.commit(db, &self.scope, &browser, &ops).await?["results"][0]["result"]["result"]
                .clone(),
        )
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, Failure> {
        let registry = self
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry.read(db, &self.scope, key, &input).await?["result"].clone())
    }
    async fn run(&self, db: &Db, id: i64) -> Result<Run, Failure> {
        let bulk = self
            .app
            .services
            .get::<BulkData>(bilibi_bulk_data::SERVICE)?;
        let client = db.get().await?;
        Ok(bulk.run(&**client, &self.scope, id).await?)
    }
    async fn upload(&self, db: &mut Db, name: &str, csv: &str) -> Result<i64, Failure> {
        let bulk = self
            .app
            .services
            .get::<BulkData>(bilibi_bulk_data::SERVICE)?;
        bulk.upload(
            db,
            &self.scope,
            "core/person.contacts",
            name,
            csv.as_bytes(),
        )
        .await?
        .map_err(Into::into)
    }
    async fn pass(
        &self,
        db: &mut Db,
        id: i64,
        mapping: &Value,
        preview: bool,
    ) -> Result<Run, Failure> {
        self.write(
            db,
            if preview {
                "base.bulk_data.import.preview"
            } else {
                "base.bulk_data.import.start"
            },
            json!({"run_id":id,"version":self.run(db, id).await?.version,"mapping":mapping}),
        )
        .await?;
        self.settle(db, id).await
    }
    async fn settle(&self, db: &Db, id: i64) -> Result<Run, Failure> {
        for _ in 0..600 {
            let run = self.run(db, id).await?;
            if !run.state.working() || run.stopped {
                return Ok(run);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err("import did not settle in 60 seconds".into())
    }
}
fn check(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL {label}").into());
    }
    println!("ok {label}");
    Ok(())
}
fn value<'a>(record: &'a Value, key: &str) -> Option<&'a Value> {
    record["custom"]
        .as_array()?
        .iter()
        .find(|field| field["key"] == key)
        .map(|field| &field["value"])
}
fn offered(types: &Value, name: &str) -> bool {
    types
        .as_array()
        .into_iter()
        .flatten()
        .find(|kind| kind["key"] == "core/person.contacts")
        .and_then(|kind| kind["fields"].as_array())
        .is_some_and(|fields| fields.iter().any(|field| field["name"] == name))
}
fn import_mapping(mut mapping: Value) -> Value {
    mapping["fields"]
        .as_array_mut()
        .expect("walkthrough mapping")
        .push(json!({"field":"kind","value":"human"}));
    mapping
}
/// A viewer restricted from phones opens another person's run: the file's
/// phone column, headed otherwise, stays hidden on every path that shows it,
/// and they cannot remap the run to expose it. Their own upload shows in full.
async fn check_restricted_viewer(
    db: &mut Db,
    admin: &Person<'_>,
    viewer: &Person<'_>,
) -> Result<(), Failure> {
    let role: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='manager'",
            &[&admin.scope.tenant()],
        )
        .await?
        .get(0);
    admin
        .app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?
        .put(db, &admin.scope, "persons", "phone", &[role])
        .await?;
    let id = admin
        .upload(
            db,
            "private.csv",
            "Name,Email,Mobile\nPrivate Person,not-an-email,+60 19 765 4321\n",
        )
        .await?;
    let mapping = import_mapping(json!({"source_key":"Mobile","fields":[
        {"field":"name","column":"Name"},{"field":"email","column":"Email"},
        {"field":"phone","column":"Mobile"}
    ]}));
    check(
        "the private file's only row fails its check",
        admin.pass(db, id, &mapping, true).await?.preview.error == 1,
    )?;
    let bulk = admin
        .app
        .services
        .get::<BulkData>(bilibi_bulk_data::SERVICE)?;
    for (person, sees) in [(admin, true), (viewer, false)] {
        let (_, bytes, _) = bulk
            .failed_rows(db, &person.scope, id, bilibi_bulk_data::Pass::Preview)
            .await?;
        let file = String::from_utf8(bytes)?;
        let mut page = person.page(db, id).await?;
        let html = page
            .update(LiveRequest {
                db,
                scope: &person.scope,
                credential: person.token,
                input: LiveInput::Refresh,
            })
            .await?
            .html;
        let rows = person
            .read(
                db,
                "base.bulk_data.import.rows",
                json!({"run_id":id,"pass":"preview"}),
            )
            .await?
            .to_string();
        for (path, shown, open) in [
            ("failed-rows download", &file, "Private Person"),
            ("detail page sample rows", &html, "Private Person"),
            ("row results", &rows, "error"),
        ] {
            check(
                &format!("{path}: restricted column shown only to an unrestricted viewer ({sees})"),
                shown.contains(open) && shown.contains("765 4321") == sees,
            )?;
        }
    }
    let remap = import_mapping(json!({"fields":[
        {"field":"name","column":"Mobile"},{"field":"email","column":"Email"}
    ]}));
    let version = viewer.run(db, id).await?.version;
    for (action, key, input) in [
        (
            "check",
            "base.bulk_data.import.preview",
            json!({"run_id":id,"version":version,"mapping":remap}),
        ),
        (
            "start with a changed mapping",
            "base.bulk_data.import.start",
            json!({"run_id":id,"version":version,"mapping":remap}),
        ),
        (
            "save a mapping from",
            "base.bulk_data.mapping.save",
            json!({"run_id":id,"record_type":"core/person.contacts","name":"Remapped","mapping":remap}),
        ),
    ] {
        check(
            &format!("a person who did not upload the file cannot {action} it"),
            viewer
                .write(db, key, input)
                .await
                .is_err_and(|error| error.to_string().contains("Only the person who uploaded")),
        )?;
    }
    let mut page = viewer.page(db, id).await?;
    let html = viewer
        .event(db, &mut *page, json!({"type":"start"}))
        .await?
        .html;
    check(
        "pressing Import on a file that writes a restricted field says which field",
        html.contains("is restricted for you, so you cannot import it.")
            && viewer.run(db, id).await?.version == version,
    )?;
    let own = viewer
        .upload(
            db,
            "own.csv",
            "Name,Email,Mobile\nOwn Person,not-an-email,+60 19 111 2222\n",
        )
        .await?;
    let mut page = viewer.page(db, own).await?;
    let html = page
        .update(LiveRequest {
            db,
            scope: &viewer.scope,
            credential: viewer.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    let mapping = import_mapping(json!({"fields":[
        {"field":"name","column":"Name"},{"field":"email","column":"Email"}
    ]}));
    viewer.pass(db, own, &mapping, true).await?;
    let (_, bytes, _) = bulk
        .failed_rows(db, &viewer.scope, own, bilibi_bulk_data::Pass::Preview)
        .await?;
    check(
        "a restricted person sees their own upload in full",
        html.contains("Own Person") && String::from_utf8(bytes)?.contains("111 2222"),
    )?;
    Ok(())
}
#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_BULK_DATA_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_BULK_DATA_DEMO=disposable and use a disposable DATABASE_URL".into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "https://plat-685-rest.localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let mut logins = Vec::new();
    for email in [
        "admin@example.test",
        "manager@example.test",
        "manager@other.example.test",
    ] {
        logins.push(
            app.user
                .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
                .await?,
        );
    }
    let person = |index: usize, scope| Person {
        app: &app,
        token: &logins[index].token,
        scope,
    };
    let admin = person(0, app.security.guard(db, &logins[0].token).await?);
    let manager = person(1, app.security.guard(db, &logins[1].token).await?);
    let other = person(2, app.security.guard(db, &logins[2].token).await?);
    let chosen = manager.new_import(db, "core/person.contacts").await?;
    check(
        "an Import link's record type opens New import with it chosen",
        chosen.contains("id=\"import-csv-template\"")
            && chosen.contains("/imports/template?record_type=core/person.contacts"),
    )?;
    let unknown = manager.new_import(db, "core/no.such_records").await?;
    check(
        "a record type the person cannot import opens New import blank",
        !unknown.contains("id=\"import-csv-template\"")
            && !unknown.contains("core/no.such_records"),
    )?;
    // Fixture-only storage location; no business rows are written by SQL.
    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    {
        let client = db.get().await?;
        client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value", &[&json!(root)]).await?;
    }
    // Provision the fixture tenant's governed lists as installation does.
    let fields = app
        .services
        .get::<bilibi_custom_fields::CustomFields>(bilibi_custom_fields::SERVICE)?;
    let list = {
        let client = db.get().await?;
        bilibi_picklists::provision_deployment(&**client, 1).await?;
        fields
            .choice_lists(&**client, &admin.scope)
            .await?
            .into_iter()
            .find(|list| list.parent.is_none())
            .ok_or("no standalone pick-list")?
            .key
    };
    let choice = admin
        .write(
            db,
            "base.picklists.value.create",
            json!({"list":list,"code":"custom_import_choice","label":"Import choice"}),
        )
        .await?;
    admin.write(db, "base.custom_fields.define",json!({"record_type":"person","key":"category","label":"Category","kind":"choice","picklist":list})).await?;
    let mut definitions = Vec::new();
    for (key, kind) in [
        ("note", "text"),
        ("amount", "number"),
        ("day", "date"),
        ("vip", "boolean"),
        ("memo", "long_text"),
        ("site", "link"),
        ("telephone", "phone"),
        ("mailbox", "email"),
    ] {
        definitions.push(
            admin
                .write(
                    db,
                    "base.custom_fields.define",
                    json!({"record_type":"person","key":key,"label":key,"kind":kind}),
                )
                .await?,
        );
    }
    check(
        "active fields discovered without restarting",
        offered(
            &manager.read(db, "base.bulk_data.types", json!({})).await?,
            "cf_amount",
        ),
    )?;
    check(
        "other tenant does not discover these fields",
        !offered(
            &other.read(db, "base.bulk_data.types", json!({})).await?,
            "cf_amount",
        ),
    )?;
    let mut mapping = import_mapping(json!({"fields":[
        {"field":"name","column":"Name"},{"field":"email","column":"Email"},
        {"field":"cf_note","column":"Note"},{"field":"cf_amount","column":"Amount"},
        {"field":"cf_day","value":"2026-11-16"},{"field":"cf_vip","column":"VIP"},
        {"field":"cf_memo","value":"A long note"},{"field":"cf_site","value":"https://example.test"},
        {"field":"cf_telephone","value":"+60 12 345 6789"},{"field":"cf_mailbox","value":"custom@example.test"}
    ]}));
    mapping["fields"]
        .as_array_mut()
        .ok_or("mapping fields")?
        .push(json!({"field":"cf_category","value":choice["code"]}));
    let id = manager.upload(db, "custom.csv", "Name,Email,Note,Amount,VIP\nCustom Import,custom-import@example.test,Original,999999999999999999.123456,Yes\nBad Import,bad-import@example.test,Bad,1e99,maybe\n").await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    let listed = registry
        .call_in(
            &tx,
            &manager.scope,
            "base.bulk_data.import.list",
            &json!({}),
        )
        .await?;
    check(
        "the import list runs on the caller's open transaction",
        listed["result"]
            .as_array()
            .is_some_and(|runs| runs.iter().any(|run| run["id"].as_i64() == Some(id))),
    )?;
    tx.rollback().await?;
    let executor = Executor::from_services(
        &app.services,
        &pool,
        Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 10,
            max_runtime: Duration::from_secs(120),
        },
    )?;
    let (stop, receive) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { executor.run(receive).await });
    let preview = manager.pass(db, id, &mapping, true).await?;
    check(
        "dry run validates exact custom values and rejects bad input",
        preview.preview.create == 1 && preview.preview.error == 1,
    )?;
    check(
        "dry run writes no contacts",
        manager
            .read(
                db,
                "core.person.duplicates",
                json!({"email":"custom-import@example.test"}),
            )
            .await?
            == json!([]),
    )?;
    // The results hold the filter, so a step with no rows must keep them:
    // without it, seeing the checked rows again takes another check.
    let mut page = manager.page(db, id).await?;
    for (step, rows) in [("run", 0), ("preview", 2)] {
        let html = manager
            .event(
                db,
                &mut *page,
                json!({"type":"filters","filters[pass]":step}),
            )
            .await?
            .html;
        let shown = (1..=2)
            .filter(|row| html.contains(&format!("id=\"import-row-{row}\"")))
            .count();
        check(
            &format!("before any import, the {step} step shows {rows} rows and the results filter"),
            shown == rows && html.contains("id=\"import-results-pass\""),
        )?;
    }
    let real = manager.pass(db, id, &mapping, false).await?;
    check(
        "one valid row committed and one refused",
        real.run.create == 1 && real.run.error == 1,
    )?;
    let rows = manager
        .read(
            db,
            "core.person.duplicates",
            json!({"email":"custom-import@example.test"}),
        )
        .await?;
    let record_id = rows[0]["id"].clone();
    let record = manager
        .read(db, "core.person.get", json!({"person_id":record_id}))
        .await?;
    check(
        "decimal digits and entered scale survive CSV unchanged",
        value(&record, "amount") == Some(&json!("999999999999999999.123456")),
    )?;
    check(
        "yes/no accepted and stored in the owner dialect",
        value(&record, "vip") == Some(&json!("true")),
    )?;
    check(
        "all additional scalar types reach owner validation",
        value(&record, "mailbox") == Some(&json!("custom@example.test"))
            && value(&record, "telephone") == Some(&json!("+60 12 345 6789")),
    )?;
    check(
        "governed pick-list code reaches owner storage",
        value(&record, "category") == Some(&json!(choice["code"])),
    )?;
    let fixed = manager
        .upload(
            db,
            "fixed.csv",
            "Name,Email\nFixed Boolean,fixed-boolean@example.test\n",
        )
        .await?;
    let mut page = manager.page(db, fixed).await?;
    manager.event(db, &mut *page, json!({"type":"map", "map[f_name]":"c0", "map[f_email]":"c1", "map[f_kind]":"fixed", "map[v_kind]":"human", "map[f_cf_vip]":"fixed"})).await?;
    manager
        .event(db, &mut *page, json!({"type":"start"}))
        .await?;
    let fixed_run = manager.settle(db, fixed).await?;
    check(
        "untouched fixed Off switch imports false",
        fixed_run.run.create == 1
            && fixed_run.mapping.as_ref().is_some_and(|mapping| {
                mapping
                    .fields
                    .iter()
                    .any(|field| field.field == "cf_vip" && field.value.as_deref() == Some("false"))
            }),
    )?;
    let fixed_records = manager
        .read(
            db,
            "core.person.duplicates",
            json!({"email":"fixed-boolean@example.test"}),
        )
        .await?;
    let fixed_record = manager
        .read(
            db,
            "core.person.get",
            json!({"person_id":fixed_records[0]["id"]}),
        )
        .await?;
    check(
        "fixed Off reaches the owner's stored custom value",
        value(&fixed_record, "vip") == Some(&json!("false")),
    )?;
    manager
        .write(
            db,
            "base.bulk_data.mapping.save",
            json!({"record_type":"core/person.contacts","name":"Custom values","mapping":mapping}),
        )
        .await?;
    check(
        "saved mappings retain custom field names",
        manager
            .read(
                db,
                "base.bulk_data.mapping.list",
                json!({"record_type":"core/person.contacts"}),
            )
            .await?
            .to_string()
            .contains("cf_amount"),
    )?;
    let update = manager
        .upload(
            db,
            "update.csv",
            "Name,Email,Note\nCustom Import Updated,custom-import@example.test,Changed\n",
        )
        .await?;
    let update_mapping = import_mapping(
        json!({"duplicates":"update","fields":[{"field":"name","column":"Name"},{"field":"email","column":"Email"},{"field":"cf_note","column":"Note"}]}),
    );
    check(
        "duplicate update uses the owner update contract",
        manager
            .pass(db, update, &update_mapping, false)
            .await?
            .run
            .update
            == 1,
    )?;
    let updated = manager
        .read(db, "core.person.get", json!({"person_id":record_id}))
        .await?;
    check(
        "mapped key changes and unmapped custom keys remain",
        value(&updated, "note") == Some(&json!("Changed"))
            && value(&updated, "amount") == value(&record, "amount"),
    )?;
    let invalid = manager
        .upload(
            db,
            "invalid.csv",
            "Name,Email,Site\nInvalid Link,invalid-link@example.test,javascript:alert(1)\n",
        )
        .await?;
    let invalid_mapping = import_mapping(
        json!({"fields":[{"field":"name","column":"Name"},{"field":"cf_site","column":"Site"}]}),
    );
    check(
        "owner semantic validation refuses an invalid link",
        manager
            .pass(db, invalid, &invalid_mapping, false)
            .await?
            .run
            .error
            == 1,
    )?;
    admin
        .write(
            db,
            "base.picklists.value.retire",
            json!({"list":list,"code":choice["code"],"version":choice["version"]}),
        )
        .await?;
    let retired = manager
        .upload(db, "retired.csv", "Name\nRetired Choice\n")
        .await?;
    let retired_mapping = import_mapping(
        json!({"fields":[{"field":"name","column":"Name"},{"field":"cf_category","value":choice["code"]}]}),
    );
    check(
        "new record cannot choose a retired governed value",
        manager
            .pass(db, retired, &retired_mapping, false)
            .await?
            .run
            .error
            == 1,
    )?;
    stop.send(true)?;
    worker.await??;
    let queued = manager
        .upload(
            db,
            "queued.csv",
            "Name,Email,Note\nQueued Import,queued-import@example.test,Must refuse\n",
        )
        .await?;
    manager.write(db, "base.bulk_data.import.start",json!({"run_id":queued,"version":manager.run(db, queued).await?.version,"mapping":update_mapping})).await?;
    let note = &definitions[0];
    admin
        .write(
            db,
            "base.custom_fields.archive",
            json!({"record_type":"person","key":"note","version":note["version"]}),
        )
        .await?;
    check(
        "archived field leaves the import catalog",
        !offered(
            &manager.read(db, "base.bulk_data.types", json!({})).await?,
            "cf_note",
        ),
    )?;
    let stale = manager
        .upload(
            db,
            "stale.csv",
            "Name,Email,Note,Amount,VIP\nStale Import,stale-import@example.test,Must refuse,1,No\n",
        )
        .await?;
    check("saved mapping with archived key is refused before writing", manager.write(db, "base.bulk_data.import.start",json!({"run_id":stale,"version":manager.run(db, stale).await?.version,"mapping":update_mapping})).await.is_err())?;
    let saved = manager
        .read(
            db,
            "base.bulk_data.mapping.list",
            json!({"record_type":"core/person.contacts"}),
        )
        .await?;
    let mut page = manager.page(db, stale).await?;
    let applied = manager.event(db, &mut *page, json!({"type":"apply_mapping", "saved[id]":saved[0]["id"].as_i64().ok_or("saved mapping id")?.to_string()})).await?;
    check(
        "applying an archived mapping shows its unavailable field and refusal",
        applied.html.contains("cf_note (unavailable)")
            && applied.html.contains("needs fixing first"),
    )?;
    manager.event(db, &mut *page, json!({"type":"map", "map[f_name]":"c0", "map[f_email]":"c1", "map[f_kind]":"fixed", "map[v_kind]":"human", "map[duplicates]":"update"})).await?;
    for action in ["preview", "start"] {
        manager
            .event(db, &mut *page, json!({"type":action}))
            .await?;
        check(
            "editing another control retains the archived mapping and refuses use",
            manager.run(db, stale).await?.pass.is_none(),
        )?;
    }
    manager.event(db, &mut *page, json!({"type":"map", "map[f_name]":"c0", "map[f_email]":"c1", "map[f_kind]":"fixed", "map[v_kind]":"human", "map[f_cf_note]":""})).await?;
    manager
        .event(db, &mut *page, json!({"type":"preview"}))
        .await?;
    check(
        "explicitly removing the unavailable mapping allows checking",
        manager.run(db, stale).await?.pass == Some(bilibi_bulk_data::Pass::Preview),
    )?;
    check(
        "other tenant cannot reuse this custom mapping",
        other
            .write(
                db,
                "base.bulk_data.mapping.save",
                json!({"record_type":"core/person.contacts","name":"Foreign","mapping":mapping}),
            )
            .await
            .is_err(),
    )?;
    let executor = Executor::from_services(
        &app.services,
        &pool,
        Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 10,
            max_runtime: Duration::from_secs(120),
        },
    )?;
    let (stop, receive) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { executor.run(receive).await });
    check(
        "checking after explicit removal succeeds",
        manager.settle(db, stale).await?.preview.create == 1,
    )?;
    check(
        "field archived after queueing refuses the row instead of dropping its value",
        manager.settle(db, queued).await?.run.error == 1,
    )?;
    check_restricted_viewer(db, &admin, &manager).await?;
    stop.send(true)?;
    worker.await??;
    println!("Custom import walkthrough passed");
    Ok(())
}
