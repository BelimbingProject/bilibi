//! Live walkthrough of saved reports (BelimbingProject/bilibi#128): build, share,
//! run as each reader, copy, export and delete, over Grid's reference tables.
//! Only run against a disposable migrated PostgreSQL with
//! BILIBI_GRID_DEMO=disposable. Each check compares a report's answer with
//! plain SQL over the same rows, or proves a refusal; it prints PASS/FAIL and
//! exits non-zero on any failure. No test runner or mocks.
use bilibi_base::{
    agent_api::{job::JobContracts, Registry},
    authz::grants::Grants,
    grid,
    reports::{
        Definition, Draft, FilterDef, Format, GroupingDef, Kind, MeasureDef, Plan, ReportError,
        Reports, RunInput, RunResult, SortDef,
    },
    schedule::Frequency,
    tenancy::{Authentication, Scope},
};
use bilibi_database::{Db, MutationBoundary};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance, Service};
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, HandlerService, Outcome, Queue, Worker,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

// The fixture's manager builds, shares and exports; its viewer only runs.
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(bilibi_walkthrough_fixture::authz::VOCABULARY, "walkthrough.fixture.reports", bilibi_walkthrough_fixture::registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_walkthrough_fixture::authz::VocabularyContribution {
    domains: &[],
    verbs: &[],
    capabilities: &[],
    roles: &[
        bilibi_walkthrough_fixture::authz::RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &["reports.view", "reports.author", "reports.share", "reports.export", "reports.schedule", "tenancy.oversight.view"] },
        bilibi_walkthrough_fixture::authz::RoleDefinition { code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false, capabilities: &["reports.view"] },
    ],
    system_principals: &[],
}) }

const PREVIEW_MODULE: &str = "extensions/report_preview_walkthrough";
const PREVIEW_WORKER: &str = "report-preview-walkthrough/check";
const PREVIEW_SERVICE: &str = "extensions/report_preview_walkthrough.worker";
const PREVIEW_SOURCE: Provenance = Provenance {
    module: PREVIEW_MODULE,
    source: file!(),
    line: line!(),
};
const PREVIEW_NAME: &str = "Job preview without saving";

struct PreviewWorker {
    contracts: Arc<JobContracts>,
}
impl Handler for PreviewWorker {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Ok(connection) = db.get_mut().await else {
                return Outcome::Cancel("no_connection");
            };
            let client: &mut tokio_postgres::Client = connection;
            if args["refusal"] == true {
                let Some(scope) = execution.scope() else {
                    return Outcome::Cancel("missing_scope");
                };
                let count =
                    async |client: &tokio_postgres::Client| -> bilibi_database::Result<i64> {
                        Ok(client.query_one("SELECT count(*) FROM authz_decision_log WHERE tenant_id=$1 AND user_id=$2 AND capability='reports.view' AND NOT allowed", &[&scope.tenant(), &scope.user()]).await?.get(0))
                    };
                let Ok(before) = count(client).await else {
                    return Outcome::Cancel("no_before_count");
                };
                let refusal = self
                    .contracts
                    .preview(
                        client,
                        execution,
                        "base.reports.delete",
                        &json!({"id": 1, "version": 1}),
                    )
                    .await;
                if matches!(
                    refusal,
                    Err(bilibi_agent_api::Error::Backend(
                        bilibi_database::Error::UnrecoveredTransaction(_)
                    ))
                ) {
                    db.discard();
                    return Outcome::Cancel("unrecovered_transaction");
                }
                let after = count(client).await;
                return if matches!(refusal, Err(bilibi_agent_api::Error::Forbidden))
                    && matches!(after, Ok(after) if after == before + 1)
                {
                    println!("PASS job owner refusal retains its reports.view denial log");
                    Outcome::Completed
                } else {
                    eprintln!(
                        "FAIL job refusal log: {refusal:?}, before={before}, after={after:?}"
                    );
                    Outcome::Cancel("missing_owner_refusal_log")
                };
            }
            let pause = self
                .contracts
                .preview(
                    client,
                    execution,
                    "base.reports.pause_subscription",
                    &json!({"subscription": args["subscription"], "version": 1, "paused": true}),
                )
                .await;
            if matches!(
                pause,
                Err(bilibi_agent_api::Error::Backend(
                    bilibi_database::Error::UnrecoveredTransaction(_)
                ))
            ) {
                db.discard();
                return Outcome::Cancel("unrecovered_transaction");
            }
            let create = self.contracts.preview(client, execution, "base.reports.create",
                &json!({"name": PREVIEW_NAME, "record_type": "reference_items", "kind": "rows", "definition": {"columns": ["name"]}})).await;
            if matches!(
                create,
                Err(bilibi_agent_api::Error::Backend(
                    bilibi_database::Error::UnrecoveredTransaction(_)
                ))
            ) {
                db.discard();
                return Outcome::Cancel("unrecovered_transaction");
            }
            match (&pause, &create) {
                (Ok(pause), Ok(create))
                    if pause["result"]["summary"]
                        == "Pause this scheduled report; deliveries not started are cancelled"
                        && create["result"]["report"]["name"] == PREVIEW_NAME =>
                {
                    Outcome::Completed
                }
                _ => {
                    eprintln!("Report job previews: {pause:?}, {create:?}");
                    Outcome::Cancel("incorrect_preview")
                }
            }
        })
    }
}
inventory::submit! { Module {
    id: PREVIEW_MODULE, layer: Layer::Extensions,
    dependencies: &["base/agent_api", "base/database", "base/queue", "base/reports"],
    migrations: &[], services: &[Service { id: PREVIEW_SERVICE, factory: |services| {
        Ok(Arc::new(HandlerService(Arc::new(PreviewWorker {
            contracts: services.get(bilibi_base::agent_api::job::SERVICE)?,
        }))))
    }}],
} }
inventory::submit! { Contribution::new(bilibi_queue::WORKERS, PREVIEW_WORKER, PREVIEW_SOURCE, &Worker {
    max_attempts: 1,
    validate: |args| {
        if args == json!({"refusal": true})
            || args["subscription"].as_i64().is_some_and(|id| id > 0 && args == json!({"subscription": id}))
        {
            Ok(args)
        } else {
            Err(bilibi_database::Error::Invalid)
        }
    },
}) }
inventory::submit! { Contribution::new(bilibi_queue::HANDLERS, PREVIEW_WORKER, PREVIEW_SOURCE, &HandlerBinding {
    service: PREVIEW_SERVICE, capability: "reports.author",
}) }

// A source the planner thinks is heavy (20 million rows) that returns one
// row at once: over the interactive cost bound, within the background one.
// And a value that takes 2.5 s to draw: past the interactive time bound
// (2 s), within the background one (60 s).
static HEAVY: grid::GridContribution = grid::GridContribution {
    record_fields: &[],
    tables: &[
        grid::TableDecl::new(
            "r1_heavy",
            "Heavy estimate",
            "grid.reference.view",
            grid::Source::global("SELECT n AS id FROM r1_heavy() n"),
            "id",
            &[grid::Field::new("id", "ID", grid::FieldType::Integer)],
        ),
        grid::TableDecl::new(
            "r1_slow",
            "Slow value",
            "grid.reference.view",
            grid::Source::global("SELECT 1 AS id, r1_slow() AS slow"),
            "id",
            &[
                grid::Field::new("id", "ID", grid::FieldType::Integer),
                grid::Field::new("slow", "Slow", grid::FieldType::Integer),
            ],
        ),
    ],
    links: &[],
};
grid::contribute!("base/grid", "r1.walkthrough", &HEAVY);

struct Checks {
    failed: usize,
}
impl Checks {
    fn check(&mut self, label: &str, ok: bool, detail: impl std::fmt::Display) {
        if !ok {
            self.failed += 1;
        }
        println!("[{}] {label} -> {detail}", if ok { "PASS" } else { "FAIL" });
    }
}

fn number(value: &Value) -> String {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .map_or_else(|| value.to_string(), |n| format!("{n:.2}"))
}
fn filter(column: &str, test: &str, value: Value, ask: bool) -> FilterDef {
    FilterDef {
        column: column.into(),
        test: test.into(),
        value,
        ask,
    }
}
fn summary_draft(name: &str, filters: Vec<FilterDef>) -> Draft {
    Draft {
        name: name.into(),
        description: String::new(),
        record_type: "reference_items".into(),
        kind: Kind::Summary,
        definition: Definition {
            filters,
            groupings: vec![GroupingDef {
                column: "category".into(),
                bucket: None,
            }],
            measures: vec![
                MeasureDef {
                    column: "quantity".into(),
                    agg: "sum".into(),
                },
                MeasureDef {
                    column: "unit_cost".into(),
                    agg: "max".into(),
                },
            ],
            chart: Some("bar".into()),
            ..Definition::default()
        },
    }
}
/// A summary's detail lines as `category -> [rows, values...]`.
fn lines(result: &RunResult) -> BTreeMap<String, Vec<String>> {
    match result {
        RunResult::Summary { lines, .. } => lines
            .iter()
            .filter(|line| !line.1)
            .map(|(keys, _, rows, values)| {
                let key = keys
                    .iter()
                    .map(|k| {
                        k.get("stored_id")
                            .and_then(Value::as_str)
                            .or_else(|| k.as_str())
                            .unwrap_or("")
                            .to_owned()
                    })
                    .collect::<Vec<_>>()
                    .join("|");
                let mut all = vec![number(&json!(rows))];
                all.extend(values.iter().map(number));
                (key, all)
            })
            .collect(),
        RunResult::Rows { .. } => BTreeMap::new(),
    }
}

async fn write<T>(
    boundary: &MutationBoundary,
    scope: &Scope,
    action: &str,
    body: impl for<'t> AsyncFnOnce(
        &mut bilibi_database::MutationTransaction<'t>,
    ) -> Result<T, ReportError>,
) -> Result<T, ReportError> {
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = boundary
        .begin(&mut client, scope.mutation_context(action))
        .await?;
    let value = body(&mut tx).await?;
    tx.commit().await?;
    Ok(value)
}

async fn delay_commit_reply(
    mut client: TcpStream,
    mut server: TcpStream,
    commits_until_delay: &AtomicUsize,
    seals_until_disconnect: &AtomicUsize,
) -> io::Result<()> {
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;
    let (mut requests, mut replies) = client.split();
    let (mut database_replies, mut database_requests) = server.split();
    let forward_replies = async {
        let mut payload = Vec::new();
        loop {
            let tag = database_replies.read_u8().await?;
            let len = database_replies.read_u32().await?;
            let size = len.checked_sub(4).ok_or(io::ErrorKind::InvalidData)?;
            payload.resize(size as usize, 0);
            database_replies.read_exact(&mut payload).await?;
            if tag == b'C'
                && payload == b"SET CONSTRAINTS\0"
                && seals_until_disconnect.try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |count| count.checked_sub(1),
                ) == Ok(1)
            {
                return Ok(());
            }
            if tag == b'C'
                && payload == b"COMMIT\0"
                && commits_until_delay.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    count.checked_sub(1)
                }) == Ok(1)
            {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            replies.write_u8(tag).await?;
            replies.write_u32(len).await?;
            replies.write_all(&payload).await?;
        }
    };
    tokio::select! {
        result = tokio::io::copy(&mut requests, &mut database_requests) => result.map(|_| ()),
        result = forward_replies => result,
    }
}

async fn delayed_commit_url(
    database_url: &str,
    commits_until_delay: Arc<AtomicUsize>,
    seals_until_disconnect: Arc<AtomicUsize>,
) -> io::Result<url::Url> {
    let mut url = url::Url::parse(database_url).map_err(io::Error::other)?;
    let host = url
        .host_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .to_owned();
    let port = url.port().unwrap_or(5432);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    url.set_host(Some("127.0.0.1")).map_err(io::Error::other)?;
    url.set_port(Some(listener.local_addr()?.port()))
        .map_err(|()| io::ErrorKind::InvalidInput)?;
    url.query_pairs_mut().append_pair("sslmode", "disable");
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let host = host.clone();
            let commits_until_delay = commits_until_delay.clone();
            let seals_until_disconnect = seals_until_disconnect.clone();
            tokio::spawn(async move {
                if let Ok(server) = TcpStream::connect((host.as_str(), port)).await {
                    let _ = delay_commit_reply(
                        client,
                        server,
                        &commits_until_delay,
                        &seals_until_disconnect,
                    )
                    .await;
                }
            });
        }
    });
    Ok(url)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_GRID_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_GRID_DEMO=disposable on a disposable migrated database".into());
    }
    let database_url = std::env::var("DATABASE_URL")?;
    let pool = bilibi_database_pool::pool(&database_url)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    // Before the first catalog read, which describes each source once.
    db.get().await?.batch_execute("CREATE OR REPLACE FUNCTION r1_heavy() RETURNS SETOF int LANGUAGE plpgsql STABLE ROWS 20000000 AS 'BEGIN RETURN NEXT 1; END'; CREATE OR REPLACE FUNCTION r1_slow() RETURNS int LANGUAGE plpgsql STABLE AS 'BEGIN PERFORM pg_sleep(2.5); RETURN 1; END'").await?;
    let commits_until_delay = Arc::new(AtomicUsize::new(0));
    let seals_until_disconnect = Arc::new(AtomicUsize::new(0));
    let reports_url = delayed_commit_url(
        &database_url,
        commits_until_delay.clone(),
        seals_until_disconnect.clone(),
    )
    .await?;
    // The app's units go through the delaying proxy.
    let reports_pool = bilibi_database_pool::pool(reports_url.as_str())?;
    let app = bilibi_web::App::new(&reports_pool, "http://localhost:35567")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let reports = app.services.get::<Reports>(bilibi_base::reports::SERVICE)?;
    let agents = app.services.get::<Registry>("base/agent_api.registry")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let client: &mut tokio_postgres::Client = &mut client;
    let manager = auth.authenticate(client, 1, 1, String::new()).await?;
    let viewer = auth.authenticate(client, 1, 2, String::new()).await?;
    let other = auth.authenticate(client, 2, 5, String::new()).await?;
    client.batch_execute(grid::reference::FIXTURE).await?;
    client
        .execute(
            "DELETE FROM field_restrictions WHERE table_id='reference_items'",
            &[],
        )
        .await?;
    let mut checks = Checks { failed: 0 };

    println!("== Building: checked against the author's catalog");
    let forged = summary_draft("Forged", vec![]);
    let mut forged = forged;
    forged.definition.measures[0].column = "no_such_field".into();
    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &forged).await
    })
    .await;
    checks.check(
        "a column the table does not have is refused",
        matches!(refused, Err(ReportError::Invalid(_))),
        format!("{refused:?}").chars().take(120).collect::<String>(),
    );
    let mut wrong = summary_draft("Wrong type", vec![]);
    wrong.definition.measures[0] = MeasureDef {
        column: "name".into(),
        agg: "sum".into(),
    };
    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &wrong).await
    })
    .await;
    checks.check(
        "summing a text column is refused at save",
        matches!(refused, Err(ReportError::Invalid(_))),
        format!("{refused:?}").chars().take(120).collect::<String>(),
    );
    let refused = write(&boundary, &viewer, "reports.create", async |tx| {
        reports
            .create(tx, &viewer, &summary_draft("Viewer's", vec![]))
            .await
    })
    .await;
    checks.check(
        "a reader without reports.author cannot build",
        matches!(refused, Err(ReportError::Forbidden)),
        format!("{refused:?}"),
    );
    let draft = summary_draft(
        "Stock by category",
        vec![filter("active", "equals", json!("true"), true)],
    );
    let id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &draft).await
    })
    .await?;
    let audited: i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE auditable_type='base_report' AND auditable_id=$1", &[&id.to_string()]).await?.get(0);
    checks.check(
        "the save is audited as a mutation",
        audited == 1,
        format!("{audited} row(s)"),
    );

    println!("== Running as the author");
    let sql = &*client;
    let expected = |active: bool| async move {
        let rows = sql.query("SELECT category, count(*)::float8, sum(quantity)::float8, max(unit_cost)::float8 FROM base_grid_ref_items WHERE tenant_id=1 AND active=$1 GROUP BY category", &[&active]).await?;
        Ok::<_, tokio_postgres::Error>(
            rows.iter()
                .map(|r| {
                    let n = |i: usize| format!("{:.2}", r.get::<_, f64>(i));
                    (r.get::<_, String>(0), vec![n(1), n(2), n(3)])
                })
                .collect::<BTreeMap<_, _>>(),
        )
    };
    let run = reports.run(db, &manager, id, &RunInput::default()).await?;
    let want = expected(true).await?;
    checks.check(
        "the stored default (active) matches SQL",
        lines(&run.result) == want,
        format!("{:?}", lines(&run.result)),
    );
    let answered = RunInput {
        answers: BTreeMap::from([(0, json!("false"))]),
        ..RunInput::default()
    };
    let run = reports.run(db, &manager, id, &answered).await?;
    let want = expected(false).await?;
    checks.check(
        "an ask-when-run answer changes the question",
        lines(&run.result) == want,
        format!("{:?}", lines(&run.result)),
    );
    if let RunResult::Summary { total, .. } = &run.result {
        checks.check(
            "the total counts every inactive item",
            total.0 == 3,
            format!("{} rows", total.0),
        );
    }

    println!("== Sharing: a saved question, run as each reader");
    let refused = reports.get(db, &viewer, id).await;
    checks.check(
        "unshared, the viewer cannot see it",
        matches!(refused, Err(ReportError::NotFound)),
        format!("{refused:?}").chars().take(80).collect::<String>(),
    );
    let refused = write(&boundary, &viewer, "reports.share", async |tx| {
        reports.share(tx, &viewer, id, 1, true, &[]).await
    })
    .await;
    checks.check(
        "the viewer cannot share it",
        matches!(refused, Err(ReportError::Forbidden | ReportError::NotFound)),
        format!("{refused:?}").chars().take(80).collect::<String>(),
    );
    write(&boundary, &manager, "reports.share", async |tx| {
        reports.share(tx, &manager, id, 1, false, &[2]).await
    })
    .await?;
    let (listed, _) = reports.page(db, &viewer, "", None, 0, 100).await?;
    checks.check(
        "shared with the viewer's role, it is listed",
        listed.iter().any(|r| r.id == id && !r.owned),
        format!("{} report(s)", listed.len()),
    );
    let run = reports.run(db, &viewer, id, &RunInput::default()).await?;
    checks.check(
        "the viewer runs it and gets the same lines",
        lines(&run.result) == expected(true).await?,
        format!("left out {:?}", run.left_out),
    );
    client.execute("INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id) VALUES(1,2,'reference_items','unit_cost') ON CONFLICT DO NOTHING", &[]).await?;
    let run = reports.run(db, &viewer, id, &RunInput::default()).await?;
    let measures = match &run.result {
        RunResult::Summary { measures, .. } => measures.len(),
        RunResult::Rows { .. } => 99,
    };
    checks.check(
        "a restricted field is left out for the viewer and named",
        run.left_out == ["unit_cost"] && measures == 1,
        format!("left out {:?}, {measures} measure(s)", run.left_out),
    );
    let run = reports.run(db, &manager, id, &RunInput::default()).await?;
    checks.check(
        "the author, without the restriction, still sees it",
        run.left_out.is_empty(),
        format!("left out {:?}", run.left_out),
    );
    let probe = write(&boundary, &manager, "reports.create", async |tx| {
        reports
            .create(
                tx,
                &manager,
                &summary_draft(
                    "Cost probe",
                    vec![filter(
                        "unit_cost",
                        "range",
                        json!({"min": 100, "max": null}),
                        false,
                    )],
                ),
            )
            .await
    })
    .await?;
    write(&boundary, &manager, "reports.share", async |tx| {
        reports.share(tx, &manager, probe, 1, true, &[]).await
    })
    .await?;
    let refused = reports.run(db, &viewer, probe, &RunInput::default()).await;
    checks.check(
        "a filter on a field the reader cannot see refuses the run",
        matches!(refused, Err(ReportError::HiddenFilter(ref c)) if c == "unit_cost"),
        format!("{refused:?}").chars().take(100).collect::<String>(),
    );
    let refused = reports.get(db, &other, id).await;
    checks.check(
        "another tenant cannot reach it by id",
        matches!(refused, Err(ReportError::NotFound | ReportError::Forbidden)),
        format!("{refused:?}").chars().take(80).collect::<String>(),
    );

    println!("== Changing: only the author, at the current version");
    let refused = write(&boundary, &manager, "reports.update", async |tx| {
        reports.update(tx, &manager, id, 1, &draft).await
    })
    .await;
    checks.check(
        "a stale version is refused",
        matches!(refused, Err(ReportError::Conflict)),
        format!("{refused:?}"),
    );
    let mut renamed = draft.clone();
    renamed.name = "Stock by category (all)".into();
    renamed.definition.filters.clear();
    write(&boundary, &manager, "reports.update", async |tx| {
        reports.update(tx, &manager, id, 2, &renamed).await
    })
    .await?;
    let current = reports.get(db, &manager, id).await?;
    checks.check(
        "the author's change lands at version 3",
        current.version == 3 && current.name == renamed.name,
        format!("v{} {}", current.version, current.name),
    );
    let copy = write(&boundary, &manager, "reports.copy", async |tx| {
        reports.copy(tx, &manager, id, None).await
    })
    .await?;
    let copied = reports.get(db, &manager, copy).await?;
    checks.check(
        "a copy is the reader's own, unshared",
        copied.owned
            && copied.name == "Copy of Stock by category (all)"
            && !copied.shared_with_everyone
            && copied.role_ids.is_empty(),
        copied.name.clone(),
    );

    println!("== Rows: pages and CSV");
    // Adjacent integers above JavaScript's exact range must not collapse in
    // equality, one-of or range filters supplied as form/agent text.
    client.batch_execute("INSERT INTO base_grid_ref_items(id,tenant_id,group_id,name,category,quantity) VALUES (9007199254740992,1,9301,'Even integer','parts',1),(9007199254740993,1,9301,'Odd integer','parts',2)").await?;
    for (test, value) in [
        ("equals", json!("9007199254740993")),
        ("one_of", json!(["9007199254740993"])),
        (
            "range",
            json!({"min":"9007199254740993","max":"9007199254740993"}),
        ),
    ] {
        let exact = Draft {
            name: format!("Exact integer {test}"),
            description: String::new(),
            record_type: "reference_items".into(),
            kind: Kind::Rows,
            definition: Definition {
                columns: vec!["id".into(), "name".into()],
                filters: vec![filter("id", test, value, false)],
                ..Definition::default()
            },
        };
        let exact_id = write(&boundary, &manager, "reports.create", async |tx| {
            reports.create(tx, &manager, &exact).await
        })
        .await?;
        let run = reports
            .run(db, &manager, exact_id, &RunInput::default())
            .await?;
        let file = reports
            .export(db, &manager, exact_id, &RunInput::default(), Format::Csv)
            .await?;
        let csv = String::from_utf8(file.bytes)?;
        checks.check(
            &format!("{test} preserves a large integer in rows and CSV"),
            matches!(run.result, RunResult::Rows { rows, total: 1, .. } if rows[0].0 == json!(9007199254740993i64))
                && csv.contains("9007199254740993,Odd integer") && !csv.contains("Even integer"),
            csv.trim(),
        );
    }
    client
        .execute(
            "DELETE FROM base_grid_ref_items WHERE tenant_id=1 AND id>=9007199254740992",
            &[],
        )
        .await?;
    let rows = Draft {
        name: "=Items, by cost".into(),
        description: String::new(),
        record_type: "reference_items".into(),
        kind: Kind::Rows,
        definition: Definition {
            columns: vec!["name".into(), "group.name".into(), "unit_cost".into()],
            sort: vec![SortDef {
                column: "unit_cost".into(),
                descending: true,
            }],
            ..Definition::default()
        },
    };
    let rows_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &rows).await
    })
    .await?;
    let run = reports
        .run(db, &manager, rows_id, &RunInput::default())
        .await?;
    if let RunResult::Rows { rows, total, .. } = &run.result {
        let first = rows
            .first()
            .and_then(|r| r.1.first())
            .cloned()
            .unwrap_or_default();
        checks.check(
            "rows come sorted by cost, the walked group name filled",
            *total == 12 && first == json!("Bench vise") && rows[0].1[1] == json!("Harbour"),
            format!("{total} rows, first {first}"),
        );
    }
    let csv = reports
        .export(db, &manager, rows_id, &RunInput::default(), Format::Csv)
        .await?;
    let text = String::from_utf8(csv.bytes.clone()).unwrap_or_default();
    let lines_out: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    checks.check(
        "the CSV holds a header and every row",
        lines_out.len() == 13 && csv.rows == 12,
        format!("{} lines, file {}", lines_out.len(), csv.filename),
    );
    checks.check(
        "the file name is safe",
        csv.filename == "items-by-cost.csv",
        csv.filename.clone(),
    );
    // At 10 rows a page the first run reads 10 rows and the file reads the
    // other 2 as keys and cells only (#555): the same file as one page.
    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('reports.page_size',0,'global',0,'10',false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value='10'", &[]).await?;
    let paged = reports
        .export(db, &manager, rows_id, &RunInput::default(), Format::Csv)
        .await;
    client
        .execute(
            "DELETE FROM base_settings WHERE key='reports.page_size' AND tenant_id=0",
            &[],
        )
        .await?;
    checks.check(
        "a file read past its first page holds every row once, in the page's order",
        matches!(&paged, Ok(file) if file.bytes == csv.bytes && file.rows == 12),
        format!(
            "{:?}",
            paged.as_ref().map(|f| f.rows).map_err(|e| e.to_string())
        ),
    );
    let exported: Value = client.query_one("SELECT payload FROM base_audit_actions WHERE event='base.reports.exported' ORDER BY id DESC LIMIT 1", &[]).await?.get(0);
    checks.check(
        "the export is audited with its row count, never its data",
        exported["rows"] == json!(12)
            && exported["report_id"] == json!(rows_id)
            && !exported.to_string().contains("Bench"),
        exported.to_string(),
    );
    let refused = reports
        .export(db, &viewer, id, &RunInput::default(), Format::Csv)
        .await;
    checks.check(
        "a reader without reports.export cannot download",
        matches!(refused, Err(ReportError::Forbidden)),
        format!("{refused:?}").chars().take(60).collect::<String>(),
    );
    let pdf = reports
        .export(db, &manager, rows_id, &RunInput::default(), Format::Pdf)
        .await?;
    checks.check(
        "the same result renders as a PDF",
        pdf.bytes.starts_with(b"%PDF-") && pdf.filename == "items-by-cost.pdf",
        format!("{} bytes, {}", pdf.bytes.len(), pdf.filename),
    );

    println!("== Phase 2: totals, drill into records, matrix");
    let totals = Draft {
        name: "Quantities".into(),
        description: String::new(),
        record_type: "reference_items".into(),
        kind: Kind::Rows,
        definition: Definition {
            columns: vec!["name".into(), "quantity".into()],
            totals: true,
            ..Definition::default()
        },
    };
    let totals_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &totals).await
    })
    .await?;
    let run = reports
        .run(db, &manager, totals_id, &RunInput::default())
        .await?;
    let want: f64 = client
        .query_one(
            "SELECT sum(quantity)::float8 FROM base_grid_ref_items WHERE tenant_id=1",
            &[],
        )
        .await?
        .get(0);
    if let RunResult::Rows { totals, .. } = &run.result {
        let got = totals
            .as_ref()
            .and_then(|t| t.get(1))
            .map(number)
            .unwrap_or_default();
        checks.check(
            "a totals line sums the number column over every row",
            got == format!("{want:.2}") && totals.as_ref().is_some_and(|t| t[0].is_null()),
            format!("{got} against {want}"),
        );
    }
    for columns in [
        vec!["quantity".into(), "name".into()],
        vec!["quantity".into()],
    ] {
        let mut numeric_first = totals.clone();
        numeric_first.definition.columns = columns;
        let numeric_id = write(&boundary, &manager, "reports.create", async |tx| {
            reports.create(tx, &manager, &numeric_first).await
        })
        .await?;
        let file = reports
            .export(db, &manager, numeric_id, &RunInput::default(), Format::Csv)
            .await?;
        let csv = String::from_utf8(file.bytes)?;
        let expected = if numeric_first.definition.columns.len() == 1 {
            format!("Total,{want:.0}")
        } else {
            format!("{want:.0},Total")
        };
        checks.check(
            "a numeric-first totals file labels its sums without replacing them",
            csv.lines().last() == Some(expected.as_str()),
            csv.lines().last().unwrap_or_default(),
        );
    }
    let drill = RunInput {
        drill: vec![filter("category", "equals", json!("parts"), false)],
        as_rows: true,
        ..RunInput::default()
    };
    let run = reports.run(db, &manager, id, &drill).await;
    let parts: i64 = client
        .query_one(
            "SELECT count(*) FROM base_grid_ref_items WHERE tenant_id=1 AND category='parts'",
            &[],
        )
        .await?
        .get(0);
    checks.check(
        "a summary drills into the records behind one group",
        matches!(&run, Ok(r) if matches!(&r.result, RunResult::Rows { total, .. } if *total == parts)),
        format!("{parts} parts expected"),
    );
    let matrix = Draft {
        name: "Stock across groups".into(),
        description: String::new(),
        record_type: "reference_items".into(),
        kind: Kind::Matrix,
        definition: Definition {
            groupings: vec![
                GroupingDef {
                    column: "category".into(),
                    bucket: None,
                },
                GroupingDef {
                    column: "group.name".into(),
                    bucket: None,
                },
            ],
            measures: vec![MeasureDef {
                column: "quantity".into(),
                agg: "sum".into(),
            }],
            ..Definition::default()
        },
    };
    let matrix_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &matrix).await
    })
    .await?;
    let run = reports
        .run(db, &manager, matrix_id, &RunInput::default())
        .await?;
    let cells: i64 = client.query_one("SELECT count(*) FROM (SELECT DISTINCT i.category, g.name FROM base_grid_ref_items i JOIN base_grid_ref_groups g ON g.id=i.group_id WHERE i.tenant_id=1) c", &[]).await?.get(0);
    if let RunResult::Summary { lines, .. } = &run.result {
        let detail = lines.iter().filter(|l| !l.1).count() as i64;
        checks.check(
            "a matrix reads one cell per pair down and across",
            detail == cells,
            format!("{detail} cells, {cells} in SQL"),
        );
    }
    let file = reports
        .export(db, &manager, matrix_id, &RunInput::default(), Format::Csv)
        .await?;
    let csv = String::from_utf8_lossy(&file.bytes).into_owned();
    let empty_matrix = Draft {
        name: "Companies without a parent".into(),
        description: String::new(),
        record_type: "companies".into(),
        kind: Kind::Matrix,
        definition: Definition {
            groupings: vec![
                GroupingDef {
                    column: "status".into(),
                    bucket: None,
                },
                GroupingDef {
                    column: "parent.name".into(),
                    bucket: None,
                },
            ],
            ..Definition::default()
        },
    };
    let empty_matrix_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &empty_matrix).await
    })
    .await?;
    let empty_bucket = reports
        .export(
            db,
            &manager,
            empty_matrix_id,
            &RunInput::default(),
            Format::Csv,
        )
        .await?;
    let header = String::from_utf8_lossy(&empty_bucket.bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    checks.check(
        "a matrix file names an empty across bucket like the page",
        header.split(',').any(|name| name == "(none)"),
        &header,
    );
    let last: Vec<f64> = csv
        .lines()
        .last()
        .unwrap_or_default()
        .split(',')
        .skip(1)
        .map(|v| v.parse().unwrap_or(f64::NAN))
        .collect();
    let (columns, grand) = last.split_at(last.len().saturating_sub(1));
    checks.check(
        "a matrix file carries the page's column totals, adding up to the grand total",
        !columns.is_empty()
            && columns.iter().all(|v| v.is_finite())
            && grand
                .first()
                .is_some_and(|g| (columns.iter().sum::<f64>() - g).abs() < 1e-6),
        csv.lines().last().unwrap_or_default().to_owned(),
    );
    // Costs with three decimals, as a dinar has: every figure of the file is
    // the exact sum SQL gives, with all its digits and at least two.
    client.batch_execute("ALTER TABLE base_grid_ref_items ALTER unit_cost TYPE numeric(14,3); UPDATE base_grid_ref_items SET unit_cost = unit_cost + 0.005 WHERE category='parts'").await?;
    let mut costs = matrix.clone();
    costs.name = "Cost across groups".into();
    costs.definition.measures[0].column = "unit_cost".into();
    let costs_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &costs).await
    })
    .await?;
    let file = reports
        .export(db, &manager, costs_id, &RunInput::default(), Format::Csv)
        .await?;
    let shown = String::from_utf8_lossy(&file.bytes).into_owned();
    let exact = "CASE WHEN scale(trim_scale(sum(unit_cost)))<2 THEN round(sum(unit_cost),2) ELSE trim_scale(sum(unit_cost)) END::text";
    let mut wanted: Vec<String> = Vec::new();
    for (group, rest) in [
        ("category", " GROUP BY 1 ORDER BY 1"),
        ("'Total'", " GROUP BY 1"),
    ] {
        let sql = format!(
            "SELECT {group}::text, {exact} FROM base_grid_ref_items WHERE tenant_id=1{rest}"
        );
        for row in client.query(&sql, &[]).await? {
            wanted.push(format!(
                "{} {}",
                row.get::<_, String>(0),
                row.get::<_, String>(1)
            ));
        }
    }
    let mut got: Vec<String> = shown
        .lines()
        .skip(1)
        .filter_map(|line| {
            Some(format!(
                "{} {}",
                line.split(',').next()?,
                line.rsplit(',').next()?
            ))
        })
        .collect();
    let (wanted_total, got_total) = (wanted.pop(), got.pop());
    got.sort_by_key(|line| line.to_lowercase());
    checks.check(
        "a matrix file totals costs exactly, with every decimal",
        wanted_total == got_total
            && got.len() == wanted.len()
            && got
                .iter()
                .zip(&wanted)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            && shown
                .lines()
                .skip(1)
                .flat_map(|line| line.split(',').skip(1))
                .filter(|figure| !figure.is_empty())
                .all(|figure| {
                    figure
                        .split_once('.')
                        .is_some_and(|(_, d)| (2..=3).contains(&d.len()))
                }),
        shown.trim().replace('\n', " / "),
    );
    client
        .batch_execute(
            "UPDATE base_grid_ref_items SET unit_cost = unit_cost - 0.005 WHERE category='parts'",
        )
        .await?;
    let ungrouped = Draft {
        name: "Stock in all".into(),
        description: String::new(),
        record_type: "reference_items".into(),
        kind: Kind::Summary,
        definition: Definition {
            measures: vec![MeasureDef {
                column: "quantity".into(),
                agg: "sum".into(),
            }],
            ..Definition::default()
        },
    };
    let ungrouped_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &ungrouped).await
    })
    .await?;
    let file = reports
        .export(
            db,
            &manager,
            ungrouped_id,
            &RunInput::default(),
            Format::Csv,
        )
        .await?;
    checks.check(
        "an ungrouped summary's file is one line and not empty",
        file.rows == 1 && !file.empty,
        format!("rows {}, empty {}", file.rows, file.empty),
    );
    let mut lopsided = matrix.clone();
    lopsided.definition.groupings.pop();
    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &lopsided).await
    })
    .await;
    checks.check(
        "a matrix needs two groupings",
        matches!(refused, Err(ReportError::Invalid(_))),
        format!("{refused:?}").chars().take(100).collect::<String>(),
    );

    println!("== Phase 2: built-in reports");
    let builtins = reports.builtins(db, &manager).await?;
    checks.check(
        "a module's built-in report is offered to a reader of its records",
        builtins
            .iter()
            .any(|r| r.builtin == Some("companies-by-status") && !r.owned),
        format!(
            "{:?}",
            builtins.iter().map(|r| r.builtin).collect::<Vec<_>>()
        ),
    );
    let run = reports
        .run_builtin(db, &manager, "companies-by-status", &RunInput::default())
        .await;
    checks.check(
        "a built-in runs as the reader",
        run.is_ok(),
        format!(
            "{:?}",
            run.as_ref()
                .map(|r| r.report.name.clone())
                .map_err(|e| e.to_string())
        ),
    );
    let copy = write(&boundary, &manager, "reports.copy", async |tx| {
        reports
            .copy_builtin(tx, &manager, "companies-by-status", None)
            .await
    })
    .await?;
    let copied = reports.get(db, &manager, copy).await?;
    checks.check(
        "a built-in copies into the reader's own report",
        copied.owned && copied.name == "Copy of Companies by status",
        copied.name.clone(),
    );
    let missing = reports.builtin(db, &manager, "no-such-report").await;
    checks.check(
        "an unknown built-in key is refused",
        matches!(missing, Err(ReportError::NotFound)),
        format!("{missing:?}").chars().take(60).collect::<String>(),
    );

    println!("== Phase 2: prepared exports and schedules");
    let plan = Plan {
        frequency: Frequency::Weekly,
        at_minute: 8 * 60,
        weekday: Some(1),
        monthday: None,
        format: Format::Csv,
        include_owner: true,
        skip_empty: true,
        roles: Vec::new(),
        people: Vec::new(),
    };
    let subscription = write(&boundary, &manager, "reports.subscribe", async |tx| {
        reports.subscribe(tx, &manager, rows_id, &plan).await
    })
    .await?;
    let prepared = write(&boundary, &manager, "reports.prepare_export", async |tx| {
        reports
            .prepare_export(tx, &manager, rows_id, &BTreeMap::new(), Format::Csv)
            .await
    })
    .await;
    match &prepared {
        Ok(export) => {
            let jobs: i64 = client.query_one("SELECT count(*) FROM base_queue_jobs WHERE worker_id='base/reports-export' AND args->>'export'=$1", &[&export.to_string()]).await?.get(0);
            checks.check(
                "a prepared export commits its request with its queue job",
                jobs == 1,
                format!("export {export}, {jobs} job(s)"),
            );
            // Queue ends the job before it runs (as when it refuses the
            // requester). A running executor then tells Reports through the
            // `base/queue.endings` hook, which fails the request: it shows
            // as failed, not preparing. Nothing derives that from the job
            // row, so the walkthrough runs an executor until it is told.
            client.execute("UPDATE base_queue_jobs SET state='cancelled', cancelled_at=now(), failure_code='actor_refused' WHERE id=(SELECT job_id FROM base_report_exports WHERE id=$1)", &[export]).await?;
            let queue = app.services.get::<Queue>(bilibi_queue::SERVICE)?;
            let preview_job = write(
                &boundary,
                &manager,
                "reports.walkthrough.preview",
                async |tx| {
                    Ok(queue
                        .enqueue_for(
                            tx,
                            &manager,
                            PREVIEW_WORKER,
                            json!({"subscription": subscription}),
                        )
                        .await?
                        .id())
                },
            )
            .await?;
            client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,'reports.author',true,'all'),($1,$2,'reports.view',false,'all') ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed", &[&viewer.tenant(), &viewer.user()]).await?;
            let refusal_job = write(
                &boundary,
                &viewer,
                "reports.walkthrough.refusal_preview",
                async |tx| {
                    Ok(queue
                        .enqueue_for(tx, &viewer, PREVIEW_WORKER, json!({"refusal": true}))
                        .await?
                        .id())
                },
            )
            .await?;
            let executor = bilibi_queue::Executor::from_services(
                &app.services,
                &pool,
                bilibi_queue::Config::default(),
            )?;
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let workers = tokio::spawn(executor.run(stopped));
            let mut shown = None;
            let mut preview_state = String::new();
            let mut refusal_state = String::new();
            for _ in 0..60 {
                preview_state = client
                    .query_one(
                        "SELECT state FROM base_queue_jobs WHERE tenant_id=$1 AND id=$2",
                        &[&manager.tenant(), &preview_job],
                    )
                    .await?
                    .get(0);
                refusal_state = client
                    .query_one(
                        "SELECT state FROM base_queue_jobs WHERE tenant_id=$1 AND id=$2",
                        &[&viewer.tenant(), &refusal_job],
                    )
                    .await?
                    .get(0);
                let listed = reports.exports(db, &manager, Some(rows_id)).await?;
                shown = listed.into_iter().find(|e| e.id == *export);
                if shown.as_ref().is_some_and(|e| e.state != "queued")
                    && matches!(
                        refusal_state.as_str(),
                        "completed" | "cancelled" | "discarded"
                    )
                    && matches!(
                        preview_state.as_str(),
                        "completed" | "cancelled" | "discarded"
                    )
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            stop.send(true)?;
            workers.await??;
            client.execute("DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability IN ('reports.author','reports.view')", &[&viewer.tenant(), &viewer.user()]).await?;
            checks.check(
                "job refusal preserves the owner's authorization decision",
                refusal_state == "completed",
                refusal_state,
            );
            let saved: bool = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM base_reports WHERE tenant_id=$1 AND name=$2)",
                    &[&manager.tenant(), &PREVIEW_NAME],
                )
                .await?
                .get(0);
            let pause_state: Option<(bool, i64)> = client
                .query_opt(
                    "SELECT paused,version FROM base_report_subscriptions WHERE tenant_id=$1 AND id=$2",
                    &[&manager.tenant(), &subscription],
                )
                .await?
                .map(|row| (row.get(0), row.get(1)));
            checks.check(
                "job previews a pause and a row draft on a plain client without saving",
                preview_state == "completed" && pause_state == Some((false, 1)) && !saved,
                format!("job {preview_state}, subscription {pause_state:?}, report saved {saved}"),
            );
            let told: Option<String> = client.query_one("SELECT ending FROM base_queue_jobs WHERE id=(SELECT job_id FROM base_report_exports WHERE id=$1)", &[export]).await?.get(0);
            checks.check(
                "Queue tells Reports once that the job ended",
                told.as_deref() == Some("told"),
                format!("ending {told:?}"),
            );
            checks.check(
                "a request whose job ended unrun shows as failed with why",
                shown
                    .as_ref()
                    .is_some_and(|e| e.state == "failed" && e.message.is_some()),
                format!("{:?}", shown.map(|e| (e.state, e.message))),
            );
            // A file made under other access than the requester has now
            // is refused before any byte is read.
            client.execute("UPDATE base_report_exports SET state='ready', artifact_id='none', filename='stale.csv', access='0:stale' WHERE id=$1", &[export]).await?;
            let stale = reports.exported(db, &manager, *export).await;
            checks.check(
                "a stored file is refused once what its requester may see has changed",
                matches!(&stale, Err(ReportError::Refused(m)) if m.contains("changed")),
                format!("{:?}", stale.map(|f| f.rows)),
            );
            // Masking a field the file holds retires it too (#554): the key
            // records a masked column apart from a full one.
            let contacts = Draft {
                name: "Contacts with email".into(),
                description: String::new(),
                record_type: "persons".into(),
                kind: Kind::Rows,
                definition: Definition {
                    columns: vec!["name".into(), "email".into()],
                    ..Definition::default()
                },
            };
            let contacts_id = write(&boundary, &manager, "reports.create", async |tx| {
                reports.create(tx, &manager, &contacts).await
            })
            .await?;
            let made = reports.access(db, &manager, contacts_id).await?;
            client
                .execute(
                    "UPDATE base_report_exports SET report_id=$2, access=$3 WHERE id=$1",
                    &[export, &contacts_id, &made],
                )
                .await?;
            let unmasked = reports.exported(db, &manager, *export).await;
            client.execute("INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id,mode) VALUES(1,1,'persons','email','mask') ON CONFLICT DO NOTHING", &[]).await?;
            let now = reports.access(db, &manager, contacts_id).await?;
            let masked = reports.exported(db, &manager, *export).await;
            client
                .execute(
                    "DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=1 AND table_id='persons'",
                    &[],
                )
                .await?;
            checks.check(
                "masking a field the file holds changes what its requester may see",
                made != now,
                format!("{made} -> {now}"),
            );
            checks.check(
                "a file made before the mask is refused after it",
                !matches!(&unmasked, Err(ReportError::Refused(_)))
                    && matches!(&masked, Err(ReportError::Refused(m)) if m.contains("changed")),
                format!(
                    "before {:?}, after {:?}",
                    unmasked.map(|f| f.rows).map_err(|e| e.to_string()),
                    masked.map(|f| f.rows).map_err(|e| e.to_string())
                ),
            );
            // Narrowing the requester's record reach retires it too (#950):
            // the key records reach, so the stored file and a dashboard's
            // cached drawing are not reused under a narrower grant.
            client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,$3,true,'all') ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true, reach='all'", &[&manager.tenant(), &manager.user(), &grid::reference::TASKS]).await?;
            let tasks = Draft {
                name: "Every task".into(),
                description: String::new(),
                record_type: "reference_tasks".into(),
                kind: Kind::Rows,
                definition: Definition {
                    columns: vec!["name".into(), "hours".into()],
                    ..Definition::default()
                },
            };
            let tasks_id = write(&boundary, &manager, "reports.create", async |tx| {
                reports.create(tx, &manager, &tasks).await
            })
            .await?;
            let made = reports.access(db, &manager, tasks_id).await?;
            client
                .execute(
                    "UPDATE base_report_exports SET report_id=$2, access=$3 WHERE id=$1",
                    &[export, &tasks_id, &made],
                )
                .await?;
            let same = reports.access(db, &manager, tasks_id).await?;
            let unchanged = reports.exported(db, &manager, *export).await;
            client.execute("UPDATE principal_capabilities SET reach='own' WHERE tenant_id=$1 AND user_id=$2 AND capability=$3", &[&manager.tenant(), &manager.user(), &grid::reference::TASKS]).await?;
            let now = reports.access(db, &manager, tasks_id).await?;
            let narrowed = reports.exported(db, &manager, *export).await;
            client.execute("DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3", &[&manager.tenant(), &manager.user(), &grid::reference::TASKS]).await?;
            checks.check(
                "an unchanged reach keeps the key a file or a dashboard drawing is reused under",
                made == same,
                format!("{made} -> {same}"),
            );
            checks.check(
                "narrowing reach changes what its requester may see",
                made != now && now.contains(":reach:reference_tasks=own"),
                format!("{made} -> {now}"),
            );
            checks.check(
                "a file made under reach all is refused after reach narrows to own",
                !matches!(&unchanged, Err(ReportError::Refused(_)))
                    && matches!(&narrowed, Err(ReportError::Refused(m)) if m.contains("What you may see of this report has changed")),
                format!(
                    "before {:?}, after {:?}",
                    unchanged.map(|f| f.rows).map_err(|e| e.to_string()),
                    narrowed.map(|f| f.rows).map_err(|e| e.to_string())
                ),
            );
            // Fewer workplaces retire it too: the teams a reader sees follow
            // the companies they work in.
            client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'teams.view',true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true", &[&manager.tenant(), &manager.user()]).await?;
            client
                .execute(
                    "UPDATE users SET all_desks=true WHERE tenant_id=$1 AND id=$2",
                    &[&manager.tenant(), &manager.user()],
                )
                .await?;
            let crews = Draft {
                name: "Every team".into(),
                description: String::new(),
                record_type: "teams".into(),
                kind: Kind::Rows,
                definition: Definition {
                    columns: vec!["name".into()],
                    ..Definition::default()
                },
            };
            let crews_id = write(&boundary, &manager, "reports.create", async |tx| {
                reports.create(tx, &manager, &crews).await
            })
            .await?;
            let made = reports.access(db, &manager, crews_id).await?;
            client
                .execute(
                    "UPDATE base_report_exports SET report_id=$2, access=$3 WHERE id=$1",
                    &[export, &crews_id, &made],
                )
                .await?;
            let same = reports.access(db, &manager, crews_id).await?;
            let unchanged = reports.exported(db, &manager, *export).await;
            client
                .execute(
                    "UPDATE users SET all_desks=false WHERE tenant_id=$1 AND id=$2",
                    &[&manager.tenant(), &manager.user()],
                )
                .await?;
            let now = reports.access(db, &manager, crews_id).await?;
            let fewer = reports.exported(db, &manager, *export).await;
            client.execute("DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='teams.view'", &[&manager.tenant(), &manager.user()]).await?;
            checks.check(
                "turning off All desks changes what its requester may see",
                made == same && made != now && now.contains(":workplaces:"),
                format!("{made} -> {now}"),
            );
            checks.check(
                "a file made with All desks is refused after it is turned off",
                !matches!(&unchanged, Err(ReportError::Refused(_)))
                    && matches!(&fewer, Err(ReportError::Refused(m)) if m.contains("changed")),
                format!(
                    "before {:?}, after {:?}",
                    unchanged.map(|f| f.rows).map_err(|e| e.to_string()),
                    fewer.map(|f| f.rows).map_err(|e| e.to_string())
                ),
            );
            // One person's waiting exports are few (#551): the default is
            // three, and the next is refused with a sentence to wait.
            let already: i64 = client.query_one("SELECT count(*) FROM base_report_exports WHERE tenant_id=1 AND requester_id=1 AND state='queued'", &[]).await?.get(0);
            let mut waiting: Vec<i64> = Vec::new();
            let mut refused = None;
            for _ in 0..10 {
                let asked = write(&boundary, &manager, "reports.prepare_export", async |tx| {
                    reports
                        .prepare_export(tx, &manager, rows_id, &BTreeMap::new(), Format::Csv)
                        .await
                })
                .await;
                match asked {
                    Ok(id) => waiting.push(id),
                    Err(error) => {
                        refused = Some(error);
                        break;
                    }
                }
            }
            checks.check(
                "a person's exports past the waiting limit are refused with a sentence to wait",
                waiting.len() as i64 == (3 - already).max(0)
                    && matches!(&refused, Some(ReportError::Refused(m)) if m.contains("Wait for one")),
                format!(
                    "{already} waiting before, {} accepted, then {:?}",
                    waiting.len(),
                    refused.map(|e| e.to_string())
                ),
            );
            client.execute("UPDATE base_queue_jobs SET state='cancelled', cancelled_at=now(), failure_code='walkthrough' WHERE id IN (SELECT job_id FROM base_report_exports WHERE id=ANY($1))", &[&waiting]).await?;
            client.execute("UPDATE base_report_exports SET state='failed', message='walkthrough', finished_at=now() WHERE id=ANY($1)", &[&waiting]).await?;
        }
        Err(ReportError::Refused(message)) => checks.check(
            "an account with no current workplace is told how to prepare an export",
            message.contains("workplace") && message.contains("desk"),
            message.clone(),
        ),
        Err(error) => checks.check("a prepared export is accepted", false, error.to_string()),
    }
    let refused = write(&boundary, &viewer, "reports.subscribe", async |tx| {
        reports.subscribe(tx, &viewer, rows_id, &plan).await
    })
    .await;
    checks.check(
        "a reader without reports.schedule cannot subscribe",
        matches!(refused, Err(ReportError::Forbidden)),
        format!("{refused:?}").chars().take(60).collect::<String>(),
    );
    let held = reports.subscriptions(db, &manager, rows_id).await?;
    let next = held
        .first()
        .map(|s| s.next_run_at.clone())
        .unwrap_or_default();
    let weekday: Option<f64> = client.query_one("SELECT extract(isodow FROM next_run_at AT TIME ZONE timezone)::float8 FROM base_report_subscriptions WHERE id=$1", &[&subscription]).await?.get(0);
    checks.check(
        "a weekly schedule next runs on its weekday, in the future",
        held.len() == 1 && weekday == Some(1.0) && next.as_str() > "2000",
        format!("next {next}, weekday {weekday:?}"),
    );
    write(
        &boundary,
        &manager,
        "reports.pause_subscription",
        async |tx| reports.pause(tx, &manager, subscription, 1, true).await,
    )
    .await?;
    let held = reports.subscriptions(db, &manager, rows_id).await?;
    checks.check(
        "pausing holds the schedule",
        held.first().is_some_and(|s| s.paused && s.version == 2),
        format!("{:?}", held.first().map(|s| (s.paused, s.version))),
    );
    let stale = write(&boundary, &manager, "reports.unsubscribe", async |tx| {
        reports.unsubscribe(tx, &manager, subscription, 1).await
    })
    .await;
    checks.check(
        "a stale schedule version is refused",
        matches!(stale, Err(ReportError::Conflict)),
        format!("{stale:?}"),
    );
    write(&boundary, &manager, "reports.unsubscribe", async |tx| {
        reports.unsubscribe(tx, &manager, subscription, 2).await
    })
    .await?;
    checks.check(
        "unsubscribing removes it",
        reports
            .subscriptions(db, &manager, rows_id)
            .await?
            .is_empty(),
        "",
    );
    // CC people (#556): the offer is each page of holders proved staff in
    // one read, and a subscription proves only the people it names.
    let offered = reports.share_people(db, &manager).await?;
    checks.check(
        "the people offered are staff of the tenant who can run reports",
        offered.iter().any(|(id, _)| *id == 2) && offered.iter().all(|(id, _)| *id != 5),
        format!(
            "{:?}",
            offered.iter().map(|(id, _)| *id).collect::<Vec<_>>()
        ),
    );
    let mut cc = plan.clone();
    cc.people = vec![2];
    let named = write(&boundary, &manager, "reports.subscribe", async |tx| {
        reports.subscribe(tx, &manager, rows_id, &cc).await
    })
    .await;
    let mut stranger = plan.clone();
    stranger.people = vec![2, 999_999];
    let unknown = write(&boundary, &manager, "reports.subscribe", async |tx| {
        reports.subscribe(tx, &manager, rows_id, &stranger).await
    })
    .await;
    checks.check(
        "a named person who can run reports is accepted, one who cannot refuses the schedule",
        named.is_ok()
            && matches!(&unknown, Err(ReportError::Invalid(fields)) if fields.contains_key("people")),
        format!(
            "{:?}, {:?}",
            named.as_ref().map_err(ToString::to_string),
            unknown.as_ref().map_err(ToString::to_string)
        ),
    );
    if let Ok(subscription) = named {
        write(&boundary, &manager, "reports.unsubscribe", async |tx| {
            reports.unsubscribe(tx, &manager, subscription, 1).await
        })
        .await?;
    }

    println!("== Totals over every column once, wider than one Grid read, and agent date drills (review of #172)");
    let mut doubled = totals.clone();
    doubled.definition.columns = vec!["name".into(), "quantity".into(), "quantity".into()];
    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &doubled).await
    })
    .await;
    checks.check(
        "a column listed twice is refused when saved",
        matches!(&refused, Err(ReportError::Invalid(fields)) if fields.contains_key("definition.columns")),
        format!("{refused:?}").chars().take(80).collect::<String>(),
    );
    let numbers = [
        "quantity",
        "reorder_level",
        "unit_cost",
        "movements:count",
        "movements.delta:sum",
        "movements.delta:min",
        "movements.delta:max",
        "movements.delta:avg",
        "group.id",
    ];
    let mut wide = totals.clone();
    wide.name = "Nine totals".into();
    wide.definition.columns = std::iter::once("name")
        .chain(numbers)
        .map(String::from)
        .collect();
    let wide_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &wide).await
    })
    .await?;
    let run = reports
        .run(db, &manager, wide_id, &RunInput::default())
        .await?;
    let want: (f64, f64) = {
        let row = client
            .query_one(
                "SELECT sum(quantity)::float8, (SELECT sum(delta) FROM base_grid_ref_movements WHERE tenant_id=1)::float8 FROM base_grid_ref_items WHERE tenant_id=1",
                &[],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    let got = match &run.result {
        RunResult::Rows {
            columns, totals, ..
        } => totals
            .as_ref()
            .filter(|t| t.len() == columns.len() && columns.len() == 10)
            .map(|t| (number(&t[1]), number(&t[5]))),
        _ => None,
    };
    checks.check(
        "nine number columns total in one line, each under its own column",
        got == Some((format!("{:.2}", want.0), format!("{:.2}", want.1))),
        format!("{got:?} against {want:?}"),
    );
    let by_month = Draft {
        name: "Movements by month".into(),
        description: String::new(),
        record_type: "reference_movements".into(),
        kind: Kind::Summary,
        definition: Definition {
            groupings: vec![GroupingDef {
                column: "recorded_at".into(),
                bucket: Some("month".into()),
            }],
            ..Definition::default()
        },
    };
    let month_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &by_month).await
    })
    .await?;
    let first: String = client
        .query_one(
            "SELECT to_char(date_trunc('month', min(recorded_at) AT TIME ZONE 'UTC'), 'YYYY-MM-DD') FROM base_grid_ref_movements WHERE tenant_id=1",
            &[],
        )
        .await?
        .get(0);
    let last = {
        let day: jiff::civil::Date = first.parse()?;
        day.last_of_month().to_string()
    };
    let page_drill = RunInput {
        drill: vec![filter(
            "recorded_at",
            "range",
            json!({"min": first, "max": last}),
            false,
        )],
        as_rows: true,
        ..RunInput::default()
    };
    let page_total = match reports
        .run(db, &manager, month_id, &page_drill)
        .await?
        .result
    {
        RunResult::Rows { total, .. } => total,
        _ => -1,
    };
    let registry = app
        .services
        .get::<bilibi_base::agent_api::Registry>("base/agent_api.registry")?;
    let agent = registry
        .read(db,
            &manager,
            "base.reports.run",
            &json!({"id": month_id, "as_rows": true, "drill": [{"column": "recorded_at", "test": "range", "min": first, "max": last}]}),
        )
        .await;
    let agent_total = agent
        .as_ref()
        .ok()
        .and_then(|v| {
            v.pointer("/data/result/total")
                .or_else(|| v.pointer("/result/total"))
        })
        .and_then(Value::as_i64);
    checks.check(
        "an agent drills into a month as the page does",
        page_total > 0 && agent_total == Some(page_total),
        format!(
            "agent {agent_total:?}, page {page_total} ({:?})",
            agent.as_ref().err()
        ),
    );

    println!("== Drill-downs in the file, and search past 500 reports (review of #168)");
    let drill = vec![filter("category", "equals", json!("tools"), false)];
    let drilled = reports
        .export(
            db,
            &manager,
            rows_id,
            &RunInput {
                drill: drill.clone(),
                ..RunInput::default()
            },
            Format::Csv,
        )
        .await?;
    let tools: i64 = client
        .query_one(
            "SELECT count(*) FROM base_grid_ref_items WHERE tenant_id=1 AND category='tools'",
            &[],
        )
        .await?
        .get(0);
    checks.check(
        "a drilled CSV holds only the drilled rows",
        drilled.rows == tools as usize && tools < 12,
        format!("{} rows, {tools} in SQL", drilled.rows),
    );
    // 500 earlier-sorting reports, written directly as filler, then one the
    // author saves: it must still be found by search and by paging.
    client
        .execute(
            "INSERT INTO base_reports (tenant_id, owner_id, name, record_type, kind, definition) SELECT tenant_id, owner_id, 'A filler ' || lpad(n::text, 3, '0'), record_type, kind, definition FROM base_reports, generate_series(1, 500) n WHERE id=$1",
            &[&rows_id],
        )
        .await?;
    let late = Draft {
        name: "Zz late report".into(),
        ..rows.clone()
    };
    let late_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &late).await
    })
    .await?;
    let (found, matched) = reports.page(db, &manager, "ZZ LATE", None, 0, 25).await?;
    checks.check(
        "search finds a report after the first 500, in any case",
        matched == 1 && found.first().is_some_and(|r| r.id == late_id),
        format!("{matched} match(es)"),
    );
    let (_, all) = reports.page(db, &manager, "", None, 0, 25).await?;
    let (last, _) = reports.page(db, &manager, "", None, all - 1, 25).await?;
    checks.check(
        "and the last page of all reports holds it",
        all > 500 && last.first().is_some_and(|r| r.id == late_id),
        format!("{all} report(s)"),
    );
    // Agents page the same list: the page envelope's total reaches the last.
    let first = agents
        .read(
            db,
            &manager,
            "base.reports.list",
            &json!({"page_size": 100}),
        )
        .await?;
    let total = first["meta"]["page"]["total"].as_u64().unwrap_or(0);
    let pages = total.div_ceil(100);
    let last = agents
        .read(
            db,
            &manager,
            "base.reports.list",
            &json!({"page": pages, "page_size": 100}),
        )
        .await?;
    checks.check(
        "an agent pages past 500 reports to the last, which holds it",
        first["result"].as_array().map_or(0, Vec::len) == 100
            && total == all
            && last["result"]
                .as_array()
                .and_then(|r| r.last())
                .is_some_and(|r| r["id"] == json!(late_id)),
        format!("{total} report(s), {pages} page(s)"),
    );
    let found = agents
        .read(
            db,
            &manager,
            "base.reports.list",
            &json!({"search": "zz late"}),
        )
        .await?;
    checks.check(
        "and finds it by search",
        found["meta"]["page"]["total"] == json!(1) && found["result"][0]["id"] == json!(late_id),
        found["meta"]["page"].to_string(),
    );
    let oversized = agents
        .read(
            db,
            &manager,
            "base.reports.list",
            &json!({"page_size": 101}),
        )
        .await;
    checks.check(
        "a page larger than 100 is refused",
        oversized.is_err(),
        format!("{:?}", oversized.err()),
    );
    client
        .execute(
            "DELETE FROM base_reports WHERE tenant_id=1 AND (name LIKE 'A filler %' OR id=$1)",
            &[&late_id],
        )
        .await?;

    println!("== Read bounds: interactive and background");
    let heavy = Draft {
        name: "Heavy".into(),
        description: String::new(),
        record_type: "r1_heavy".into(),
        kind: Kind::Summary,
        definition: Definition {
            groupings: vec![GroupingDef {
                column: "id".into(),
                bucket: None,
            }],
            ..Definition::default()
        },
    };
    let heavy_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &heavy).await
    })
    .await?;
    let refused = reports
        .run(db, &manager, heavy_id, &RunInput::default())
        .await;
    checks.check(
        "a cost refusal names the limit without promising a prepared export",
        matches!(&refused, Err(ReportError::TooHeavy(_)))
            && refused.as_ref().err().is_some_and(|e| {
                e.to_string().contains("reading limit") && !e.to_string().contains("Prepare")
            }),
        refused
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect::<String>(),
    );
    let background = RunInput {
        background: true,
        ..RunInput::default()
    };
    let run = reports.run(db, &manager, heavy_id, &background).await;
    checks.check(
        "the same report runs under the larger background bounds",
        run.is_ok(),
        format!("{:?}", run.as_ref().err()),
    );
    // The Rows projection reads under the same bounds as its keys (review
    // of #175).
    let rows_of = |record_type: &str, column: &str| Draft {
        name: format!("Rows of {record_type}"),
        description: String::new(),
        record_type: record_type.into(),
        kind: Kind::Rows,
        definition: Definition {
            columns: vec![column.into()],
            ..Definition::default()
        },
    };
    for (record_type, column, what) in [
        ("r1_heavy", "id", "a heavy-estimate list"),
        ("r1_slow", "slow", "a list with a 2.5 s value"),
    ] {
        let draft = rows_of(record_type, column);
        let id = write(&boundary, &manager, "reports.create", async |tx| {
            reports.create(tx, &manager, &draft).await
        })
        .await?;
        let refused = reports.run(db, &manager, id, &RunInput::default()).await;
        checks.check(
            &format!("{what} is refused under the interactive bounds"),
            matches!(&refused, Err(ReportError::TooHeavy(_))),
            format!("{:?}", refused.as_ref().err())
                .chars()
                .take(120)
                .collect::<String>(),
        );
        let started = std::time::Instant::now();
        let run = reports.run(db, &manager, id, &background).await;
        checks.check(
            &format!("{what} is read whole under the background bounds"),
            matches!(&run, Ok(r) if matches!(&r.result, RunResult::Rows { rows, .. } if rows.len() == 1)),
            format!("{:?} in {:?}", run.as_ref().err(), started.elapsed()),
        );
    }
    println!("== Sharing at a stale version, instants and full definitions (review 2 of #168)");
    let held = reports.get(db, &manager, rows_id).await?;
    write(&boundary, &manager, "reports.share", async |tx| {
        reports
            .share(tx, &manager, rows_id, held.version, false, &[])
            .await
    })
    .await?;
    let refused = write(&boundary, &manager, "reports.share", async |tx| {
        reports
            .share(tx, &manager, rows_id, held.version, true, &[])
            .await
    })
    .await;
    let after = reports.get(db, &manager, rows_id).await?;
    checks.check(
        "a share from an older form is refused, and the report stays private",
        matches!(refused, Err(ReportError::Conflict)) && !after.shared_with_everyone,
        format!("{refused:?}, everyone {}", after.shared_with_everyone),
    );
    let instant = "2025-01-01T00:00:00Z";
    let movements = Draft {
        name: "Movements since".into(),
        description: String::new(),
        record_type: "reference_movements".into(),
        kind: Kind::Rows,
        definition: Definition {
            columns: vec!["recorded_at".into(), "delta".into()],
            filters: vec![filter("recorded_at", "equals", json!(instant), true)],
            ..Definition::default()
        },
    };
    let since = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &movements).await
    })
    .await?;
    let saved = reports.get(db, &manager, since).await?;
    let described = Draft {
        description: "Every movement since the start of 2025.".into(),
        definition: saved.definition.clone(),
        ..movements.clone()
    };
    write(&boundary, &manager, "reports.update", async |tx| {
        reports
            .update(tx, &manager, since, saved.version, &described)
            .await
    })
    .await?;
    let kept = reports.get(db, &manager, since).await?;
    checks.check(
        "a timestamp default keeps its exact instant through an unrelated change",
        kept.definition.filters[0].value == json!(instant),
        kept.definition.filters[0].value.to_string(),
    );
    let full = Draft {
        name: "Sixteen filters".into(),
        definition: Definition {
            filters: (0..16)
                .map(|i| {
                    filter(
                        "quantity",
                        "range",
                        json!({"min": i, "max": null}),
                        i % 2 == 0,
                    )
                })
                .collect(),
            ..summary_draft("", vec![]).definition
        },
        ..summary_draft("Sixteen filters", vec![])
    };
    let full_id = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &full).await
    })
    .await?;
    let full_run = reports
        .run(db, &manager, full_id, &RunInput::default())
        .await;
    checks.check(
        "a definition at the filter bound saves and runs",
        reports
            .get(db, &manager, full_id)
            .await?
            .definition
            .filters
            .len()
            == 16
            && full_run.is_ok(),
        format!("{:?}", full_run.err()),
    );
    client
        .execute(
            "DELETE FROM base_reports WHERE tenant_id=1 AND id = ANY($1)",
            &[&vec![since, full_id]],
        )
        .await?;

    println!("== Deleting");
    let refused = write(&boundary, &viewer, "reports.delete", async |tx| {
        reports.delete(tx, &viewer, id, 3).await
    })
    .await;
    checks.check(
        "the viewer cannot delete it",
        matches!(refused, Err(ReportError::Forbidden | ReportError::NotOwner)),
        format!("{refused:?}"),
    );
    let current = reports.get(db, &manager, id).await?;
    let manager_delete = manager
        .clone()
        .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(&current.name));
    write(&boundary, &manager_delete, "reports.delete", async |tx| {
        reports.delete(tx, &manager_delete, id, 3).await
    })
    .await?;
    let shares: i64 = client
        .query_one(
            "SELECT count(*) FROM base_report_shares WHERE report_id=$1",
            &[&id],
        )
        .await?
        .get(0);
    let gone = reports.get(db, &viewer, id).await;
    checks.check(
        "deleted, its shares go with it",
        shares == 0 && matches!(gone, Err(ReportError::NotFound)),
        format!("{shares} share(s)"),
    );

    println!("== Oversight probe audit");
    client
        .execute(
            "UPDATE tenants SET parent_id=$1 WHERE id=$2",
            &[&1_i64, &2_i64],
        )
        .await?;
    let consent = json!({"reference_items":{"level":"rows","withheld":[],"personal":[]}});
    client
        .execute(
            "INSERT INTO base_tenancy_oversight(tenant_id,parent_id,active,tables) VALUES($1,$2,true,$3)
             ON CONFLICT(tenant_id) DO UPDATE SET parent_id=EXCLUDED.parent_id,active=true,tables=EXCLUDED.tables",
            &[&2_i64, &1_i64, &consent],
        )
        .await?;
    client.batch_execute(
        "INSERT INTO tenants(id,name,parent_id) SELECT n,'Timing child',1 FROM generate_series(10001,10008) n;
         INSERT INTO base_tenancy_oversight(tenant_id,parent_id,active,tables)
           SELECT n,1,true,'{\"reference_items\":{\"level\":\"rows\",\"withheld\":[],\"personal\":[]}}'::jsonb FROM generate_series(10001,10008) n;
         CREATE FUNCTION r1_delay_oversight_child() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN IF NEW.event = 'tenancy.oversight.read' AND NEW.tenant_id BETWEEN 10001 AND 10008 THEN PERFORM pg_sleep(0.3); END IF; RETURN NEW; END $$;
         CREATE TRIGGER r1_delay_oversight_child BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION r1_delay_oversight_child();"
    ).await?;
    let oversight = app
        .services
        .get::<grid::OversightQueries>(grid::OVERSIGHT_QUERIES)?;
    let proof = oversight.prove(db, &manager).await?;
    let started = std::time::Instant::now();
    let timed_children = oversight
        .read(
            db,
            &proof,
            "reference_items",
            &grid::OversightSpec::Summary(grid::SummarySpec {
                filters: vec![],
                groupings: vec![],
                measures: vec![],
                min_count: None,
                timezone: "UTC".into(),
                max_groups: 1,
                bounds: grid::Bounds::default(),
            }),
        )
        .await;
    let elapsed = started.elapsed();
    client.batch_execute("DROP TRIGGER r1_delay_oversight_child ON base_audit_actions; DROP FUNCTION r1_delay_oversight_child(); DELETE FROM base_tenancy_oversight WHERE tenant_id BETWEEN 10001 AND 10008;").await?;
    // Under 2.1s is two overlapped waves of the 0.3s sleep (concurrency 4).
    // Eight in a row is 2.4s before the queries. CI runs this walkthrough in
    // its own job so a long neighbour cannot queue the sleeps; the bound stays
    // 2.1s. docs/runtime-parity.md, "The reports timing proof runs alone".
    checks.check(
        "eight delayed oversight children finish concurrently",
        elapsed < Duration::from_millis(2100)
            && timed_children.as_ref().is_ok_and(|result| {
                result
                    .children
                    .iter()
                    .filter(|child| {
                        (10001..=10008).contains(&child.tenant) && child.outcome == "ok"
                    })
                    .count()
                    == 8
            }),
        format!("{elapsed:?}: {timed_children:?}"),
    );
    let mut oversight_summary = summary_draft("Oversight check", vec![]);
    oversight_summary.definition.oversight = true;
    let oversight_rows = Draft {
        name: "Rolled-back oversight report".into(),
        kind: Kind::Rows,
        definition: Definition {
            oversight: true,
            columns: vec!["name".into()],
            ..Definition::default()
        },
        ..oversight_summary.clone()
    };
    let single_pool = bilibi_database_pool::pool_with(
        reports_url.as_str(),
        bilibi_database_pool::PoolLimits {
            size: 4,
            wait: Duration::from_secs(5),
            independent: 1,
        },
    )?;
    let single_oversight = grid::OversightQueries::new(
        app.services.get("base/settings.store")?,
        app.services.get(bilibi_tenancy::OVERSIGHT)?,
        Arc::new(single_pool.independent()),
    );
    let (ready, held) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let independent = single_pool.independent();
    let holder = tokio::spawn(async move {
        let audit = independent.open("the walkthrough fills the independent audit pool");
        let acquired = audit.get().await.is_ok();
        let _ = ready.send(acquired);
        let _ = released.await;
    });
    assert!(held.await.unwrap_or(false));
    let saturated = {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        let spec = grid::OversightSpec::Summary(grid::SummarySpec {
            filters: vec![],
            groupings: vec![],
            measures: vec![],
            min_count: None,
            timezone: "UTC".into(),
            max_groups: 1,
            bounds: grid::Bounds::default(),
        });
        let result = tokio::time::timeout(
            Duration::from_millis(750),
            single_oversight.probe_on(&tx, &manager, "reference_items", &spec),
        )
        .await;
        tx.rollback().await?;
        result
    };
    let _ = release.send(());
    holder.await.map_err(|_| bilibi_database::Error::Internal)?;
    checks.check(
        "a saturated independent pool refuses an oversight probe promptly",
        matches!(saturated, Ok(Err(_))),
        format!("{saturated:?}"),
    );
    let audit_counts = async || -> Result<(i64, i64), tokio_postgres::Error> {
        let counts = client
            .query_one(
                "SELECT count(*) FILTER (WHERE tenant_id=$1 AND event='tenancy.oversight.query'),
                        count(*) FILTER (WHERE tenant_id=$2 AND event='tenancy.oversight.read')
                 FROM base_audit_actions WHERE tenant_id IN ($1,$2) AND
                 payload->>'table'='reference_items' AND payload->>'row_count'='1'",
                &[&1_i64, &2_i64],
            )
            .await?;
        Ok((counts.get(0), counts.get(1)))
    };
    let before = audit_counts().await?;
    reports.check(db, &manager, &oversight_summary).await?;
    let checked = audit_counts().await?;
    checks.check(
        "a standalone oversight check records both audits",
        checked == (before.0 + 1, before.1 + 1),
        format!("parent and child audit counts: {before:?} to {checked:?}"),
    );

    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &oversight_rows).await?;
        let invalid = Draft {
            name: String::new(),
            ..oversight_rows.clone()
        };
        reports.create(tx, &manager, &invalid).await
    })
    .await;
    let saved: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_reports WHERE tenant_id=$1 AND name=$2)",
            &[&1_i64, &oversight_rows.name],
        )
        .await?
        .get(0);
    let audited = audit_counts().await?;
    checks.check(
        "both oversight audits survive a later step rolling back the report",
        matches!(refused, Err(ReportError::Invalid(ref errors)) if errors.contains_key("name"))
            && !saved
            && audited == (checked.0 + 1, checked.1 + 1),
        format!("{refused:?}, report saved: {saved}, audit counts: {checked:?} to {audited:?}"),
    );

    let audit_watermark = async || -> Result<i64, tokio_postgres::Error> {
        Ok(client
            .query_one("SELECT coalesce(max(id),0) FROM base_audit_actions", &[])
            .await?
            .get(0))
    };
    let oversight_events =
        async |after: i64| -> Result<Vec<(i64, String, Value)>, tokio_postgres::Error> {
            Ok(client
            .query(
                "SELECT tenant_id,event,payload FROM base_audit_actions WHERE id>$1
                 AND tenant_id IN (1,2,3) AND event IN ('tenancy.oversight.query','tenancy.oversight.read')
                 AND payload->>'table'='reference_items' ORDER BY id",
                &[&after],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
        };
    let after = audit_watermark().await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let lock = blocker.transaction().await?;
    lock.batch_execute("LOCK TABLE base_grid_ref_items IN ACCESS EXCLUSIVE MODE")
        .await?;
    let refused = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &oversight_rows).await
    })
    .await;
    lock.rollback().await?;
    drop(blocker);
    let events = oversight_events(after).await?;
    checks.check(
        "a source lock timeout refuses the child and the parent evidence survives rollback",
        matches!(refused, Err(ReportError::Invalid(ref errors)) if errors.contains_key("definition"))
            && matches!(&events[..], [(1, event, parent)]
                if event == "tenancy.oversight.query"
                && parent["row_count"] == 0
                && parent["children"] == json!([{"tenant_id": 2, "outcome": "refused"}])),
        format!("{refused:?}, oversight evidence: {events:?}"),
    );

    let after = audit_watermark().await?;
    client
        .batch_execute(
            "ALTER TABLE base_grid_ref_items RENAME TO r1_probe_items;
             CREATE VIEW base_grid_ref_items AS SELECT * FROM r1_probe_items
                 WHERE set_config('r1.probe_read', 'done', true) = 'done';
             CREATE FUNCTION r1_delay_probe_recheck() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF current_setting('r1.probe_read', true) = 'done' THEN
                     PERFORM pg_sleep(3);
                 END IF;
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER r1_delay_probe_recheck BEFORE INSERT ON authz_decision_log
                 FOR EACH ROW WHEN (NEW.capability = 'tenancy.oversight.view')
                 EXECUTE FUNCTION r1_delay_probe_recheck()",
        )
        .await?;
    let refused = reports.check(db, &manager, &oversight_summary).await;
    client
        .batch_execute(
            "DROP TRIGGER r1_delay_probe_recheck ON authz_decision_log;
             DROP FUNCTION r1_delay_probe_recheck();
             DROP VIEW base_grid_ref_items;
             ALTER TABLE r1_probe_items RENAME TO base_grid_ref_items",
        )
        .await?;
    let events = oversight_events(after).await?;
    checks.check(
        "a policy recheck timeout after a child read cannot validate an oversight draft",
        matches!(refused, Err(ReportError::Invalid(ref errors)) if errors.contains_key("definition"))
            && matches!(&events[..], [(1, event, parent)]
                if event == "tenancy.oversight.query"
                && parent["row_count"] == 0
                && parent["children"] == json!([{"tenant_id": 2, "outcome": "timed_out"}])),
        format!("{refused:?}, oversight evidence: {events:?}"),
    );

    let after = audit_watermark().await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let lock = blocker.transaction().await?;
    lock.query_one(
        "SELECT 1 FROM base_audit_chain_heads WHERE chain='actions' AND tenant_id=$1 FOR UPDATE",
        &[&2_i64],
    )
    .await?;
    let refused = reports.check(db, &manager, &oversight_rows).await;
    let events = oversight_events(after).await?;
    checks.check(
        "a child audit timeout alone cannot validate an oversight draft",
        matches!(refused, Err(ReportError::Invalid(ref errors)) if errors.contains_key("definition"))
            && matches!(&events[..], [(1, event, parent)]
                if event == "tenancy.oversight.query"
                && parent["row_count"] == 0
                && parent["children"] == json!([{"tenant_id": 2, "outcome": "timed_out"}])),
        format!("{refused:?}, oversight evidence: {events:?}"),
    );

    let budget_key = "tenancy.oversight.total_timeout_ms";
    client
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
             VALUES($1,0,'global',0,'1000',false)
             ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&budget_key],
        )
        .await?;
    let timed = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        reports.check(db, &manager, &oversight_rows),
    )
    .await;
    lock.rollback().await?;
    drop(blocker);
    reports.check(db, &manager, &oversight_rows).await?;
    let after_retry = audit_counts().await?;
    checks.check(
        "a blocked audit times out without writing late and the next check can audit",
        matches!(timed, Ok(Err(ReportError::TooHeavy(_))))
            && after_retry == (audited.0 + 1, audited.1 + 1),
        format!("{timed:?}, parent and child audit counts: {audited:?} to {after_retry:?}"),
    );

    client
        .execute(
            "INSERT INTO tenants(id,name,parent_id) VALUES($1,'Deadline child',$2)",
            &[&3_i64, &1_i64],
        )
        .await?;
    client
        .execute(
            "INSERT INTO base_tenancy_oversight(tenant_id,parent_id,active,tables) VALUES($1,$2,true,$3)",
            &[&3_i64, &1_i64, &consent],
        )
        .await?;
    client
        .batch_execute(
            "INSERT INTO base_grid_ref_groups(id,tenant_id,name,region) VALUES (9305,3,'Deadline group','west');
             INSERT INTO base_grid_ref_items(id,tenant_id,group_id,name,category,quantity,unit_cost)
             VALUES (9324,3,9305,'Deadline item','parts',1,1)",
        )
        .await?;
    reports.check(db, &manager, &oversight_rows).await?;
    let after = audit_watermark().await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let lock = blocker.transaction().await?;
    lock.query_one(
        "SELECT 1 FROM base_audit_chain_heads WHERE chain='actions' AND tenant_id=$1 FOR UPDATE",
        &[&3_i64],
    )
    .await?;
    let timed = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        write(&boundary, &manager, "reports.create", async |tx| {
            reports.create(tx, &manager, &oversight_rows).await
        }),
    )
    .await;
    lock.rollback().await?;
    drop(blocker);
    let events = oversight_events(after).await?;
    checks.check(
        "the total deadline preserves the first child audit and the partial parent summary on rollback",
        matches!(timed, Ok(Err(ReportError::TooHeavy("oversight total time bound exceeded"))))
            && matches!(&events[..], [(2, child_event, child), (1, parent_event, parent)]
                if child_event == "tenancy.oversight.read" && child["row_count"] == 1
                && parent_event == "tenancy.oversight.query" && parent["row_count"] == 1
                && parent["children"] == json!([
                    {"tenant_id": 2, "outcome": "ok"},
                    {"tenant_id": 3, "outcome": "timed_out"}
                ])),
        format!("{timed:?}, oversight evidence: {events:?}"),
    );

    // The checks below need both children to finish, which a slow runner cannot
    // do in the deadline checks' budget. It stays under the 3s reply delay, so a
    // withheld COMMIT still times out.
    client
        .execute(
            "UPDATE base_settings SET value='2500'
             WHERE key=$1 AND tenant_id=0 AND scope_type='global' AND scope_id=0",
            &[&budget_key],
        )
        .await?;

    let after = audit_watermark().await?;
    commits_until_delay.store(2, Ordering::Relaxed);
    let pool_size = app.pool.status().max_size;
    app.pool.resize(1);
    let (uncertain, contender) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            write(&boundary, &manager, "reports.create", async |tx| {
                reports.create(tx, &manager, &oversight_rows).await
            }),
            async {
                while commits_until_delay.load(Ordering::Relaxed) != 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                // The waiting checkout is another request: its own unit in
                // its own task, taking the pool's only slot (ADR 38).
                let contender = {
                    let pool = app.pool.clone();
                    tokio::spawn(async move {
                        let unit = pool.open();
                        unit.get()
                            .await
                            .map(|_| ())
                            .map_err(bilibi_database::Error::from)?;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok::<_, bilibi_database::Error>(())
                    })
                };
                let summary_pending = oversight_events(after).await?.len() == 2;
                contender
                    .await
                    .map_err(|_| bilibi_database::Error::Internal)??;
                Ok::<_, bilibi_database::Error>(summary_pending)
            },
        )
    })
    .await?;
    app.pool.resize(pool_size);
    let summary_pending = contender?;
    let events = oversight_events(after).await?;
    let unknown_message =
        "The oversight audit commit could not be confirmed. Check the audit trail before retrying.";
    checks.check(
        "a child COMMIT with a withheld reply is summarized after a waiting checkout gets the slot",
        summary_pending
            && matches!(uncertain, Err(ReportError::Refused(ref why)) if why == unknown_message)
            && matches!(&events[..], [(2, first_event, first), (3, second_event, second), (1, parent_event, parent)]
                if first_event == "tenancy.oversight.read" && first["row_count"] == 1
                && second_event == "tenancy.oversight.read" && second["row_count"] == 1
                && parent_event == "tenancy.oversight.query" && parent["row_count"] == 1
                && parent["children"] == json!([
                    {"tenant_id": 2, "outcome": "ok"},
                    {"tenant_id": 3, "outcome": "outcome unknown"}
                ])),
        format!("{uncertain:?}, oversight evidence: {events:?}"),
    );

    let after = audit_watermark().await?;
    commits_until_delay.store(3, Ordering::Relaxed);
    let uncertain = tokio::time::timeout(
        Duration::from_secs(4),
        reports.check(db, &manager, &oversight_rows),
    )
    .await?
    .map_err(bilibi_agent_api::Error::from);
    let events = oversight_events(after).await?;
    checks.check(
        "a parent COMMIT with a withheld reply gives agent callers the uncertainty message",
        matches!(uncertain, Err(bilibi_agent_api::Error::InvalidInput(ref fields))
            if fields.get("report").is_some_and(|messages| messages.as_slice() == [unknown_message]))
            && matches!(&events[..], [(2, first_event, _), (3, second_event, _), (1, parent_event, parent)]
                if first_event == "tenancy.oversight.read" && second_event == "tenancy.oversight.read"
                && parent_event == "tenancy.oversight.query" && parent["row_count"] == 2
                && parent["children"] == json!([
                    {"tenant_id": 2, "outcome": "ok"},
                    {"tenant_id": 3, "outcome": "ok"}
                ])),
        format!("{uncertain:?}, oversight evidence: {events:?}"),
    );
    let after = audit_watermark().await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let lock = blocker.transaction().await?;
    lock.query_one(
        "SELECT 1 FROM base_audit_chain_heads WHERE chain='actions' AND tenant_id=$1 FOR UPDATE",
        &[&1_i64],
    )
    .await?;
    commits_until_delay.store(2, Ordering::Relaxed);
    let failed = tokio::time::timeout(
        Duration::from_secs(10),
        write(&boundary, &manager, "reports.create", async |tx| {
            reports.create(tx, &manager, &oversight_rows).await
        }),
    )
    .await?;
    lock.rollback().await?;
    drop(blocker);
    let events = oversight_events(after).await?;
    checks.check(
        "a blocked parent summary reports its failure alongside the uncertain child commit",
        matches!(failed, Err(ReportError::Refused(ref message))
            if message.contains(unknown_message) && message.contains("oversight summary audit timed out"))
            && matches!(&events[..], [(2, first, _), (3, second, _)]
                if first == "tenancy.oversight.read" && second == "tenancy.oversight.read"),
        format!("{failed:?}, oversight evidence: {events:?}"),
    );

    let after = audit_watermark().await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let lock = blocker.transaction().await?;
    lock.query_one(
        "SELECT 1 FROM base_audit_chain_heads WHERE chain='actions' AND tenant_id=$1 FOR UPDATE",
        &[&2_i64],
    )
    .await?;
    // Each child's audit commits on the independent pool (ADR 38): its one
    // connection carries the short lock timeout, so the blocked audit is
    // refused at once instead of waiting out the child's time.
    let independent_size = app.pool.independent_status().max_size;
    app.pool.resize_independent(1);
    let audit_session = async |sql: &'static str| {
        let audit = app
            .pool
            .independent()
            .open("the walkthrough sets the audit connection's lock timeout");
        audit.get().await?.batch_execute(sql).await?;
        Ok::<(), bilibi_database::Error>(())
    };
    audit_session("SET lock_timeout = '100ms'").await?;
    let recovered = write(&boundary, &manager, "reports.create", async |tx| {
        reports.create(tx, &manager, &oversight_rows).await?;
        Err::<(), _>(ReportError::NotFound)
    })
    .await;
    audit_session("RESET lock_timeout").await?;
    app.pool.resize_independent(independent_size);
    lock.rollback().await?;
    drop(blocker);
    let events = oversight_events(after).await?;
    checks.check(
        "a recovered audit lock refusal leaves later children eligible",
        matches!(recovered, Err(ReportError::NotFound))
            && matches!(&events[..], [(3, child, _), (1, event, parent)]
            if child == "tenancy.oversight.read" && event == "tenancy.oversight.query"
            && parent["row_count"] == 1 && parent["children"] == json!([
                {"tenant_id": 2, "outcome": "refused"},
                {"tenant_id": 3, "outcome": "ok"}
            ])),
        format!("{recovered:?}, oversight evidence: {events:?}"),
    );
    let after = audit_watermark().await?;
    seals_until_disconnect.store(3, Ordering::Relaxed);
    let recovered = tokio::time::timeout(
        Duration::from_secs(4),
        reports.check(db, &manager, &oversight_rows),
    )
    .await?;
    let events = oversight_events(after).await?;
    checks.check(
        "a disconnect while sealing the parent summary before COMMIT permits one replacement write",
        seals_until_disconnect.load(Ordering::Relaxed) == 0
            && recovered.is_ok()
            && matches!(&events[..], [(2, first, _), (3, second, _), (1, event, parent)]
            if first == "tenancy.oversight.read" && second == "tenancy.oversight.read"
            && event == "tenancy.oversight.query" && parent["row_count"] == 2
            && parent["children"] == json!([
                {"tenant_id": 2, "outcome": "ok"},
                {"tenant_id": 3, "outcome": "ok"}
            ])),
        format!("{recovered:?}, oversight evidence: {events:?}"),
    );
    client
        .execute(
            "DELETE FROM base_tenancy_oversight WHERE tenant_id=$1",
            &[&3_i64],
        )
        .await?;
    client
        .execute(
            "DELETE FROM base_settings WHERE key=$1 AND tenant_id=0 AND scope_type='global' AND scope_id=0",
            &[&budget_key],
        )
        .await?;

    client
        .batch_execute(
            "INSERT INTO base_grid_ref_items(id,tenant_id,group_id,name,category,quantity,unit_cost)
             SELECT 10000+n,2,9304,'Distinct item ' || n,'parts',1,1
             FROM generate_series(1,1000) n",
        )
        .await?;
    oversight_summary.definition.groupings[0].column = "name".into();
    let refused = reports.check(db, &manager, &oversight_summary).await;
    checks.check(
        "an oversight summary over the group limit cannot be saved",
        matches!(refused, Err(ReportError::Invalid(ref errors)) if errors.contains_key("definition")),
        format!("{refused:?}"),
    );

    client
        .execute(
            "DELETE FROM field_restrictions WHERE table_id='reference_items'",
            &[],
        )
        .await?;
    println!("{} check(s) failed", checks.failed);
    if checks.failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}
