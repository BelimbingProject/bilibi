//! Running-database proof of report subjects (#877): a report source declares
//! the record its rows are about (`TableDecl::subject`), and a saved report
//! then counts rows about records merged since under their survivor, and
//! gives a reader only the rows whose subject they may read (record reach on
//! the subject's own table). Cases about accounts stand in for a Domain's
//! records about its customers. Run on an empty disposable database; it
//! migrates, installs the walkthrough fixture, compares every answer with
//! plain SQL and exits non-zero when a check does not hold.
//!
//! BILIBI_REPORT_SUBJECTS=disposable cargo run -p bilibi-web --example report-subjects
use bilibi_authz::{
    grants::{CreatedRole, Grants},
    roles::NewRole,
    CapabilityDefinition, Reach, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_base::reports::{
    Definition, Draft, FilterDef, Format, GroupingDef, Kind, MeasureDef, ReportError, Reports,
    RunInput, RunResult,
};
use bilibi_database::{Db, MutationBoundary};
use bilibi_grid::{
    Bounds, Field, FieldType, GridContribution, LinkDecl, LinkKind, PageSpec, Source, TableDecl,
};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance};
use bilibi_records::{Access, RecordKind, RecordOwner, Records};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/report_subjects";
const ACCOUNT_LIST: &str = "reference.accounts.list";
const ACCOUNTS: &str = "reference.accounts.view";
const CASES: &str = "reference.cases.view";
const ACCOUNT: &str = "report-subjects.account";
const SURVIVOR: &str = "9223372036854775807";

inventory::submit! {
    Module {
        id: MODULE, layer: Layer::Extensions,
        dependencies: &["base/database", "base/grid", "base/records", "base/authz", "base/tenancy"],
        migrations: &[("extensions-report-subjects-001-cases",
            "CREATE TABLE report_subject_accounts (id bigint PRIMARY KEY, tenant_id bigint NOT NULL REFERENCES tenants(id), name text NOT NULL, owner_user_id bigint, removed boolean NOT NULL DEFAULT false); \
             CREATE TABLE report_subject_cases (id bigint PRIMARY KEY, tenant_id bigint NOT NULL REFERENCES tenants(id), title text NOT NULL, account_id bigint, minutes integer NOT NULL, opened_on date NOT NULL); \
             CREATE INDEX report_subject_cases_account_idx ON report_subject_cases(tenant_id, account_id);")],
        services: &[],
    }
}
// The manager reads every account; the viewer reads cases and runs reports,
// and reaches accounts only through the role the walkthrough gives them.
inventory::submit! { Contribution::new(VOCABULARY, MODULE, Provenance { module: MODULE, source: file!(), line: line!() }, &VocabularyContribution {
    domains: &["reference"], verbs: &["view", "list"],
    capabilities: &[CapabilityDefinition::tenant(ACCOUNT_LIST).with_reach(), CapabilityDefinition::tenant(ACCOUNTS).with_reach(), CapabilityDefinition::tenant(CASES)],
    roles: &[
        RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &[ACCOUNT_LIST, ACCOUNTS, CASES, "reports.view", "reports.author", "reports.share"] },
        RoleDefinition { code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false, capabilities: &[ACCOUNT_LIST, CASES, "reports.view", "reports.export"] },
    ],
    system_principals: &[],
}) }
static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[
        TableDecl::new(
            "report_subject_accounts",
            "Accounts",
            ACCOUNT_LIST,
            Source::tenant("SELECT id, name, owner_user_id FROM report_subject_accounts WHERE tenant_id = $1 AND NOT removed"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer),
                Field::new("name", "Name", FieldType::String),
                Field::new("owner_user_id", "Owner", FieldType::Integer),
            ],
        )
        .label_field("name")
        .owner("owner_user_id")
        .record_types(&[ACCOUNT]),
        TableDecl::new(
            "report_subject_cases",
            "Cases",
            CASES,
            Source::tenant("SELECT id, title, account_id, minutes, opened_on FROM report_subject_cases WHERE tenant_id = $1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer),
                Field::new("title", "Title", FieldType::String),
                Field::new("account_id", "Account", FieldType::Integer),
                Field::new("minutes", "Minutes", FieldType::Integer),
                Field::new("opened_on", "Opened", FieldType::Date),
            ],
        )
        .label_field("title")
        .time_field("opened_on")
        // Each case is about one account.
        .subject("account_id", ACCOUNT),
        TableDecl::new(
            "report_subject_text_cases",
            "Cases with text account IDs",
            CASES,
            Source::tenant("SELECT id, title, CASE WHEN account_id = 2 THEN '0002' ELSE account_id::text END AS account_id, minutes, opened_on FROM report_subject_cases WHERE tenant_id = $1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer),
                Field::new("title", "Title", FieldType::String),
                Field::new("account_id", "Account", FieldType::String),
                Field::new("minutes", "Minutes", FieldType::Integer),
                Field::new("opened_on", "Opened", FieldType::Date),
            ],
        )
        .label_field("title")
        .subject("account_id", ACCOUNT),
        TableDecl::new(
            "report_subject_events", "Events", CASES,
            Source::tenant("SELECT id, opened_on FROM report_subject_cases WHERE tenant_id = $1"),
            "id",
            &[Field::new("id", "ID", FieldType::Integer),
              Field::new("opened_on", "Opened", FieldType::Date)],
        ),
        TableDecl::new(
            "report_subject_details", "Account details", CASES,
            Source::tenant("SELECT DISTINCT account_id AS id, account_id, account_id::text AS title FROM report_subject_cases WHERE tenant_id = $1 AND account_id IS NOT NULL"),
            "id",
            &[Field::new("id", "ID", FieldType::Integer),
              Field::new("account_id", "Account", FieldType::Integer),
              Field::new("title", "Details", FieldType::String)],
        )
        .subject("account_id", ACCOUNT),
    ],
    links: &[LinkDecl::on(
        "text_case", "Text case", LinkKind::One,
        "report_subject_cases", "id", "report_subject_text_cases", "id",
    ), LinkDecl::on(
        "event", "Event", LinkKind::One,
        "report_subject_text_cases", "id", "report_subject_events", "id",
    ), LinkDecl::on(
        "detail", "Detail", LinkKind::One,
        "report_subject_cases", "account_id", "report_subject_details", "id",
    )],
};
bilibi_grid::contribute!("extensions/report_subjects", "report_subjects.grid", &GRID);

/// The account owner's read rule: a live account of the reader's tenant that
/// their reach on the accounts capability admits.
struct AccountRecords;
static OWNER: AccountRecords = AccountRecords;
impl RecordOwner for AccountRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(Access::NotFound);
            };
            let Some(row) = client
                .query_opt(
                    "SELECT owner_user_id FROM report_subject_accounts WHERE tenant_id=$1 AND id=$2 AND NOT removed",
                    &[&scope.tenant(), &id],
                )
                .await?
            else {
                return Ok(Access::NotFound);
            };
            if !bilibi_authz::decide_proof(client, scope, ACCOUNTS)
                .await?
                .allowed
            {
                return Ok(Access::Forbidden);
            }
            Ok(
                if bilibi_authz::reach_admits(client, scope, ACCOUNTS, row.get(0), None).await? {
                    Access::Readable
                } else {
                    Access::Forbidden
                },
            )
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Ok(id) = raw.parse::<i64>() {
                    by_id.entry(id).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            if !bilibi_authz::decide_proof(client, scope, ACCOUNTS)
                .await?
                .allowed
            {
                return Ok(BTreeSet::new());
            }
            let Some(reach) = bilibi_authz::reach_proof(client, scope, ACCOUNTS).await? else {
                return Ok(BTreeSet::new());
            };
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let rows = if reach == Reach::All {
                client
                    .query(
                        "SELECT id FROM report_subject_accounts WHERE tenant_id=$1 AND id=ANY($2) AND NOT removed",
                        &[&scope.tenant(), &wanted],
                    )
                    .await?
            } else {
                let sql = format!(
                    "SELECT id FROM report_subject_accounts WHERE tenant_id=$1 AND id=ANY($3) AND NOT removed AND {}",
                    reach.predicate("owner_user_id", None)
                );
                client
                    .query(&sql, &[&scope.tenant(), &scope.user(), &wanted])
                    .await?
            };
            let mut readable = BTreeSet::new();
            for row in rows {
                let id: i64 = row.get(0);
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}
bilibi_records::declare!(
    "extensions/report_subjects",
    RecordKind::new(ACCOUNT, "report_subject_accounts", &OWNER)
);

type Failure = Box<dyn std::error::Error>;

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

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Failure> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

fn draft(name: &str, kind: Kind, definition: Definition) -> Draft {
    Draft {
        name: name.into(),
        description: String::new(),
        record_type: "report_subject_cases".into(),
        kind,
        definition,
    }
}

/// A summary's lines as `account -> (stored id, cases, minutes)`, and its
/// total `(cases, minutes)`. A line without an account is keyed `-`.
type Lines = BTreeMap<String, (String, i64, i64)>;
fn summary(result: &RunResult) -> (Lines, (i64, i64)) {
    let RunResult::Summary { lines, total, .. } = result else {
        return (Lines::new(), (-1, -1));
    };
    let minutes = |values: &[Value]| values.first().and_then(Value::as_i64).unwrap_or(0);
    let lines = lines
        .iter()
        .map(|(keys, _, rows, values)| {
            let key = &keys[0];
            (
                key["label"].as_str().unwrap_or("-").to_owned(),
                (
                    key["stored_id"].as_str().unwrap_or("-").to_owned(),
                    *rows,
                    minutes(values),
                ),
            )
        })
        .collect();
    (lines, (total.0, minutes(&total.1)))
}
fn expected(lines: &[(&str, &str, i64, i64)]) -> Lines {
    lines
        .iter()
        .map(|(label, id, rows, minutes)| {
            ((*label).to_owned(), ((*id).to_owned(), *rows, *minutes))
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_REPORT_SUBJECTS").as_deref() != Ok("disposable") {
        return Err("set BILIBI_REPORT_SUBJECTS=disposable on an empty disposable database".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    // Ada Manager (1) reads every account. Lee Viewer (2) is the reader whose
    // reach is "mine". Each has a desk in company 1.
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human'),(11,1,'lee_viewer','Lee Viewer','human') ON CONFLICT DO NOTHING; \
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; UPDATE users SET person_id=11 WHERE tenant_id=1 AND id=2; \
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,4,1),(1,11,1) ON CONFLICT DO NOTHING; \
         SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));",
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43877")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let reports = app.services.get::<Reports>(bilibi_base::reports::SERVICE)?;
    let records = app.services.get::<Records>(bilibi_records::SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let admin = login(db, &app, "admin@example.test").await?;
    let manager = login(db, &app, "manager@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let mut checks = Checks { failed: 0 };

    // Northwind was entered twice; the duplicate (2) is Ada's, the record
    // that survives is Lee's. Contoso is Ada's, Fabrikam is Lee's. One
    // case names no account, and tenant 2 has an account and a case of its own.
    db.get().await?.batch_execute(
        "INSERT INTO report_subject_accounts(id,tenant_id,name,owner_user_id) VALUES \
         (9223372036854775807,1,'Northwind',2),(2,1,'Northwind Ltd',1),(3,1,'Contoso',1),(4,1,'Fabrikam',2),(5,2,'Other tenant account',5); \
         INSERT INTO report_subject_cases(id,tenant_id,title,account_id,minutes,opened_on) VALUES \
         (1,1,'Late delivery',9223372036854775807,10,(now() AT TIME ZONE 'UTC')::date),(2,1,'Wrong invoice',2,20,(now() AT TIME ZONE 'UTC')::date),(3,1,'Missing part',2,30,(now() AT TIME ZONE 'UTC')::date), \
         (4,1,'Broken seal',3,40,(now() AT TIME ZONE 'UTC')::date),(5,1,'No reply',3,50,(now() AT TIME ZONE 'UTC')::date),(6,1,'Slow refund',4,60,(now() AT TIME ZONE 'UTC')::date), \
         (7,1,'General question',NULL,70,(now() AT TIME ZONE 'UTC')::date),(8,2,'Other tenant case',5,80,(now() AT TIME ZONE 'UTC')::date)",
    ).await?;

    let by_account = Definition {
        groupings: vec![GroupingDef {
            column: "account_id".into(),
            bucket: None,
        }],
        measures: vec![MeasureDef {
            column: "minutes".into(),
            agg: "sum".into(),
        }],
        ..Definition::default()
    };
    let write = async |draft: &Draft| -> Result<i64, ReportError> {
        let mut client = bilibi_walkthrough_fixture::checking().await?;
        let mut tx = boundary
            .begin(&mut client, manager.mutation_context("reports.create"))
            .await?;
        let id = reports.create(&mut tx, &manager, draft).await?;
        reports.share(&mut tx, &manager, id, 1, true, &[]).await?;
        tx.commit().await?;
        Ok(id)
    };
    let report = write(&draft("Cases by account", Kind::Summary, by_account)).await?;
    let listed = write(&draft(
        "Cases",
        Kind::Rows,
        Definition {
            columns: vec![
                "title".into(),
                "account_id".into(),
                "minutes".into(),
                "text_case.account_id".into(),
            ],
            totals: true,
            ..Definition::default()
        },
    ))
    .await?;
    let run = async |db: &mut Db, scope: &Scope| -> Result<(Lines, (i64, i64)), Failure> {
        let run = reports
            .run(db, scope, report, &RunInput::default())
            .await
            .map_err(|e| format!("run: {e:?}"))?;
        Ok(summary(&run.result))
    };

    println!("== Merged duplicates count under the survivor");
    let before = run(db, &manager).await?;
    checks.check(
        "before the merge the duplicate is a line of its own",
        before
            == (
                expected(&[
                    ("Northwind", SURVIVOR, 1, 10),
                    ("Northwind Ltd", "2", 2, 50),
                    ("Contoso", "3", 2, 90),
                    ("Fabrikam", "4", 1, 60),
                    ("-", "-", 1, 70),
                ]),
                (7, 280),
            ),
        format!("{before:?}"),
    );
    // The owner's merge: the duplicate is removed and redirected to the
    // survivor in one audited transaction. No case row is rewritten.
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, admin.mutation_context("report_subjects.merge"))
        .await?;
    records
        .redirect(&mut tx, &admin, ACCOUNT, "2", SURVIVOR)
        .await?;
    tx.sql()
        .execute(
            "UPDATE report_subject_accounts SET removed=true WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?;
    tx.commit().await?;
    db.release();
    let stored: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM report_subject_cases WHERE tenant_id=1 AND account_id=2",
            &[],
        )
        .await?
        .get(0);
    let merged = run(db, &manager).await?;
    checks.check(
        "after the merge both records are one line under the survivor, and the total is unchanged",
        stored == 2
            && merged
                == (
                    expected(&[
                        ("Northwind", SURVIVOR, 3, 60),
                        ("Contoso", "3", 2, 90),
                        ("Fabrikam", "4", 1, 60),
                        ("-", "-", 1, 70),
                    ]),
                    (7, 280),
                ),
        format!("{merged:?}; {stored} cases still store the merged id"),
    );
    let drill = RunInput {
        as_rows: true,
        drill: vec![FilterDef {
            column: "account_id".into(),
            test: "equals".into(),
            value: json!(SURVIVOR),
            ask: false,
        }],
        ..RunInput::default()
    };
    let behind = reports
        .run(db, &manager, report, &drill)
        .await
        .map_err(|e| format!("drill: {e:?}"))?;
    let RunResult::Rows { total, rows, .. } = &behind.result else {
        return Err("a drill-down lists rows".into());
    };
    checks.check(
        "drilling into the survivor lists the cases stored under either id",
        *total == 3 && rows.len() == 3,
        format!("{total} cases"),
    );

    for (test, value, expected_total) in [
        ("equals", json!("2"), 3),
        ("equals", json!(2.0), 3),
        ("equals", json!(2.4), 0),
        ("one_of", json!([2.0, 4]), 4),
        ("one_of", json!([2.4, 4]), 1),
    ] {
        let mut older = drill.clone();
        older.drill[0].test = test.into();
        older.drill[0].value = value;
        let result = reports.run(db, &manager, report, &older).await?;
        checks.check(
            "a drill filter saved before the merge still matches the survivor",
            matches!(result.result, RunResult::Rows { total, .. } if total == expected_total),
            format!("{test}: expected {expected_total}"),
        );
    }
    let owner_projection = bilibi_grid::project(
        db,
        &manager,
        "report_subject_cases",
        &[json!(2)],
        &["account_id"],
    )
    .await?;
    checks.check(
        "an ordinary Grid projection retains the stored subject id",
        owner_projection.rows[0].cells.values().next() == Some(&json!(2)),
        format!("{:?}", owner_projection.rows),
    );

    println!("== A reader gets only the rows whose subject they may read");
    let none = run(db, &viewer).await?;
    checks.check(
        "a reader with list access but no owner read grant sees only the case without an account",
        none == (expected(&[("-", "-", 1, 70)]), (1, 70)),
        format!("{none:?}"),
    );
    let readers = match grants
        .create_role(
            db,
            &admin,
            &NewRole {
                company_id: Some(1),
                name: "Account readers".into(),
                code: "account_readers".into(),
                description: "Disposable report subjects proof".into(),
            },
        )
        .await?
    {
        CreatedRole::Created(id) => id,
        CreatedRole::Refused(errors) => return Err(format!("create role: {errors:?}").into()),
    };
    grants
        .set_role_capability(db, &admin, readers, ACCOUNTS, Some(Reach::Own))
        .await?;
    grants.assign_role(db, &admin, 2, readers, true).await?;
    let own = run(db, &viewer).await?;
    checks.check(
        "reach mine: the survivor's line holds every merged case, the account they do not reach is no line, and no line is Restricted",
        own == (
            expected(&[
                ("Northwind", SURVIVOR, 3, 60),
                ("Fabrikam", "4", 1, 60),
                ("-", "-", 1, 70),
            ]),
            (5, 190),
        ),
        format!("{own:?}"),
    );
    let plain: (i64, i64) = {
        let row = db.get().await?.query_one(
            "SELECT count(*), COALESCE(sum(c.minutes),0)::bigint FROM report_subject_cases c WHERE c.tenant_id=1 AND (c.account_id IS NULL OR EXISTS (SELECT 1 FROM report_subject_accounts a WHERE a.tenant_id=1 AND NOT a.removed AND a.owner_user_id=2 AND a.id=COALESCE((SELECT r.to_id::bigint FROM base_records_redirects r WHERE r.tenant_id=1 AND r.kind=$1 AND r.from_id=c.account_id::text), c.account_id)))",
            &[&ACCOUNT],
        ).await?;
        (row.get(0), row.get(1))
    };
    checks.check(
        "the reader's total equals plain SQL over the same rows",
        own.1 == plain,
        format!("{:?} = {plain:?}", own.1),
    );
    let rows = reports
        .run(db, &viewer, listed, &RunInput::default())
        .await
        .map_err(|e| format!("rows: {e:?}"))?;
    let RunResult::Rows {
        total,
        rows,
        totals,
        ..
    } = &rows.result
    else {
        return Err("a rows report lists rows".into());
    };
    let named: Vec<String> = rows
        .iter()
        .map(|(_, cells)| {
            format!(
                "{}={}",
                cells[0].as_str().unwrap_or("-"),
                cells[1].as_str().unwrap_or("-")
            )
        })
        .collect();
    checks.check(
        "a list of cases leaves out the cases about that account and names a merged account as its survivor",
        *total == 5
            && totals.as_deref() == Some(&[Value::Null, Value::Null, json!(190), Value::Null])
            && named
                == [
                    "Late delivery=Northwind",
                    "Wrong invoice=Northwind",
                    "Missing part=Northwind",
                    "Slow refund=Fabrikam",
                    "General question=-",
                ],
        format!("{total}: {named:?}"),
    );
    let hidden = RunInput {
        as_rows: true,
        drill: vec![FilterDef {
            column: "account_id".into(),
            test: "equals".into(),
            value: json!("3"),
            ask: false,
        }],
        ..RunInput::default()
    };
    let answer = reports
        .run(db, &viewer, report, &hidden)
        .await
        .map_err(|e| format!("hidden: {e:?}"))?;
    checks.check(
        "asking for the account they do not reach by its id finds nothing",
        matches!(answer.result, RunResult::Rows { total: 0, .. }),
        "0 cases",
    );
    let keys = bilibi_grid::page_keys(
        db,
        &viewer,
        "report_subject_cases",
        &PageSpec {
            filters: Vec::new(),
            sorts: Vec::new(),
            timezone: "UTC".into(),
            offset: 0,
            limit: 100,
            bounds: Bounds::default(),
        },
    )
    .await?;
    checks.check(
        "ordinary Grid paging still lists all seven cases",
        keys.keys.len() == 7 && keys.total == 7,
        format!("{:?}", keys.keys),
    );

    let title_only = write(&draft(
        "Case titles",
        Kind::Rows,
        Definition {
            columns: vec!["title".into()],
            ..Definition::default()
        },
    ))
    .await?;
    let artifact_root = std::env::current_dir()?
        .join(".local")
        .join(format!("report-subjects-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&artifact_root)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&artifact_root, std::fs::Permissions::from_mode(0o700))?;
    db.get().await?.execute(
        "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false)",
        &[&json!(artifact_root)],
    ).await?;
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, viewer.mutation_context("reports.prepare_export"))
        .await?;
    let export = reports
        .prepare_export(&mut tx, &viewer, title_only, &BTreeMap::new(), Format::Csv)
        .await?;
    tx.commit().await?;
    db.release();
    let executor = bilibi_queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(executor.run(stopped));
    let prepared = async {
        for _ in 0..60 {
            let exports = reports.exports(db, &viewer, Some(title_only)).await?;
            if let Some(prepared) = exports
                .into_iter()
                .find(|entry| entry.id == export && entry.state != "queued")
            {
                return Ok::<_, Failure>(prepared);
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        Err("report export did not finish".into())
    }
    .await;
    stop.send(true)?;
    worker.await??;
    let prepared = prepared?;
    if prepared.state != "ready" {
        return Err(format!("prepare export: {prepared:?}").into());
    }
    let before = reports.exported(db, &viewer, export).await?;
    db.get()
        .await?
        .execute(
            "UPDATE report_subject_accounts SET owner_user_id=1 WHERE tenant_id=1 AND id=$1",
            &[&SURVIVOR.parse::<i64>()?],
        )
        .await?;
    let after = reports.exported(db, &viewer, export).await?;
    checks.check(
        "a prepared title-only CSV reflects a subject reassignment under the same Own grant",
        before.rows == 5
            && String::from_utf8(before.bytes)?.contains("Late delivery")
            && after.rows == 2
            && !String::from_utf8(after.bytes)?.contains("Late delivery"),
        format!("{} rows before, {} rows after", before.rows, after.rows),
    );

    let current = reports.get(db, &manager, title_only).await?;
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, manager.mutation_context("reports.update"))
        .await?;
    reports
        .update(
            &mut tx,
            &manager,
            title_only,
            current.version,
            &draft(
                "Edited case titles",
                Kind::Rows,
                Definition {
                    columns: vec!["title".into(), "minutes".into()],
                    ..Definition::default()
                },
            ),
        )
        .await?;
    tx.commit().await?;
    db.release();
    checks.check(
        "an old prepared link refuses the edited report",
        matches!(
            reports.exported(db, &viewer, export).await,
            Err(ReportError::Refused(_))
        ),
        "definition changed after preparation",
    );

    std::fs::remove_dir_all(&artifact_root)?;

    println!("== Wider reach and other tenants");
    grants
        .set_role_capability(db, &admin, readers, ACCOUNTS, Some(Reach::All))
        .await?;
    let all = run(db, &viewer).await?;
    checks.check(
        "reach all: the reader sees what the manager sees, never another tenant's case",
        all == merged,
        format!("{all:?}"),
    );
    // A redirect of the same id in another tenant changes nothing here.
    db.get()
        .await?
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES(2,$1,'4','5')",
            &[&ACCOUNT],
        )
        .await?;
    let still = run(db, &manager).await?;
    checks.check(
        "another tenant's merge of the same id is not followed",
        still == merged,
        format!("{still:?}"),
    );

    let linked = write(&draft(
        "Stored account links",
        Kind::Rows,
        Definition {
            columns: vec!["title".into(), "detail.title".into()],
            ..Definition::default()
        },
    ))
    .await?;
    let linked = reports
        .run(db, &viewer, linked, &RunInput::default())
        .await?;
    checks.check(
        "a One link keeps the duplicate's original detail after a merge",
        matches!(&linked.result, RunResult::Rows { rows, .. } if rows.iter().any(|(_, cells)| cells == &[json!("Wrong invoice"), json!("2")])),
        "case 2 still joins by stored account ID 2",
    );
    let rejected = reports
        .check(
            db,
            &manager,
            &draft(
                "Oversight cases",
                Kind::Rows,
                Definition {
                    oversight: true,
                    columns: vec!["title".into()],
                    ..Definition::default()
                },
            ),
        )
        .await;
    checks.check(
        "oversight refuses a subject-declaring source",
        matches!(&rejected, Err(ReportError::Refused(message)) if message.contains("record subjects")),
        format!("{rejected:?}"),
    );

    db.get().await?.execute(
        "INSERT INTO report_subject_cases(id,tenant_id,title,account_id,minutes,opened_on) SELECT id,1,'Historical case',id,1,(now() AT TIME ZONE 'UTC')::date - 120 FROM generate_series(100,1100) id",
        &[],
    ).await?;
    let mut recent = draft(
        "Recent cases by text account",
        Kind::Summary,
        Definition {
            groupings: vec![GroupingDef {
                column: "account_id".into(),
                bucket: None,
            }],
            measures: vec![MeasureDef {
                column: "minutes".into(),
                agg: "sum".into(),
            }],
            filters: vec![FilterDef {
                column: "event.opened_on".into(),
                test: "within".into(),
                value: json!("last_30_days"),
                ask: false,
            }],
            ..Definition::default()
        },
    );
    recent.record_type = "report_subject_text_cases".into();
    let recent = write(&recent).await?;
    let result = reports
        .run(db, &viewer, recent, &RunInput::default())
        .await?;
    checks.check(
        "recent groups ignore 1,001 historical subject IDs and merge padded text IDs",
        summary(&result.result) == merged,
        format!("{:?}", summary(&result.result)),
    );
    let mut old_spelling = drill.clone();
    old_spelling.drill[0].value = json!("0002");
    let recent_drill = reports.run(db, &viewer, recent, &old_spelling).await?;
    checks.check(
        "a padded text operand drills into all three survivor cases",
        matches!(recent_drill.result, RunResult::Rows { total: 3, .. }),
        "stored alias 0002",
    );

    db.get().await?.execute(
        "INSERT INTO report_subject_cases(id,tenant_id,title,account_id,minutes,opened_on) SELECT id,1,'Export case ' || id,$1,1,(now() AT TIME ZONE 'UTC')::date FROM generate_series(1200,1301) id",
        &[&SURVIVOR.parse::<i64>()?],
    ).await?;
    let mut export_draft = draft(
        "Recent rows file",
        Kind::Rows,
        Definition {
            columns: vec!["title".into(), "minutes".into()],
            filters: vec![FilterDef {
                column: "event.opened_on".into(),
                test: "within".into(),
                value: json!("last_30_days"),
                ask: false,
            }],
            totals: true,
            ..Definition::default()
        },
    );
    export_draft.record_type = "report_subject_text_cases".into();
    let export_report = write(&export_draft).await?;
    let file = reports
        .export(
            db,
            &viewer,
            export_report,
            &RunInput::default(),
            Format::Csv,
        )
        .await?;
    let csv = String::from_utf8(file.bytes)?;
    checks.check(
        "the multi-page CSV contains every recent row and its totals line",
        file.rows == 109
            && (1200..=1301).all(|id| csv.matches(&format!("Export case {id},")).count() == 1)
            && csv
                .lines()
                .last()
                .is_some_and(|line| line.ends_with(",382")),
        format!("{} data rows", file.rows),
    );

    // Verify last_90_days, count_distinct, and summary min_count (+ min_count_column)
    // under narrow record reach (Own):
    grants
        .set_role_capability(db, &admin, readers, ACCOUNTS, Some(Reach::Own))
        .await?;
    // - Account 50 (readable to viewer) gets 1 case 60 days ago and 1 case 100 days ago -> only 1 in last 90 days (excluded by min_count >= 2).
    // - Account 51 (readable to viewer) gets 2 rows with the SAME `title` ("Shared incident") within 60 days -> rows=2, count_distinct(title)=1 (excluded when min_count_column="title", included when min_count_column=None).
    // - Account 52 (readable) and Account 53 (merged into 52) each get 1 distinct title within 60 days -> merged survivor 52 has count_distinct(title)=2 (included!).
    // - Account 54 (unreadable to viewer: owned by manager, viewer has mine reach) gets 2 distinct titles within 60 days -> excluded for viewer, included for manager.
    db.get().await?.batch_execute(&format!(
        "INSERT INTO report_subject_accounts(id,tenant_id,name,owner_user_id) VALUES \
         (50,1,'Fifty Co',{viewer_id}),(51,1,'FiftyOne Co',{viewer_id}),(52,1,'FiftyTwo Survivor',{viewer_id}),\
         (53,1,'FiftyThree Merged',{viewer_id}),(54,1,'FiftyFour Private',{manager_id}); \
         INSERT INTO report_subject_cases(id,tenant_id,title,account_id,minutes,opened_on) VALUES \
         (1501,1,'Fifty recent',50,777,(now() AT TIME ZONE 'UTC')::date - 60),\
         (1502,1,'Fifty old',50,777,(now() AT TIME ZONE 'UTC')::date - 100),\
         (1503,1,'Shared incident',51,777,(now() AT TIME ZONE 'UTC')::date - 45),\
         (1504,1,'Shared incident',51,777,(now() AT TIME ZONE 'UTC')::date - 40),\
         (1505,1,'Risk A',52,777,(now() AT TIME ZONE 'UTC')::date - 50),\
         (1506,1,'Risk B',53,777,(now() AT TIME ZONE 'UTC')::date - 55),\
         (1507,1,'Private A',54,777,(now() AT TIME ZONE 'UTC')::date - 50),\
         (1508,1,'Private B',54,777,(now() AT TIME ZONE 'UTC')::date - 55);",
        viewer_id = viewer.user(),
        manager_id = manager.user(),
    )).await?;
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, manager.mutation_context("report_subjects.merge_53"))
            .await?;
        records
            .redirect(&mut tx, &manager, ACCOUNT, "53", "52")
            .await?;
        tx.sql()
            .execute(
                "UPDATE report_subject_accounts SET removed=true WHERE tenant_id=1 AND id=53",
                &[],
            )
            .await?;
        tx.commit().await?;
    }
    let risk_draft = draft(
        "At-risk accounts (2+ distinct titles in 90 days)",
        Kind::Summary,
        Definition {
            filters: vec![
                FilterDef {
                    column: "opened_on".into(),
                    test: "within".into(),
                    value: json!("last_90_days"),
                    ask: false,
                },
                FilterDef {
                    column: "minutes".into(),
                    test: "equals".into(),
                    value: json!(777),
                    ask: false,
                },
            ],
            groupings: vec![GroupingDef {
                column: "account_id".into(),
                bucket: None,
            }],
            measures: vec![MeasureDef {
                column: "title".into(),
                agg: "count_distinct".into(),
            }],
            min_count: Some(2),
            min_count_column: Some("title".into()),
            chart: Some("bar".into()),
            ..Definition::default()
        },
    );
    let risk_report = write(&risk_draft).await?;
    let viewer_risk = reports
        .run(db, &viewer, risk_report, &RunInput::default())
        .await?;
    let risk_rows = |r: &RunResult| -> Vec<(String, i64, Value)> {
        let RunResult::Summary { lines, .. } = r else {
            return vec![];
        };
        lines
            .iter()
            .map(|(keys, _, rows, values)| {
                let id = keys[0]
                    .get("stored_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (id, *rows, values[0].clone())
            })
            .collect()
    };
    checks.check(
        "last_90_days + min_count_column keeps only readable merged survivor 52 (excludes 50 old, 51 same-title, 54 private)",
        risk_rows(&viewer_risk.result) == vec![("52".into(), 2, json!(2))]
            && matches!(
                &viewer_risk.result,
                RunResult::Summary { total: (2, vals), .. } if vals == &[json!(2)]
            ),
        format!("{:?}", viewer_risk.result),
    );
    let manager_risk = reports
        .run(db, &manager, risk_report, &RunInput::default())
        .await?;
    checks.check(
        "manager sees both 52 and 54 with exact totals",
        risk_rows(&manager_risk.result)
            == vec![("52".into(), 2, json!(2)), ("54".into(), 2, json!(2))]
            && matches!(
                &manager_risk.result,
                RunResult::Summary { total: (4, vals), .. } if vals == &[json!(4)]
            ),
        format!("{:?}", manager_risk.result),
    );
    // Drilling into a surviving group succeeds; listing total rows without a group drill is refused.
    let risk_drill = reports
        .run(
            db,
            &viewer,
            risk_report,
            &RunInput {
                as_rows: true,
                drill: vec![FilterDef {
                    column: "account_id".into(),
                    test: "equals".into(),
                    value: json!("52"),
                    ask: false,
                }],
                ..RunInput::default()
            },
        )
        .await?;
    checks.check(
        "drilling into surviving at-risk group 52 lists both merged cases",
        matches!(risk_drill.result, RunResult::Rows { total: 2, .. }),
        format!("{:?}", risk_drill.result),
    );
    let undrilled = reports
        .run(
            db,
            &viewer,
            risk_report,
            &RunInput {
                as_rows: true,
                ..RunInput::default()
            },
        )
        .await;
    checks.check(
        "as_rows without a complete group drill is refused on a min_count report",
        matches!(undrilled, Err(ReportError::Invalid(_))),
        format!("{undrilled:?}"),
    );
    // Row-count min_count (no min_count_column) includes 51 (2 rows) as well as 52.
    let row_min_draft = draft(
        "Two or more rows in 90 days",
        Kind::Summary,
        Definition {
            min_count: Some(2),
            min_count_column: None,
            ..risk_draft.definition.clone()
        },
    );
    let row_min_report = write(&row_min_draft).await?;
    let row_min_res = reports
        .run(db, &viewer, row_min_report, &RunInput::default())
        .await?;
    checks.check(
        "row-based min_count without min_count_column keeps 51 (2 rows, 1 distinct) and 52",
        risk_rows(&row_min_res.result)
            == vec![("51".into(), 2, json!(1)), ("52".into(), 2, json!(2))],
        format!("{:?}", row_min_res.result),
    );
    // Zero-match min_count returns empty lines and total 0.
    let high_min = write(&draft(
        "High threshold",
        Kind::Summary,
        Definition {
            min_count: Some(99),
            min_count_column: Some("title".into()),
            ..risk_draft.definition.clone()
        },
    ))
    .await?;
    let high_res = reports
        .run(db, &viewer, high_min, &RunInput::default())
        .await?;
    checks.check(
        "zero-match min_count returns empty lines and zero total",
        matches!(
            &high_res.result,
            RunResult::Summary { lines, total: (0, vals), .. } if lines.is_empty() && vals == &[json!(0)]
        ),
        format!("{:?}", high_res.result),
    );
    // Validation refusals: ungrouped min_count, min_count_column without min_count, min_count 0.
    let bad_ungrouped = draft(
        "Bad ungrouped",
        Kind::Summary,
        Definition {
            min_count: Some(2),
            ..Definition::default()
        },
    );
    let bad_col_only = draft(
        "Bad col only",
        Kind::Summary,
        Definition {
            groupings: vec![GroupingDef {
                column: "account_id".into(),
                bucket: None,
            }],
            min_count_column: Some("title".into()),
            ..Definition::default()
        },
    );
    checks.check(
        "invalid min_count shapes are refused by Definition::check",
        bad_ungrouped.definition.check(Kind::Summary).is_err()
            && bad_col_only.definition.check(Kind::Summary).is_err(),
        "ungrouped and column-only refused",
    );

    if checks.failed > 0 {
        return Err(format!("{} check(s) failed", checks.failed).into());
    }
    println!("PASS all report subject checks");
    Ok(())
}
