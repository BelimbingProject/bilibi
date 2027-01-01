//! The live operation registry and MCP dispatcher on a fresh fixture database.
use bilibi_agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    page::PageContracts,
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, Error};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Authority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for Authority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "workspace-walkthrough", None)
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

struct Connector<'a> {
    scope: &'a Scope,
    authority: &'a Authority<'a>,
    registry: &'a Registry,
    plans: &'a Plans,
    step_up: &'a StepUp,
    reviews: &'a Reviews,
}
impl Connector<'_> {
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let message = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
        let result = mcp::dispatch(
            db,
            self.registry,
            self.plans,
            Some(Session {
                scope: self.scope,
                authority: self.authority,
                step_up: self.step_up,
                reviews: self.reviews,
                chat: None,
            }),
            &message,
        )
        .await;
        let Outcome::Reply(reply) = result else {
            return Err(format!("{name} did not return an MCP reply").into());
        };
        if reply["result"]["isError"] != false {
            return Err(format!("{name} refused: {}", reply["result"]["structuredContent"]).into());
        }
        Ok(reply["result"]["structuredContent"].clone())
    }
    async fn read(&self, db: &mut Db, key: &str) -> Result<Value> {
        let answer = self
            .call(db, "read", json!({"key":key,"input":{}}))
            .await
            .map_err(|error| format!("{key}: {error}"))?;
        Ok(answer["result"].clone())
    }
    async fn plan(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "plan", json!({"operations":operations}))
            .await
    }
    async fn commit(&self, db: &mut Db, operations: &Value, plan: &Value) -> Result<()> {
        self.call(
            db,
            "commit",
            json!({"operations":operations,"request_key":plan["request_key"]}),
        )
        .await?;
        Ok(())
    }
    async fn write(&self, db: &mut Db, operations: &Value) -> Result<()> {
        let preview = self.plan(db, operations).await?;
        if preview["valid"] != true {
            return Err(format!("workspace plan was refused: {}", preview["results"]).into());
        }
        self.commit(db, operations, &preview).await
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_WORKSPACE_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_WORKSPACE_DEMO=disposable on a disposable database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    {
        // Add the two desks this specimen needs. The common fixture gives the
        // manager a desk but leaves the viewer unlinked and the AI account without one.
        let client = db.get().await?;
        let person: i64 = client.query_one(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'workspace_viewer','Workspace viewer','human') RETURNING id", &[],
        ).await?.get(0);
        client
            .execute(
                "UPDATE users SET person_id=$1 WHERE tenant_id=1 AND id=2",
                &[&person],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,1),(1,2,1)",
                &[],
            )
            .await?;
    }
    let app = bilibi_web::App::new(&pool, "http://localhost:35572")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let viewer = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer = app.security.guard(db, &viewer.token).await?;
    let manager = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, CLIENT_ID, "Workspace walkthrough")
        .await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    {
        // Poll immediately in this disposable database without sleeping.
        let client = db.get().await?;
        client
            .execute(
                "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
                &[],
            )
            .await?;
    }
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let scope = access
        .seal(db, &claims, "workspace-walkthrough", None)
        .await?;
    let authority = Authority {
        access: &access,
        claims,
    };
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let connector = Connector {
        scope: &scope,
        authority: &authority,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    let managed = connector.read(db, "base.tiling.manage").await?;
    let company = &managed["company_id"];
    assert_eq!(managed["layouts"], json!([]));
    let tree = "h.5(/companies,/system/sessions)";
    let publish = json!([{"key":"base.tiling.publish","input":{
        "company_id":company,"label":"Service desk","slug":"service-desk","tree":tree,"roles":["viewer"],"version":""
    }}]);
    let plan = connector.plan(db, &publish).await?;
    assert_eq!(plan["valid"], true);
    let mut wrong_slug = publish.clone();
    wrong_slug[0]["input"]["slug"] = json!("service-desk-2");
    assert_eq!(connector.plan(db, &wrong_slug).await?["valid"], false);
    let mut unserved_tile = publish.clone();
    unserved_tile[0]["input"]["tree"] = json!("h.5(/companies,/workspace-route-typo)");
    assert_eq!(connector.plan(db, &unserved_tile).await?["valid"], false);

    assert_eq!(
        connector.read(db, "base.tiling.manage").await?["layouts"],
        json!([])
    );
    connector.commit(db, &publish, &plan).await?;
    assert_eq!(connector.plan(db, &publish).await?["valid"], false);
    let visible = pages
        .read(db, &viewer, "base.tiling.read", &json!({}))
        .await?;
    assert_eq!(visible["result"]["layouts"][0]["tree"], tree);
    assert_eq!(
        visible["result"]["layouts"][0]["url"],
        "/workspace/shared/service-desk"
    );
    let hidden = pages
        .read(db, &manager, "base.tiling.read", &json!({}))
        .await?;
    assert_eq!(hidden["result"]["layouts"], json!([]));
    assert!(pages
        .read(db, &viewer, "base.tiling.manage", &json!({}))
        .await
        .is_err());
    let workspace = app
        .services
        .get::<PageService<Scope, Error>>("base/tiling.pages")?;
    let path = HashMap::from([("shared".into(), "service-desk".into())]);
    let query = HashMap::new();
    let page = workspace
        .0
        .render(PageRequest {
            db,
            operation: "index",
            scope: Some(&viewer),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?;
    assert!(page.html.contains("src=\"/companies\""));
    assert!(page.html.contains("open /system/sessions"));
    assert!(!page.html.contains("src=\"/system/sessions\""));
    let unknown = json!([{"key":"base.tiling.publish","input":{
        "company_id":company,"label":"Unknown audience","slug":"unknown-audience","tree":tree,"roles":["not_a_role"],"version":""
    }}]);
    assert_eq!(connector.plan(db, &unknown).await?["valid"], false);

    let pins = connector.read(db, "core.user.pins.read").await?;
    let landing = connector.read(db, "core.user.landing.read").await?;
    let dashboard = connector.read(db, "base.dashboard_agent.read").await?;
    let menu = landing["pages"]
        .as_array()
        .ok_or("no landing choices")?
        .iter()
        .find(|page| page["url"] == "/companies")
        .ok_or("companies not offered for landing")?;
    fn ids(list: &Value) -> Vec<&str> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["id"].as_str())
            .collect()
    }
    assert_eq!(
        ids(&dashboard["grid"]["default"]),
        vec![
            "my-work",
            "recently-opened",
            "base-dashboard-company-stats",
            "base-dashboard-recent-audit",
        ]
    );
    assert_eq!(dashboard["grid"]["placed"], dashboard["grid"]["default"]);
    // The Companies stat strip shows Total and Active counts only; the top bar
    // already names the current company so it does not repeat or truncate it.
    let company_pages = app
        .services
        .get::<PageService<Scope, Error>>("core/company.pages")?;
    let stats_path = HashMap::from([("entry".into(), "base-dashboard-company-stats".into())]);
    let stats_query = HashMap::from([
        ("editing".into(), "false".into()),
        ("refresh".into(), "60000".into()),
    ]);
    let stats_page = company_pages
        .0
        .render(PageRequest {
            db,
            operation: "dashboard_companies",
            scope: Some(&manager),
            path: &stats_path,
            query: &stats_query,
            body: &[],
            framed: false,
        })
        .await?;
    assert!(
        stats_page.html.contains("id=\"stat-companies\"")
            && stats_page.html.contains(">Total<")
            && stats_page.html.contains(">Active<")
            && !stats_page.html.contains("stat-companies-item-2")
            && !stats_page.html.contains("Current"),
        "unexpected Companies stat strip HTML: {}",
        stats_page.html
    );
    let spare_grid = ids(&dashboard["grid"]["available"]);
    for opt_in in [
        "base-dashboard-user-stats",
        "base-dashboard-session-stats",
        "base-perf-health",
    ] {
        assert!(
            spare_grid.contains(&opt_in),
            "opt-in widget {opt_in} should be offered in Customize"
        );
    }
    let default_sections = ["missing-desks"];
    assert_eq!(ids(&dashboard["sections"]["default"]), default_sections);
    assert_eq!(
        dashboard["sections"]["placed"],
        dashboard["sections"]["default"]
    );
    let spare_sections = ids(&dashboard["sections"]["available"]);
    for opt_in in ["current-company", "recent-users"] {
        assert!(
            spare_sections.contains(&opt_in),
            "opt-in section {opt_in} should be offered in Customize"
        );
    }
    // Saving an arrangement containing opt-in entries preserves them untouched.
    let saved_opt_in = json!([
        {"key":"base.dashboard_agent.set","input":{"version":dashboard["grid"]["version"],"region":"grid","entry_ids":["my-work","base-dashboard-session-stats"]}},
        {"key":"base.dashboard_agent.set","input":{"version":dashboard["sections"]["version"],"region":"sections","entry_ids":["current-company"]}}
    ]);
    connector.write(db, &saved_opt_in).await?;
    let dashboard = connector.read(db, "base.dashboard_agent.read").await?;
    assert_eq!(
        ids(&dashboard["grid"]["placed"]),
        vec!["my-work", "base-dashboard-session-stats"]
    );
    assert_eq!(
        ids(&dashboard["sections"]["placed"]),
        vec!["current-company"]
    );
    let proposed = json!([
        {"key":"core.user.pins.set","input":{"version":pins["version"],"pins":[
            {"url":"/workspace/shared/service-desk","label":"Service desk"},
            {"url":"/companies","label":"Companies","icon":"building-office"}
        ]}},
        {"key":"core.user.landing.set","input":{"version":landing["version"],"menu_id":menu["id"]}},
        {"key":"base.dashboard_agent.set","input":{"version":dashboard["grid"]["version"],"region":"grid","entry_ids":[]}},
        {"key":"base.dashboard_agent.set","input":{"version":dashboard["sections"]["version"],"region":"sections","entry_ids":[]}}
    ]);
    connector.write(db, &proposed).await?;
    let pins = connector.read(db, "core.user.pins.read").await?;
    let landing = connector.read(db, "core.user.landing.read").await?;
    let dashboard = connector.read(db, "base.dashboard_agent.read").await?;
    assert_eq!(pins["pins"][0]["label"], "Service desk");
    assert_eq!(landing["menu_id"], menu["id"]);
    assert_eq!(
        app.user.landing_route(db, &login.token).await?,
        Some("/companies".into())
    );
    assert_eq!(dashboard["grid"]["placed"], json!([]));
    assert_eq!(dashboard["grid"]["customised"], true);
    assert_eq!(dashboard["sections"]["placed"], json!([]));
    assert_eq!(dashboard["sections"]["customised"], true);
    assert_eq!(
        pages
            .read(db, &viewer, "core.user.pins.read", &json!({}))
            .await?["result"]["pins"],
        json!([])
    );
    assert_eq!(
        pages
            .read(db, &viewer, "core.user.landing.read", &json!({}))
            .await?["result"]["menu_id"],
        ""
    );
    assert_eq!(
        pages
            .read(db, &viewer, "base.dashboard_agent.read", &json!({}))
            .await?["result"]["grid"]["customised"],
        false
    );

    let managed = connector.read(db, "base.tiling.manage").await?;
    let company = &managed["company_id"];
    let saved = &managed["layouts"][0];
    let withdraw = json!([
        {"key":"base.tiling.withdraw","input":{"company_id":company,"slug":saved["slug"],"version":saved["version"]}}
    ]);
    let refused_withdraw = connector.plan(db, &withdraw).await?;
    assert_eq!(refused_withdraw["valid"], false, "{refused_withdraw}");
    assert!(refused_withdraw["results"][0]["error"]["reason"]
        .as_str()
        .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)));
    let restore = json!([
        {"key":"core.user.pins.restore","input":{"version":pins["version"]}},
        {"key":"core.user.landing.restore","input":{"version":landing["version"]}},
        {"key":"base.dashboard_agent.restore","input":{"version":dashboard["grid"]["version"],"region":"grid"}},
        {"key":"base.dashboard_agent.restore","input":{"version":dashboard["sections"]["version"],"region":"sections"}}
    ]);
    connector.write(db, &restore).await?;
    let withdraw_scope =
        browser
            .clone()
            .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(
                saved["label"].as_str().unwrap_or_default(),
            ));
    pages
        .commit(
            db,
            &bilibi_agent_api::page::Call {
                scope: &withdraw_scope,
                credential: &login.token,
                service: "base/tiling.pages",
                event: "confirm_delete_layout",
                contract: "base.tiling.withdraw",
            },
            json!({"company_id":company,"slug":saved["slug"],"version":saved["version"]}),
        )
        .await?;
    assert_eq!(
        connector.read(db, "base.tiling.manage").await?["layouts"],
        json!([])
    );
    assert_eq!(
        connector.read(db, "core.user.pins.read").await?["pins"],
        json!([])
    );
    assert_eq!(
        connector.read(db, "core.user.landing.read").await?["menu_id"],
        ""
    );
    let restored_dashboard = connector.read(db, "base.dashboard_agent.read").await?;
    assert_eq!(
        restored_dashboard["grid"]["placed"],
        dashboard["grid"]["default"]
    );
    assert_eq!(
        ids(&restored_dashboard["sections"]["placed"]),
        default_sections
    );
    let client = db.get().await?;
    let audit = client.query_one(
        "SELECT count(*) FROM base_audit_mutations m WHERE m.tenant_id=$1 AND m.auditable_type IN ('base/settings','user_pin') AND EXISTS (SELECT 1 FROM base_audit_actions a WHERE a.tenant_id=m.tenant_id AND a.trace_id=m.trace_id AND a.event='base.agent_api.write' AND a.payload->>'agent_connection'=$2)",
        &[&scope.tenant(), &authority.claims.connection.to_string()],
    ).await?;
    assert!(audit.get::<_, i64>(0) >= 11, "missing agent audit evidence");
    println!(
        "PASS workspace publishing, role visibility, forbidden tile refusal and stale review refusal; account pins, landing and dashboard set/restore; isolated reads and audited connector writes."
    );
    Ok(())
}
