//! Run the saved-query contracts through a browser session and a live AI connection.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error as AgentError, Registry,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_user::database_queries::{EDIT, LIST};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Connection<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for Connection<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "saved-query-parity", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

const CREATE: &str = "core.user.database_query.create";
const UPDATE: &str = "core.user.database_query.update";
const DUPLICATE: &str = "core.user.database_query.duplicate";
const DELETE: &str = "core.user.database_query.delete";

struct Doors<'a> {
    pages: &'a PageContracts,
    browser: &'a Scope,
    credential: &'a str,
    plans: &'a Plans,
    connection: &'a Connection<'a>,
    agent: &'a Scope,
}
impl Doors<'_> {
    fn page_call(&self, event: &'static str, contract: &'static str) -> Call<'_> {
        Call {
            scope: self.browser,
            credential: self.credential,
            service: "core/user.query-pages",
            event,
            contract,
        }
    }

    async fn browser(
        &self,
        db: &mut Db,
        event: &'static str,
        contract: &'static str,
        input: Value,
    ) -> Result<Value> {
        let call = self.page_call(event, contract);
        if contract == DELETE {
            let preview = self
                .pages
                .preview(db, &self.page_call("request_delete", DELETE), input.clone())
                .await?;
            assert_eq!(preview["valid"], true, "{preview}");
            let reviewed = &preview["results"][0]["preview"]["result"]["query"];
            assert_eq!(reviewed["id"], input["query_id"]);
            assert_eq!(reviewed["version"], input["version"]);
            let name = reviewed["name"].as_str().unwrap_or_default();
            let call_scope = self
                .browser
                .clone()
                .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(name));
            let mut call = self.page_call(event, contract);
            call.scope = &call_scope;
            let result = self.pages.commit(db, &call, input).await?;
            Ok(result["results"][0]["result"]["result"].clone())
        } else {
            Ok(self.pages.submit(db, &call, input).await?["result"].clone())
        }
    }

    async fn agent(&self, db: &mut Db, key: &'static str, input: Value) -> Result<Value> {
        let operations = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let preview = self.plans.preview(db, self.connection, &operations).await?;
        assert_eq!(preview["valid"], true, "{preview}");
        let commit = self
            .plans
            .commit(db, self.agent, self.connection, &operations)
            .await?;
        Ok(commit["results"][0]["result"]["result"].clone())
    }
}

fn draft(sql: &str) -> Value {
    json!({"name":"Parity query", "sql_query":sql, "description":"Saved by either caller"})
}

fn target(query: &Value) -> Value {
    json!({"query_id":query["id"], "version":query["version"]})
}

async fn history(db: &Db, scope: &Scope, query: &Value) -> Result<Vec<(String, Value, Value)>> {
    let id = query["id"]
        .as_i64()
        .ok_or("missing saved query ID")?
        .to_string();
    let client = db.get().await?;
    let rows = client.query(
        "SELECT actor_id,event,old_values,new_values FROM base_audit_mutations
         WHERE tenant_id=$1 AND auditable_type='user_database_query' AND auditable_id=$2 ORDER BY id",
        &[&scope.tenant(), &id],
    ).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            assert_eq!(row.get::<_, Option<i64>>(0), Some(scope.user()));
            let mut old: Value = row.get(2);
            let mut new: Value = row.get(3);
            for values in [&mut old, &mut new] {
                if let Some(fields) = values.as_object_mut() {
                    fields.remove("slug");
                }
            }
            (row.get(1), old, new)
        })
        .collect())
}

async fn executions(db: &Db, scope: &Scope) -> Result<i64> {
    let client = db.get().await?;
    Ok(client.query_one(
        "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND actor_id=$2
         AND event IN ('database_query.executed', 'database_query.refused', 'database_query.failed')",
        &[&scope.tenant(), &scope.user()],
    ).await?.get(0))
}

async fn check_editor(
    db: &mut Db,
    editor: &PageService<Scope, Error>,
    doors: &Doors<'_>,
    query: &Value,
    requires_run: bool,
) -> Result<()> {
    let path = HashMap::from([(
        "slug".into(),
        query["path"]
            .as_str()
            .and_then(|path| path.strip_prefix("/admin/system/database-queries/"))
            .ok_or("missing saved query path")?
            .into(),
    )]);
    let query = HashMap::from([("page".into(), "2".into())]);
    let before = executions(db, doors.browser).await?;
    let mut editor = editor
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(doors.browser),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing live query editor")?;
    let initial = editor
        .update(LiveRequest {
            db,
            scope: doors.browser,
            credential: doors.credential,
            input: LiveInput::Refresh,
        })
        .await?;
    if requires_run {
        assert_eq!(initial.rows, 0);
        assert!(
            initial.html.contains("SELECT 2"),
            "saved SQL is visible before Run"
        );
        assert!(initial
            .html
            .contains("Saved by AI Agent through AI Connect"));
        let page = json!({"type":"page_results","page":"2"});
        let size = json!({"type":"result_page_size","filters[page_size]":"50"});
        let sort = json!({"type":"results_grid","op":"sort","sort":"c0"});
        for input in [
            LiveInput::Params(&query),
            LiveInput::Event(&page),
            LiveInput::Event(&size),
            LiveInput::Event(&sort),
        ] {
            let reply = editor
                .update(LiveRequest {
                    db,
                    scope: doors.browser,
                    credential: doors.credential,
                    input,
                })
                .await?;
            assert_eq!(reply.rows, 0);
        }
        assert_eq!(executions(db, doors.browser).await?, before);
        let run = editor
            .update(LiveRequest {
                db,
                scope: doors.browser,
                credential: doors.credential,
                input: LiveInput::Event(&json!({"type":"run_query"})),
            })
            .await?;
        assert_eq!(run.rows, 1);
        assert_eq!(executions(db, doors.browser).await?, before + 1);
    } else {
        assert_eq!(initial.rows, 1);
        assert!(executions(db, doors.browser).await? > before);
    }
    Ok(())
}

async fn check_multiline_metadata(
    db: &mut Db,
    editor: &PageService<Scope, Error>,
    doors: &Doors<'_>,
) -> Result<()> {
    let mut input = draft("SELECT 1");
    input["name"] = json!("First label\r\nSecond label");
    input["description"] = json!("First line\rSecond line");
    let mut query = doors.agent(db, CREATE, input).await?;
    let description = "First line\nSecond line";
    assert_eq!(query["draft"]["name"], "First label\nSecond label");
    assert_eq!(query["draft"]["description"], description);
    let path = HashMap::from([(
        "slug".into(),
        query["path"]
            .as_str()
            .and_then(|path| path.strip_prefix("/admin/system/database-queries/"))
            .ok_or("missing saved query path")?
            .into(),
    )]);
    let empty = HashMap::new();
    let before = executions(db, doors.browser).await?;
    let mut detail = editor
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(doors.browser),
            path: &path,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing live query editor")?;
    let initial = detail
        .update(LiveRequest {
            db,
            scope: doors.browser,
            credential: doors.credential,
            input: LiveInput::Refresh,
        })
        .await?;
    for (form, field, value) in [
        (
            "query-label-form",
            "query-name-input",
            "First label\nSecond label",
        ),
        ("query-details-form", "query-description-input", description),
    ] {
        let controls = initial
            .html
            .split_once(&format!("<form id=\"{form}\""))
            .and_then(|(_, rest)| rest.split_once("</form>"))
            .ok_or("missing metadata form")?
            .0;
        assert_eq!(controls.matches("<textarea ").count(), 1);
        assert!(controls.contains(&format!("<textarea id=\"{field}\"")));
        assert!(controls.contains(value));
    }
    let label = "Renamed first line\nRenamed second line";
    for (change, expected_description) in [
        (
            json!({"type":"change_field","name":"Renamed first line\rRenamed second line"}),
            description,
        ),
        (
            json!({"type":"change_field","description":"Edited first line\r\nEdited second line"}),
            "Edited first line\nEdited second line",
        ),
    ] {
        detail
            .update(LiveRequest {
                db,
                scope: doors.browser,
                credential: doors.credential,
                input: LiveInput::Event(&change),
            })
            .await?;
        let key = format!("{}:{}", query["id"], query["version"]);
        let save = json!({"type":"save","query":key});
        let reply = detail
            .update(LiveRequest {
                db,
                scope: doors.browser,
                credential: doors.credential,
                input: LiveInput::Event(&save),
            })
            .await?;
        assert!(reply.html.contains("Saved by AI Agent through AI Connect"));
        let navigation = detail
            .update(LiveRequest {
                db,
                scope: doors.browser,
                credential: doors.credential,
                input: LiveInput::Params(&empty),
            })
            .await?;
        assert_eq!(navigation.rows, 0);
        assert_eq!(executions(db, doors.browser).await?, before);
        let trail = history(db, doors.browser, &query).await?;
        let (_, _, saved) = trail.last().ok_or("missing browser save history")?;
        assert_eq!(saved["name"], label);
        assert_eq!(saved["description"], expected_description);
        query["version"] = saved["version"].clone();
    }
    let run = detail
        .update(LiveRequest {
            db,
            scope: doors.browser,
            credential: doors.credential,
            input: LiveInput::Event(&json!({"type":"run_query"})),
        })
        .await?;
    assert_eq!(run.rows, 1);
    assert_eq!(executions(db, doors.browser).await?, before + 1);
    doors.browser(db, "delete", DELETE, target(&query)).await?;
    Ok(())
}

async fn check_overlapping_delete_reviews(
    db: &mut Db,
    pages: &PageService<Scope, Error>,
    doors: &Doors<'_>,
    first: &Value,
    second: &Value,
) -> Result<()> {
    let empty = HashMap::new();
    let mut list = pages
        .0
        .mount(PageRequest {
            db,
            operation: "index",
            scope: Some(doors.browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing live query list")?;
    let first_key = format!("{}:{}", first["id"], first["version"]);
    let second_key = format!("{}:{}", second["id"], second["version"]);
    let first_name = first["name"].as_str().ok_or("missing first query name")?;
    let phrase = bilibi_tenancy::deletion_phrase(first_name);
    for (event, dialog_open) in [
        (json!({"type":"request_delete","query":first_key}), true),
        (json!({"type":"request_delete","query":second_key}), true),
        (
            json!({"type":"delete","key":second_key,"deletion_phrase":phrase}),
            true,
        ),
        (json!({"type":"delete","key":first_key}), true),
        (
            json!({"type":"delete","key":first_key,"deletion_phrase":phrase}),
            false,
        ),
    ] {
        let reply = list
            .update(LiveRequest {
                db,
                scope: doors.browser,
                credential: doors.credential,
                input: LiveInput::Event(&event),
            })
            .await?;
        assert_eq!(
            reply
                .html
                .contains(&format!("name=\"key\" value=\"{first_key}\"")),
            dialog_open,
            "the shared confirm form must keep the first reviewed target",
        );
        assert!(!reply
            .html
            .contains(&format!("name=\"key\" value=\"{second_key}\"")));
    }
    let client = db.get().await?;
    let ids = [
        first["id"].as_i64().ok_or("missing first query ID")?,
        second["id"].as_i64().ok_or("missing second query ID")?,
    ];
    let remaining = client
        .query(
            "SELECT id FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND id=ANY($3)",
            &[&doors.browser.tenant(), &doors.browser.user(), &&ids[..]],
        )
        .await?;
    let remaining: Vec<i64> = remaining.iter().map(|row| row.get(0)).collect();
    assert_eq!(
        remaining,
        [ids[1]],
        "confirmation deletes only the first reviewed query"
    );
    Ok(())
}

async fn remove_fixture_query_history(db: &mut Db, scope: &Scope) -> Result<()> {
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    tx.batch_execute(
        "ALTER TABLE base_audit_mutations DISABLE TRIGGER base_audit_mutations_evidence_guard",
    )
    .await?;
    let removed = tx.execute(
        "DELETE FROM base_audit_mutations WHERE tenant_id=$1 AND actor_id=$2 AND auditable_type='user_database_query'",
        &[&scope.tenant(), &scope.user()],
    ).await?;
    assert!(
        removed > 0,
        "the disposable fixture has saved-query history to remove"
    );
    tx.batch_execute(
        "ALTER TABLE base_audit_mutations ENABLE TRIGGER base_audit_mutations_evidence_guard",
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_QUERY_DEMO").as_deref() != Ok("yes") {
        return Err("use a disposable migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let db = &mut pool.open();
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, CLIENT_ID, "Saved query parity walkthrough")
        .await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let agent = access.seal(db, &claims, "saved-query-parity", None).await?;
    let connection = Connection {
        access: &access,
        claims,
    };
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let doors = Doors {
        pages: &pages,
        browser: &browser,
        credential: &login.token,
        plans: &plans,
        connection: &connection,
        agent: &agent,
    };

    let mut create = draft("SELECT 1, 'first\rsecond\r\nthird' AS message");
    create["description"] = json!("First line\r\nSecond line\rThird line");
    let created_description = "First line\nSecond line\nThird line";
    let created_sql = "SELECT 1, 'first\nsecond\nthird' AS message";
    let browser_preview = pages
        .preview(db, &doors.page_call("save", CREATE), create.clone())
        .await?;
    let agent_preview = plans
        .preview(
            db,
            &connection,
            &[PlannedOperation {
                key: CREATE.into(),
                input: create.clone(),
            }],
        )
        .await?;
    for preview in [browser_preview, agent_preview] {
        let new = &preview["results"][0]["preview"]["result"]["new"];
        assert_eq!(new["sql_query"], created_sql);
        assert_eq!(new["description"], created_description);
    }
    let browser_query = doors.browser(db, "save", CREATE, create.clone()).await?;
    let agent_query = doors.agent(db, CREATE, create).await?;
    assert_eq!(agent_query["draft"]["sql_query"], created_sql);
    for query in [&browser_query, &agent_query] {
        assert_eq!(query["draft"]["description"], created_description);
    }
    assert_ne!(browser_query["id"], agent_query["id"]);
    assert_eq!(browser_query["version"], 1);
    assert_eq!(
        browser_query["path"],
        "/admin/system/database-queries/parity-query"
    );
    assert_eq!(
        agent_query["path"],
        "/admin/system/database-queries/parity-query-2"
    );
    assert_eq!(browser_query["draft"]["sql_query"], created_sql);
    assert_eq!(
        registry
            .read(
                db,
                &agent,
                "core.user.database_query.list",
                &json!({"search":"Parity query"})
            )
            .await?["result"]["total"],
        2
    );

    let update = |query: &Value| {
        let mut values = draft("SELECT 2");
        values["name"] = json!("Renamed parity query");
        values["query_id"] = query["id"].clone();
        values["version"] = query["version"].clone();
        values
    };
    let updated_browser = doors
        .browser(db, "save", UPDATE, update(&browser_query))
        .await?;
    let updated_agent = doors.agent(db, UPDATE, update(&agent_query)).await?;
    assert_eq!(updated_browser["version"], 2);
    assert_eq!(updated_agent["version"], 2);
    assert_eq!(updated_browser["path"], browser_query["path"]);
    assert_eq!(updated_agent["path"], agent_query["path"]);
    assert_eq!(updated_browser["draft"]["name"], "Renamed parity query");
    assert_eq!(updated_browser["draft"]["sql_query"], "SELECT 2");

    let editor = app
        .services
        .get::<PageService<Scope, Error>>("core/user.query-pages")?;
    check_editor(db, &editor, &doors, &updated_browser, false).await?;
    check_editor(db, &editor, &doors, &updated_agent, true).await?;

    let stale = plans
        .preview(
            db,
            &connection,
            &[PlannedOperation {
                key: DUPLICATE.into(),
                input: target(&agent_query),
            }],
        )
        .await?;
    assert_eq!(
        stale["valid"], false,
        "duplicate must match the reviewed version"
    );
    assert!(matches!(
        pages
            .submit(
                db,
                &doors.page_call("duplicate", DUPLICATE),
                target(&browser_query),
            )
            .await,
        Err(ref error) if error.is_conflict() && error.current_revision() == Some(&json!(updated_browser["version"]))
    ));
    let browser_copy = doors
        .browser(db, "duplicate", DUPLICATE, target(&updated_browser))
        .await?;
    let agent_copy = doors.agent(db, DUPLICATE, target(&updated_agent)).await?;
    assert_eq!(browser_copy["name"], "Renamed parity query (Copy)");
    assert_eq!(agent_copy["name"], "Renamed parity query (Copy)");
    let copy_history = history(db, &browser, &browser_copy).await?;
    assert_eq!(copy_history, history(db, &browser, &agent_copy).await?);
    assert_eq!(copy_history.len(), 1);
    assert_eq!(copy_history[0].0, "created");
    assert_eq!(copy_history[0].2["sql_query"], "SELECT 2");

    assert_eq!(
        doors
            .browser(db, "delete", DELETE, target(&updated_browser))
            .await?["deleted"],
        true
    );
    let refused_delete = plans
        .preview(
            db,
            doors.connection,
            &[PlannedOperation {
                key: DELETE.into(),
                input: target(&updated_agent),
            }],
        )
        .await?;
    assert_eq!(refused_delete["valid"], false, "{refused_delete}");
    assert!(refused_delete["results"][0]["error"]["reason"]
        .as_str()
        .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)));
    assert_eq!(
        doors
            .browser(db, "delete", DELETE, target(&updated_agent))
            .await?["deleted"],
        true
    );
    let browser_history = history(db, &browser, &browser_query).await?;
    assert_eq!(browser_history, history(db, &browser, &agent_query).await?);
    assert_eq!(
        browser_history
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>(),
        ["created", "updated", "deleted"]
    );
    assert_eq!(browser_history[0].2["sql_query"], created_sql);
    assert_eq!(browser_history[1].1["sql_query"], created_sql);
    assert_eq!(browser_history[1].2["sql_query"], "SELECT 2");
    assert_eq!(browser_history[2].1["sql_query"], "SELECT 2");

    let mut clear_description = update(&agent_copy);
    clear_description
        .as_object_mut()
        .ok_or("missing query draft")?
        .remove("description");
    let review = plans
        .preview(
            db,
            &connection,
            &[PlannedOperation {
                key: UPDATE.into(),
                input: clear_description,
            }],
        )
        .await?;
    assert_eq!(review["valid"], true);
    let preview = &review["results"][0]["preview"]["result"];
    assert_eq!(preview["before"]["description"], "Saved by either caller");
    assert_eq!(preview["after"]["description"], "");

    let original_sql = "SELECT 2, 'first\r\nsecond\rthird' AS message";
    let saved_sql = "SELECT 2, 'first\nsecond\nthird' AS message";
    let mut agent_update = update(&agent_copy);
    agent_update["sql_query"] = json!(original_sql);
    let preview = plans
        .preview(
            db,
            &connection,
            &[PlannedOperation {
                key: UPDATE.into(),
                input: agent_update.clone(),
            }],
        )
        .await?;
    assert_eq!(
        preview["results"][0]["preview"]["result"]["after"]["sql_query"],
        saved_sql
    );
    let agent_copy = doors.agent(db, UPDATE, agent_update).await?;
    assert_eq!(agent_copy["draft"]["sql_query"], saved_sql);
    check_editor(db, &editor, &doors, &agent_copy, true).await?;

    let unicode_label = "報".repeat(70);
    let mut textarea_update = update(&agent_copy);
    textarea_update["name"] = json!(unicode_label);
    textarea_update["sql_query"] = json!(original_sql);
    let preview = pages
        .preview(
            db,
            &doors.page_call("save", UPDATE),
            textarea_update.clone(),
        )
        .await?;
    assert_eq!(
        preview["results"][0]["preview"]["result"]["after"]["sql_query"],
        saved_sql
    );
    let renamed = doors.browser(db, "save", UPDATE, textarea_update).await?;
    assert_eq!(renamed["draft"]["sql_query"], saved_sql);
    assert_eq!(
        history(db, &browser, &renamed)
            .await?
            .last()
            .ok_or("missing browser save history")?
            .2["sql_query"],
        saved_sql
    );
    assert_eq!(
        registry
            .read(
                db,
                &agent,
                "core.user.database_query.list",
                &json!({"search": unicode_label})
            )
            .await?["result"]["total"],
        1
    );
    check_editor(db, &editor, &doors, &renamed, true).await?;
    let id = renamed["id"].as_i64().ok_or("missing query ID")?;
    db.get().await?.execute(
        "UPDATE user_database_queries SET sql_query=$4,description=$5 WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
        &[&browser.tenant(), &browser.user(), &id, &original_sql, &"Prior\r\nline"],
    ).await?;
    for (call, preview) in [
        (
            "browser",
            pages
                .preview(
                    db,
                    &doors.page_call("duplicate", DUPLICATE),
                    target(&renamed),
                )
                .await?,
        ),
        (
            "AI Connect",
            plans
                .preview(
                    db,
                    &connection,
                    &[PlannedOperation {
                        key: DUPLICATE.into(),
                        input: target(&renamed),
                    }],
                )
                .await?,
        ),
    ] {
        assert_eq!(
            preview["results"][0]["preview"]["result"]["new"]["sql_query"], saved_sql,
            "{call}"
        );
        assert_eq!(
            preview["results"][0]["preview"]["result"]["new"]["description"], "Prior\nline",
            "{call}"
        );
    }
    let copied = doors
        .browser(db, "duplicate", DUPLICATE, target(&renamed))
        .await?;
    assert_eq!(
        history(db, &browser, &copied).await?[0].2["sql_query"],
        saved_sql
    );
    assert_eq!(
        history(db, &browser, &copied).await?[0].2["description"],
        "Prior\nline"
    );
    check_editor(db, &editor, &doors, &copied, true).await?;
    let ai_copy = doors.agent(db, DUPLICATE, target(&renamed)).await?;
    assert_eq!(
        history(db, &browser, &ai_copy).await?[0].2["sql_query"],
        saved_sql
    );
    assert_eq!(
        history(db, &browser, &ai_copy).await?[0].2["description"],
        "Prior\nline"
    );
    check_editor(db, &editor, &doors, &ai_copy, true).await?;
    doors
        .browser(db, "delete", DELETE, target(&ai_copy))
        .await?;
    db.get().await?.execute(
        "UPDATE user_database_queries SET sql_query=$4,description=$5 WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
        &[&browser.tenant(), &browser.user(), &id, &saved_sql, &"Saved by either caller"],
    ).await?;
    check_overlapping_delete_reviews(db, &editor, &doors, &copied, &renamed).await?;
    let history_before_refusals = history(db, &browser, &agent_copy).await?;
    let actions = [
        ("save", CREATE, draft("SELECT 3")),
        ("save", UPDATE, update(&renamed)),
        ("duplicate", DUPLICATE, target(&renamed)),
        ("delete", DELETE, target(&renamed)),
    ];
    for (event, key, input) in &actions {
        let page_preview = pages
            .preview(db, &doors.page_call(event, key), input.clone())
            .await?;
        assert_eq!(page_preview["valid"], true);
        let operation = PlannedOperation {
            key: (*key).into(),
            input: input.clone(),
        };
        let ai_preview = plans.preview(db, &connection, &[operation]).await?;
        if *key == DELETE {
            assert_eq!(ai_preview["valid"], false);
            assert!(ai_preview["results"][0]["error"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)));
        } else {
            assert_eq!(ai_preview["valid"], true);
        }
    }
    let empty = HashMap::new();
    let new_path = HashMap::from([("slug".into(), "_new".into())]);
    let mut unsaved = editor
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(&browser),
            path: &new_path,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("missing unsaved query editor")?;
    for capability in [EDIT, LIST] {
        let client = db.get().await?;
        client.execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false)
             ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&browser.tenant(), &browser.user(), &capability],
        ).await?;
        for (event, key, input) in &actions {
            let call = doors.page_call(event, key);
            if *key == DELETE {
                assert!(matches!(
                    pages.commit(db, &call, input.clone()).await,
                    Err(AgentError::PlanRejected(_))
                ));
            } else {
                assert!(matches!(
                    pages.submit(db, &call, input.clone()).await,
                    Err(AgentError::Forbidden | AgentError::Backend(Error::Forbidden))
                ));
            }
            let operation = PlannedOperation {
                key: (*key).into(),
                input: input.clone(),
            };
            assert!(matches!(
                plans.commit(db, &agent, &connection, &[operation]).await,
                Err(AgentError::PlanRejected(_))
            ));
        }
        if capability == EDIT {
            let discard = unsaved
                .update(LiveRequest {
                    db,
                    scope: &browser,
                    credential: doors.credential,
                    input: LiveInput::Event(&json!({"type":"discard"})),
                })
                .await?;
            assert_eq!(
                discard.redirect.as_deref(),
                Some("/admin/system/database-queries")
            );
        }
        if capability == LIST {
            assert!(matches!(
                registry
                    .read(db, &agent, "core.user.database_query.list", &json!({}))
                    .await,
                Err(AgentError::Forbidden)
            ));
        }
        db.get().await?.execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&browser.tenant(), &browser.user(), &capability],
        ).await?;
    }
    let client = db.get().await?;
    let count: i64 = client
        .query_one(
            "SELECT count(*) FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2",
            &[&browser.tenant(), &browser.user()],
        )
        .await?
        .get(0);
    assert_eq!(count, 2, "only the two copies remain");
    assert_eq!(
        history(db, &browser, &agent_copy).await?,
        history_before_refusals
    );
    let mut browser_edit = update(&browser_copy);
    browser_edit["sql_query"] = json!("SELECT 2, 'one\rtwo' AS message");
    let browser_copy = doors.browser(db, "save", UPDATE, browser_edit).await?;
    let mut browser_edit = update(&browser_copy);
    let browser_sql = "SELECT 2, 'one\ntwo' AS message";
    browser_edit["sql_query"] = json!(browser_sql);
    let browser_copy = doors.browser(db, "save", UPDATE, browser_edit).await?;
    assert_eq!(browser_copy["draft"]["sql_query"], browser_sql);

    check_multiline_metadata(db, &editor, &doors).await?;
    remove_fixture_query_history(db, &browser).await?;
    assert!(history(db, &browser, &browser_copy).await?.is_empty());
    assert!(history(db, &browser, &renamed).await?.is_empty());
    check_editor(db, &editor, &doors, &browser_copy, false).await?;
    check_editor(db, &editor, &doors, &renamed, true).await?;
    let mut changed_sql = update(&renamed);
    changed_sql["sql_query"] = json!("SELECT 3");
    let changed = doors.browser(db, "save", UPDATE, changed_sql).await?;
    check_editor(db, &editor, &doors, &changed, false).await?;
    println!("PASS: both callers save, edit, duplicate and delete with matching history and refuse writes after a live permission denial");
    Ok(())
}
