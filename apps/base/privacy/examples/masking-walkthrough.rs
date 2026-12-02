//! Manual running-service walkthrough of field masking (ADR 05): a restriction
//! in mask mode shows a partial value in the record, the list, Grid columns,
//! agent JSON and history, refuses search and writes, and reveals the full
//! value only with `privacy.field.reveal` and a reason, recorded. Explicit
//! disposable DB only; prints real outcomes and durable state for inspection.
//! No assertions or test harness.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_authz::{grants::Grants, restrictions::FieldRestrictions, restrictions::Mode};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_privacy::{Privacy, SERVICE};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

// A walkthrough-only table under Core Person (which answers for its personal
// data): one numeric personal value per contact, as a Domain might hold. Over
// one linked row its sum or average would be the value itself.
static SCORES: bilibi_grid::GridContribution = bilibi_grid::GridContribution {
    record_fields: &[],
    tables: &[bilibi_grid::TableDecl::new(
        "walkthrough_scores",
        "Scores",
        "admin.person.list",
        bilibi_grid::Source::tenant(
            "SELECT id,person_id,score FROM walkthrough_scores WHERE tenant_id=$1",
        ),
        "id",
        &[
            bilibi_grid::Field::new("id", "ID", bilibi_grid::FieldType::Integer).protected(),
            bilibi_grid::Field::new("person_id", "Person", bilibi_grid::FieldType::Integer)
                .protected(),
            bilibi_grid::Field::new("score", "Score", bilibi_grid::FieldType::Integer)
                .personal(bilibi_grid::PersonalKind::Identifier),
        ],
    )],
    links: &[bilibi_grid::LinkDecl::on(
        "scores",
        "Scores",
        bilibi_grid::LinkKind::Many,
        "persons",
        "id",
        "walkthrough_scores",
        "person_id",
    )],
};
bilibi_grid::contribute!("core/person", "person.walkthrough_scores", &SCORES);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A signed-in browser session, as the host proves one for a reviewed write.
struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}
/// Reviews one safe write and commits it as the session's own account.
async fn write(
    db: &mut Db,
    app: &bilibi_web::App,
    token: &str,
    key: &str,
    input: Value,
) -> Result<std::result::Result<Value, String>> {
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let browser = Browser { app, token };
    let scope = app.security.guard(db, token).await?;
    let ops = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let plan = match plans.preview(db, &browser, &ops).await {
        Ok(plan) => plan,
        Err(error) => return Ok(Err(error.to_string())),
    };
    if plan["valid"] != true {
        return Ok(Err(format!("not valid: {}", plan["operations"])));
    }
    Ok(plans
        .commit(db, &scope, &browser, &ops)
        .await
        .map_err(|e| e.to_string()))
}

fn show<T: std::fmt::Debug, E: std::fmt::Display>(label: &str, result: std::result::Result<T, E>) {
    match result {
        Ok(value) => println!("{label}: ok {value:?}"),
        Err(error) => println!("{label}: refused — {error}"),
    }
}
/// The first object in `value` (depth first) with an `id` of `id`.
fn record(value: &Value, id: i64) -> Option<&Value> {
    match value {
        Value::Object(object)
            if object.get("id") == Some(&json!(id)) && object.contains_key("name") =>
        {
            Some(value)
        }
        Value::Object(object) => object.values().find_map(|v| record(v, id)),
        Value::Array(items) => items.iter().find_map(|v| record(v, id)),
        _ => None,
    }
}
/// The contact facts of person 1 in an agent result.
fn contacts(value: &Value) -> Value {
    match record(value, 1) {
        Some(person) => {
            json!({"email": person["email"], "phone": person["phone"], "masked": person["masked"], "restricted": person["restricted"]})
        }
        None => json!("person 1 not in the result"),
    }
}
/// Renders one page as `scope` and reports which of `needles` the HTML holds.
async fn page(
    db: &mut Db,
    app: &bilibi_web::App,
    service: &str,
    operation: &'static str,
    scope: &Scope,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
    needles: &[&str],
) -> Result<()> {
    let pages = app.services.get::<PageService<Scope, Error>>(service)?;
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
        .await;
    match body {
        Ok(body) => {
            for needle in needles {
                println!(
                    "  {service} {operation} shows {needle:?}: {}",
                    body.html.contains(needle)
                );
            }
        }
        Err(error) => println!("  {service} {operation}: refused — {error}"),
    }
    Ok(())
}

/// Opens the person 1 update in the audit mutations page, as a reader expands
/// it, and reports what the diff shows.
async fn history(db: &mut Db, app: &bilibi_web::App, scope: &Scope, token: &str) -> Result<()> {
    let client = bilibi_walkthrough_fixture::checking().await?;
    let id: i64 = client
        .query_one(
            "SELECT id FROM base_audit_mutations WHERE auditable_type='person' AND auditable_id='1' AND event='updated' ORDER BY id DESC LIMIT 1",
            &[],
        )
        .await?
        .get(0);
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/audit_views.mutations")?;
    let (path, query) = (HashMap::new(), HashMap::new());
    let Some(mut live) = pages
        .0
        .mount(PageRequest {
            db,
            operation: "mutations",
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
    else {
        println!("  history: not live");
        return Ok(());
    };
    let event = json!({"type": "toggle_details", "id": id.to_string()});
    match live
        .update(bilibi_ui::page::LiveRequest {
            db,
            scope,
            credential: token,
            input: bilibi_ui::page::LiveInput::Event(&event),
        })
        .await
    {
        Ok(body) => {
            for needle in [
                "ada@example.test",
                "ada.manager@corp.example",
                "a•••@example.test",
                "a•••@corp.example",
                "+60 12-345 6789",
                "Restricted",
            ] {
                println!(
                    "  history of person 1 shows {needle:?}: {}",
                    body.html.contains(needle)
                );
            }
        }
        Err(error) => println!("  history: refused — {error}"),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get()
        .await?
        .batch_execute(
            "CREATE TABLE walkthrough_scores(id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, tenant_id bigint NOT NULL, person_id bigint NOT NULL, score integer NOT NULL); \
             INSERT INTO walkthrough_scores(tenant_id,person_id,score) VALUES(1,1,4217)",
        )
        .await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35576")?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<(Scope, String)> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok((app.security.guard(db, &login.token).await?, login.token))
    }
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    // The viewer may reveal and read history; staff may read history but not reveal.
    client
        .batch_execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES \
             (1,2,'privacy.field.reveal'),(1,2,'admin.audit.log.list'),(1,2,'admin.audit.log.view'),\
             (1,3,'admin.audit.log.list'),(1,3,'admin.audit.log.view'),(1,3,'admin.person.view'),(1,3,'admin.person.list') \
             ON CONFLICT DO NOTHING",
        )
        .await?;
    let (admin, admin_token) = login(db, &app, "admin@example.test").await?;
    let (viewer, viewer_token) = login(db, &app, "viewer@example.test").await?;
    let (staff, _) = login(db, &app, "staff@example.test").await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let restrictions = app
        .services
        .get::<FieldRestrictions>("base/authz.field_restrictions")?;

    println!("== a contact with history: admin sets Ada's email and phone");
    let ada = registry
        .read(db, &admin, "core.person.get", &json!({"person_id": 1}))
        .await?;
    let version = ada
        .pointer("/data/json/version")
        .or_else(|| ada.pointer("/data/version"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    show(
        "update",
        write(db, &app, &admin_token, "core.person.update", json!({"person_id": 1, "version": version, "identity": {"name": "Ada Manager", "kind": "human", "email": "ada.manager@corp.example", "phone": "+60 12-345 6789"}}))
            .await?
            .map(|v| contacts(&v)),
    );

    println!("== restricting: mask email and work email, withhold phone, for viewer and staff");
    show(
        "mask a field not marked personal (companies.email)",
        restrictions
            .put_mode(db, &admin, "companies", "email", &[2, 3], Mode::Mask)
            .await
            .map(|s| s.mode),
    );
    for (table, field, mode) in [
        ("persons", "email", Mode::Mask),
        ("persons", "phone", Mode::Withhold),
        ("person_affiliations", "work_email", Mode::Mask),
    ] {
        show(
            &format!("{table}.{field} {}", mode.as_str()),
            restrictions
                .put_mode(db, &admin, table, field, &[2, 3], mode)
                .await
                .map(|s| (s.mode, s.role_names)),
        );
    }

    println!("== what each reader sees of person 1 (agent JSON)");
    for (label, scope) in [("admin", &admin), ("viewer", &viewer), ("staff", &staff)] {
        show(
            label,
            registry
                .read(db, scope, "core.person.get", &json!({"person_id": 1}))
                .await
                .map(|v| contacts(&v)),
        );
    }

    println!("== the list: search and columns");
    show(
        "viewer lists contacts",
        registry
            .read(db, &viewer, "core.person.list", &json!({}))
            .await
            .map(|v| contacts(&v)),
    );
    show(
        "viewer searches by Ada's email",
        registry
            .read(
                db,
                &viewer,
                "core.person.list",
                &json!({"search": "ada.manager@corp"}),
            )
            .await
            .map(|v| record(&v, 1).is_some()),
    );
    show(
        "admin searches by Ada's email",
        registry
            .read(
                db,
                &admin,
                "core.person.list",
                &json!({"search": "ada.manager@corp"}),
            )
            .await
            .map(|v| record(&v, 1).is_some()),
    );
    for (label, scope) in [("admin", &admin), ("viewer", &viewer)] {
        show(
            &format!("Grid columns for {label}"),
            bilibi_grid::query::project(
                db,
                scope,
                "persons",
                &[json!(1)],
                &["email", "work.work_email:list"],
            )
            .await
            .map(|p| p.rows.into_iter().map(|r| r.cells).collect::<Vec<_>>()),
        );
    }

    println!("== #252: a masked numeric field over one linked row: no sum, average or series");
    show(
        "mask walkthrough_scores.score for viewer and staff",
        restrictions
            .put_mode(
                db,
                &admin,
                "walkthrough_scores",
                "score",
                &[2, 3],
                Mode::Mask,
            )
            .await
            .map(|s| s.mode),
    );
    for (label, scope) in [("admin", &admin), ("viewer", &viewer)] {
        for spec in [
            "scores:count",
            "scores.score:sum",
            "scores.score:avg",
            "scores.score:max",
        ] {
            show(
                &format!("{label} projects Ada's {spec}"),
                bilibi_grid::query::project(db, scope, "persons", &[json!(1)], &[spec])
                    .await
                    .map(|p| {
                        p.rows
                            .into_iter()
                            .map(|r| r.cells.into_values().collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    }),
            );
        }
        show(
            &format!("{label} summarises the sum of scores by person"),
            bilibi_grid::summarize(
                db,
                scope,
                "walkthrough_scores",
                &bilibi_grid::SummarySpec {
                    filters: vec![],
                    groupings: vec![bilibi_grid::Grouping {
                        column: "person_id".into(),
                        bucket: None,
                    }],
                    measures: vec![bilibi_grid::Measure {
                        column: "score".into(),
                        agg: bilibi_grid::Agg::Sum,
                    }],
                    min_count: None,
                    timezone: "UTC".into(),
                    max_groups: 10,
                    bounds: Default::default(),
                },
            )
            .await
            .map(|summary| format!("{:?}", summary.lines).contains("4217")),
        );
    }
    for (label, scope) in [("admin", &admin), ("viewer", &viewer)] {
        let catalog = bilibi_grid::Catalog::for_scope(&**client, scope).await?;
        let offered: Vec<String> = catalog
            .table("persons")
            .map(|root| catalog.suggest(root, "score", &[], 50))
            .unwrap_or_default()
            .into_iter()
            .map(|column| column.spec)
            .collect();
        println!("{label}'s column suggestions for \"score\": {offered:?}");
    }

    println!("== pages: the record and history");
    for (label, scope) in [("admin", &admin), ("viewer", &viewer)] {
        println!("{label}:");
        page(
            db,
            &app,
            "core/person.pages",
            "detail",
            scope,
            HashMap::from([("id".into(), "1".into())]),
            HashMap::new(),
            &[
                "ada.manager@corp.example",
                "a•••@corp.example",
                "person-contact-email-reveal",
                "person-contact-phone-restricted",
            ],
        )
        .await?;
        history(db, &app, scope, &admin_token).await?;
    }

    println!("== writes to a masked field are refused");
    show(
        "viewer updates Ada's email",
        write(db, &app, &viewer_token, "core.person.update", json!({"person_id": 1, "version": version + 1, "identity": {"name": "Ada Manager", "kind": "human", "email": "x@example.test"}}))
            .await?
            .map(|v| contacts(&v)),
    );

    println!("== reveal");
    let record = json!(1);
    show(
        "viewer, no reason",
        privacy
            .reveal_field(db, &viewer, "persons", "email", &record, " ")
            .await,
    );
    let disclosed = privacy
        .reveal_field(db, &viewer, "persons", "email", &record, "Ticket 4411")
        .await?;
    assert_eq!(disclosed.as_deref(), Some("ada.manager@corp.example"));
    show(
        "viewer, withheld phone",
        privacy
            .reveal_field(db, &viewer, "persons", "phone", &record, "Ticket 4411")
            .await,
    );
    show(
        "viewer, an unrestricted field (name)",
        privacy
            .reveal_field(db, &viewer, "persons", "name", &record, "Ticket 4411")
            .await,
    );
    show(
        "staff without privacy.field.reveal",
        privacy
            .reveal_field(db, &staff, "persons", "email", &record, "Ticket 4411")
            .await,
    );
    show(
        "admin, who sees it in full",
        privacy
            .reveal_field(db, &admin, "persons", "email", &record, "Ticket 4411")
            .await,
    );
    let agent_reveal = write(db,
        &app,
        &viewer_token,
        "base.privacy.field.reveal",
        json!({"table": "person_affiliations", "field": "work_email", "record": 1, "reason": "Ticket 4412"}),
    )
    .await?
    .unwrap_or_else(|error| panic!("agent reveal failed: {error}"));
    assert_eq!(
        agent_reveal
            .pointer("/results/0/result/result/value")
            .and_then(Value::as_str),
        Some("manager@example.test")
    );
    let tx = client.transaction().await?;
    let disclosed = privacy
        .reveal_field_in(
            &tx,
            &viewer,
            "persons",
            "email",
            &record,
            "Ticket rollback proof",
        )
        .await?;
    assert_eq!(disclosed.as_deref(), Some("ada.manager@corp.example"));
    tx.rollback().await?;
    let survived: i64 = client.query_one("SELECT count(*) FROM base_audit_actions WHERE event='privacy.field.revealed' AND payload->>'reason'='Ticket rollback proof'", &[]).await?.get(0);
    assert_eq!(
        survived, 1,
        "the disclosure audit must survive outer rollback"
    );
    for row in client
        .query(
            "SELECT event||' by '||actor_type||':'||actor_id||' '||payload::text FROM base_audit_actions WHERE event='privacy.field.revealed' ORDER BY id",
            &[],
        )
        .await?
    {
        println!("audit action: {}", row.get::<_, String>(0));
    }
    let values: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE event='privacy.field.revealed' AND payload::text ILIKE '%ada.manager%'",
            &[],
        )
        .await?
        .get(0);
    println!("reveal actions holding the revealed value: {values}");

    println!("== overlapping reveals do not exhaust the pool");
    // Twice the pool's 16 connections at once, while this walkthrough holds
    // one, as a page does.
    let started = std::time::Instant::now();
    let calls: Vec<_> = (0..32)
        .map(|_| {
            let privacy = privacy.clone();
            let viewer = viewer.clone();
            tokio::spawn({
                let mut db = pool.open();
                async move {
                    privacy
                        .reveal_field(
                            &mut db,
                            &viewer,
                            "persons",
                            "email",
                            &json!(1),
                            "Ticket CONC-32",
                        )
                        .await
                }
            })
        })
        .collect();
    let finished = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let (mut ok, mut refused) = (0, std::collections::BTreeMap::<String, i32>::new());
        for call in calls {
            match call.await {
                Ok(Ok(Some(value))) => {
                    assert_eq!(value, "ada.manager@corp.example");
                    ok += 1;
                }
                Ok(other) => *refused.entry(format!("{other:?}")).or_default() += 1,
                Err(error) => *refused.entry(error.to_string()).or_default() += 1,
            }
        }
        (ok, refused)
    })
    .await;
    match finished {
        Ok((ok, refused)) => println!(
            "32 overlapping reveals: {ok} returned the value in {} ms; others: {refused:?}",
            started.elapsed().as_millis()
        ),
        Err(_) => println!("32 overlapping reveals: not finished within 20 s"),
    }
    let recorded: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE event='privacy.field.revealed' AND payload->>'reason'='Ticket CONC-32'",
            &[],
        )
        .await?
        .get(0);
    println!("reveal records for them: {recorded}");

    println!("== a reveal whose grant is removed before it is recorded keeps the denial");
    // The contacts table is held while the reveal reads it, after its first
    // check; the grant is removed meanwhile, so only the recording
    // transaction's recheck refuses, and its denial must stay logged.
    const DECISIONS: &str = "SELECT count(*) FILTER (WHERE allowed), count(*) FILTER (WHERE NOT allowed) FROM authz_decision_log WHERE tenant_id=1 AND user_id=$1 AND capability='privacy.field.reveal'";
    let decided = client.query_one(DECISIONS, &[&viewer.user()]).await?;
    let (allows, denials): (i64, i64) = (decided.get(0), decided.get(1));
    let hold = db.get_mut().await?.transaction().await?;
    hold.batch_execute("LOCK TABLE persons IN ACCESS EXCLUSIVE MODE")
        .await?;
    let reveal = tokio::spawn({
        let (privacy, viewer) = (privacy.clone(), viewer.clone());
        let mut unit = pool.open();
        async move {
            privacy
                .reveal_field(
                    &mut unit,
                    &viewer,
                    "persons",
                    "email",
                    &json!(1),
                    "Ticket REVOKED",
                )
                .await
        }
    });
    let mut waiting = false;
    for _ in 0..200 {
        let allowed: i64 = client.query_one(DECISIONS, &[&viewer.user()]).await?.get(0);
        let blocked: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation='persons'::regclass",
                &[],
            )
            .await?
            .get(0);
        if allowed == allows + 1 && blocked > 0 {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    hold.execute(
        "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=2 AND capability='privacy.field.reveal'",
        &[],
    )
    .await?;
    hold.commit().await?;
    db.release();
    let outcome = reveal.await?;
    let decided = client.query_one(DECISIONS, &[&viewer.user()]).await?;
    let recorded: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE event='privacy.field.revealed' AND payload->>'reason'='Ticket REVOKED'",
            &[],
        )
        .await?
        .get(0);
    println!(
        "waited in its read after the first check: {waiting}; reveal: {:?}; decisions since: {} allowed, {} denied; reveal records: {recorded}",
        outcome.as_ref().map(|_| "value returned"),
        decided.get::<_, i64>(0) - allows,
        decided.get::<_, i64>(1) - denials
    );
    client
        .execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,2,'privacy.field.reveal')",
            &[],
        )
        .await?;
    assert!(
        waiting,
        "the reveal did not pass its first check and wait in its read"
    );
    assert!(matches!(outcome, Err(Error::Forbidden)));
    assert_eq!(
        (
            decided.get::<_, i64>(0) - allows,
            decided.get::<_, i64>(1) - denials,
            recorded
        ),
        (1, 1, 0),
        "the recording recheck's denial must stay in the decision log, and nothing is recorded as revealed"
    );

    println!("== restrictions page lists the modes");
    for summary in restrictions.list(db, &admin).await? {
        println!(
            "restriction {}.{} {} maskable={} for {:?}",
            summary.table_id,
            summary.field_id,
            summary.mode.as_str(),
            summary.maskable,
            summary.role_names
        );
    }
    Ok(())
}
