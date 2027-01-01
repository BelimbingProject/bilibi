//! Browser and AI Connect parity for Company administration. Run only against
//! a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-administration-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
const SERVICE: &str = "core/company.pages";
const REFERENCE_LIST: &str = "core.company.reference_type.list";
const REFERENCE_CREATE: &str = "core.company.reference_type.create";
const REFERENCE_UPDATE: &str = "core.company.reference_type.update";
const REFERENCE_TOGGLE: &str = "core.company.reference_type.toggle";
const REFERENCE_DELETE: &str = "core.company.reference_type.delete";
const DEPARTMENT_LIST: &str = "core.company.department.list";
const DEPARTMENT_AVAILABLE_TYPES: &str = "core.company.department.available_types";
const DEPARTMENT_CREATE: &str = "core.company.department.create";
const DEPARTMENT_STATUS: &str = "core.company.department.change_status";
const DEPARTMENT_HEAD: &str = "core.company.department.set_head";
const DEPARTMENT_DELETE: &str = "core.company.department.delete";
const PRIMARY_CREATE: &str = "core.company.primary.create";
const PRIMARY_DESIGNATE: &str = "core.company.primary.designate";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
    trace: String,
}
impl Agent<'_> {
    const NAME: &str = "Company administration parity walkthrough";

    async fn connect<'a>(
        access: &'a AgentAccess,
        db: &mut Db,
        browser: &Scope,
    ) -> Result<(Agent<'a>, Scope), Error> {
        let device = access.start_device(db, CLIENT_ID, Self::NAME).await?;
        access
            .decide(db, browser, &device.user_code, Decision::Approve)
            .await?;
        tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        let claims = access.authenticate(db, &tokens.access_token, None).await?;
        let scope = access.seal(db, &claims, Self::NAME, None).await?;
        Ok((
            Agent {
                access,
                claims,
                trace: browser.mutation_context(Self::NAME).trace_id,
            },
            scope,
        ))
    }
}
impl PlanAuthority for Agent<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, &self.trace, None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => bilibi_database::Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

fn result(envelope: &Value) -> Value {
    if envelope["results"].is_array() {
        envelope["results"][0]["result"]["result"].clone()
    } else {
        envelope["result"].clone()
    }
}

async fn ai_write(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value, Error> {
    let operations = [PlannedOperation {
        key: key.into(),
        input,
    }];
    Ok(result(
        &ai_plan(db, plans, agent, scope, &operations).await?,
    ))
}

/// Reviews and commits one plan as AI Connect does, returning the whole answer.
async fn ai_plan(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    operations: &[PlannedOperation],
) -> Result<Value, Error> {
    let key = operations.first().map_or("", |op| op.key.as_str());
    let request = Agent {
        access: agent.access,
        claims: agent.claims.clone(),
        trace: bilibi_database::Context::user(scope.tenant(), scope.user(), key).trace_id,
    };
    let preview = plans.preview(db, &request, operations).await?;
    if preview["valid"] != true {
        return Err(format!("{key} AI preview failed: {preview}").into());
    }
    let request_scope = request
        .access
        .seal(db, &request.claims, &request.trace, None)
        .await?;
    Ok(plans
        .commit(db, &request_scope, &request, operations)
        .await?)
}

type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;

struct Browser<'a> {
    scope: &'a Scope,
    token: &'a str,
    pages: &'a Pages,
}
impl Browser<'_> {
    async fn mount(
        &self,
        db: &mut Db,
        operation: &'static str,
        path: HashMap<String, String>,
    ) -> Result<State, Error> {
        self.pages
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(self.scope),
                path: &path,
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await?
            .ok_or_else(|| format!("{operation} page did not mount").into())
    }

    async fn send(
        &self,
        db: &mut Db,
        state: &mut State,
        event: Option<Value>,
    ) -> Result<LiveBody, Error> {
        let input = event.as_ref().map_or(LiveInput::Refresh, LiveInput::Event);
        Ok(state
            .update(LiveRequest {
                db,
                scope: self.scope,
                credential: self.token,
                input,
            })
            .await?)
    }
}

/// Fills and submits a rendered form in Chromium with the live transport.
async fn submit_form(body: &LiveBody, form_id: &str, values: Value) -> Result<Value, Error> {
    let action = format!(
        r#"const form = document.getElementById({});
        for (const [name, value] of Object.entries({})) {{
            const field = form.elements.namedItem(name);
            field.value = value;
        }}
        form.requestSubmit(form.querySelector('button[type=submit]'));"#,
        json!(form_id),
        values
    );
    browser_intent(body, form_id, &action).await
}

/// Clicks a rendered control in Chromium with the live transport.
async fn click(body: &LiveBody, control_id: &str) -> Result<Value, Error> {
    let action = format!("document.getElementById({}).click();", json!(control_id));
    browser_intent(body, control_id, &action).await
}

/// Loads a rendered page in Chromium with the live transport, runs `action`
/// and returns the event payload the transport sends to the server.
async fn browser_intent(body: &LiveBody, label: &str, action: &str) -> Result<Value, Error> {
    let dir = std::env::current_dir()?.join("company-administration-browser");
    std::fs::create_dir_all(&dir)?;
    let page = dir.join("form.html");
    let live = bilibi_ui::Assets::get("/assets/live.js").ok_or("Live browser asset missing")?;
    std::fs::write(dir.join("live.js"), &live.bytes)?;
    std::fs::write(
        &page,
        format!(
            r#"<!doctype html><meta charset="utf-8">
        <main data-live data-live-socket="ws://localhost/live">{}</main>
        <script id="submitted-intent" type="application/json"></script>
        <script>
        window.WebSocket = class {{
            static OPEN = 1;
            readyState = 1;
            send(wire) {{
                const intent = JSON.parse(wire);
                if (intent.type === 'event') document.getElementById('submitted-intent').textContent = wire;
            }}
        }};
        </script>
        <script src="live.js"></script>
        <script>
        {}
        </script>"#,
            body.html, action
        ),
    )?;
    let chromium = std::env::var_os("WALKTHROUGH_CHROMIUM").unwrap_or_else(|| "chromium".into());
    let mut command = tokio::process::Command::new(chromium);
    command
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-background-networking",
            "--no-first-run",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .arg(format!("file://{}", page.display()))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(25), command.output()).await??;
    if !output.status.success() {
        return Err(format!("Chromium could not drive {label}: {}", output.status).into());
    }
    let html = String::from_utf8(output.stdout)?;
    let wire = html
        .split_once(r#"<script id="submitted-intent" type="application/json">"#)
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(wire, _)| wire)
        .filter(|wire| !wire.is_empty())
        .ok_or_else(|| format!("{label} did not send a live event"))?;
    let intent: Value = serde_json::from_str(wire)?;
    Ok(intent["payload"].clone())
}

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    kind: &str,
    id: i64,
    events: &[&str],
) -> Result<Vec<(Value, Value)>, Error> {
    let rows = client
        .query(
            "SELECT a.event,m.old_values,m.new_values FROM base_audit_mutations m
         LEFT JOIN base_audit_actions a ON a.tenant_id=m.tenant_id AND a.trace_id=m.trace_id
         WHERE m.tenant_id=$1 AND m.auditable_type=$2 AND m.auditable_id=$3 ORDER BY m.id",
            &[&tenant, &kind, &id.to_string()],
        )
        .await?;
    let actual = rows
        .iter()
        .map(|row| row.get::<_, Option<&str>>(0))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        events.iter().copied().map(Some).collect::<Vec<_>>(),
        "{kind} {id} action history"
    );
    Ok(rows.iter().map(|row| (row.get(1), row.get(2))).collect())
}

fn replace_department_type(value: &mut Value, id: i64) {
    if value["department_type_id"] == id {
        value["department_type_id"] = json!(0);
    }
}

fn replace_text(value: &mut Value, from: &str) {
    match value {
        Value::String(text) if text == from => *text = "PARITY".into(),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| replace_text(value, from)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| replace_text(value, from)),
        _ => {}
    }
}

fn same_history(
    mut browser: Vec<(Value, Value)>,
    browser_type_id: i64,
    browser_texts: &[&str],
    mut agent: Vec<(Value, Value)>,
    agent_type_id: i64,
    agent_texts: &[&str],
) -> bool {
    for (old, new) in &mut browser {
        replace_department_type(old, browser_type_id);
        replace_department_type(new, browser_type_id);
        for text in browser_texts {
            replace_text(old, text);
            replace_text(new, text);
        }
    }
    for (old, new) in &mut agent {
        replace_department_type(old, agent_type_id);
        replace_department_type(new, agent_type_id);
        for text in agent_texts {
            replace_text(old, text);
            replace_text(new, text);
        }
    }
    browser == agent
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_COMPANY_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_COMPANY_DEMO=disposable for this walkthrough".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35577")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let contracts = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let pages = app.services.get::<Pages>(SERVICE)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let manager_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;
    let tenant = manager.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    client
        .batch_execute(
            "INSERT INTO platform_operator(tenant_id) VALUES(1) ON CONFLICT DO NOTHING;
             DELETE FROM company_departments WHERE department_type_id IN
               (SELECT id FROM company_department_types WHERE code LIKE 'PARITY_%');
             DELETE FROM company_department_types WHERE code LIKE 'PARITY_%';
             DELETE FROM company_legal_entity_types WHERE code LIKE 'PARITY_%';",
        )
        .await?;
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;

    let browser = Browser {
        scope: &manager,
        token: &manager_login.token,
        pages: &pages,
    };
    let department_path = HashMap::from([("id".into(), "1".into())]);
    let mut departments = browser.mount(db, "departments", department_path).await?;
    let seeded = browser.send(db, &mut departments, None).await?;
    assert!(seeded.html.contains("Engineering") && seeded.html.contains("Operations"));

    for (page, kind, audit_kind) in [
        (
            "legal_entity_types",
            "legal_entity_type",
            "company.legal_entity_type",
        ),
        (
            "department_types",
            "department_type",
            "company.department_type",
        ),
    ] {
        let mut catalog = browser.mount(db, page, HashMap::new()).await?;
        let form_id = format!("{}-form", kind.replace('_', "-"));
        let mut browser_create = json!({
            format!("{kind}[code]"):"PARITY_BROWSER",
            format!("{kind}[name]"):"Parity Browser"
        });
        let mut agent_create = json!({"kind":kind,"code":"PARITY_AGENT","name":"Parity Agent"});
        if kind == "department_type" {
            browser_create["department_type[category]"] = json!("operational");
            agent_create["category"] = json!("operational");
        }
        let form = browser
            .send(db, &mut catalog, Some(json!({"type":"new"})))
            .await?;
        let submitted = submit_form(&form, &form_id, browser_create).await?;
        browser.send(db, &mut catalog, Some(submitted)).await?;
        let agent_type = ai_write(
            db,
            &plans,
            &agent,
            &agent_scope,
            REFERENCE_CREATE,
            agent_create,
        )
        .await?;
        let listed = result(
            &registry
                .read(db, &agent_scope, REFERENCE_LIST, &json!({"kind":kind}))
                .await?,
        );
        let rows = listed
            .as_array()
            .ok_or("reference list did not return rows")?;
        let browser_type = rows
            .iter()
            .find(|row| row["code"] == "PARITY_BROWSER")
            .ok_or("browser did not create the type")?;
        let agent_row = rows
            .iter()
            .find(|row| row["code"] == "PARITY_AGENT")
            .ok_or("agent type missing from list")?;
        let browser_id = browser_type["id"].as_i64().ok_or("browser type id")?;
        let agent_id = agent_type["record"]["id"].as_i64().ok_or("agent type id")?;
        let version = agent_row["version"].as_i64().ok_or("agent type version")?;
        assert_eq!(agent_row["id"], agent_id);
        assert_eq!(browser_type["is_active"], true);
        assert!(browser_type["description"].is_null());

        let form = browser
            .send(
                db,
                &mut catalog,
                Some(json!({"type":"edit","id":browser_id.to_string()})),
            )
            .await?;
        let mut browser_update = json!({format!("{kind}[name]"):"Parity renamed"});
        let mut agent_update = json!({"kind":kind,"id":agent_id,"version":version,"name":" Parity renamed ", "description":" "});
        if kind == "department_type" {
            browser_update["department_type[category]"] = json!("administrative");
            agent_update["category"] = json!("administrative");
        }
        let submitted = submit_form(&form, &form_id, browser_update).await?;
        browser.send(db, &mut catalog, Some(submitted)).await?;
        let padded_update = [PlannedOperation {
            key: REFERENCE_UPDATE.into(),
            input: agent_update.clone(),
        }];
        let review = plans.preview(db, &agent, &padded_update).await?;
        let changes = review["results"][0]["preview"]["result"]["changes"]
            .as_array()
            .ok_or("reference edit preview missing")?;
        assert!(changes
            .iter()
            .any(|change| change["field"] == "name" && change["to"] == "Parity renamed"));
        assert!(changes
            .iter()
            .any(|change| change["field"] == "description" && change["to"].is_null()));
        let edited = ai_write(
            db,
            &plans,
            &agent,
            &agent_scope,
            REFERENCE_UPDATE,
            agent_update,
        )
        .await?;

        if kind == "legal_entity_type" {
            let seeded = rows
                .iter()
                .find(|row| row["code"] == "sdn_bhd")
                .ok_or("fixture legal type missing")?;
            let in_use = [PlannedOperation {
                key: REFERENCE_DELETE.into(),
                input: json!({"kind":kind,"id":seeded["id"],"version":seeded["version"]}),
            }];
            assert_eq!(plans.preview(db, &agent, &in_use).await?["valid"], false);
        }
        if kind == "department_type" {
            let options = result(
                &registry
                    .read(
                        db,
                        &agent_scope,
                        DEPARTMENT_AVAILABLE_TYPES,
                        &json!({"company_id":1}),
                    )
                    .await?,
            );
            let choices = options
                .as_array()
                .ok_or("department type choices missing")?;
            assert!(choices
                .iter()
                .any(|entry| entry["id"] == agent_id && entry["name"] == "Parity renamed"));
            assert!(!choices
                .iter()
                .any(|entry| entry["code"] == "ENG" || entry["code"] == "OPS"));
            let form = browser
                .send(db, &mut departments, Some(json!({"type":"new"})))
                .await?;
            let submitted = submit_form(
                &form,
                "department-form",
                json!({
                    "department[department_type_id]":browser_id.to_string(),
                    "department[status]":"active"
                }),
            )
            .await?;
            browser.send(db, &mut departments, Some(submitted)).await?;
            let browser_department: i64 = client.query_one(
                "SELECT id FROM company_departments WHERE tenant_id=$1 AND company_id=1 AND department_type_id=$2",
                &[&tenant, &browser_id],
            ).await?.get(0);
            let mut row = ai_write(
                db,
                &plans,
                &agent,
                &agent_scope,
                DEPARTMENT_CREATE,
                json!({"company_id":1,"department_type_id":agent_id,"status":"active"}),
            )
            .await?;
            let agent_department = row["id"].as_i64().ok_or("agent department id")?;
            let created_version = row["version"].clone();

            let in_use = [PlannedOperation {
                key: REFERENCE_DELETE.into(),
                input: json!({"kind":kind,"id":agent_id,"version":edited["version"]}),
            }];
            assert_eq!(plans.preview(db, &agent, &in_use).await?["valid"], false);

            for (event, status) in [
                ("suspend", "suspended"),
                ("deactivate", "inactive"),
                ("activate", "active"),
            ] {
                let page = browser.send(db, &mut departments, None).await?;
                let clicked = click(&page, &format!("{event}-dept-{browser_department}")).await?;
                assert_eq!(clicked["type"], event);
                browser.send(db, &mut departments, Some(clicked)).await?;
                row = ai_write(db, &plans, &agent, &agent_scope, DEPARTMENT_STATUS,
                    json!({"company_id":1,"department_id":agent_department,"version":row["version"],"status":status})).await?;
                let stored: String = client
                    .query_one(
                        "SELECT status FROM company_departments WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &browser_department],
                    )
                    .await?
                    .get(0);
                assert_eq!(stored, status);
                assert_eq!(row["status"], status);
            }
            let head: i64 = client.query_one(
                "SELECT id FROM person_affiliations WHERE tenant_id=$1 AND organisation_id=1 AND person_id=1",
                &[&tenant],
            ).await?.get(0);
            let seeded = client
                .execute(
                    "UPDATE company_departments SET head_affiliation_id=$3, version=version+1
                 WHERE tenant_id=$1 AND company_id=1 AND id=ANY($2)",
                    &[&tenant, &vec![browser_department, agent_department], &head],
                )
                .await?;
            assert_eq!(seeded, 2);
            let page = browser.send(db, &mut departments, None).await?;
            let opened = click(&page, &format!("edit-dept-head-{browser_department}")).await?;
            assert_eq!(opened["type"], "edit_head");
            let form = browser.send(db, &mut departments, Some(opened)).await?;
            let submitted = submit_form(
                &form,
                "department-head-form",
                json!({"department_head[head_id]":""}),
            )
            .await?;
            assert_eq!(submitted["type"], "save_head");
            browser.send(db, &mut departments, Some(submitted)).await?;
            let head_version: i64 = client
                .query_one(
                    "SELECT version FROM company_departments WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &agent_department],
                )
                .await?
                .get(0);
            row = ai_write(db, &plans, &agent, &agent_scope, DEPARTMENT_HEAD,
                json!({"company_id":1,"department_id":agent_department,"version":head_version,"head_affiliation_id":null})).await?;
            let stored: Option<i64> = client.query_one(
                "SELECT head_affiliation_id FROM company_departments WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &browser_department],
            ).await?.get(0);
            assert_eq!(stored, None);
            assert!(row["head_affiliation_id"].is_null());
            let listed = result(
                &registry
                    .read(db, &agent_scope, DEPARTMENT_LIST, &json!({"company_id":1}))
                    .await?,
            );
            let rows = listed
                .as_array()
                .ok_or("department list did not return rows")?;
            for id in [browser_department, agent_department] {
                assert!(rows
                    .iter()
                    .any(|row| row["id"] == id && row["status"] == "active"));
            }
            for code in ["ENG", "OPS"] {
                assert!(rows.iter().any(|row| row["type_code"] == code));
            }

            let stale_delete = [PlannedOperation {
                key: DEPARTMENT_DELETE.into(),
                input: json!({"company_id":1,"department_id":agent_department,"version":created_version}),
            }];
            assert_eq!(
                plans.preview(db, &agent, &stale_delete).await?["valid"],
                false
            );
            let page = browser.send(db, &mut departments, None).await?;
            let requested = click(&page, &format!("delete-dept-{browser_department}")).await?;
            assert_eq!(requested["type"], "request_delete");
            let confirm = browser.send(db, &mut departments, Some(requested)).await?;
            let confirmed = submit_form(
                &confirm,
                "delete-dept-confirm-form",
                json!({"deletion_phrase": bilibi_tenancy::deletion_phrase("Parity renamed")}),
            )
            .await?;
            assert_eq!(confirmed["type"], "delete");
            browser.send(db, &mut departments, Some(confirmed)).await?;
            let ai_refused = plans
                .preview(
                    db,
                    &agent,
                    &[PlannedOperation {
                        key: DEPARTMENT_DELETE.into(),
                        input: json!({"company_id":1,"department_id":agent_department,"version":row["version"]}),
                    }],
                )
                .await?;
            assert_eq!(ai_refused["valid"], false, "{ai_refused}");
            assert!(ai_refused["results"][0]["error"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)));
            let page = browser.send(db, &mut departments, None).await?;
            let requested = click(&page, &format!("delete-dept-{agent_department}")).await?;
            let confirm = browser.send(db, &mut departments, Some(requested)).await?;
            let confirmed = submit_form(
                &confirm,
                "delete-dept-confirm-form",
                json!({"deletion_phrase": bilibi_tenancy::deletion_phrase("Parity renamed")}),
            )
            .await?;
            browser.send(db, &mut departments, Some(confirmed)).await?;
            let events = [
                DEPARTMENT_CREATE,
                DEPARTMENT_STATUS,
                DEPARTMENT_STATUS,
                DEPARTMENT_STATUS,
                DEPARTMENT_HEAD,
                DEPARTMENT_DELETE,
            ];
            let browser_history = history(
                &client,
                tenant,
                "company.department",
                browser_department,
                &events,
            )
            .await?;
            let agent_history = history(
                &client,
                tenant,
                "company.department",
                agent_department,
                &events,
            )
            .await?;
            assert!(browser_history[0].0.is_null() && browser_history[5].1.is_null());
            assert_eq!(browser_history[4].0["head_affiliation_id"], head);
            assert!(browser_history[4].1["head_affiliation_id"].is_null());
            assert!(same_history(
                browser_history,
                browser_id,
                &[],
                agent_history,
                agent_id,
                &[]
            ));
        }

        let (toggle, remove) = if kind == "legal_entity_type" {
            ("toggle-type", "delete-type")
        } else {
            ("toggle-dept-type", "delete-dept-type")
        };
        let page = browser.send(db, &mut catalog, None).await?;
        let clicked = click(&page, &format!("{toggle}-{browser_id}")).await?;
        assert_eq!(clicked["type"], "toggle_active");
        browser.send(db, &mut catalog, Some(clicked)).await?;
        let same_state = [PlannedOperation {
            key: REFERENCE_TOGGLE.into(),
            input: json!({"kind":kind,"id":agent_id,"version":edited["version"],"is_active":true}),
        }];
        let refused = plans.preview(db, &agent, &same_state).await?;
        assert_eq!(
            refused["results"][0]["error"]["fields"]["is_active"][0],
            "must change the current availability"
        );
        let changed = ai_write(
            db,
            &plans,
            &agent,
            &agent_scope,
            REFERENCE_TOGGLE,
            json!({"kind":kind,"id":agent_id,"version":edited["version"],"is_active":false}),
        )
        .await?;
        let stale = [PlannedOperation {
            key: REFERENCE_TOGGLE.into(),
            input: json!({"kind":kind,"id":agent_id,"version":edited["version"],"is_active":true}),
        }];
        assert_eq!(plans.preview(db, &agent, &stale).await?["valid"], false);
        let stale_delete = [PlannedOperation {
            key: REFERENCE_DELETE.into(),
            input: json!({"kind":kind,"id":agent_id,"version":edited["version"]}),
        }];
        assert_eq!(
            plans.preview(db, &agent, &stale_delete).await?["valid"],
            false
        );
        let page = browser.send(db, &mut catalog, None).await?;
        let requested = click(&page, &format!("{remove}-{browser_id}")).await?;
        assert_eq!(requested["type"], "request_delete");
        let confirm = browser.send(db, &mut catalog, Some(requested)).await?;
        let confirmed = click(&confirm, &format!("{remove}-confirm-confirm")).await?;
        assert_eq!(confirmed["type"], "delete");
        browser.send(db, &mut catalog, Some(confirmed)).await?;
        ai_write(
            db,
            &plans,
            &agent,
            &agent_scope,
            REFERENCE_DELETE,
            json!({"kind":kind,"id":agent_id,"version":changed["version"]}),
        )
        .await?;
        let events = [
            REFERENCE_CREATE,
            REFERENCE_UPDATE,
            REFERENCE_TOGGLE,
            REFERENCE_DELETE,
        ];
        let browser_history = history(&client, tenant, audit_kind, browser_id, &events).await?;
        let agent_history = history(&client, tenant, audit_kind, agent_id, &events).await?;
        assert_eq!(browser_history[1].1["name"], "Parity renamed");
        assert_eq!(browser_history[2].1["is_active"], false);
        assert!(browser_history[0].0.is_null() && browser_history[3].1.is_null());
        assert!(same_history(
            browser_history,
            browser_id,
            &["PARITY_BROWSER", "Parity Browser"],
            agent_history,
            agent_id,
            &["PARITY_AGENT", "Parity Agent"]
        ));
    }

    let mut setup = browser
        .mount(db, "platform_operator_setup", HashMap::new())
        .await?;
    for (key, input, expected_id) in [
        (PRIMARY_DESIGNATE, json!({"company_id":1}), Some(2)),
        (PRIMARY_CREATE, json!({"name":"Parity Agent Primary"}), None),
    ] {
        client
            .execute(
                "DELETE FROM tenant_primary_companies WHERE tenant_id=$1",
                &[&tenant],
            )
            .await?;
        if key == PRIMARY_CREATE {
            // The review names the generated code and the initial status.
            let review = plans
                .preview(
                    db,
                    &agent,
                    &[PlannedOperation {
                        key: key.into(),
                        input: input.clone(),
                    }],
                )
                .await?;
            let changes = review["results"][0]["preview"]["result"]["changes"]
                .as_array()
                .ok_or("primary create review missing")?;
            let to = |field: &str| {
                changes
                    .iter()
                    .find(|change| change["field"] == field)
                    .map(|change| change["to"].clone())
            };
            assert!(
                to("code").is_some_and(|code| code.as_str().is_some_and(|code| !code.is_empty())),
                "primary create review names the generated code: {review}"
            );
            assert_eq!(to("status"), Some(json!("active")), "{review}");
        }
        let written = ai_write(db, &plans, &agent, &agent_scope, key, input).await?;
        let agent_id = written["company_id"]
            .as_i64()
            .ok_or("AI primary company ID")?;
        let assigned = history(&client, tenant, "company.primary", agent_id, &[key]).await?;
        assert_eq!(
            assigned[0].1,
            json!({"tenant_id":tenant,"company_id":agent_id})
        );

        client
            .execute(
                "DELETE FROM tenant_primary_companies WHERE tenant_id=$1",
                &[&tenant],
            )
            .await?;
        let page = browser.send(db, &mut setup, None).await?;
        assert!(
            page.html
                .contains(r#"id="platform-operator-company-wrapper" data-hook="Combobox""#),
            "platform operator company picker must use Combobox"
        );
        let event = if key == PRIMARY_DESIGNATE {
            submit_form(
                &page,
                "platform-operator-designate-form",
                json!({"company_id":"2"}),
            )
            .await?
        } else {
            // A refused selection does not follow the reader into create mode.
            let unselected = submit_form(
                &page,
                "platform-operator-designate-form",
                json!({"company_id":""}),
            )
            .await?;
            let refused = browser.send(db, &mut setup, Some(unselected)).await?;
            assert!(refused.html.contains("Select a company in this workspace."));
            let switched = click(&refused, "platform-operator-switch-create").await?;
            let form = browser.send(db, &mut setup, Some(switched)).await?;
            assert!(
                !form.html.contains("Select a company in this workspace."),
                "{}",
                form.html
            );
            // Create refusals read as sentences that start with the field. The
            // event is sent as the live transport would, since Chromium's own
            // email check stops this form before it is sent.
            let invalid = json!({
                "type":"create",
                "name":" ",
                "email":"nope",
                "website":"nope",
                "jurisdiction":"1"
            });
            let form = browser.send(db, &mut setup, Some(invalid)).await?;
            assert!(
                form.html.contains(
                    r#"id="platform-operator-jurisdiction-wrapper" data-hook="Combobox""#
                ),
                "platform operator jurisdiction must use Combobox"
            );
            assert!(
                form.html.contains(r#"id="platform-operator-errors""#),
                "platform operator create form must show ErrorSummary on validation errors"
            );
            for sentence in [
                "Name can&#39;t be blank.",
                "Email must be an email address.",
                "Website must be a web address, like example.com.",
                "Jurisdiction must be a two-letter country code, like MY.",
            ] {
                assert!(form.html.contains(sentence), "{sentence}: {}", form.html);
            }
            assert!(!form.html.contains("country ISO code"), "{}", form.html);
            submit_form(
                &form,
                "platform-operator-create-form",
                json!({"name":"Parity Browser Primary","email":"","website":"","jurisdiction":""}),
            )
            .await?
        };
        assert_eq!(
            event["type"],
            if key == PRIMARY_DESIGNATE {
                "designate"
            } else {
                "create"
            }
        );
        let landed = browser.send(db, &mut setup, Some(event)).await?;
        let browser_id: i64 = client
            .query_one(
                "SELECT company_id FROM tenant_primary_companies WHERE tenant_id=$1",
                &[&tenant],
            )
            .await?
            .get(0);
        if let Some(id) = expected_id {
            assert_eq!(browser_id, id);
        } else {
            let created = history(&client, tenant, "company", browser_id, &[key]).await?;
            assert_eq!(created[0].1["name"], "Parity Browser Primary");
        }
        assert_eq!(landed.redirect, Some(format!("/companies/{browser_id}")));
        let assigned = history(&client, tenant, "company.primary", browser_id, &[key]).await?;
        assert_eq!(
            assigned[0].1,
            json!({"tenant_id":tenant,"company_id":browser_id})
        );
    }

    batch_locks(db, &plans, &agent, &agent_scope, tenant).await?;
    mixed_plans(db, &plans, &agent, &agent_scope, tenant).await?;
    restrictions(
        db,
        &plans,
        &contracts,
        &registry,
        &browser,
        (&agent, &agent_scope),
        tenant,
    )
    .await?;

    let viewer_browser = Browser {
        scope: &viewer,
        token: &viewer_login.token,
        pages: &pages,
    };
    let mut catalog = viewer_browser
        .mount(db, "department_types", HashMap::new())
        .await?;
    viewer_browser
        .send(db, &mut catalog, Some(json!({"type":"new"})))
        .await?;
    let refused = viewer_browser
        .send(
            db,
            &mut catalog,
            Some(json!({
                "type":"create_reference_type",
                "department_type[code]":"PARITY_DENIED",
                "department_type[name]":"Denied",
                "department_type[category]":"operational",
                "department_type[is_active]":"true"
            })),
        )
        .await?;
    assert!(refused.html.contains("You do not have permission"));

    let (denied, _) = Agent::connect(&access, db, &viewer).await?;
    let denied_operation = [PlannedOperation {
        key: REFERENCE_CREATE.into(),
        input: json!({"kind":"department_type","code":"PARITY_DENIED","name":"Denied","category":"operational"}),
    }];
    assert_eq!(
        plans.preview(db, &denied, &denied_operation).await?["valid"],
        false
    );
    assert!(client
        .query_opt(
            "SELECT id FROM company_department_types WHERE code=$1",
            &[&"PARITY_DENIED"]
        )
        .await?
        .is_none());

    println!("Company administration live page events, AI writes, history and refusals verified");
    Ok(())
}

/// Two department changes in one plan take their row locks in id order before
/// any owner commit, whatever order the plan lists them in: while another
/// session holds the lower row, the plan waits for it without holding the
/// higher one.
async fn batch_locks(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    tenant: i64,
) -> Result<(), Error> {
    let client = bilibi_walkthrough_fixture::checking().await?;
    let rows = client
        .query(
            "SELECT id,version FROM company_departments WHERE tenant_id=$1 AND company_id=1 ORDER BY id LIMIT 2",
            &[&tenant],
        )
        .await?;
    let [low, high] = [&rows[0], &rows[1]].map(|row| (row.get::<_, i64>(0), row.get::<_, i64>(1)));
    let batch = [high, low].map(|(id, version)| PlannedOperation {
        key: DEPARTMENT_STATUS.into(),
        input: json!({"company_id":1,"department_id":id,"version":version,"status":"suspended"}),
    });
    let holder = bilibi_walkthrough_fixture::checking().await?;
    holder
        .batch_execute(&format!(
            "BEGIN; SELECT id FROM company_departments WHERE id={} FOR UPDATE",
            low.0
        ))
        .await?;
    let probe = bilibi_walkthrough_fixture::checking().await?;
    // The holder and the probe run on their own task and connections, beside
    // the plan's unit of work.
    let high_id = high.0;
    let probing = tokio::spawn(async move {
        let mut waiting = false;
        for _ in 0..200 {
            let blocked: i64 = probe
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'",
                    &[],
                )
                .await?
                .get(0);
            if blocked > 0 {
                waiting = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let free = probe
            .batch_execute(&format!(
                "BEGIN; SELECT id FROM company_departments WHERE id={high_id} FOR UPDATE NOWAIT"
            ))
            .await
            .is_ok();
        probe.batch_execute("ROLLBACK").await?;
        holder.batch_execute("ROLLBACK").await?;
        Ok::<_, tokio_postgres::Error>((waiting, free))
    });
    let committed = ai_plan(db, plans, agent, scope, &batch).await;
    let (waiting, free) = probing.await??;
    let committed = committed?;
    assert!(
        waiting,
        "the batch did not wait for the held department row"
    );
    assert!(
        free,
        "the batch locked department {} out of id order while it waited for {}",
        high.0, low.0
    );
    assert_eq!(committed["results"].as_array().map(Vec::len), Some(2));
    let statuses: Vec<String> = client
        .query(
            "SELECT status FROM company_departments WHERE tenant_id=$1 AND id=ANY($2)",
            &[&tenant, &vec![low.0, high.0]],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(statuses, ["suspended", "suspended"]);
    Ok(())
}

/// Different administration writes share a plan and each records its own
/// operation history; a plan that adds a write recorded as generic AI history
/// is refused.
async fn mixed_plans(
    db: &mut Db,
    plans: &Plans,
    agent: &Agent<'_>,
    scope: &Scope,
    tenant: i64,
) -> Result<(), Error> {
    let client = bilibi_walkthrough_fixture::checking().await?;
    let rows = client
        .query(
            "SELECT id,version FROM company_departments WHERE tenant_id=$1 AND company_id=1 ORDER BY id LIMIT 2",
            &[&tenant],
        )
        .await?;
    let [low, high] = [&rows[0], &rows[1]].map(|row| (row.get::<_, i64>(0), row.get::<_, i64>(1)));
    let mixed = [
        PlannedOperation {
            key: DEPARTMENT_STATUS.into(),
            input: json!({"company_id":1,"department_id":low.0,"version":low.1,"status":"active"}),
        },
        PlannedOperation {
            key: DEPARTMENT_HEAD.into(),
            input: json!({"company_id":1,"department_id":high.0,"version":high.1,"head_affiliation_id":null}),
        },
    ];
    let committed = ai_plan(db, plans, agent, scope, &mixed).await?;
    assert_eq!(committed["results"].as_array().map(Vec::len), Some(2));
    let events: Vec<String> = client
        .query_one(
            "SELECT array_agg(a.event ORDER BY a.event) FROM base_audit_actions a
             WHERE a.tenant_id=$1 AND a.trace_id=(SELECT m.trace_id FROM base_audit_mutations m
               WHERE m.tenant_id=$1 AND m.auditable_type='company.department' AND m.auditable_id=$2
               ORDER BY m.id DESC LIMIT 1)",
            &[&tenant, &low.0.to_string()],
        )
        .await?
        .get(0);
    assert_eq!(events, [DEPARTMENT_STATUS, DEPARTMENT_HEAD]);

    let version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=1",
            &[&tenant],
        )
        .await?
        .get(0);
    let generic = [
        PlannedOperation {
            key: DEPARTMENT_STATUS.into(),
            input: json!({"company_id":1,"department_id":low.0,"version":low.1 + 1,"status":"inactive"}),
        },
        PlannedOperation {
            key: "core.company.update".into(),
            input: json!({"id":1,"version":version,"fields":{"website":"parity.example.test"}}),
        },
    ];
    let refused = match plans.preview(db, agent, &generic).await {
        Ok(answer) => answer.to_string(),
        Err(error) => format!("{error:?}"),
    };
    assert!(
        refused.contains("Use a separate plan for other operations"),
        "a plan mixing administration with a generic-history write: {refused}"
    );
    Ok(())
}

/// A role restricted from a department's type code and status, and from a
/// legal entity type's code and availability, sees the restricted marker in
/// both channels and cannot write those fields from either.
async fn restrictions(
    db: &mut Db,
    plans: &Plans,
    contracts: &bilibi_agent_api::page::PageContracts,
    registry: &bilibi_agent_api::Registry,
    browser: &Browser<'_>,
    (agent, scope): (&Agent<'_>, &Scope),
    tenant: i64,
) -> Result<(), Error> {
    let restricted = json!({"restricted":true});
    let client = bilibi_walkthrough_fixture::checking().await?;
    client
        .execute(
            "INSERT INTO field_restrictions (tenant_id,role_id,table_id,field_id)
             SELECT r.tenant_id,r.id,f.table_id,f.field_id FROM roles r,
               (VALUES ('departments','status'),('departments','type_code'),
                       ('legal_entity_types','code'),('legal_entity_types','is_active')) AS f(table_id,field_id)
             WHERE r.tenant_id=$1 AND r.name='manager'",
            &[&tenant],
        )
        .await?;
    let department = client
        .query_one(
            "SELECT id,version,status FROM company_departments WHERE tenant_id=$1 AND company_id=1 ORDER BY id LIMIT 1",
            &[&tenant],
        )
        .await?;
    let (department_id, version, status): (i64, i64, String) =
        (department.get(0), department.get(1), department.get(2));

    let listed = result(
        &registry
            .read(db, scope, DEPARTMENT_LIST, &json!({"company_id":1}))
            .await?,
    );
    for row in listed.as_array().ok_or("department list rows")? {
        assert_eq!(row["status"], restricted, "{row}");
        assert_eq!(row["type_code"], restricted, "{row}");
        assert!(row["type_name"].is_string(), "{row}");
    }
    let change = [PlannedOperation {
        key: DEPARTMENT_STATUS.into(),
        input: json!({"company_id":1,"department_id":department_id,"version":version,"status":"suspended"}),
    }];
    let refused = plans.preview(db, agent, &change).await?;
    assert_eq!(
        refused["results"][0]["error"]["fields"]["status"][0], "is restricted",
        "{refused}"
    );
    let available = result(
        &registry
            .read(
                db,
                scope,
                DEPARTMENT_AVAILABLE_TYPES,
                &json!({"company_id":1}),
            )
            .await?,
    );
    let type_id = available[0]["id"].clone();
    let create = [PlannedOperation {
        key: DEPARTMENT_CREATE.into(),
        input: json!({"company_id":1,"department_type_id":type_id,"status":"suspended"}),
    }];
    let refused = plans.preview(db, agent, &create).await?;
    assert_eq!(
        refused["results"][0]["error"]["fields"]["status"][0], "is restricted",
        "{refused}"
    );
    let remove = [PlannedOperation {
        key: DEPARTMENT_DELETE.into(),
        input: json!({"company_id":1,"department_id":department_id,"version":version}),
    }];
    let ai_refused = plans.preview(db, agent, &remove).await?;
    assert_eq!(ai_refused["valid"], false, "{ai_refused}");
    let review = contracts
        .preview(
            db,
            &bilibi_agent_api::page::Call {
                scope: browser.scope,
                credential: browser.token,
                service: "core/company.pages",
                event: "delete",
                contract: DEPARTMENT_DELETE,
            },
            json!({"company_id":1,"department_id":department_id,"version":version}),
        )
        .await?;
    let removed = &review["results"][0]["preview"]["result"]["changes"][0]["from"];
    assert_eq!(removed["status"], restricted, "{review}");
    assert_eq!(removed["type_code"], restricted, "{review}");

    let mut departments = browser
        .mount(
            db,
            "departments",
            HashMap::from([("id".into(), "1".into())]),
        )
        .await?;
    let page = browser.send(db, &mut departments, None).await?;
    assert!(page
        .html
        .contains(&format!("company-department-{department_id}-status")));
    assert!(page
        .html
        .contains(&format!("company-department-{department_id}-code")));
    for control in ["activate-dept", "suspend-dept", "deactivate-dept"] {
        assert!(!page.html.contains(&format!("{control}-{department_id}")));
    }
    let form = browser
        .send(db, &mut departments, Some(json!({"type":"new"})))
        .await?;
    assert!(!form.html.contains("department[status]"));
    browser
        .send(
            db,
            &mut departments,
            Some(json!({"type":"suspend","id":department_id.to_string()})),
        )
        .await?;
    let stored: String = client
        .query_one(
            "SELECT status FROM company_departments WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &department_id],
        )
        .await?
        .get(0);
    assert_eq!(
        stored, status,
        "a forged status event changed a restricted status"
    );

    let listed = result(
        &registry
            .read(
                db,
                scope,
                REFERENCE_LIST,
                &json!({"kind":"legal_entity_type"}),
            )
            .await?,
    );
    let rows = listed.as_array().ok_or("legal entity type rows")?;
    for row in rows {
        assert_eq!(row["code"], restricted, "{row}");
        assert_eq!(row["is_active"], restricted, "{row}");
        assert!(row["name"].is_string(), "{row}");
    }
    let legal = client
        .query_one(
            "SELECT id,version,is_active FROM company_legal_entity_types WHERE code='sdn_bhd'",
            &[],
        )
        .await?;
    let (legal_id, legal_version, active): (i64, i64, bool) =
        (legal.get(0), legal.get(1), legal.get(2));
    let toggle = [PlannedOperation {
        key: REFERENCE_TOGGLE.into(),
        input: json!({"kind":"legal_entity_type","id":legal_id,"version":legal_version,"is_active":!active}),
    }];
    let refused = plans.preview(db, agent, &toggle).await?;
    assert_eq!(
        refused["results"][0]["error"]["fields"]["is_active"][0], "is restricted",
        "{refused}"
    );
    let create = [PlannedOperation {
        key: REFERENCE_CREATE.into(),
        input: json!({"kind":"legal_entity_type","code":"PARITY_RESTRICTED","name":"Parity Restricted"}),
    }];
    let refused = plans.preview(db, agent, &create).await?;
    assert_eq!(
        refused["results"][0]["error"]["fields"]["code"][0], "is restricted",
        "{refused}"
    );
    let mut catalog = browser
        .mount(db, "legal_entity_types", HashMap::new())
        .await?;
    let page = browser.send(db, &mut catalog, None).await?;
    assert!(page
        .html
        .contains(&format!("legal-entity-type-{legal_id}-code")));
    assert!(page
        .html
        .contains(&format!("legal-entity-type-{legal_id}-active")));
    assert!(!page.html.contains(">sdn_bhd<"));
    assert!(!page.html.contains("toggle-type-"));
    assert!(!page.html.contains("new-legal-entity-type-btn"));
    browser
        .send(
            db,
            &mut catalog,
            Some(json!({"type":"toggle_active","id":legal_id.to_string()})),
        )
        .await?;
    let stored: bool = client
        .query_one(
            "SELECT is_active FROM company_legal_entity_types WHERE id=$1",
            &[&legal_id],
        )
        .await?
        .get(0);
    assert_eq!(
        stored, active,
        "a forged toggle changed a restricted availability"
    );

    client
        .execute(
            "DELETE FROM field_restrictions WHERE tenant_id=$1 AND table_id IN ('departments','legal_entity_types')",
            &[&tenant],
        )
        .await?;
    Ok(())
}
