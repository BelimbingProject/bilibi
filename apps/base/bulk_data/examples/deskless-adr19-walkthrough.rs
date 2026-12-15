//! Live proof of ADR 19 for Bulk Data:
//! 1. Deskless caller with tenant-wide role runs bulk exports and bulk updates
//!    end-to-end (contracts, queued jobs, CSV download, and `/exports` + `/updates`
//!    HTTP pages) with zero `user_desks` rows.
//! 2. Caller at desk X (and deskless with sole reachable company Y) whose role
//!    for a company-scoped record type is only at company Y discovers the type in
//!    `base.bulk_data.types`, reads its `schema`, CSV template, `record_type` and
//!    saved mappings, imports and exports against `company_id = Y`, and is
//!    refused with `Forbidden`/no-access (never `invalid_token`/401) for an
//!    unauthorized company Z.
//! 3. Callers with no access at any company do not see the company-scoped type
//!    and are refused by `schema`, CSV template and `record_type`.
use bilibi_agent_api::{
    json::{Data, Output, Page},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    Registry, WriteHandler, DEFINITIONS,
};
use bilibi_authz::{CapabilityDefinition as C, VocabularyContribution, VOCABULARY};
use bilibi_bulk_data::{
    BulkData, Export, ExportState, Import, RecordType, RunState, UpdateState, RECORD_TYPES, SERVICE,
};
use bilibi_database::{Change, Db, Error, MutationTransaction};
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, os::unix::fs::DirBuilderExt, time::Duration};
use tokio::{sync::watch, task::JoinHandle};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "reference/deskless_adr19";
const TYPE: &str = "reference/deskless_adr19.items";
const IMPORT_CAP: &str = "reference.deskless-adr19.import";
const EXPORT_CAP: &str = "reference.deskless-adr19.export";
const VIEW_CAP: &str = "reference.deskless-adr19.view";

macro_rules! fixture_provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Module {
    id: MODULE,
    layer: Layer::Extensions,
    dependencies: &["base/agent_api", "base/authz", "base/bulk_data", "base/database", "base/grid", "base/module_registry", "base/tenancy"],
    migrations: &[(
        "reference-deskless-adr19-001-items",
        "CREATE TABLE reference_deskless_items(id bigserial PRIMARY KEY, tenant_id bigint NOT NULL, company_id bigint NOT NULL, code text NOT NULL, UNIQUE(tenant_id, company_id, code));",
    )],
    services: &[],
} }

inventory::submit! { Contribution::new(VOCABULARY, MODULE, fixture_provenance!(), &VocabularyContribution {
    domains: &["reference"],
    verbs: &[],
    capabilities: &[C::company(IMPORT_CAP), C::company(EXPORT_CAP), C::company(VIEW_CAP)],
    roles: &[],
    system_principals: &[],
}) }

static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[TableDecl::new(
        "reference_deskless_items",
        "Company items",
        VIEW_CAP,
        Source::company("SELECT id,company_id,code FROM reference_deskless_items WHERE tenant_id=$1 AND company_id=$3 AND $2::bigint IS NOT NULL"),
        "id",
        &[
            Field::new("id", "ID", FieldType::Integer).non_personal(),
            Field::new("company_id", "Company", FieldType::Integer)
                .hidden()
                .non_personal(),
            Field::new("code", "Code", FieldType::String).non_personal(),
        ],
    )
    .label_field("code")],
    links: &[],
};
bilibi_grid::contribute!(
    "reference/deskless_adr19",
    "reference.deskless_adr19.grid",
    &GRID
);

inventory::submit! { Contribution::new(RECORD_TYPES, TYPE, fixture_provenance!(), &RecordType {
    label: "Company items",
    table: "reference_deskless_items",
    path: None,
    id: "id",
    import: Some(Import {
        capability: IMPORT_CAP,
        create: "reference.deskless_adr19.create",
        duplicates: None,
        references: &[],
    }),
    export: Some(Export {
        capability: EXPORT_CAP,
        list: "reference.deskless_adr19.list",
    }),
    bulk_update: None,
}) }

fn create_input() -> Value {
    json!({"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"]})
}
fn list_input() -> Value {
    json!({"type": "object", "properties": {"page": {"type": "integer"}, "page_size": {"type": "integer"}}})
}
fn obj_output() -> Value {
    json!({"type": "object"})
}
fn arr_output() -> Value {
    json!({"type": "array"})
}

struct ListItems;
impl ReadHandler for ListItems {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, VIEW_CAP).await?;
            let company = scope.current_company().ok_or(Error::Forbidden)?.get();
            let page = input["page"].as_i64().unwrap_or(1).max(1);
            let page_size = input["page_size"].as_i64().unwrap_or(100).clamp(1, 100);
            let offset = (page - 1) * page_size;
            let rows = client
                .query(
                    "SELECT id, code, count(*) OVER() AS total FROM reference_deskless_items WHERE tenant_id=$1 AND company_id=$2 ORDER BY id LIMIT $3 OFFSET $4",
                    &[&scope.tenant(), &company, &page_size, &offset],
                )
                .await?;
            let total = rows.first().map_or(0, |row| row.get::<_, i64>(2));
            Ok(Output::Page(Page {
                entries: Data::Json(Value::Array(
                    rows.iter()
                        .map(|row| json!({"id": row.get::<_, i64>(0), "code": row.get::<_, String>(1)}))
                        .collect(),
                )),
                page: page as u64,
                page_size: page_size as u64,
                total: total as u64,
            }))
        })
    }
}

struct CreateItem;
impl WriteHandler for CreateItem {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, IMPORT_CAP).await?;
            let _ = scope.current_company().ok_or(Error::Forbidden)?;
            let code = input["code"].as_str().ok_or(Error::Invalid)?;
            Ok(json!({"summary": format!("Create company item {code}")}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, IMPORT_CAP).await?;
            let company = scope.current_company().ok_or(Error::Forbidden)?.get();
            let code = input["code"].as_str().ok_or(Error::Invalid)?.to_owned();
            let tenant = scope.tenant();
            let id = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let id: i64 = sql
                            .query_one(
                                "INSERT INTO reference_deskless_items(tenant_id, company_id, code) VALUES($1, $2, $3) RETURNING id",
                                &[&tenant, &company, &code],
                            )
                            .await?
                            .get(0);
                        Ok((
                            id,
                            vec![Change {
                                kind: "reference/deskless_adr19.item".into(),
                                id,
                                old: Value::Null,
                                new: json!({"code": code}),
                            }],
                        ))
                    })
                })
                .await?;
            Ok(json!({"id": id}).into())
        })
    }
}

inventory::submit! { Contribution::new(DEFINITIONS, "reference/deskless_adr19.agent", fixture_provenance!(), &Definitions {
    operations: &[
        Operation {
            key: "reference.deskless_adr19.create",
            title: "Create company item",
            summary: "Create one company-scoped walkthrough item.",
            keywords: &["reference", "item"],
            capability: IMPORT_CAP,
            input: create_input,
            output: obj_output,
            handler: Handler::SafeWrite(&CreateItem),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: "reference.deskless_adr19.list",
            title: "List company items",
            summary: "List company-scoped walkthrough items.",
            keywords: &["reference", "item"],
            capability: VIEW_CAP,
            input: list_input,
            output: arr_output,
            handler: Handler::Read(&ListItems),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[],
}) }

type Failure = Box<dyn std::error::Error>;

struct StaticAuthority {
    scope: Scope,
    binding: String,
}
impl PlanAuthority for StaticAuthority {
    fn verify<'a>(&'a self, _tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.scope.clone(),
                credential_binding: self.binding.clone(),
            })
        })
    }
}

fn require(ok: bool, label: &str) -> Result<(), Failure> {
    if !ok {
        return Err(format!("FAILED: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

async fn plan_commit(
    plans: &Plans,
    db: &mut Db,
    scope: &Scope,
    binding: &str,
    key: &str,
    input: Value,
) -> Result<Value, Value> {
    let authority = StaticAuthority {
        scope: scope.clone(),
        binding: binding.to_owned(),
    };
    let ops = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let preview = plans
        .preview(db, &authority, &ops)
        .await
        .map_err(|error| json!({"preview_error": error.to_string()}))?;
    if preview["valid"] != json!(true) {
        return Err(preview["results"][0]["error"].clone());
    }
    plans
        .commit(db, scope, &authority, &ops)
        .await
        .map(|result| result["results"][0]["result"]["result"].clone())
        .map_err(|error| json!({"commit_error": error.to_string()}))
}

async fn render_page(
    pages: &PageService<Scope, Error>,
    db: &mut Db,
    scope: &Scope,
    operation: &'static str,
    path: HashMap<String, String>,
) -> Result<String, Failure> {
    let query = HashMap::new();
    let body = pages
        .0
        .render(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?;
    Ok(body.html)
}

fn start_worker(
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

async fn settle_export(
    db: &mut Db,
    bulk: &BulkData,
    scope: &Scope,
    id: i64,
) -> Result<(), Failure> {
    for _ in 0..300 {
        let run = bulk.export(db.get_mut().await?, scope, id).await?;
        if run.state != ExportState::Running {
            return require(
                run.state == ExportState::Completed,
                &format!(
                    "export {id} completed (state={:?}, error={:?})",
                    run.state, run.error
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("export {id} did not settle").into())
}

async fn settle_update(db: &Db, bulk: &BulkData, scope: &Scope, id: i64) -> Result<(), Failure> {
    for _ in 0..300 {
        let run = bulk.update(&**db.get().await?, scope, id).await?;
        if !run.state.working() || run.stopped {
            return require(
                run.state == UpdateState::Completed,
                &format!(
                    "update {id} completed (state={:?}, error={:?})",
                    run.state, run.error
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("update {id} did not settle").into())
}

async fn settle_import(db: &Db, bulk: &BulkData, scope: &Scope, id: i64) -> Result<(), Failure> {
    for _ in 0..300 {
        let run = bulk.run(&**db.get().await?, scope, id).await?;
        if !run.state.working() || run.stopped {
            return require(
                run.state == RunState::Completed,
                &format!(
                    "import {id} completed (state={:?}, created={})",
                    run.state, run.run.create
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("import {id} did not settle").into())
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
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let app = bilibi_web::App::new(&pool, "http://localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let bulk = app.services.get::<BulkData>(SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/bulk_data.pages")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;

    let root = std::env::current_dir()?.join("data/artifacts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;

    let (company_z, contact_id) = {
        let sql = db.get().await?;
        sql.execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=$1",
            &[&json!(root)],
        )
        .await?;
        // Deskless tenant-wide admin account (zero user_desks rows, no Person).
        sql.batch_execute(
            "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 91, kind, 'nodesk-bulk@example.test', password_hash, last_tenant_id FROM user_identities WHERE id=4;
             INSERT INTO users(id,tenant_id,identity_id,name) VALUES(91,1,91,'Deskless Bulk');
             INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1, 91, id FROM roles WHERE tenant_id=1 AND grant_all AND name='admin';",
        )
        .await?;
        let contact_id: i64 = sql
            .query_one(
                "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(1,'deskless_target','Deskless Target Contact','human','deskless.target@example.test') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        // Company Z (3rd operating company in tenant 1) for unauthorized-target proof.
        let company_z: i64 = sql
            .query_one(
                "INSERT INTO companies(tenant_id,code,name,status,parent_id) VALUES(1,'COMP-Z','Company Z Sdn Bhd','active',1) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        // Seed one company-scoped item in each of companies 1 (X), 2 (Y), and Z.
        sql.execute(
            "INSERT INTO reference_deskless_items(tenant_id,company_id,code) VALUES (1,1,'ITEM-X'),(1,2,'ITEM-Y'),(1,$1,'ITEM-Z')",
            &[&company_z],
        )
        .await?;
        // Staff user (id=3) gets desks at X=1 and Y=2, tenant-wide Bulk Data page
        // grants, and a company-bound role for the company-scoped type ONLY at Y=2.
        sql.batch_execute(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'adr19_staff','ADR 19 Staff','human') ON CONFLICT (tenant_id,code) DO NOTHING;
             UPDATE users SET person_id=(SELECT id FROM persons WHERE tenant_id=1 AND code='adr19_staff') WHERE tenant_id=1 AND id=3;
             DELETE FROM user_desks WHERE tenant_id=1 AND person_id=(SELECT person_id FROM users WHERE tenant_id=1 AND id=3);
             INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,users.person_id,c.company_id FROM users CROSS JOIN (VALUES(1),(2)) AS c(company_id) WHERE users.tenant_id=1 AND users.id=3;
             INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES
               (1,3,'admin.import.view'),(1,3,'admin.import.create'),(1,3,'admin.export.view') ON CONFLICT DO NOTHING;",
        )
        .await?;
        let role_y: i64 = sql
            .query_one(
                "INSERT INTO roles(tenant_id,name,code,description,company_id) VALUES(1,'Company Y items','company_y_items','Company Y only grant',2) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        sql.execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES (1,$1,$2),(1,$1,$3),(1,$1,$4)",
            &[&role_y, &IMPORT_CAP, &EXPORT_CAP, &VIEW_CAP],
        )
        .await?;
        sql.execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,3,$1,2)",
            &[&role_y],
        )
        .await?;
        // Viewer (id=2) holds admin.import.view but NO grant on the company-scoped type.
        sql.execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,2,'admin.import.view') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
        (company_z, contact_id)
    };

    let nodesk_token = app
        .user
        .login(
            db,
            "nodesk-bulk@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    let nodesk_scope = app.security.guard(db, &nodesk_token).await?;
    require(
        nodesk_scope.current_company().is_none(),
        "deskless caller has no current desk",
    )?;

    let staff_token = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    let staff_at_x = {
        let base = app.security.guard(db, &staff_token).await?;
        auth.reprove_work_company(&**db.get().await?, &base, OrganisationId::new(1)?)
            .await?
    };
    require(
        staff_at_x.current_company().map(OrganisationId::get) == Some(1),
        "staff caller starts on desk X (company 1)",
    )?;

    let viewer_token = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    let viewer_scope = app.security.guard(db, &viewer_token).await?;

    let (stop, worker) = start_worker(&pool, &app)?;

    // =========================================================================
    // 1. Deskless caller with tenant-wide role runs export + bulk update + UI.
    // =========================================================================
    let export_started = plan_commit(
        &plans,
        db,
        &nodesk_scope,
        &format!("browser:{nodesk_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": "core/person.contacts",
            "filter": json!({"search": "Deskless Target Contact"}).to_string(),
            "columns": ["name", "email"]
        }),
    )
    .await
    .map_err(|err| format!("deskless export start refused: {err}"))?;
    let export_id = export_started["id"].as_i64().ok_or("missing export id")?;
    settle_export(db, &bulk, &nodesk_scope, export_id).await?;
    let export_got = registry
        .read(
            db,
            &nodesk_scope,
            "base.bulk_data.export.get",
            &json!({"export_id": export_id}),
        )
        .await?;
    require(
        export_got["result"]["downloadable"] == json!(true),
        "deskless export.get reports downloadable=true",
    )?;
    let export_list = registry
        .read(db, &nodesk_scope, "base.bulk_data.export.list", &json!({}))
        .await?;
    require(
        export_list["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == json!(export_id))),
        "deskless export.list includes the export",
    )?;
    let (_, csv_bytes) = bulk.export_file(db, &nodesk_scope, export_id).await?;
    let csv_text = String::from_utf8(csv_bytes)?;
    require(
        csv_text.contains("Deskless Target Contact")
            && csv_text.contains("deskless.target@example.test"),
        "deskless export CSV downloads with matching contact data",
    )?;

    let update_started = plan_commit(
        &plans,
        db,
        &nodesk_scope,
        &format!("browser:{nodesk_token}"),
        "base.bulk_data.update.start",
        json!({
            "record_type": "core/person.contacts",
            "field": "kind",
            "value": "agent",
            "ids": [contact_id.to_string()]
        }),
    )
    .await
    .map_err(|err| format!("deskless bulk update start refused: {err}"))?;
    let update_id = update_started["id"].as_i64().ok_or("missing update id")?;
    settle_update(db, &bulk, &nodesk_scope, update_id).await?;
    let updated_kind: String = db
        .get()
        .await?
        .query_one(
            "SELECT kind FROM persons WHERE tenant_id=1 AND id=$1",
            &[&contact_id],
        )
        .await?
        .get(0);
    require(
        updated_kind == "agent",
        "deskless bulk update actually changed the contact record",
    )?;
    let update_list = registry
        .read(db, &nodesk_scope, "base.bulk_data.update.list", &json!({}))
        .await?;
    require(
        update_list["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == json!(update_id))),
        "deskless update.list includes the bulk update",
    )?;
    let exports_html = render_page(&pages, db, &nodesk_scope, "exports", HashMap::new()).await?;
    require(
        exports_html.contains("id=\"exports-card\"")
            && exports_html.contains(&format!("/exports/{export_id}")),
        "deskless /exports page renders with the export",
    )?;
    let export_detail_html = render_page(
        &pages,
        db,
        &nodesk_scope,
        "export",
        HashMap::from([("id".into(), export_id.to_string())]),
    )
    .await?;
    require(
        export_detail_html.contains("id=\"export-download\"")
            && !export_detail_html.contains("id=\"export-company\""),
        "deskless /exports/{id} page renders with Download CSV link and omits Company fact for tenant-wide type",
    )?;
    let updates_html = render_page(&pages, db, &nodesk_scope, "updates", HashMap::new()).await?;
    require(
        updates_html.contains("id=\"bulk-updates-card\"")
            && updates_html.contains(&format!("/updates/{update_id}")),
        "deskless /updates page renders with the bulk update",
    )?;
    let update_detail_html = render_page(
        &pages,
        db,
        &nodesk_scope,
        "update",
        HashMap::from([("id".into(), update_id.to_string())]),
    )
    .await?;
    require(
        update_detail_html.contains("id=\"bulk-update-facts\""),
        "deskless /updates/{id} page renders cleanly",
    )?;

    // =========================================================================
    // 2. Caller on desk X whose role is only at company Y discovers & executes.
    // =========================================================================
    let staff_new_html = render_page(&pages, db, &staff_at_x, "new", HashMap::new()).await?;
    require(
        staff_new_html.contains(TYPE),
        "staff on desk X sees company-Y-only record type on /imports/new",
    )?;
    let staff_types = registry
        .read(db, &staff_at_x, "base.bulk_data.types", &json!({}))
        .await?;
    require(
        staff_types["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["key"] == json!(TYPE))),
        "staff on desk X sees company-Y-only record type in base.bulk_data.types",
    )?;
    let staff_schema = registry
        .read(
            db,
            &staff_at_x,
            "base.bulk_data.schema",
            &json!({"record_type": TYPE}),
        )
        .await?;
    require(
        staff_schema["result"]["key"] == json!(TYPE),
        "staff on desk X fetches schema for company-Y-only record type",
    )?;
    {
        let client = db.get().await?;
        let (_, tpl) = bulk.csv_template(&**client, &staff_at_x, TYPE).await?;
        require(
            String::from_utf8(tpl)?.contains("code"),
            "staff on desk X downloads CSV template for company-Y-only record type",
        )?;
        let info = bulk.record_type(&**client, &staff_at_x, TYPE).await?;
        require(
            info.key == TYPE,
            "staff on desk X resolves BulkData::record_type for company-Y-only type",
        )?;
    }
    let staff_mappings = registry
        .read(
            db,
            &staff_at_x,
            "base.bulk_data.mapping.list",
            &json!({"record_type": TYPE}),
        )
        .await;
    require(
        staff_mappings.is_ok(),
        "staff on desk X reads saved mappings for company-Y-only type",
    )?;

    // Import into company Y (2) while sitting on desk X (1).
    let import_y = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.import.load",
        json!({
            "record_type": TYPE,
            "company_id": 2,
            "columns": ["code"],
            "rows": [["ITEM-Y-IMPORTED"]]
        }),
    )
    .await
    .map_err(|err| format!("company Y import from desk X refused: {err}"))?;
    let import_y_id = import_y["id"].as_i64().ok_or("missing import id")?;
    settle_import(db, &bulk, &staff_at_x, import_y_id).await?;
    let imported_in_y: bool = db
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM reference_deskless_items WHERE tenant_id=1 AND company_id=2 AND code='ITEM-Y-IMPORTED')",
            &[],
        )
        .await?
        .get(0);
    require(
        imported_in_y,
        "import from desk X with company_id=Y wrote record into company Y",
    )?;

    // Export company Y (2) while sitting on desk X (1), then download still on desk X.
    let export_y = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "company_id": 2,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await
    .map_err(|err| format!("company Y export from desk X refused: {err}"))?;
    let export_y_id = export_y["id"]
        .as_i64()
        .ok_or("missing company Y export id")?;
    settle_export(db, &bulk, &staff_at_x, export_y_id).await?;
    let (_, export_y_bytes) = bulk.export_file(db, &staff_at_x, export_y_id).await?;
    let export_y_csv = String::from_utf8(export_y_bytes)?;
    require(
        export_y_csv.contains("ITEM-Y")
            && export_y_csv.contains("ITEM-Y-IMPORTED")
            && !export_y_csv.contains("ITEM-X")
            && !export_y_csv.contains("ITEM-Z"),
        "export from desk X with company_id=Y contains only company Y records and downloads from desk X",
    )?;

    // Seated caller on desk X (lacking EXPORT_CAP) omitting company_id falls
    // through to sole reachable company Y and exports cleanly.
    let fallback_y = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await
    .map_err(|err| format!("seated desk-X fallback export omitting company_id refused: {err}"))?;
    let fallback_y_id = fallback_y["id"]
        .as_i64()
        .ok_or("missing fallback company Y export id")?;
    settle_export(db, &bulk, &staff_at_x, fallback_y_id).await?;
    let (_, fallback_y_bytes) = bulk.export_file(db, &staff_at_x, fallback_y_id).await?;
    let fallback_y_csv = String::from_utf8(fallback_y_bytes)?;
    require(
        fallback_y_csv.contains("ITEM-Y")
            && fallback_y_csv.contains("ITEM-Y-IMPORTED")
            && !fallback_y_csv.contains("ITEM-X")
            && !fallback_y_csv.contains("ITEM-Z"),
        "seated caller on desk X omitting company_id fell through and exported sole reachable company Y",
    )?;

    // /exports renders the Company column naming company Y when a company-scoped
    // export type is registered, and /exports/{id} shows the Company fact.
    let company_y_name: String = db
        .get()
        .await?
        .query_one("SELECT name FROM companies WHERE tenant_id=1 AND id=2", &[])
        .await?
        .get(0);
    let staff_exports_html =
        render_page(&pages, db, &staff_at_x, "exports", HashMap::new()).await?;
    require(
        staff_exports_html.contains("id=\"exports-head-company\"")
            && staff_exports_html.contains(&company_y_name),
        &format!("/exports shows Company column naming company Y ({company_y_name})"),
    )?;
    let staff_export_detail_html = render_page(
        &pages,
        db,
        &staff_at_x,
        "export",
        HashMap::from([("id".into(), fallback_y_id.to_string())]),
    )
    .await?;
    require(
        staff_export_detail_html.contains("id=\"export-company\"")
            && staff_export_detail_html.contains(&company_y_name),
        &format!("/exports/{{id}} shows Company fact naming company Y ({company_y_name})"),
    )?;

    // Unauthorized company Z is refused cleanly (never invalid_token / 401).
    let import_z = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.import.load",
        json!({
            "record_type": TYPE,
            "company_id": company_z,
            "columns": ["code"],
            "rows": [["ITEM-Z-FORBIDDEN"]]
        }),
    )
    .await;
    require(
        import_z.as_ref().is_err_and(|err| {
            let text = err.to_string();
            !text.contains("invalid_token") && !text.contains("unauthorized")
        }),
        &format!("import into unauthorized company Z refused without invalid_token ({import_z:?})"),
    )?;
    let export_z = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "company_id": company_z,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await;
    require(
        export_z
            .as_ref()
            .is_err_and(|err| err["code"] == json!("missing_capability")),
        &format!("export of unauthorized company Z refused with missing_capability/Forbidden, not invalid_token ({export_z:?})"),
    )?;

    // Seated caller on desk X (lacking EXPORT_CAP) reaching TWO operating
    // companies (Y and Z) and omitting company_id gets an actionable refusal
    // asking to name company_id.
    let role_z: i64 = {
        let sql = db.get().await?;
        let role_z: i64 = sql
            .query_one(
                "INSERT INTO roles(tenant_id,name,code,description,company_id) VALUES(1,'Company Z items','company_z_items','Company Z only grant',$1) RETURNING id",
                &[&company_z],
            )
            .await?
            .get(0);
        sql.execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES (1,$1,$2),(1,$1,$3)",
            &[&role_z, &EXPORT_CAP, &VIEW_CAP],
        )
        .await?;
        sql.execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,3,$1,$2)",
            &[&role_z, &company_z],
        )
        .await?;
        sql.execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,$1 FROM users WHERE tenant_id=1 AND id=3 ON CONFLICT DO NOTHING",
            &[&company_z],
        )
        .await?;
        role_z
    };
    let ambiguous_export = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await;
    require(
        ambiguous_export.as_ref().is_err_and(|err| {
            err["code"] == json!("invalid_input")
                && err["fields"]["company_id"]
                    .as_array()
                    .is_some_and(|msgs| {
                        msgs.iter().any(|m| {
                            m.as_str()
                                .is_some_and(|text| text.contains("Choose the company"))
                        })
                    })
        }),
        &format!("seated caller on desk X reaching two companies (Y, Z) omitting company_id refused asking for company_id ({ambiguous_export:?})"),
    )?;
    // Remove company Z grant and desk so Y is once again the sole reachable company.
    {
        let sql = db.get().await?;
        sql.execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=3 AND role_id=$1",
            &[&role_z],
        )
        .await?;
        sql.execute(
            "DELETE FROM user_desks WHERE tenant_id=1 AND person_id=(SELECT person_id FROM users WHERE tenant_id=1 AND id=3) AND company_id=$1",
            &[&company_z],
        )
        .await?;
    }

    // Deskless scope whose sole reachable company for the type is Y (company 2):
    // clear desk X so only desk Y remains, keep a scope with current_company == None.
    let staff_deskless = {
        {
            let sql = db.get().await?;
            sql.execute(
                "DELETE FROM user_desks WHERE tenant_id=1 AND person_id=(SELECT person_id FROM users WHERE tenant_id=1 AND id=3)",
                &[],
            )
            .await?;
        }
        let deskless = app.security.guard(db, &staff_token).await?;
        db.get()
            .await?
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,2 FROM users WHERE tenant_id=1 AND id=3",
                &[],
            )
            .await?;
        deskless
    };
    require(
        staff_deskless.current_company().is_none(),
        "staff_deskless scope has no selected desk while reaching company Y",
    )?;
    let deskless_types = registry
        .read(db, &staff_deskless, "base.bulk_data.types", &json!({}))
        .await?;
    require(
        deskless_types["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["key"] == json!(TYPE))),
        "deskless caller reaching company Y sees company-scoped type in base.bulk_data.types",
    )?;
    let sole_export = plan_commit(
        &plans,
        db,
        &staff_deskless,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await
    .map_err(|err| format!("deskless sole-company export refused: {err}"))?;
    let sole_export_id = sole_export["id"].as_i64().ok_or("missing sole export id")?;
    settle_export(db, &bulk, &staff_deskless, sole_export_id).await?;
    let (_, sole_bytes) = bulk
        .export_file(db, &staff_deskless, sole_export_id)
        .await?;
    require(
        String::from_utf8(sole_bytes)?.contains("ITEM-Y"),
        "deskless export omitting company_id auto-selected sole reachable company Y",
    )?;

    // Deskless caller with a tenant-wide grant (no desk) discovers the type
    // and reads its schema/template/record_type, matching `bulk-import`'s
    // tenant-wide selling-price discovery contract.
    let nodesk_types = registry
        .read(db, &nodesk_scope, "base.bulk_data.types", &json!({}))
        .await?;
    require(
        nodesk_types["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["key"] == json!(TYPE))),
        "deskless caller with tenant-wide grant discovers company-scoped type",
    )?;
    let _ = registry
        .read(
            db,
            &nodesk_scope,
            "base.bulk_data.schema",
            &json!({"record_type": TYPE}),
        )
        .await?;

    // =========================================================================
    // 3. Callers with NO access at any company (no grant, or direct deny)
    //    cannot see or fetch type/schema/template.
    // =========================================================================
    {
        let sql = db.get().await?;
        sql.execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,$1,$2,false) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&nodesk_scope.user(), &IMPORT_CAP],
        )
        .await?;
    }
    for (label, scope) in [
        ("viewer with no company-scoped grant", &viewer_scope),
        ("deskless admin with direct deny", &nodesk_scope),
    ] {
        let listed = registry
            .read(db, scope, "base.bulk_data.types", &json!({}))
            .await?;
        require(
            listed["result"]
                .as_array()
                .is_some_and(|rows| !rows.iter().any(|row| row["key"] == json!(TYPE))),
            &format!("{label} does not see {TYPE} in base.bulk_data.types"),
        )?;
        require(
            registry
                .read(
                    db,
                    scope,
                    "base.bulk_data.schema",
                    &json!({"record_type": TYPE}),
                )
                .await
                .is_err(),
            &format!("{label} is refused by base.bulk_data.schema for {TYPE}"),
        )?;
        let client = db.get().await?;
        require(
            matches!(
                bulk.csv_template(&**client, scope, TYPE).await,
                Err(Error::Forbidden)
            ),
            &format!("{label} is refused with Forbidden by csv_template for {TYPE}"),
        )?;
        require(
            matches!(
                bulk.record_type(&**client, scope, TYPE).await,
                Err(Error::Forbidden)
            ),
            &format!("{label} is refused with Forbidden by record_type for {TYPE}"),
        )?;
    }

    // Seated caller on desk X with a direct deny on EXPORT_CAP (0 reachable
    // companies) omitting company_id is refused cleanly with Forbidden
    // (missing_capability), never invalid_token.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,3,$1,false) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&EXPORT_CAP],
        )
        .await?;
    let denied_export = plan_commit(
        &plans,
        db,
        &staff_at_x,
        &format!("browser:{staff_token}"),
        "base.bulk_data.export.start",
        json!({
            "record_type": TYPE,
            "filter": "{}",
            "columns": ["code"]
        }),
    )
    .await;
    require(
        denied_export
            .as_ref()
            .is_err_and(|err| err["code"] == json!("missing_capability")),
        &format!("seated caller on desk X with 0 reachable companies (direct deny) omitting company_id refused with missing_capability/Forbidden ({denied_export:?})"),
    )?;

    let _ = stop.send(true);
    let _ = worker.await;
    println!("ALL ADR 19 BULK DATA CHECKS PASSED");
    Ok(())
}
