//! Exports from one fixture tenant and previews and applies in the other
//! through the same Registry and Plans that dispatch agent operations.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error, Registry,
};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error + Send + Sync>;
const EXPORT: &str = "base.setup_packs.export";
const PREVIEW: &str = "base.setup_packs.preview";
const APPLY: &str = "base.setup_packs.apply";
const SET: &str = "base.labels.set";
const DEFINE: &str = "base.custom_fields.define";
const LABEL: &str = "admin.labels";
const OTHER_LABEL: &str = "admin.custom_fields";

struct Person<'a> {
    app: &'a bilibi_web::App,
    token: String,
    scope: Scope,
}

impl PlanAuthority for Person<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, &self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

impl<'a> Person<'a> {
    async fn login(app: &'a bilibi_web::App, db: &mut Db, email: &str) -> Result<Self, Failure> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok(Self {
            app,
            token: login.token,
            scope,
        })
    }

    fn plans(&self) -> Result<std::sync::Arc<Plans>, Failure> {
        Ok(self.app.services.get("base/agent_api.plans")?)
    }

    async fn read(&self, db: &mut Db, key: &str, input: &Value) -> Result<Value, Failure> {
        let registry = self
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry.read(db, &self.scope, key, input).await?["result"].clone())
    }

    async fn write(&self, db: &mut Db, operations: &[PlannedOperation]) -> Result<Value, Failure> {
        let plans = self.plans()?;
        let preview = plans.preview(db, self, operations).await?;
        if preview["valid"] != true {
            return Err(format!(
                "The operation plan refused the dry run: {}",
                preview["results"]
            )
            .into());
        }
        Ok(plans.commit(db, &self.scope, self, operations).await?)
    }
}

fn op(key: &str, input: Value) -> PlannedOperation {
    PlannedOperation {
        key: key.into(),
        input,
    }
}

fn set_label(subject: &str, label: &str) -> PlannedOperation {
    op(
        SET,
        json!({"kind":"menu", "subject":subject, "label":label, "version":"0:0"}),
    )
}

fn apply(request: &Value, preview: &Value) -> PlannedOperation {
    let mut input = request.clone();
    input["expected_additions"] = preview["expected_additions"].clone();
    op(APPLY, input)
}

fn check(label: &str, pass: bool) -> Result<(), Failure> {
    if !pass {
        return Err(label.to_owned().into());
    }
    println!("ok  {label}");
    Ok(())
}

async fn counts(db: &Db, tenant: i64) -> Result<(i64, i64, i64, i64), Failure> {
    let client = db.get().await?;
    let row = client.query_one(
        "SELECT (SELECT count(*) FROM base_labels WHERE tenant_id=$1),
                (SELECT count(*) FROM base_custom_fields WHERE tenant_id=$1),
                (SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='label'),
                (SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='custom_field')",
        &[&tenant],
    ).await?;
    Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
}

async fn round_trip(
    db: &mut Db,
    source: &Person<'_>,
    target: &Person<'_>,
) -> Result<Value, Failure> {
    let field = json!({
        "record_type":"company", "key":"contract_stage", "label":"Contract stage",
        "help":"The stage of the contract", "kind":"choice",
        "picklist":"core.document.status", "watcher_condition":true
    });
    source
        .write(
            db,
            &[set_label(LABEL, "Vocabulary"), op(DEFINE, field.clone())],
        )
        .await?;
    let selection = json!({
        "labels":[{"kind":"menu","subject":LABEL}],
        "custom_fields":[{"record_type":"company","key":"contract_stage"}]
    });
    let pack = source.read(db, EXPORT, &selection).await?;
    check(
        "Tenant A exports the definition and override in version 3",
        pack == json!({
            "version":3,
            "labels":[{"kind":"menu","subject":LABEL,"label":"Vocabulary"}],
            "custom_fields":[field], "views":[], "watchers":[]
        }),
    )?;
    check(
        "Tenant B cannot export definitions and overrides held only by tenant A",
        target.read(db, EXPORT, &selection).await.is_err(),
    )?;

    let request = json!({
        "pack":pack, "picklist_map":[{"from":"core.document.status","to":"core.document.category"}]
    });
    let difference = target.read(db, PREVIEW, &request).await?;
    check(
        "Tenant B previews both additions and maps the destination pick-list",
        difference["ready"] == true
            && difference["additions"]["labels"][0]["label"] == "Vocabulary"
            && difference["additions"]["custom_fields"][0]["picklist"] == "core.document.category"
            && counts(db, target.scope.tenant()).await? == (0, 0, 0, 0),
    )?;

    let write = apply(&request, &difference);
    let outcome = target.write(db, std::slice::from_ref(&write)).await?;
    check(
        "Tenant B applies both owner changes with one audit row each",
        outcome["results"][0]["result"]["result"]
            == json!({"labels_added":1,"custom_fields_added":1,"views_added":0,"watchers_added":0})
            && counts(db, target.scope.tenant()).await? == (1, 1, 1, 1)
            && counts(db, source.scope.tenant()).await? == (1, 1, 1, 1),
    )?;
    let repeat = target.read(db, PREVIEW, &request).await?;
    check(
        "A repeat import shows an empty difference",
        repeat
            == json!({
                "ready":true,"additions":{"labels":[],"custom_fields":[],"views":[],"watchers":[]},
                "expected_additions":{"labels":[],"custom_fields":[],"views":[],"watchers":[]},
                "collisions":[],"missing":[],"invalid":[]
            }),
    )?;
    let outcome = target.write(db, &[write]).await?;
    check(
        "Reapplying the original reviewed request writes no rows or audit changes",
        outcome["results"][0]["result"]["result"]
            == json!({"labels_added":0,"custom_fields_added":0,"views_added":0,"watchers_added":0})
            && counts(db, target.scope.tenant()).await? == (1, 1, 1, 1),
    )?;
    Ok(request)
}

async fn shared_views(
    db: &mut Db,
    source: &Person<'_>,
    target: &Person<'_>,
) -> Result<(), Failure> {
    let client = db.get().await?;
    let source_role: i64 = client
        .query_one(
            "INSERT INTO roles(tenant_id,name) VALUES($1,'Setup pack reviewers') RETURNING id",
            &[&source.scope.tenant()],
        )
        .await?
        .get(0);
    let target_role: i64 = client
        .query_one(
            "INSERT INTO roles(tenant_id,name) VALUES($1,'Local reviewers') RETURNING id",
            &[&target.scope.tenant()],
        )
        .await?
        .get(0);
    db.release();
    let outcome = source
        .write(db, &[op(
            "base.grid.view.save",
            json!({
                "page":"companies","name":"Regional companies",
                "view":json!({"columns":["name"],"lenses":{},"zoom":18,"since":null}).to_string(),
                "params":json!({"status":"active"}).to_string(),"audience":{"roles":[source_role]}
            }),
        )])
        .await?;
    let id = outcome["results"][0]["result"]["result"]["id"].clone();
    let personal_outcome = source
        .write(db, &[op(
            "base.grid.view.save",
            json!({
                "page":"companies","name":"My personal companies",
                "view":json!({"columns":["name"],"lenses":{},"zoom":18,"since":null}).to_string(),
                "params":"{}","audience":{"only_me":true}
            }),
        )])
        .await?;
    let personal_id = personal_outcome["results"][0]["result"]["result"]["id"].clone();
    check(
        "Export refuses personal Only me views",
        source
            .read(
                db,
                EXPORT,
                &json!({"labels":[],"custom_fields":[],"views":[{"page":"companies","id":personal_id}]}),
            )
            .await
            .is_err(),
    )?;
    let pack = source
        .read(
            db,
            EXPORT,
            &json!({"labels":[],"custom_fields":[],"views":[{"page":"companies","id":id}]}),
        )
        .await?;
    check(
        "Export carries the view and portable audience key",
        pack["views"][0]["roles"] == json!(["name:Setup pack reviewers"]),
    )?;
    let mut request = json!({"pack":pack});
    let missing = target.read(db, PREVIEW, &request).await?;
    check(
        "A custom role needs an explicit mapping",
        missing["ready"] == false
            && missing["missing"]
                .as_array()
                .is_some_and(|issues| issues.len() == 1),
    )?;
    request["role_map"] = json!([{"from":"name:Setup pack reviewers","to":target_role}]);
    let ready = target.read(db, PREVIEW, &request).await?;
    check(
        "The review names the mapped audience",
        ready["ready"] == true
            && ready["expected_additions"]["views"][0]["role_ids"] == json!([target_role]),
    )?;

    let mut unavailable = request.clone();
    unavailable["pack"]["watchers"] = json!([{
        "name":"Unavailable watcher","watch":"unmounted.opened",
        "definition":{"do":[{"operation":"unmounted.route","input":{}}]}
    }]);
    let missing = target.read(db, PREVIEW, &unavailable).await?;
    check(
        "Missing watcher modules block the otherwise valid view",
        missing["ready"] == false
            && missing["missing"]
                .as_array()
                .is_some_and(|issues| issues.len() == 2)
            && target
                .plans()?
                .preview(db, target, &[apply(&unavailable, &missing)])
                .await?["valid"]
                == false,
    )?;
    let result = target.write(db, &[apply(&request, &ready)]).await?;
    let views = target
        .read(db, "base.grid.view.list", &json!({"page":"companies"}))
        .await?;
    check(
        "The view uses the destination role and keeps its filter",
        result["results"][0]["result"]["result"]["views_added"] == 1
            && views["views"].as_array().is_some_and(|views| {
                views.iter().any(|view| {
                    view["name"] == "Regional companies"
                        && view["params"]["status"] == "active"
                        && view["audience"]["roles"] == json!([target_role])
                })
            }),
    )?;
    let repeat = target.read(db, PREVIEW, &request).await?;
    check(
        "A repeat role-mapped view import is empty",
        repeat["ready"] == true && repeat["additions"]["views"] == json!([]),
    )?;
    request["pack"]["views"][0]["params"]["status"] = json!("suspended");
    let collision = target.read(db, PREVIEW, &request).await?;
    check(
        "A same-name view with a different filter collides",
        collision["ready"] == false
            && collision["collisions"]
                .as_array()
                .is_some_and(|issues| issues.len() == 1),
    )
}

const OPENED: &str = "watcher_cases/cases.opened";

async fn watcher_draft(
    db: &mut Db,
    source: &Person<'_>,
    target: &Person<'_>,
) -> Result<(), Failure> {
    let field = json!({"record_type":"watcher_case","key":"pack_threshold","label":"Pack threshold","kind":"number","watcher_condition":true});
    source.write(db, &[op(DEFINE, field)]).await?;
    let draft = source
        .write(db, &[op(
            "base.watchers.draft",
            json!({
                "name":"Route high thresholds","watch":OPENED,
                "if":{"conditions":[{"field":"cf_pack_threshold","op":"gt","value":"100"},{"field":"title","op":"eq","value":"Urgent"}]},
                "do":[{"operation":"watcher_cases.cases.route","input":{"queue":"review"}}],
                "examples":[{"facts":"{\"cf_pack_threshold\":\"150\",\"title\":\"Urgent\"}","expect":"match"}],
                "explanation":"Source-only request"
            }),
        )])
        .await?;
    let draft_id = &draft["results"][0]["result"]["result"]["watcher_id"];
    let pack = source.read(db, EXPORT, &json!({
        "labels":[],"custom_fields":[{"record_type":"watcher_case","key":"pack_threshold"}],"watchers":[draft_id]
    })).await?;
    check(
        "Export contains the authored configuration without source evidence",
        pack["watchers"][0]["watch"] == OPENED
            && pack["watchers"][0].as_object().is_some_and(|draft| {
                draft.len() == 4
                    && draft.contains_key("definition")
                    && !draft.contains_key("examples")
            }),
    )?;
    let condition_path = "/if/conditions/1/value";
    let action_path = "/do/0/input/queue";
    let flags = &pack["watchers"][0]["warnings"];
    let has_path = |flags: &Value, path: &str| {
        flags.as_array().is_some_and(|flags| {
            flags
                .iter()
                .any(|flag| flag.as_str().is_some_and(|reason| reason.contains(path)))
        })
    };
    check(
        "Export flags the free-text condition and action parameter",
        has_path(flags, condition_path) && has_path(flags, action_path),
    )?;
    let without_examples = json!({"pack":pack});
    let incomplete = target.read(db, PREVIEW, &without_examples).await?;
    check(
        "New filtered drafts need destination examples",
        incomplete["ready"] == false,
    )?;
    let mut request = without_examples.clone();
    request["watcher_examples"] = json!({"Route high thresholds":[
        {"facts":{"cf_pack_threshold":"200","title":"Urgent"},"expect":"match"}
    ]});
    let preview = target.read(db, PREVIEW, &request).await?;
    check(
        "Preview resolves the watcher condition against a field in the same pack",
        preview["ready"] == true
            && preview["additions"]["watchers"]
                .as_array()
                .is_some_and(|entries| entries.len() == 1),
    )?;
    let mut edited = request.clone();
    edited["pack"]["watchers"][0]["warnings"] = json!([]);
    let edited_preview = target.read(db, PREVIEW, &edited).await?;
    let reasons = |preview: &Value| {
        Value::Array(
            preview["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|issue| issue["reason"].clone())
                .collect(),
        )
    };
    let warnings = reasons(&edited_preview);
    check(
        "Preview flags both literals even when source flags are removed",
        has_path(&warnings, condition_path)
            && has_path(&warnings, action_path)
            && edited_preview["additions"]["watchers"][0]
                .get("examples")
                .is_none(),
    )?;
    let outcome = target.write(db, &[apply(&request, &preview)]).await?;
    let watchers = target
        .read(
            db,
            "base.watchers.list",
            &json!({"search":"Route high thresholds"}),
        )
        .await?;
    let imported = &watchers["watchers"][0];
    check(
        "Import creates the field and an unapproved watcher with no running version",
        outcome["results"][0]["result"]["result"]["watchers_added"] == 1
            && imported["awaiting_approval"] == true
            && imported["running_version"].is_null(),
    )?;
    let repeat = target.read(db, PREVIEW, &without_examples).await?;
    check(
        "A repeat draft import is empty",
        repeat["ready"] == true && repeat["additions"]["watchers"] == json!([]),
    )?;
    let mut distinct = request.clone();
    distinct["pack"]["watchers"][0]["name"] = json!("Route High Thresholds");
    distinct["watcher_examples"]["Route High Thresholds"] =
        distinct["watcher_examples"]["Route high thresholds"].clone();
    distinct["watcher_examples"]
        .as_object_mut()
        .ok_or("missing examples")?
        .remove("Route high thresholds");
    let different_case = target.read(db, PREVIEW, &distinct).await?;
    check(
        "A differently capitalized watcher is a distinct addition",
        different_case["ready"] == true
            && different_case["additions"]["watchers"][0]["name"] == "Route High Thresholds",
    )?;
    let receipts = target.read(db, "base.labels.receipts", &json!({})).await?;
    let receipt = receipts["receipts"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["changes"].as_array().into_iter().flatten())
        .find(|change| change["kind"] == "base/watchers.watcher")
        .ok_or("missing imported watcher receipt")?;
    check(
        "The import receipt offers discard and shows the rule without example facts",
        receipt["undo"]["operation"] == "base.watchers.discard_draft"
            && receipt["after"]["rule"]["conditions"][1]["field"] == "title"
            && receipt["effective"]["rule"] == receipt["after"]["rule"]
            && receipt["after"]["rule"]["example outcomes"] == json!(["match"])
            && receipt["after"]["rule"].get("examples").is_none(),
    )?;
    let mut collision = edited;
    collision["pack"]["watchers"][0]["definition"]["do"][0]["input"]["queue"] = json!("another");
    let preview = target.read(db, PREVIEW, &collision).await?;
    check(
        "A collision still warns about both incoming free-text literals",
        preview["ready"] == false
            && preview["collisions"]
                .as_array()
                .is_some_and(|issues| issues.len() == 1)
            && has_path(&reasons(&preview), condition_path)
            && has_path(&reasons(&preview), action_path),
    )?;
    collision["pack"]["watchers"][0]["watch"] = json!("unmounted.opened");
    let missing = target.read(db, PREVIEW, &collision).await?;
    check(
        "A missing trigger still warns about both incoming free-text literals",
        missing["ready"] == false
            && missing["missing"]
                .as_array()
                .is_some_and(|issues| issues.len() == 1)
            && has_path(&reasons(&missing), condition_path)
            && has_path(&reasons(&missing), action_path),
    )?;
    let discard = op(
        "base.watchers.discard_draft",
        json!({"watcher_id":imported["watcher_id"]}),
    );
    let set_read = async |db: &mut Db, allowed| {
        let sql = db.get().await?;
        sql.execute(
            "UPDATE principal_capabilities SET is_allowed=$3 WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.watchers.view'",
            &[&target.scope.tenant(), &target.scope.user(), &allowed],
        ).await?;
        Ok::<_, Failure>(())
    };
    set_read(db, false).await?;
    let refused = target
        .plans()?
        .preview(db, target, std::slice::from_ref(&discard))
        .await?;
    check(
        "A watcher manager denied read access cannot preview discard",
        refused["valid"] == false,
    )?;
    set_read(db, true).await?;
    check(
        "An initial imported draft can be discarded through its reviewed operation",
        target.write(db, &[discard]).await?["results"][0]["result"]["result"]["discarded"] == true,
    )
}

/// A script step travels once its source and examples hold no value that
/// identifies a person or a source record; free text is flagged by path.
async fn script_drafts(
    db: &mut Db,
    source: &Person<'_>,
    target: &Person<'_>,
) -> Result<(), Failure> {
    let call = json!({"operation":"watcher_cases.cases.route","input":{"queue":"priority"}});
    let script = |name: &str, body: &str, facts: Value| {
        json!({"name":name,"watch":OPENED,"do":[{"script":{
            "name":name,"fields":["priority","title"],"calls":[call],
            "source":format!("if (facts.priority !== 'urgent') return [];\n{body}\nreturn [{{operation:'watcher_cases.cases.route',input:{{queue:'priority'}}}}];"),
            "examples":[{"facts":facts,"expect":[call]}]
        }}]})
    };
    let draft = async |db: &mut Db, watcher: Value| {
        let done = source
            .write(db, &[op("base.watchers.draft", watcher)])
            .await?;
        Ok::<_, Failure>(done["results"][0]["result"]["result"]["watcher_id"].clone())
    };
    let export = async |db: &mut Db, id: Value| {
        source
            .read(
                db,
                EXPORT,
                &json!({"labels":[],"custom_fields":[],"watchers":[id]}),
            )
            .await
    };
    let good = draft(
        db,
        script(
            "Route urgent cases by script",
            "const note = 'Escalate before lunch';",
            json!({"priority":"urgent","title":"Printer jam"}),
        ),
    )
    .await?;
    let pack = export(db, good).await?;
    let flags = pack["watchers"][0]["warnings"].to_string();
    check(
        "A scripted watcher exports without its source digest and flags free text by path",
        pack["watchers"][0]["definition"]["do"][0]["script"]
            .get("source_digest")
            .is_none()
            && flags.contains("/do/0/script/source line 2")
            && flags.contains("/do/0/script/examples/0/facts/title"),
    )?;
    let request = json!({"pack":pack});
    let preview = target.read(db, PREVIEW, &request).await?;
    check(
        "The destination previews the script step and recomputes its flags",
        preview["ready"] == true
            && preview["warnings"]
                .to_string()
                .contains("/do/0/script/source line 2"),
    )?;
    let outcome = target.write(db, &[apply(&request, &preview)]).await?;
    let imported = target
        .read(
            db,
            "base.watchers.list",
            &json!({"search":"Route urgent cases by script"}),
        )
        .await?;
    check(
        "Import creates an unapproved scripted draft that the destination must approve",
        outcome["results"][0]["result"]["result"]["watchers_added"] == 1
            && imported["watchers"][0]["awaiting_approval"] == true
            && imported["watchers"][0]["running_version"].is_null(),
    )?;
    for (name, body, facts, why) in [
        (
            "Phone number in source",
            "const desk = 'call +60 12 345 6789';",
            json!({"priority":"urgent","title":"Printer jam"}),
            "a phone number in the script source",
        ),
        (
            "Email in an example",
            "",
            json!({"priority":"urgent","title":"From jane@customer.example"}),
            "an email address in an example fact",
        ),
    ] {
        let id = draft(db, script(name, body, facts)).await?;
        check(
            &format!("Export refuses {why}"),
            export(db, id).await.is_err(),
        )?;
    }
    let notify = json!({"operation":"watcher_cases.cases.notify","input":{"include":["title"]}});
    let outbound = draft(db, json!({"name":"Share urgent cases","watch":OPENED,"do":[{"script":{
        "name":"Share urgent cases","fields":["priority"],"calls":[notify],
        "outbound":[{"operation":"watcher_cases.cases.notify","destination":"desk@partner.example","data":["title"]}],
        "source":format!("return facts.priority === 'urgent' ? [{notify}] : [];"),
        "examples":[{"facts":{"priority":"urgent"},"expect":[notify]}]
    }}]}))
    .await?;
    let shared = export(db, outbound).await?;
    check(
        "Export flags an outbound destination for the destination tenant to confirm",
        shared["watchers"][0]["warnings"]
            .to_string()
            .contains("/do/0/script/outbound/0/destination"),
    )?;
    let case = source
        .write(
            db,
            &[op(
                "watcher_cases.cases.open",
                json!({"company_id":1,"title":"Desk settings","priority":"normal","amount":"1"}),
            )],
        )
        .await?["results"][0]["result"]["result"]["case_id"]
        .clone();
    let lookup = json!({"operation":"watcher_cases.cases.lookup","input":{"case_id":case}});
    let looked_up = draft(db, json!({"name":"Lookup a source case","watch":OPENED,"do":[{"script":{
        "name":"Lookup a source case","fields":["priority"],"calls":[call],"lookups":[lookup],
        "source":format!("const desk = lookup('watcher_cases.cases.lookup', {{case_id:{case}}}); return facts.priority === 'urgent' ? [{call}] : [];"),
        "examples":[{"facts":{"priority":"urgent"},"lookup_fixtures":[{"operation":"watcher_cases.cases.lookup","input":{"case_id":case},"reply":{"title":"Desk"}}],"expect":[call]}]
    }}]}))
    .await?;
    check(
        "Export refuses a script lookup that names a source record",
        export(db, looked_up).await.is_err(),
    )
}

async fn refusals(db: &mut Db, target: &Person<'_>, mut request: Value) -> Result<(), Failure> {
    request["pack"]["labels"][0]["label"] = json!("A different label");
    request["pack"]["custom_fields"][0]["key"] = json!("new_stage");
    let collision = target.read(db, PREVIEW, &request).await?;
    check(
        "A collision is reported alongside an otherwise valid addition",
        collision["ready"] == false
            && collision["collisions"][0]["entry"] == format!("menu label {LABEL}")
            && collision["additions"]["custom_fields"][0]["key"] == "new_stage",
    )?;
    let plans = target.plans()?;
    let operations = [apply(&request, &collision)];
    check(
        "A collision refuses the entire pack at dry run and commit",
        plans.preview(db, target, &operations).await?["valid"] == false
            && matches!(
                plans.commit(db, &target.scope, target, &operations).await,
                Err(Error::PlanRejected(_))
            )
            && counts(db, target.scope.tenant()).await? == (1, 1, 1, 1),
    )?;

    request["pack"]["labels"][0] =
        json!({"kind":"menu","subject":OTHER_LABEL,"label":"Extra facts"});
    let mut unavailable = request.clone();
    unavailable["pack"]["custom_fields"][0]["record_type"] = json!("unmounted");
    unavailable["pack"]["custom_fields"] = json!([
        unavailable["pack"]["custom_fields"][0],
        {
            "record_type":"unmounted", "key":"related_item", "label":"Related item",
            "kind":"reference", "target":"unmounted_item", "watcher_condition":false
        }
    ]);
    unavailable["picklist_map"][0]["to"] = json!("unmounted.status");
    let missing = target.read(db, PREVIEW, &unavailable).await?;
    check(
        "The preview reports all missing dependencies for both fields",
        missing["ready"] == false
            && missing["missing"]
                == json!([
                    {"entry":"custom field unmounted.new_stage",
                     "reason":"Record type “unmounted” is unavailable."},
                    {"entry":"custom field unmounted.new_stage",
                     "reason":"Pick-list “unmounted.status” is unavailable. Choose a destination pick-list mapping."},
                    {"entry":"custom field unmounted.related_item",
                     "reason":"Record type “unmounted” is unavailable."},
                    {"entry":"custom field unmounted.related_item",
                     "reason":"Reference kind “unmounted_item” is unavailable."}
                ])
            && missing["additions"]["custom_fields"] == json!([]),
    )?;

    let ready = target.read(db, PREVIEW, &request).await?;
    let late_collision = [
        apply(&request, &ready),
        set_label(OTHER_LABEL, "A competing label"),
    ];
    let late_preview = plans.preview(db, target, &late_collision).await?;
    check(
        "A later owner conflict is caught at preview and rolls back both pack writes and their audit rows",
        late_preview["valid"] == false
            && late_preview["results"][0]["valid"] == true
            && late_preview["results"][1]["valid"] == false
            && late_preview["results"][1]["error"]["reason"] == "record_changed"
            && matches!(
                plans
                    .commit(db, &target.scope, target, &late_collision)
                    .await,
                Err(Error::Backend(bilibi_database::Error::Conflict))
            )
            && counts(db, target.scope.tenant()).await? == (1, 1, 1, 1),
    )?;
    Ok(())
}

async fn stale_review(db: &mut Db, target: &Person<'_>, request: &Value) -> Result<(), Failure> {
    let before = target.read(db, PREVIEW, request).await?;
    let reviewed = [apply(request, &before)];
    let labels = target
        .read(
            db,
            "base.labels.list",
            &json!({"kind":"menu", "search":LABEL}),
        )
        .await?;
    let version = labels
        .as_array()
        .and_then(|rows| rows.iter().find(|label| label["subject"] == LABEL))
        .map(|label| &label["version"])
        .ok_or("missing label version")?;
    target
        .write(
            db,
            &[op(
                "base.labels.clear",
                json!({"kind":"menu", "subject":LABEL, "version":version}),
            )],
        )
        .await?;
    check(
        "An identical entry removed after review needs a fresh preview before apply",
        matches!(
            target
                .plans()?
                .commit(db, &target.scope, target, &reviewed)
                .await,
            Err(Error::PlanRejected(_))
        ) && counts(db, target.scope.tenant()).await? == (0, 1, 2, 1),
    )
}

fn main() -> Result<(), Failure> {
    // Script steps are checked in a worker process started from this binary.
    bilibi_watchers::enter_worker();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(walkthrough())
}

async fn walkthrough() -> Result<(), Failure> {
    if std::env::var("BILIBI_SETUP_PACKS_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_SETUP_PACKS_DEMO=disposable against a disposable migrated database".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    // The mounted walkthrough links its fixture after the runner prepares the database.
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    // Fixture grants only. Both actors sign in through the ordinary boundary.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         SELECT 2,5,capability,true FROM unnest(ARRAY[
             'base.setup-packs.view','base.setup-packs.manage','base.labels.view',
             'base.labels.manage','base.labels.customisations.view','base.custom-fields.view','base.custom-fields.manage',
             'grid.views.share','admin.watchers.view','admin.watchers.manage','watcher-cases.case.view',
             'watchers.script.execute'
         ]) capability ON CONFLICT DO NOTHING",
        )
        .await?;
    let source = Person::login(&app, db, "ai@agent.my").await?;
    let target = Person::login(&app, db, "manager@other.example.test").await?;
    shared_views(db, &source, &target).await?;
    let vocabulary = source
        .read(db, "base.watchers.vocabulary", &json!({}))
        .await?;
    if vocabulary["triggers"]
        .as_array()
        .is_some_and(|triggers| triggers.iter().any(|trigger| trigger["trigger"] == OPENED))
    {
        watcher_draft(db, &source, &target).await?;
        return script_drafts(db, &source, &target).await;
    }
    let request = round_trip(db, &source, &target).await?;
    let staff = Person::login(&app, db, "staff@example.test").await?;
    check(
        "A caller without pack view capability is refused",
        staff.read(db, PREVIEW, &request).await.is_err(),
    )?;
    // Simulate a role with the pack capability but neither owner's grant.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         VALUES (1,3,'base.setup-packs.view',true) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    check(
        "Pack view capability alone cannot read the owners' destination state",
        staff
            .read(db,
                PREVIEW,
                &json!({"pack":{"version":3,"labels":[],"custom_fields":[],"views":[],"watchers":[]}}),
            )
            .await?["ready"]
            == true
            && staff.read(db, PREVIEW, &request).await.is_err(),
    )?;
    refusals(db, &target, request.clone()).await?;
    stale_review(db, &target, &request).await
}
