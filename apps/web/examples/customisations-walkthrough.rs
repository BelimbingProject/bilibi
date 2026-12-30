//! Two-tenant customisations inventory and owner-operation walkthrough.
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_authz::grants::Grants;
use bilibi_base::session::session_id;
use bilibi_database::Db;
use bilibi_tenancy::{Authentication, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

fn request<'a>(
    db: &'a mut Db,
    scope: &'a Scope,
    credential: &'a str,
    input: LiveInput<'a>,
) -> LiveRequest<'a, Scope> {
    LiveRequest {
        db,
        scope,
        credential,
        input,
    }
}

/// The index page's request for `scope`, on the walkthrough's unit.
fn index<'a>(
    db: &'a mut Db,
    scope: &'a Scope,
    path: &'a HashMap<String, String>,
    query: &'a HashMap<String, String>,
) -> PageRequest<'a, Scope> {
    PageRequest {
        db,
        operation: "index",
        scope: Some(scope),
        path,
        query,
        body: &[],
        framed: false,
    }
}

fn row_for<'a>(html: &'a str, label: &str) -> &'a str {
    html.split("</tr>")
        .filter_map(|part| part.rsplit_once("<tr"))
        .map(|(_, row)| row)
        .find(|row| row.contains(label))
        .expect("rendered inventory row")
}

fn confirmation_event(html: &str, event: &str) -> Value {
    let button = html
        .split("<button")
        .find(|button| button.starts_with(" id=\"customisations-confirm-confirm\""))
        .and_then(|button| button.split_once('>').map(|(attrs, _)| attrs))
        .expect("rendered confirm button");
    assert!(button.contains(&format!("data-event=\"{event}\"")));
    let key = button
        .split_once("data-value-key=\"")
        .expect("versioned confirmation key")
        .1
        .split('"')
        .next()
        .expect("confirmation key");
    json!({"type":event, "key":key})
}

/// "What can I change here?" through the read contract, for both tenants.
async fn discovery(
    db: &mut bilibi_database::Db,
    contracts: &PageContracts,
    one: &Scope,
    two: &Scope,
    credential: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    const KEY: &str = "base.labels.customisations.discover";
    let section_ids = |answer: &Value| -> Vec<String> {
        answer["result"]["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|section| section["section"].as_str().map(str::to_owned))
            .collect()
    };
    let choice = |answer: &Value, subject: &str| -> Option<Value> {
        answer["result"]["choices"]
            .as_array()?
            .iter()
            .find(|choice| choice["subject"] == subject)
            .cloned()
    };

    // Every section answers, on one bounded page, with choices nobody changed.
    let all = contracts.read(db, one, KEY, &json!({})).await?;
    let sections = section_ids(&all);
    for id in [
        "base/labels.customisations",
        "base/custom_fields.customisations",
        "base/grid.customisations",
        "base/menu_order.customisations",
    ] {
        assert!(sections.iter().any(|section| section == id), "{id}");
    }
    let page = &all["meta"]["page"];
    assert_eq!(page["page_size"], 25);
    assert_eq!(all["result"]["choices"].as_array().map(Vec::len), Some(25));
    assert!(page["total"].as_u64().is_some_and(|total| total > 25));
    let last = contracts
        .read(db, one, KEY, &json!({"page": 1000000, "page_size": 100}))
        .await?;
    assert_eq!(last["result"]["choices"], json!([]));
    assert!(contracts
        .read(db, one, KEY, &json!({"page_size": 101}))
        .await
        .is_err());

    // By record kind: the label override, the custom field and the list's views.
    let company = contracts
        .read(
            db,
            one,
            KEY,
            &json!({"record_kind": "company", "page_size": 100}),
        )
        .await?;
    let word = choice(&company, "record:companies").ok_or("missing record label")?;
    assert_eq!(word["value"], "Tenant one word");
    assert_eq!(word["default"], "Companies");
    assert_eq!(word["source"], "tenant");
    assert_eq!(word["customised"], true);
    assert_eq!(word["target"], "tenant");
    let field = choice(&company, "company.walkthrough_field").ok_or("missing field")?;
    assert_eq!(field["value"]["label"], "Tenant one field");
    assert_eq!(field["value"]["kind"], "reference");
    assert_eq!(field["value"]["target"], "company");
    assert_eq!(field["value"]["position"], 10);
    assert_eq!(field["source"], "tenant");
    let add = choice(&company, "company").ok_or("missing record type")?;
    assert_eq!(add["value"], json!(["walkthrough_field"]));
    assert_eq!(add["limits"]["max_fields"], 50);
    assert_eq!(add["limits"]["active_fields"], 1);
    let views = choice(&company, "companies").ok_or("missing list views")?;
    assert_eq!(views["section"], "base/grid.customisations");
    assert_eq!(views["customised"], false);
    assert_eq!(views["value"], json!([]));
    assert!(choice(&company, "admin.labels").is_none());
    let labels = company["result"]["sections"]
        .as_array()
        .and_then(|sections| {
            sections
                .iter()
                .find(|section| section["section"] == "base/labels.customisations")
        })
        .ok_or("missing labels section")?;
    assert_eq!(labels["operations"]["change"][0]["key"], "base.labels.set");
    assert_eq!(labels["operations"]["change"][0]["available"], true);
    assert_eq!(labels["operations"]["restore"]["key"], "base.labels.clear");
    assert_eq!(labels["operations"]["verify"]["key"], "base.labels.list");
    assert!(labels["limits"]
        .as_str()
        .is_some_and(|limits| limits.contains("60")));

    let company_page = contracts
        .read(db, one, KEY, &json!({"on_page": "/companies"}))
        .await?;
    for subject in [
        "record:companies",
        "field:companies.name",
        "company",
        "company.walkthrough_field",
        "companies",
    ] {
        let found = choice(&company_page, subject)
            .unwrap_or_else(|| panic!("{subject} missing on /companies"));
        assert_eq!(found["on_page"], "/companies");
    }

    for (page, subjects) in [
        (
            "/documents",
            &[
                "record:documents",
                "field:documents.name",
                "field:document_revisions.label",
            ][..],
        ),
        (
            "/activities",
            &["record:activities", "field:activities.subject"][..],
        ),
        ("/geonames/countries", &["field:countries.country"][..]),
        ("/work-calendars", &["field:work_calendars.timezone"][..]),
        (
            "/companies/legal-entity-types",
            &["field:legal_entity_types.name"][..],
        ),
    ] {
        let listed = contracts
            .read(db, one, KEY, &json!({"on_page":page,"page_size":100}))
            .await?;
        for subject in subjects {
            assert!(
                choice(&listed, subject).is_some(),
                "{subject} missing on {page}"
            );
        }
        assert!(!section_ids(&listed)
            .iter()
            .any(|section| section == "base/grid.customisations"));
    }
    let columns = contracts
        .read(
            db,
            one,
            KEY,
            &json!({"on_page":"/companies","purpose":"rename a column"}),
        )
        .await?;
    assert!(choice(&columns, "field:companies.name").is_some());
    assert!(choice(&columns, "record:companies").is_none());
    assert!(columns["result"]["choices"]
        .as_array()
        .ok_or("missing column choices")?
        .iter()
        .all(|choice| !choice["subject"]
            .as_str()
            .unwrap_or_default()
            .starts_with("menu:")));
    let add_fields = contracts
        .read(
            db,
            one,
            KEY,
            &json!({"on_page":"/companies","purpose":"add field"}),
        )
        .await?;
    assert_eq!(add_fields["meta"]["page"]["total"], 1);
    assert_eq!(add_fields["result"]["choices"][0]["subject"], "company");

    for filters in [
        json!({"on_page":"/admin/labels", "record_kind":"company"}),
        json!({"record_kind":"Company"}),
        json!({"on_page":"?page=2"}),
        json!({"on_page":"/admin/labels/?page=2"}),
        json!({"on_page":"/admin/labels/"}),
        json!({"on_page":"/admin/labels#top"}),
        json!({"on_page":""}),
    ] {
        assert_eq!(
            contracts.read(db, one, KEY, &filters).await?["result"]["choices"],
            json!([])
        );
    }
    // By page, and by purpose.
    let here = contracts
        .read(db, one, KEY, &json!({"on_page": "/admin/labels"}))
        .await?;
    assert_eq!(here["meta"]["page"]["total"], 1);
    assert_eq!(here["result"]["choices"][0]["value"], "Second override");
    assert_eq!(here["result"]["choices"][0]["on_page"], "/admin/labels");
    let override_choice = &here["result"]["choices"][0];
    let token = override_choice["version"]
        .as_str()
        .ok_or("missing label version")?;
    assert_ne!(token, "0:0");
    assert_eq!(override_choice["input"]["version"], token);
    let clear = Call {
        scope: one,
        credential,
        service: "base/labels.customisations",
        event: "customisation.labels",
        contract: "base.labels.clear",
    };
    let input = override_choice["input"].clone();
    assert_eq!(
        contracts.preview(db, &clear, input.clone()).await?["valid"],
        true
    );
    contracts.commit(db, &clear, input).await?;
    let restored = contracts
        .read(db, one, KEY, &json!({"on_page": "/admin/labels"}))
        .await?;
    let default = &restored["result"]["choices"][0];
    assert_eq!(default["value"], "Labels");
    assert_eq!(default["source"], "default");
    assert_eq!(default["version"], "0:0");
    let mut input = default["input"].clone();
    input["label"] = json!("Second override");
    contracts
        .submit(
            db,
            &Call {
                scope: one,
                credential,
                service: "base/labels.pages",
                event: "save_field",
                contract: "base.labels.set",
            },
            input,
        )
        .await?;
    let order = contracts
        .read(db, one, KEY, &json!({"purpose": "Sidebar navigation"}))
        .await?;
    assert_eq!(section_ids(&order), ["base/menu_order.customisations"]);
    let preview = &order["result"]["sections"][0]["operations"]["preview"];
    assert_eq!(preview["key"], "base.menu_order.preview");

    let theirs = contracts
        .read(db, two, KEY, &json!({"on_page": "/companies"}))
        .await?;
    assert_eq!(
        choice(&theirs, "record:companies").ok_or("missing tenant two label")?["value"],
        "Tenant two word"
    );
    assert!(choice(&theirs, "company.walkthrough_field").is_none());
    db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,4,'base.custom-fields.view',false)", &[]).await?;
    let denied = contracts
        .read(db, one, KEY, &json!({"on_page": "/companies"}))
        .await?;
    assert!(choice(&denied, "company.walkthrough_field").is_none());
    assert!(choice(&denied, "record:companies").is_some());
    assert!(!section_ids(&denied)
        .iter()
        .any(|section| section == "base/custom_fields.customisations"));
    let logged: i64 = db.get().await?.query_one("SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=4 AND capability='base.custom-fields.view' AND NOT allowed", &[]).await?.get(0);
    assert_eq!(logged, 0);
    db.get().await?.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=4 AND capability='base.custom-fields.view'", &[]).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_CUSTOMISATIONS_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_CUSTOMISATIONS_DEMO=disposable on a disposable database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35567")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/labels.customisations")?;
    let token1 = uuid::Uuid::new_v4().simple().to_string();
    let token2 = uuid::Uuid::new_v4().simple().to_string();
    let (one, two) = {
        let client = db.get().await?;
        client.execute("INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 2,5,id FROM roles WHERE tenant_id=2 AND code='tenant_owner' ON CONFLICT DO NOTHING", &[]).await?;
        for (tenant, user, token) in [(1_i64, 4_i64, &token1), (2, 5, &token2)] {
            client.execute("INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,$2,$3,$4,now()+interval '1 hour','portable')", &[&session_id(token), &tenant, &user, &uuid::Uuid::new_v4().simple().to_string()]).await?;
        }
        (
            auth.authenticate(&**client, 1, 4, String::new()).await?,
            auth.authenticate(&**client, 2, 5, String::new()).await?,
        )
    };
    {
        let client = db.get().await?;
        let grants = bilibi_authz::effective_capabilities(&**client, &two).await?;
        assert!(grants.contains("base.labels.customisations.view"));
        assert!(grants.contains("base.custom-fields.manage"));
        assert!(!grants.contains("admin.audit.log.list"));
    }
    {
        let client = db.get().await?;
        client.execute("INSERT INTO base_settings(key, tenant_id, scope_type, scope_id, value, is_encrypted) VALUES('agent_api.plan_max_operations',0,'global',0,'7',false)", &[]).await?;
        let registry = app
            .services
            .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
        let key = "base.labels.customise";
        let viewer = auth.authenticate(&**client, 1, 2, String::new()).await?;
        assert!(matches!(
            registry.guide(&**client, &viewer, key).await,
            Err(bilibi_agent_api::Error::Forbidden)
        ));
        for (scope, available) in [(&one, true), (&viewer, false)] {
            let hits = registry
                .search(&**client, scope, key, Default::default())
                .await?;
            assert_eq!(hits.iter().any(|hit| hit["key"] == key), available);
        }
        let guide = registry.guide(&**client, &one, key).await?;
        let body = guide["body"].as_str().expect("guide body");
        let (instructions, contracts) = body
            .split_once("\n## Live contracts\n")
            .expect("live contracts section");
        let define = contracts
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|contract| contract["key"] == "base.custom_fields.define")
            .expect("custom field definition contract");
        assert_eq!(
            define["input"]["required"],
            json!(["record_type", "key", "label", "kind"])
        );
        let (example, watcher) = instructions
            .split_once("\n## Watcher preflight\n")
            .expect("watcher preflight section");
        assert!(example.contains("one atomic plan: 7."));
        assert!(example.contains("base.labels.clear"));
        assert!(
            example.contains("base.grid.view.delete using the ID from this setup's confirmed save")
        );
        assert!(example.contains("Archive the field only if this setup's confirmed save"));
        assert!(example.contains(
            "If attribution remains uncertain, report it and stop before proposing cleanup."
        ));
        assert!(!example.contains("base.rules.vocabulary"));
        assert!(watcher.contains("base.rules.vocabulary"));
        for limit in ["conditions", "examples", "facts_read", "values_per_list"] {
            assert!(watcher.contains(limit), "missing watcher limit {limit}");
        }
        assert!(watcher.contains("lower of actions and actions_per_run"));
        assert!(!body.contains("{{contract:") && !body.contains("{{plan_limit}}"));
    }
    let label_call = |scope, credential, contract| Call {
        scope,
        credential,
        service: "base/labels.pages",
        event: "save_field",
        contract,
    };
    for (scope, credential, label) in [
        (&one, token1.as_str(), "Tenant one word"),
        (&two, token2.as_str(), "Tenant two word"),
    ] {
        contracts
            .submit(
                db,
                &label_call(scope, credential, "base.labels.set"),
                json!({"kind":"record", "subject":"companies", "label":label, "version":"0:0"}),
            )
            .await?;
    }
    contracts.submit(db,
        &label_call(&one, &token1, "base.labels.set"),
        json!({"kind":"menu", "subject":"admin.labels", "label":"Second override", "version":"0:0"}),
    ).await?;
    contracts.submit(db, &Call { scope: &one, credential: &token1, service: "base/custom_fields.pages", event: "create", contract: "base.custom_fields.define" }, json!({"record_type":"company", "key":"walkthrough_field", "label":"Tenant one field", "kind":"reference", "target":"company"})).await?;
    discovery(db, &contracts, &one, &two, &token1).await?;
    // Personal list arrangements must not crowd tenant customisations out of
    // the first bounded history page. A separate Tenant Owner sees its own
    // receipt values while attribution remains restricted.
    let views = app
        .services
        .get::<bilibi_grid::PageViews>(bilibi_grid::PAGE_VIEWS)?;
    for i in 0..30 {
        let mut view = bilibi_grid::View::new("companies");
        view.add_column(if i % 2 == 0 { "name" } else { "code" });
        views.remember(db, &one, &view).await?;
    }
    let recent = contracts
        .read(db, &one, "base.labels.receipts", &json!({"limit":1}))
        .await?;
    assert!(
        !recent["result"]["receipts"]
            .as_array()
            .ok_or("missing receipts")?
            .is_empty(),
        "personal view state must not crowd out tenant history"
    );
    let mut cursor = None;
    let mut ids = std::collections::HashSet::new();
    for _ in 0..20 {
        let input = cursor.map_or_else(
            || json!({"limit":1}),
            |before| json!({"limit":1,"before":before}),
        );
        let page = contracts
            .read(db, &one, "base.labels.receipts", &input)
            .await?;
        for group in page["result"]["receipts"]
            .as_array()
            .ok_or("missing receipts")?
        {
            for change in group["changes"].as_array().ok_or("missing changes")? {
                assert!(
                    ids.insert(
                        change["mutation_id"]
                            .as_i64()
                            .ok_or("missing mutation id")?
                    ),
                    "cursor repeated a change"
                );
            }
        }
        cursor = page["result"]["next_before"].as_i64();
        if cursor.is_none() {
            break;
        }
    }
    assert!(
        cursor.is_none() && ids.len() >= 3,
        "cursor must reach all tenant changes"
    );
    let owner_history = contracts
        .read(db, &two, "base.labels.receipts", &json!({"limit":25}))
        .await?;
    let changes: Vec<_> = owner_history["result"]["receipts"]
        .as_array()
        .ok_or("missing owner receipts")?
        .iter()
        .flat_map(|group| group["changes"].as_array().into_iter().flatten())
        .collect();
    assert!(!changes.is_empty());
    for change in changes {
        assert_eq!(change["who"], "Restricted");
        for key in [
            "actor_type",
            "actor_id",
            "impersonator_id",
            "system_principal",
        ] {
            assert!(change.get(key).is_none());
        }
    }
    let path = HashMap::new();
    let query = HashMap::new();
    let a = pages.0.render(index(db, &one, &path, &query)).await?.html;
    let b = pages.0.render(index(db, &two, &path, &query)).await?.html;
    assert!(
        a.contains("Tenant one word")
            && a.contains("Tenant one field")
            && !a.contains("Tenant two word")
    );
    let attributed = row_for(&a, "Tenant one word");
    assert!(attributed.contains("Alex Admin") && attributed.contains("<time"));
    {
        db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,4,'admin.audit.log.list',false)", &[]).await?;
        // Whoever may change a section sees who changed it, as its History says.
        let editing = pages.0.render(index(db, &one, &path, &query)).await?.html;
        assert!(row_for(&editing, "Tenant one word").contains("Alex Admin"));
        db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,4,'base.labels.manage',false)", &[]).await?;
        let denied = pages.0.render(index(db, &one, &path, &query)).await?.html;
        let restricted = row_for(&denied, "Tenant one word");
        assert!(
            restricted.contains("Restricted")
                && !restricted.contains("Alex Admin")
                && restricted.contains("<time")
        );
        db.get().await?.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=4 AND capability IN ('admin.audit.log.list','base.labels.manage')", &[]).await?;
    }
    // Tenant two's owner may rename labels but holds no audit permission.
    let owned = row_for(&b, "Tenant two word");
    assert!(owned.contains("<time") && !owned.contains("Restricted"));
    assert!(
        b.contains("Tenant two word")
            && !b.contains("Tenant one word")
            && !b.contains("Tenant one field")
    );
    {
        db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,4,'base.custom-fields.view',false)", &[]).await?;
        let restricted = pages.0.render(index(db, &one, &path, &query)).await?.html;
        assert!(restricted.contains("Tenant one word"));
        assert!(restricted.contains("You do not have access to these sections"));
        assert!(
            restricted.contains("Archived custom fields")
                && !restricted.contains("Tenant one field")
        );
        db.get().await?.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=4 AND capability='base.custom-fields.view'", &[]).await?;
    }
    let mut live = pages
        .0
        .mount(index(db, &one, &path, &query))
        .await?
        .ok_or("missing live page")?;
    live.update(request(db, &one, &token1, LiveInput::Refresh))
        .await?;
    live.update(request(
        db,
        &one,
        &token1,
        LiveInput::Event(&json!({"type":"grid","op":"remove","spec":"actor"})),
    ))
    .await?;
    let refreshed = live
        .update(request(db, &one, &token1, LiveInput::Refresh))
        .await?
        .html;
    // Switched off, the column stays in the table tab to be shown again.
    let switch = refreshed
        .split_once("id=\"customisations-table-show-actor\"")
        .and_then(|(_, switch)| switch.split_once('>'))
        .ok_or("missing the switch of Changed by after hiding it")?
        .0;
    assert!(switch.contains("data-op=\"add\"") && switch.contains("Show Changed by"));
    let labels = contracts
        .read(db, &one, "base.labels.list", &json!({}))
        .await?;
    let label_rows = labels["result"].as_array().ok_or("missing labels")?;
    let mut shown = Vec::new();
    for (subject, word) in [
        ("companies", "Tenant one word"),
        ("admin.labels", "Second override"),
    ] {
        let label = label_rows
            .iter()
            .find(|row| row["subject"] == subject)
            .ok_or("missing label")?;
        let token = label["version"].as_str().ok_or("missing label version")?;
        let (id, revision) = token.split_once(':').ok_or("invalid label version")?;
        let open = json!({"type":"request_undo","key":format!("label:{id}@{revision}")});
        let dialog = live
            .update(request(db, &one, &token1, LiveInput::Event(&open)))
            .await?
            .html;
        assert!(dialog.contains(&format!("→ {word}?")));
        shown.push(confirmation_event(&dialog, "customisation.labels"));
    }
    let stale = live
        .update(request(db, &one, &token1, LiveInput::Event(&shown[0])))
        .await?
        .html;
    assert!(stale.contains("Tenant one word") && stale.contains("Second override"));
    let cleared = live
        .update(request(db, &one, &token1, LiveInput::Event(&shown[1])))
        .await?
        .html;
    assert!(cleared.contains("Tenant one word"));
    let labels = contracts
        .read(db, &one, "base.labels.list", &json!({}))
        .await?;
    let restored = labels["result"]
        .as_array()
        .ok_or("missing labels")?
        .iter()
        .find(|row| row["subject"] == "admin.labels")
        .ok_or("missing restored label")?;
    assert!(
        restored["label"].is_null(),
        "the override must be removed even though its receipt remains visible"
    );
    let fields = contracts
        .read(db, &one, "base.custom_fields.list", &json!({}))
        .await?;
    let field = fields["result"]
        .as_array()
        .ok_or("missing fields")?
        .iter()
        .find(|row| row["key"] == "walkthrough_field")
        .ok_or("missing field")?;
    let archive = json!({"type":"request_undo", "key":format!("custom_field:{}@{}", field["id"], field["version"])});
    let confirmation = live
        .update(request(db, &one, &token1, LiveInput::Event(&archive)))
        .await?
        .html;
    assert!(confirmation.contains("Approved watchers that use this field may stop running"));
    let commit = confirmation_event(&confirmation, "customisation.fields");
    contracts.submit(db,
        &Call { scope: &one, credential: &token1, service: "base/custom_fields.pages", event: "save_field", contract: "base.custom_fields.update" },
        json!({"record_type":"company","key":"walkthrough_field","label":"Renamed field","version":field["version"]}),
    ).await?;
    let rejected = live
        .update(request(db, &one, &token1, LiveInput::Event(&commit)))
        .await?
        .html;
    assert!(rejected.contains(bilibi_ui::stale_record()));
    assert!(!rejected.contains("Archived custom fields") && rejected.contains("Renamed field"));
    let fields = contracts
        .read(db, &one, "base.custom_fields.list", &json!({}))
        .await?;
    let field = fields["result"]
        .as_array()
        .ok_or("missing fields")?
        .iter()
        .find(|row| row["key"] == "walkthrough_field")
        .ok_or("missing field")?;
    let archive = json!({"type":"request_undo","key":format!("custom_field:{}@{}", field["id"], field["version"])});
    let confirmation = live
        .update(request(db, &one, &token1, LiveInput::Event(&archive)))
        .await?
        .html;
    let commit = confirmation_event(&confirmation, "customisation.fields");
    let after = live
        .update(request(db, &one, &token1, LiveInput::Event(&commit)))
        .await?
        .html;
    assert!(after.contains("Archived custom fields") && after.contains("Renamed field"));
    let other = pages.0.render(index(db, &two, &path, &query)).await?.html;
    assert!(other.contains("Tenant two word"));
    {
        let client = db.get().await?;
        client.execute("INSERT INTO base_settings(key, tenant_id, scope_type, scope_id, value, is_encrypted) VALUES('base.custom_fields.max_fields',1,'tenant',1,'1',false)", &[]).await?;
    }
    contracts.submit(db, &Call { scope: &one, credential: &token1, service: "base/custom_fields.pages", event: "create", contract: "base.custom_fields.define" }, json!({"record_type":"company", "key":"active_field", "label":"Active field", "kind":"text"})).await?;
    let fields = contracts
        .read(
            db,
            &one,
            "base.custom_fields.list",
            &json!({"include_archived":true}),
        )
        .await?;
    let archived = fields["result"]
        .as_array()
        .ok_or("missing fields")?
        .iter()
        .find(|row| row["key"] == "walkthrough_field")
        .ok_or("missing archived field")?;
    let restore = json!({"type":"request_undo", "key":format!("custom_field:{}@{}", archived["id"], archived["version"])});
    live.update(request(db, &one, &token1, LiveInput::Refresh))
        .await?;
    let confirmation = live
        .update(request(db, &one, &token1, LiveInput::Event(&restore)))
        .await?
        .html;
    assert!(
        confirmation.contains("archive one first")
            && !confirmation.contains("customisations-confirm-title")
    );
    println!(
        "PASS: tenant isolation, owner undo operations, section denials, picker refresh, revision-bound confirmations, actor disclosure and owner refusals"
    );
    Ok(())
}
