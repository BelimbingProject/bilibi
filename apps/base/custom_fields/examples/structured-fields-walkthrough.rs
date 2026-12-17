//! Structured custom fields (#685) through the real doors on a disposable,
//! migrated database: several choices from a governed pick-list and a record
//! field pointing at a company, kept in the contact's own JSON column, then
//! read through reports (Grid's scoped catalog) and global search; a company
//! field restricted for the reader's role leaves the record's History. Each line
//! is `ok` or `FAIL`; the run fails if any check does.
//!
//! ```text
//! BILIBI_CUSTOM_FIELDS_DEMO=disposable BILIBI_CUSTOM_FIELDS_ROOT=… DATABASE_URL=… APP_ORIGIN=… \
//!   cargo run -p bilibi-custom-fields --example structured-fields-walkthrough
//! ```
//!
//! Fixture setup with no page of its own is plain SQL and says so: the
//! fixture tenant's pick-lists, provisioned as a new tenant's are, and a
//! direct deny that keeps one account from seeing companies.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::os::unix::fs::DirBuilderExt;
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Default)]
struct Proof {
    failed: Vec<String>,
}
impl Proof {
    fn check(&mut self, label: &str, ok: bool) {
        println!("{} {label}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failed.push(label.into());
        }
    }
}

/// A plan's browser session, as the walkthrough fixture signs it in.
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

/// One signed-in person, calling operations as the pages and agents do.
struct Person<'a> {
    app: &'a bilibi_web::App,
    token: String,
    scope: Scope,
}
impl Person<'_> {
    /// A reviewed write: the preview, then (when it is valid) the commit.
    async fn plan(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, Failure> {
        let plans = self.app.services.get::<Plans>("base/agent_api.plans")?;
        let browser = Browser {
            app: self.app,
            token: &self.token,
        };
        let ops = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let preview = plans.preview(db, &browser, &ops).await?;
        if preview["valid"] != true {
            return Ok(preview);
        }
        Ok(plans.commit(db, &self.scope, &browser, &ops).await?)
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value, Failure> {
        let registry = self
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry.read(db, &self.scope, key, &input).await?["result"].clone())
    }
    /// The ids of the contacts a global search finds.
    async fn found(&self, db: &mut Db, text: &str) -> Result<Vec<String>, Failure> {
        let answer = self
            .read(db, "base.search.records", json!({"q": text}))
            .await?;
        Ok(answer["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|hit| hit["kind"] == "persons")
            .filter_map(|hit| hit["id"].as_str().map(str::to_owned))
            .collect())
    }
}

fn result(plan: &Value) -> &Value {
    &plan["results"][0]["result"]["result"]
}
fn refusals(plan: &Value) -> &Value {
    &plan["results"][0]["error"]["fields"]
}
fn custom<'a>(record: &'a Value, key: &str) -> &'a Value {
    record["custom"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["key"] == key))
        .map_or(&Value::Null, |item| &item["value"])
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_CUSTOM_FIELDS_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_CUSTOM_FIELDS_DEMO=disposable and use a disposable migrated DATABASE_URL"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let origin = std::env::var("APP_ORIGIN")?;
    let artifacts_root = std::env::var("BILIBI_CUSTOM_FIELDS_ROOT")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&artifacts_root)?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &origin)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    {
        let client = db.get().await?;
        // Fixture setup: the tenant's pick-lists, as a new tenant gets them;
        // reports, records and search for the fixture accounts, which an
        // administrator grants on the Roles page; and a direct deny that keeps
        // Sam Staff (user 3) from companies.
        bilibi_picklists::provision_deployment(&**client, 1).await?;
        client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,to_jsonb($1::text),false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value", &[&artifacts_root]).await?;
        client
            .batch_execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES
                 (1,1,'reports.view',true),(1,1,'reports.author',true),(1,1,'reports.share',true),(1,1,'reports.export',true),(1,1,'base.records.view',true),(1,1,'base.search.records.list',true),
                 (1,3,'reports.view',true),(1,3,'base.records.view',true),(1,3,'base.search.records.list',true),
                 (2,5,'reports.view',true),(2,5,'base.search.records.list',true),
                 (1,3,'admin.company.view',false),(1,3,'admin.company.list',false) ON CONFLICT DO NOTHING",
            )
            .await?;
    }
    let mut people = Vec::new();
    for email in [
        "admin@example.test",
        "manager@example.test",
        "staff@example.test",
        "manager@other.example.test",
    ] {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        people.push(Person {
            app: &app,
            token: login.token,
            scope,
        });
    }
    let (admin, manager, staff, other) = (&people[0], &people[1], &people[2], &people[3]);
    let mut proof = Proof::default();

    println!("-- definitions");
    let kinds = admin
        .read(db, "base.custom_fields.record_types", json!({}))
        .await?;
    let list = kinds["pick_lists"][0]["key"]
        .as_str()
        .ok_or("no standalone pick-list")?
        .to_owned();
    proof.check(
        "record types offer companies as a record field's target",
        kinds["record_kinds"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind["key"] == "company")),
    );
    let codes: Vec<String> = {
        let client = db.get().await?;
        client
            .query(
                "SELECT code FROM base_picklist_values WHERE tenant_id=1 AND list=$1 AND retired_on IS NULL ORDER BY position LIMIT 2",
                &[&list],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    let [first, second] = codes.as_slice() else {
        return Err(format!("pick-list {list} needs two active values").into());
    };
    for (key, label, kind, extra) in [
        ("memo", "Memo", "text", json!({})),
        ("site", "Site", "link", json!({})),
        ("old_note", "Old note", "text", json!({})),
        ("tags", "Tags", "choices", json!({"picklist": list})),
        (
            "partner",
            "Partner",
            "reference",
            json!({"target": "company"}),
        ),
    ] {
        let mut input = json!({"record_type": "person", "key": key, "label": label, "kind": kind});
        input
            .as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        let defined = admin.plan(db, "base.custom_fields.define", input).await?;
        if result(&defined)["key"] != key {
            println!("     {key}: {defined}");
        }
    }
    let wrong = admin
        .plan(db,
            "base.custom_fields.define",
            json!({"record_type": "person", "key": "bad_target", "label": "Bad", "kind": "reference", "target": "no_such_kind"}),
        )
        .await?;
    proof.check(
        "a record field must point at a mounted kind of record",
        refusals(&wrong)["target"].is_array(),
    );

    println!("-- values");
    let created = manager
        .plan(
            db,
            "core.person.create",
            json!({"name": "Zara Quill", "kind": "human", "custom": [
                {"key": "memo", "value": "Velvetine orchard"},
                {"key": "site", "value": "https://example.test/orchard"},
                {"key": "old_note", "value": "Quokkaberry"},
                {"key": "tags", "values": [first, second, first]},
                {"key": "partner", "value": "01"},
            ]}),
        )
        .await?;
    let zara = result(&created).clone();
    let zara_id = zara["id"]
        .as_i64()
        .ok_or_else(|| format!("no contact: {created}"))?;
    proof.check(
        "several choices are stored as one array of codes, each once, in the order chosen",
        custom(&zara, "tags") == &json!([first, second]),
    );
    proof.check(
        "a record field stores the record's id in its one spelling",
        custom(&zara, "partner") == "1",
    );
    let stored: Value = db
        .get()
        .await?
        .query_one(
            "SELECT custom_fields FROM persons WHERE tenant_id=1 AND id=$1",
            &[&zara_id],
        )
        .await?
        .get(0);
    proof.check(
        "the values live in the contact's own JSON column",
        stored["tags"] == json!([first, second]) && stored["partner"] == "1",
    );
    for (what, pair, key) in [
        (
            "an unknown code",
            json!({"key": "tags", "values": [first, "no-such-code"]}),
            "cf_tags",
        ),
        (
            "a single text value for several choices",
            json!({"key": "tags", "value": first}),
            "cf_tags",
        ),
        (
            "several values for a text field",
            json!({"key": "memo", "values": ["a", "b"]}),
            "cf_memo",
        ),
        (
            "a forged record id",
            json!({"key": "partner", "value": "999999"}),
            "cf_partner",
        ),
    ] {
        let refused = manager
            .plan(
                db,
                "core.person.create",
                json!({"name": "Refused", "kind": "human", "custom": [pair]}),
            )
            .await?;
        proof.check(
            &format!("{what} is refused on {key}"),
            refused["valid"] == false && refusals(&refused)[key].is_array(),
        );
    }

    println!("-- company reference pages with one connection");
    let defined = admin.plan(db, "base.custom_fields.define", json!({
        "record_type": "company", "key": "partner", "label": "Partner", "kind": "reference", "target": "company"
    })).await?;
    proof.check(
        "the company reference field is defined",
        result(&defined)["key"] == "partner",
    );
    let company = manager
        .read(db, "core.company.get", json!({"company_id": 1}))
        .await?;
    let held = manager.plan(db, "core.company.update", json!({"company_id": 1, "version": company["version"], "fields": {"custom": [{"key": "partner", "value": "1"}]}})).await?;
    proof.check(
        "the company holds its reference",
        result(&held)["company_id"] == 1,
    );
    let pages = app
        .services
        .get::<bilibi_ui::page::PageService<Scope, bilibi_database::Error>>("core/company.pages")?;
    let capacity = pool.status().max_size;
    pool.resize(1);
    for (operation, path, query) in [
        (
            "list",
            std::collections::HashMap::new(),
            std::collections::HashMap::from([("cols".into(), "name,cf_partner".into())]),
        ),
        (
            "detail",
            std::collections::HashMap::from([("id".into(), "1".into())]),
            std::collections::HashMap::new(),
        ),
    ] {
        let shown = pages
            .0
            .render(bilibi_ui::page::PageRequest {
                db,
                operation,
                scope: Some(&manager.scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await;
        proof.check(
            &format!("company {operation} renders a reference with one connection"),
            shown.as_ref().is_ok_and(|page| {
                page.html.contains("data-related-record")
                    && page.html.contains(if operation == "list" {
                        "company-1-cf-partner"
                    } else {
                        "company-cf-partner"
                    })
            }),
        );
    }
    let empty = std::collections::HashMap::new();
    let mut draft = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "create",
            scope: Some(&manager.scope),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("company create did not mount")?;
    let search = json!({"type": "validate_company", "custom_reference_search[cf_partner]": "Company 001", "parent[parent_search]": "Company 002"});
    let searched = draft
        .update(bilibi_ui::page::LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: bilibi_ui::page::LiveInput::Event(&search),
        })
        .await?;
    let refreshed = draft
        .update(bilibi_ui::page::LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: bilibi_ui::page::LiveInput::Refresh,
        })
        .await?;
    for record in ["company:1", "company:2"] {
        let hit = format!("data-value=\"{record}\"");
        proof.check(
            &format!("picker {record} survives refresh with fresh access and one connection"),
            searched.html.contains(&hit) && refreshed.html.contains(&hit),
        );
    }
    pool.resize(capacity);

    println!("-- fixture definitions retained after a pick-list module is removed");
    db.get().await?.execute("INSERT INTO base_custom_fields(tenant_id,record_type,key,label,kind,picklist,position) VALUES (1,'person','orphan_choice','Retained choice','choice','walkthrough.unmounted_choices',80),(1,'person','orphan_choices','Retained choices','choices','walkthrough.unmounted_choices',81)", &[]).await?;

    println!("-- the record field follows the target's access");
    let hidden = staff
        .plan(db,
            "core.person.create",
            json!({"name": "Hidden Partner", "kind": "human", "custom": [{"key": "partner", "value": "1"}]}),
        )
        .await?;
    proof.check(
        "a person who may not see companies cannot choose one",
        hidden["valid"] == false && refusals(&hidden)["cf_partner"].is_array(),
    );
    let read = staff
        .read(db, "core.person.get", json!({"person_id": zara_id}))
        .await?;
    let version = read["version"].clone();
    let edited = staff
        .plan(db,
            "core.person.update",
            json!({"person_id": zara_id, "version": version, "identity": {"name": "Zara Quill", "kind": "human"}, "custom": [{"key": "memo", "value": "Velvetine orchard, east gate"}]}),
        )
        .await?;
    proof.check(
        "they may still change another field of a contact that holds it",
        custom(result(&edited), "partner") == "1"
            && custom(result(&edited), "memo") == "Velvetine orchard, east gate",
    );
    let names = staff
        .read(
            db,
            "base.records.resolve",
            json!({"references": [{"kind": "company", "id": "1"}]}),
        )
        .await?;
    proof.check(
        "and the held company stays unnamed for them",
        names["references"]
            .as_array()
            .and_then(|items| items.first())
            .is_some_and(|item| item["label"].is_null()),
    );

    println!("-- reports");
    let fields = manager
        .read(db, "base.reports.fields", json!({"record_type": "persons"}))
        .await?;
    let specs = |fields: &Value| -> Vec<String> {
        fields["columns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|column| column["spec"].as_str().map(str::to_owned))
            .collect()
    };
    let offered = specs(&fields);
    proof.check(
        "Grid omits choice fields whose pick-list is no longer offered",
        !offered
            .iter()
            .any(|spec| spec == "cf_orphan_choice" || spec == "cf_orphan_choices"),
    );
    proof.check(
        "a report on contacts offers each active custom field as a column",
        ["cf_memo", "cf_tags", "cf_partner", "cf_old_note"]
            .iter()
            .all(|spec| offered.iter().any(|s| s == spec)),
    );
    let staff_offered = specs(
        &staff
            .read(db, "base.reports.fields", json!({"record_type": "persons"}))
            .await?,
    );
    proof.check(
        "a record field stays offered to root-table readers without company access",
        staff_offered.iter().any(|s| s == "cf_memo")
            && staff_offered.iter().any(|s| s == "cf_partner"),
    );
    let other_offered = specs(
        &other
            .read(db, "base.reports.fields", json!({"record_type": "persons"}))
            .await?,
    );
    proof.check(
        "another tenant's catalog has none of these fields",
        !other_offered.iter().any(|s| s.starts_with("cf_")),
    );
    let report = manager
        .plan(db,
            "base.reports.create",
            json!({"name": "Velvetine contacts", "record_type": "persons", "kind": "rows", "definition": {
                "columns": ["name", "cf_memo", "cf_tags", "cf_partner"],
                "filters": [{"column": "cf_memo", "test": "contains", "value": "velvetine"}],
                "sort": [{"column": "cf_memo"}],
            }}),
        )
        .await?;
    let report_id = result(&report)["id"]
        .as_i64()
        .ok_or_else(|| format!("no report: {report}"))?;
    let reports = app
        .services
        .get::<bilibi_base::reports::Reports>(bilibi_base::reports::SERVICE)?;
    let access = reports.access(db, &manager.scope, report_id).await?;
    proof.check(
        "reference report access is stable with unchanged permissions",
        access == reports.access(db, &manager.scope, report_id).await?,
    );
    for agg in ["sum", "avg", "min", "max"] {
        let refused = manager.plan(db, "base.reports.create", json!({
            "name": "Refused reference measure", "record_type": "persons", "kind": "summary",
            "definition": {"measures": [{"column": "cf_partner", "agg": agg}]}
        })).await?;
        proof.check(
            &format!("a reference {agg} measure is refused"),
            refused["valid"] == false,
        );
    }
    let run = manager
        .read(db, "base.reports.run", json!({"id": report_id}))
        .await?;
    let rows = run["rows"].as_array().cloned().unwrap_or_default();
    let company: String = db
        .get()
        .await?
        .query_one("SELECT name FROM companies WHERE tenant_id=1 AND id=1", &[])
        .await?
        .get(0);
    let cells = rows.first().map(|row| row[1].clone()).unwrap_or_default();
    let cell = |index: usize| {
        let value = &cells[index];
        value
            .get("value")
            .or(Some(value))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    proof.check(
        "the report filters, sorts and shows custom values: text, the codes chosen and the partner's name",
        rows.len() == 1
            && cell(1).contains("Velvetine")
            && cell(2) == format!("{first}, {second}")
            && cell(3) == company,
    );
    if rows.len() != 1 {
        println!("     {run}");
    }
    let staff_run = staff
        .read(db, "base.reports.run", json!({"id": report_id}))
        .await;
    proof.check(
        "the report is the author's: another reader cannot run it unshared",
        staff_run.is_err(),
    );
    let owned = manager
        .read(db, "base.reports.get", json!({"id": report_id}))
        .await?;
    manager
        .plan(
            db,
            "base.reports.share",
            json!({"id": report_id, "version": owned["version"], "everyone": true}),
        )
        .await?;
    let unnamed = staff
        .read(db, "base.reports.run", json!({"id": report_id}))
        .await?;
    proof.check(
        "staff keep the reference column without its name",
        unnamed["columns"]
            .as_array()
            .is_some_and(|columns| columns.iter().any(|c| c["spec"] == "cf_partner"))
            && unnamed["rows"][0][1][3] == "Restricted",
    );
    let prepared = manager
        .plan(
            db,
            "base.reports.prepare_export",
            json!({"id": report_id, "format": "csv"}),
        )
        .await?;
    let export = result(&prepared)["export"]
        .as_i64()
        .ok_or_else(|| format!("no prepared export: {prepared}"))?;
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));
    let ready: Result<bool, Failure> = async {
        for _ in 0..60 {
            let exports = reports.exports(db, &manager.scope, Some(report_id)).await?;
            if let Some(found) = exports
                .into_iter()
                .find(|entry| entry.id == export && entry.state != "queued")
            {
                return Ok(found.state == "ready" && found.path.is_some());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        Ok(false)
    }
    .await;
    let _ = stop.send(true);
    workers.await??;
    proof.check(
        "a reference export is ready and downloadable before revocation",
        ready? && reports.exported(db, &manager.scope, export).await.is_ok(),
    );
    {
        let client = db.get().await?;
        client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES (1,$1,'admin.company.list',true),(1,$1,'admin.company.view',false) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed", &[&manager.scope.user()]).await?;
    }
    proof.check(
        "a prepared reference export is refused after view access is revoked while list remains",
        matches!(
            reports.exported(db, &manager.scope, export).await,
            Err(bilibi_base::reports::ReportError::Refused(_))
        ),
    );
    let unnamed = manager
        .read(db, "base.reports.run", json!({"id": report_id}))
        .await?;
    proof.check(
        "company list permission without view never names a report reference",
        unnamed["rows"][0][1][3] == "Restricted" && !unnamed["rows"].to_string().contains(&company),
    );
    let grouped = manager
        .plan(db,
            "base.reports.create",
            json!({"name": "Contacts by tags", "record_type": "persons", "kind": "summary", "definition": {
                "groupings": [{"column": "cf_tags"}],
                "measures": [{"column": "cf_partner", "agg": "count"}],
            }}),
        )
        .await?;
    let grouped_id = result(&grouped)["id"].as_i64().ok_or("no summary report")?;
    let summary = manager
        .read(db, "base.reports.run", json!({"id": grouped_id}))
        .await?;
    proof.check(
        "a summary groups by a custom field and counts its one stored reference",
        summary["lines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty())
            && summary["total"][1][0] == 1,
    );

    for (partner, count) in [(1, 2), (2, 3)] {
        for n in 0..count {
            let created = admin
                .plan(
                    db,
                    "core.person.create",
                    json!({
                        "name": format!("Chart partner {partner} {n}"), "kind": "human",
                        "custom": [{"key": "partner", "value": partner.to_string()}],
                    }),
                )
                .await?;
            proof.check(
                "chart fixture contact is created",
                result(&created)["id"].is_number(),
            );
        }
    }
    let report_pages = app
        .services
        .get::<bilibi_ui::page::PageService<Scope, bilibi_database::Error>>("base/reports.pages")?;
    for columns in [["cf_partner", "kind"], ["kind", "cf_partner"]] {
        let grouped = manager.plan(db, "base.reports.create", json!({
            "name": "Restricted partner chart", "record_type": "persons", "kind": "summary",
            "definition": { "groupings": [{"column": columns[0]}, {"column": columns[1]}],
                "filters": [{"column": "name", "test": "contains", "value": "Chart partner"}],
                "chart": "bar" }
        })).await?;
        let id = result(&grouped)["id"].as_i64().ok_or("no partner chart")?;
        let path = std::collections::HashMap::from([("id".into(), id.to_string())]);
        let page = report_pages
            .0
            .render(bilibi_ui::page::PageRequest {
                db,
                operation: "show",
                scope: Some(&manager.scope),
                path: &path,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?;
        let figure = page
            .html
            .split("<figure")
            .nth(1)
            .and_then(|s| s.split("</figure>").next())
            .unwrap_or("");
        proof.check(
            &format!("chart keeps both unnamed groups on the {} axis", columns[0]),
            figure.matches("<rect ").count() == 2
                && figure.contains(": 2</title>")
                && figure.contains(": 3</title>"),
        );
    }

    println!("-- global search");
    proof.check(
        "a contact is found by a word of a custom text field",
        manager
            .found(db, "velvetine")
            .await?
            .contains(&zara_id.to_string()),
    );
    for (query, expected) in [
        ("zara velvetine", true),
        ("zara -velvetine", false),
        ("velvetine -zara", false),
    ] {
        proof.check(
            &format!("combined search: {query}"),
            manager
                .found(db, query)
                .await?
                .contains(&zara_id.to_string())
                == expected,
        );
    }
    proof.check(
        "a complete custom link matches PostgreSQL's plain-text alternative",
        manager
            .found(db, "https://example.test/orchard")
            .await?
            .contains(&zara_id.to_string()),
    );
    proof.check(
        "another tenant does not find it",
        other.found(db, "velvetine").await?.is_empty(),
    );
    proof.check(
        "a pick-list code is not searchable text",
        !manager
            .found(db, first)
            .await?
            .contains(&zara_id.to_string()),
    );
    proof.check(
        "an active field's text is found before it is archived",
        manager
            .found(db, "quokkaberry")
            .await?
            .contains(&zara_id.to_string()),
    );
    let definition = admin
        .read(
            db,
            "base.custom_fields.list",
            json!({"record_type": "person"}),
        )
        .await?;
    let old_version = definition
        .as_array()
        .and_then(|items| items.iter().find(|item| item["key"] == "old_note"))
        .map(|item| item["version"].clone())
        .ok_or("no old_note")?;
    admin
        .plan(
            db,
            "base.custom_fields.archive",
            json!({"record_type": "person", "key": "old_note", "version": old_version}),
        )
        .await?;
    proof.check(
        "an archived field's text no longer finds the record",
        !manager
            .found(db, "quokkaberry")
            .await?
            .contains(&zara_id.to_string()),
    );
    let after = specs(
        &manager
            .read(db, "base.reports.fields", json!({"record_type": "persons"}))
            .await?,
    );
    proof.check(
        "an archived field leaves the report columns",
        !after.iter().any(|s| s == "cf_old_note") && after.iter().any(|s| s == "cf_memo"),
    );

    println!("-- a restricted field leaves the record's History (#730)");
    admin
        .plan(
            db,
            "base.custom_fields.define",
            json!({"record_type": "company", "key": "segment", "label": "Segment", "kind": "text"}),
        )
        .await?;
    let company = admin
        .read(db, "core.company.get", json!({"company_id": 1}))
        .await?;
    let saved = admin
        .plan(db, "core.company.update", json!({"company_id": 1, "version": company["version"], "fields": {"custom": [{"key": "segment", "value": "Enterprise-SECRET"}]}}))
        .await?;
    proof.check(
        "the company's Segment holds Enterprise-SECRET",
        result(&saved)["company_id"] == 1,
    );
    // The History embed a company page mounts, as the reader opens it.
    let history = app
        .services
        .get::<bilibi_ui::page::PageService<Scope, bilibi_database::Error>>(
            "base/audit_views.history",
        )?;
    let trail = async |db: &mut Db, reader: &Scope| {
        let history = history.clone();
        let reader = reader.clone();
        let token = admin.token.clone();
        {
            let path = std::collections::HashMap::from([
                ("panel".to_owned(), "company-record-history".to_owned()),
                ("kinds".to_owned(), "company".to_owned()),
                ("id".to_owned(), "1".to_owned()),
            ]);
            let empty = std::collections::HashMap::new();
            let mut panel = history
                .0
                .mount(bilibi_ui::page::PageRequest {
                    db,
                    operation: "record",
                    scope: Some(&reader),
                    path: &path,
                    query: &empty,
                    body: &[],
                    framed: false,
                })
                .await?
                .ok_or("the History embed did not mount")?;
            let shown = panel
                .update(bilibi_ui::page::LiveRequest {
                    db,
                    scope: &reader,
                    credential: &token,
                    input: bilibi_ui::page::LiveInput::Refresh,
                })
                .await?;
            Ok::<String, Failure>(shown.html)
        }
    };
    let before = trail(db, &admin.scope).await?;
    proof.check(
        "unrestricted, History shows the Segment value",
        before.contains("Enterprise-SECRET"),
    );
    let role: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT pr.role_id FROM principal_roles pr JOIN roles r ON r.tenant_id=pr.tenant_id AND r.id=pr.role_id WHERE pr.tenant_id=1 AND pr.user_id=$1 AND r.grant_all ORDER BY pr.role_id LIMIT 1",
            &[&admin.scope.user()],
        )
        .await?
        .get(0);
    let restrictions = app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?;
    restrictions
        .put(db, &admin.scope, "companies", "cf_segment", &[role])
        .await?;
    let after = trail(db, &admin.scope).await?;
    proof.check(
        "restricted for the reader's role, History no longer shows the value",
        !after.contains("Enterprise-SECRET"),
    );
    proof.check(
        "and names the change as a withheld Custom fields › Segment",
        after.contains("Custom fields › Segment"),
    );
    proof.check(
        "while the unrestricted Partner value stays in History",
        after.contains("partner"),
    );
    restrictions
        .remove(db, &admin.scope, "companies", "cf_segment")
        .await?;
    proof.check(
        "once the restriction is removed, History shows the value again",
        trail(db, &admin.scope).await?.contains("Enterprise-SECRET"),
    );

    if proof.failed.is_empty() {
        println!("Structured custom fields walkthrough passed");
        Ok(())
    } else {
        Err(format!("{} checks failed: {:?}", proof.failed.len(), proof.failed).into())
    }
}
