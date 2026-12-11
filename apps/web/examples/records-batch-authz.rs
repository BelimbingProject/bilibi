//! Running-database proof of batched record authorization and visibility (#1034):
//! a 100-record list stays within a small fixed number of database queries and
//! table scans, matches single-record `RecordOwner::authorize`/`select` across
//! readable, denied, reach-restricted, field-restricted, retired, soft-deleted,
//! merged and cross-tenant records, and runs on a single pooled connection
//! (`DATABASE_POOL_SIZE=1`, ADR 38).
//!
//! Run on an empty disposable database:
//! ```text
//! BILIBI_BATCH_AUTHZ=disposable DATABASE_POOL_SIZE=1 cargo run -p bilibi-web --example records-batch-authz
//! ```
use bilibi_authz::{
    grants::{CreatedRole, Grants},
    roles::NewRole,
    CapabilityDefinition, Reach, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_grid::{
    Bounds, Field, FieldType, GridContribution, PageSpec, Source, SummarySpec, TableDecl,
};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance};
use bilibi_records::{Access, RecordKind, RecordOwner, Records, Reference};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicUsize, Ordering},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/records_batch_authz";
const CASE_LIST: &str = "batchauthz.cases.list";
const CASE_VIEW: &str = "batchauthz.cases.view";
const TICKET_VIEW: &str = "batchauthz.tickets.view";
const CASE_KIND: &str = "batchauthz.case";

static SINGLE_AUTHZ: AtomicUsize = AtomicUsize::new(0);
static BATCH_AUTHZ: AtomicUsize = AtomicUsize::new(0);
static SINGLE_SELECT: AtomicUsize = AtomicUsize::new(0);
static BATCH_SELECT: AtomicUsize = AtomicUsize::new(0);

fn reset_counters() {
    SINGLE_AUTHZ.store(0, Ordering::SeqCst);
    BATCH_AUTHZ.store(0, Ordering::SeqCst);
    SINGLE_SELECT.store(0, Ordering::SeqCst);
    BATCH_SELECT.store(0, Ordering::SeqCst);
}

inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/authz", "base/grid", "base/records"],
        migrations: &[(
            "extensions-records-batch-authz-001-tables",
            "CREATE TABLE batch_authz_cases (
                id BIGINT PRIMARY KEY,
                tenant_id BIGINT NOT NULL REFERENCES tenants(id),
                title TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                owner_user_id BIGINT,
                team_id BIGINT,
                deleted_at TIMESTAMPTZ
            );
            CREATE INDEX batch_authz_cases_tenant_idx ON batch_authz_cases (tenant_id, id);
            CREATE TABLE batch_authz_tickets (
                id BIGINT PRIMARY KEY,
                tenant_id BIGINT NOT NULL REFERENCES tenants(id),
                title TEXT NOT NULL,
                case_id BIGINT
            );
            CREATE INDEX batch_authz_tickets_tenant_idx ON batch_authz_tickets (tenant_id, id);",
        )],
        services: &[],
    }
}

inventory::submit! {
    Contribution::new(
        VOCABULARY,
        "extensions/records_batch_authz",
        Provenance { module: MODULE, source: file!(), line: line!() },
        &VocabularyContribution {
            domains: &["batchauthz"],
            verbs: &["list", "view"],
            capabilities: &[
                CapabilityDefinition::tenant(CASE_LIST).with_reach(),
                CapabilityDefinition::tenant(CASE_VIEW).with_reach(),
                CapabilityDefinition::tenant(TICKET_VIEW),
            ],
            roles: &[RoleDefinition {
                code: "tenant_owner",
                name: "Tenant Owner",
                description: "Contributed system role; reconciled explicitly",
                grant_all: false,
                capabilities: &[CASE_LIST, CASE_VIEW, TICKET_VIEW],
            }],
            system_principals: &[],
        },
    )
}

static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[
        TableDecl::new(
            "batch_authz_cases",
            "Cases",
            CASE_LIST,
            Source::tenant(
                "SELECT id, title, status, owner_user_id, team_id FROM batch_authz_cases WHERE tenant_id=$1 AND deleted_at IS NULL",
            ),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("title", "Title", FieldType::String),
                Field::new("status", "Status", FieldType::String).protected(),
                Field::new("owner_user_id", "Owner", FieldType::Integer).protected(),
                Field::new("team_id", "Team", FieldType::Integer).protected(),
            ],
        )
        .owner("owner_user_id")
        .team("team_id")
        .label_field("title")
        .record_types(&[CASE_KIND]),
        TableDecl::new(
            "batch_authz_tickets",
            "Tickets",
            TICKET_VIEW,
            Source::tenant("SELECT id, title, case_id FROM batch_authz_tickets WHERE tenant_id=$1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("title", "Title", FieldType::String).protected(),
                Field::new("case_id", "Case", FieldType::Integer).protected(),
            ],
        )
        .subject("case_id", CASE_KIND)
        .label_field("title")
        .record_types(&["batch_authz.ticket"]),
    ],
    links: &[],
};
bilibi_grid::contribute!("extensions/records_batch_authz", "batch_authz.grid", &GRID);

/// Domain-style `RecordOwner` implementing reach, soft-delete and active-only
/// selection in both single-record and batched methods, with call counters.
struct CaseRecords;
static CASES: CaseRecords = CaseRecords;

impl CaseRecords {
    async fn check_one(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: &str,
        select: bool,
    ) -> bilibi_database::Result<Access> {
        let Ok(id) = id.parse::<i64>() else {
            return Ok(Access::NotFound);
        };
        if !bilibi_authz::decide_proof(client, scope, CASE_VIEW)
            .await?
            .allowed
        {
            return Ok(Access::Forbidden);
        }
        let Some(row) = client
            .query_opt(
                "SELECT owner_user_id, team_id, status FROM batch_authz_cases WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &id],
            )
            .await?
        else {
            return Ok(Access::NotFound);
        };
        let owner: Option<i64> = row.get(0);
        let team: Option<i64> = row.get(1);
        let status: String = row.get(2);
        if select && status != "active" {
            return Ok(Access::Forbidden);
        }
        Ok(
            if bilibi_authz::reach_admits(client, scope, CASE_VIEW, owner, team).await? {
                Access::Readable
            } else {
                Access::Forbidden
            },
        )
    }

    async fn check_many(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        ids: &[String],
        select: bool,
    ) -> bilibi_database::Result<BTreeSet<String>> {
        let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
        for raw in ids {
            if let Ok(id) = raw.parse::<i64>() {
                by_id.entry(id).or_default().push(raw.as_str());
            }
        }
        if by_id.is_empty() {
            return Ok(BTreeSet::new());
        }
        if !bilibi_authz::decide_proof(client, scope, CASE_VIEW)
            .await?
            .allowed
        {
            return Ok(BTreeSet::new());
        }
        let Some(reach) = bilibi_authz::reach_proof(client, scope, CASE_VIEW).await? else {
            return Ok(BTreeSet::new());
        };
        let wanted: Vec<i64> = by_id.keys().copied().collect();
        let active_sql = if select { " AND status='active'" } else { "" };
        let rows = if reach == Reach::All {
            client
                .query(
                    &format!(
                        "SELECT id FROM batch_authz_cases WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL{active_sql}"
                    ),
                    &[&scope.tenant(), &wanted],
                )
                .await?
        } else {
            let sql = format!(
                "SELECT id FROM batch_authz_cases WHERE tenant_id=$1 AND id=ANY($3) AND deleted_at IS NULL{active_sql} AND {}",
                reach.predicate("owner_user_id", Some("team_id"))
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
    }
}

impl RecordOwner for CaseRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        SINGLE_AUTHZ.fetch_add(1, Ordering::SeqCst);
        Box::pin(self.check_one(client, scope, id, false))
    }

    fn select<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        SINGLE_SELECT.fetch_add(1, Ordering::SeqCst);
        Box::pin(self.check_one(client, scope, id, true))
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        BATCH_AUTHZ.fetch_add(1, Ordering::SeqCst);
        Box::pin(self.check_many(client, scope, ids, false))
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        BATCH_SELECT.fetch_add(1, Ordering::SeqCst);
        Box::pin(self.check_many(client, scope, ids, true))
    }
}

bilibi_records::declare!(
    "extensions/records_batch_authz",
    RecordKind::new(CASE_KIND, "batch_authz_cases", &CASES)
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

/// Snapshot of `pg_stat_user_tables` scans (`seq_scan + idx_scan`) per table,
/// after flushing backend stats so the delta reflects only the measured call.
async fn scan_snapshot(db: &mut Db) -> Result<BTreeMap<String, i64>, Failure> {
    let client = db.get().await?;
    client
        .execute("SELECT pg_stat_force_next_flush()", &[])
        .await?;
    client
        .execute("SELECT pg_stat_clear_snapshot()", &[])
        .await?;
    let mut counts = BTreeMap::new();
    for row in client
        .query(
            "SELECT relname, COALESCE(seq_scan, 0) + COALESCE(idx_scan, 0) FROM pg_stat_user_tables",
            &[],
        )
        .await?
    {
        counts.insert(row.get::<_, String>(0), row.get::<_, i64>(1));
    }
    Ok(counts)
}

fn scan_delta(
    before: &BTreeMap<String, i64>,
    after: &BTreeMap<String, i64>,
) -> (BTreeMap<String, i64>, i64) {
    let mut per_table = BTreeMap::new();
    let mut total = 0;
    for (table, &after_count) in after {
        let diff = after_count - before.get(table).copied().unwrap_or(0);
        if diff > 0 {
            total += diff;
            per_table.insert(table.clone(), diff);
        }
    }
    (per_table, total)
}

/// Reference oracle: check each input id with the single-record path (handling
/// canonical spelling, redirects, and `RecordOwner::authorize` one by one).
async fn oracle_readable(
    db: &mut Db,
    records: &Records,
    scope: &Scope,
    kind: &str,
    ids: &[String],
) -> Result<BTreeSet<String>, Failure> {
    let Some(record) = records.kind(kind) else {
        return Ok(BTreeSet::new());
    };
    let client = db.get().await?;
    let mut out = BTreeSet::new();
    for raw in ids {
        if !bilibi_ui::workspace::record_id(raw) {
            continue;
        }
        let canonical = if let Ok(n) = raw.parse::<i64>() {
            n.to_string()
        } else {
            raw.clone()
        };
        let target: String = client
            .query_opt(
                "SELECT to_id FROM base_records_redirects WHERE tenant_id=$1 AND kind=$2 AND from_id=$3",
                &[&scope.tenant(), &kind, &canonical],
            )
            .await?
            .map(|r| r.get(0))
            .unwrap_or(canonical);
        if record.owner.authorize(&**client, scope, &target).await? == Access::Readable {
            out.insert(raw.clone());
        }
    }
    Ok(out)
}

async fn create_role(
    db: &mut Db,
    grants: &Grants,
    admin: &Scope,
    code: &str,
    name: &str,
    caps: &[(&str, Reach)],
    user_id: i64,
) -> Result<i64, Failure> {
    let id = match grants
        .create_role(
            db,
            admin,
            &NewRole {
                code: code.into(),
                name: name.into(),
                description: name.into(),
                company_id: Some(1),
            },
        )
        .await?
    {
        CreatedRole::Created(id) => id,
        CreatedRole::Refused(errors) => {
            return Err(format!("could not create role {code}: {errors:?}").into());
        }
    };
    for &(cap, reach) in caps {
        grants
            .set_role_capability(db, admin, id, cap, Some(reach))
            .await?;
    }
    grants.assign_role(db, admin, user_id, id, true).await?;
    Ok(id)
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_BATCH_AUTHZ").as_deref() != Ok("disposable") {
        return Err("set BILIBI_BATCH_AUTHZ=disposable on an empty disposable database".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    // Give each staff user a person and desk in company 1 so team/company reads work.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES
            (4,1,'alex_admin','Alex Admin','human'),
            (11,1,'lee_viewer','Lee Viewer','human'),
            (12,1,'sam_staff','Sam Staff','human')
         ON CONFLICT DO NOTHING;
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4;
         UPDATE users SET person_id=11 WHERE tenant_id=1 AND id=2;
         UPDATE users SET person_id=12 WHERE tenant_id=1 AND id=3;
         UPDATE users SET person_id=2 WHERE tenant_id=1 AND id=7;
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES
            (1,4,1),(1,11,1),(1,12,1),(1,2,1)
         ON CONFLICT DO NOTHING;
         SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));",
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43878")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let records = app.services.get::<Records>(bilibi_records::SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;

    let admin = login(db, &app, "admin@example.test").await?;
    let manager = login(db, &app, "manager@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let staff = login(db, &app, "staff@example.test").await?;
    let contractor = login(db, &app, "contractor@example.test").await?;

    // Set up team memberships: Manager (1) and Viewer (2) share Team 101; Staff (3) is in Team 102.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO authz_groups(tenant_id,source,group_id,label) VALUES
            (1,'team',101,'Team Alpha'),(1,'team',102,'Team Beta')
         ON CONFLICT DO NOTHING;
         INSERT INTO authz_group_members(tenant_id,source,group_id,user_id) VALUES
            (1,'team',101,1),(1,'team',101,2),(1,'team',102,3)
         ON CONFLICT DO NOTHING;",
        )
        .await?;

    create_role(
        db,
        &grants,
        &admin,
        "batch_cases_team",
        "Cases Team",
        &[
            (CASE_LIST, Reach::Team),
            (CASE_VIEW, Reach::Team),
            (TICKET_VIEW, Reach::All),
        ],
        manager.user(),
    )
    .await?;
    create_role(
        db,
        &grants,
        &admin,
        "batch_cases_own",
        "Cases Own",
        &[
            (CASE_LIST, Reach::Own),
            (CASE_VIEW, Reach::Own),
            (TICKET_VIEW, Reach::All),
        ],
        viewer.user(),
    )
    .await?;
    create_role(
        db,
        &grants,
        &admin,
        "batch_cases_denied",
        "Cases Denied",
        &[(TICKET_VIEW, Reach::All)],
        contractor.user(),
    )
    .await?;
    // Staff can list cases in Grid (CASE_LIST), but lacks CASE_VIEW: Grid projects
    // 100 labels and authorize_many must drop all 100 in a single batch call.
    create_role(
        db,
        &grants,
        &admin,
        "batch_cases_list_only",
        "Cases List Only",
        &[(CASE_LIST, Reach::All), (TICKET_VIEW, Reach::All)],
        staff.user(),
    )
    .await?;

    // Seed 108 cases:
    //  1..=35  : active, owner=1 (Manager), team=101
    // 36..=70  : active, owner=2 (Viewer),  team=101
    // 71..=95  : active, owner=3 (Staff),   team=102
    // 96..=100 : active, unowned
    // 101..=103: retired (owners 1, 2, 3)
    // 104..=105: soft-deleted (owners 1, 2)
    // 106      : soft-deleted, redirected -> 1 (Manager's case)
    // 107      : soft-deleted, redirected -> 71 (Staff's case in Team 102)
    // 108      : tenant 2
    db.get().await?.batch_execute(
        "INSERT INTO batch_authz_cases(id,tenant_id,title,status,owner_user_id,team_id,deleted_at)
         SELECT n, 1, 'Case ' || lpad(n::text, 3, '0'), 'active',
                CASE WHEN n <= 35 THEN 1 WHEN n <= 70 THEN 2 WHEN n <= 95 THEN 3 ELSE NULL END,
                CASE WHEN n <= 70 THEN 101 WHEN n <= 95 THEN 102 ELSE NULL END,
                NULL
         FROM generate_series(1, 100) n;
         INSERT INTO batch_authz_cases(id,tenant_id,title,status,owner_user_id,team_id,deleted_at) VALUES
            (101, 1, 'Case 101 Retired', 'retired', 1, 101, NULL),
            (102, 1, 'Case 102 Retired', 'retired', 2, 101, NULL),
            (103, 1, 'Case 103 Retired', 'retired', 3, 102, NULL),
            (104, 1, 'Case 104 Deleted', 'active', 1, 101, now()),
            (105, 1, 'Case 105 Deleted', 'active', 2, 101, now()),
            (106, 1, 'Case 106 Merged To Manager', 'active', 1, 101, now()),
            (107, 1, 'Case 107 Merged To Staff', 'active', 3, 102, now()),
            (108, 2, 'Case 108 Other Tenant', 'active', 5, NULL, NULL);",
    ).await?;

    // Record merge redirects 106 -> 1 and 107 -> 71 through MutationBoundary.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, admin.mutation_context("batch_authz.redirect"))
            .await?;
        records
            .redirect(&mut tx, &admin, CASE_KIND, "106", "1")
            .await?;
        records
            .redirect(&mut tx, &admin, CASE_KIND, "107", "71")
            .await?;
        tx.commit().await?;
    }

    // Seed 100 tickets pointing at cases 1..=100, plus tickets for merged/deleted/null subjects.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO batch_authz_tickets(id,tenant_id,title,case_id)
         SELECT n, 1, 'Ticket ' || lpad(n::text, 3, '0'), n FROM generate_series(1, 100) n;
         INSERT INTO batch_authz_tickets(id,tenant_id,title,case_id) VALUES
            (101, 1, 'Ticket Merged Manager', 106),
            (102, 1, 'Ticket Merged Staff', 107),
            (103, 1, 'Ticket Deleted Case', 104),
            (104, 1, 'Ticket No Case', NULL);",
        )
        .await?;

    let mut checks = Checks { failed: 0 };

    // -------------------------------------------------------------------------
    // 1. Scale & query-count proof: 10-record vs 100-record list
    // -------------------------------------------------------------------------
    let ten_refs: Vec<Reference> = (1..=10)
        .map(|i| Reference::new(CASE_KIND, i.to_string()))
        .collect();
    let hundred_refs: Vec<Reference> = (1..=100)
        .map(|i| Reference::new(CASE_KIND, i.to_string()))
        .collect();
    let hundred_ids: Vec<String> = (1..=100).map(|i| i.to_string()).collect();

    // Warm catalog/plans once so pg_stat_user_tables measures steady-state list reads.
    let _ = records.resolve(db, &admin, &ten_refs).await?;

    // 10-record resolve
    reset_counters();
    let before_10 = scan_snapshot(db).await?;
    let res_10 = records.resolve(db, &admin, &ten_refs).await?;
    let after_10 = scan_snapshot(db).await?;
    let (delta_10, total_10) = scan_delta(&before_10, &after_10);
    let cases_scans_10 = delta_10.get("batch_authz_cases").copied().unwrap_or(0);
    checks.check(
        "10-record resolve uses 1 batched authorize_many call",
        res_10.iter().filter(|r| r.label.is_some()).count() == 10
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && BATCH_AUTHZ.load(Ordering::SeqCst) == 1,
        format!(
            "named={}, single={}, batch={}, case_scans={cases_scans_10}, total_scans={total_10}",
            res_10.iter().filter(|r| r.label.is_some()).count(),
            SINGLE_AUTHZ.load(Ordering::SeqCst),
            BATCH_AUTHZ.load(Ordering::SeqCst),
        ),
    );

    // 100-record resolve (Admin, Reach::All)
    reset_counters();
    let before_100 = scan_snapshot(db).await?;
    let res_100 = records.resolve(db, &admin, &hundred_refs).await?;
    let after_100 = scan_snapshot(db).await?;
    let (delta_100, total_100) = scan_delta(&before_100, &after_100);
    let cases_scans_100 = delta_100.get("batch_authz_cases").copied().unwrap_or(0);
    let redirect_scans_100 = delta_100
        .get("base_records_redirects")
        .copied()
        .unwrap_or(0);
    checks.check(
        "100-record resolve stays O(1) in calls and table scans",
        res_100.iter().filter(|r| r.label.is_some()).count() == 100
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && BATCH_AUTHZ.load(Ordering::SeqCst) == 1
            && cases_scans_100 <= 4
            && cases_scans_100 == cases_scans_10
            && redirect_scans_100 <= 2
            && total_100 <= total_10 + 20
            && total_100 <= 500,
        format!(
            "named={}, single={}, batch={}, case_scans={cases_scans_100} (10-row={cases_scans_10}), redirect_scans={redirect_scans_100}, total_scans={total_100} (10-row={total_10})",
            res_100.iter().filter(|r| r.label.is_some()).count(),
            SINGLE_AUTHZ.load(Ordering::SeqCst),
            BATCH_AUTHZ.load(Ordering::SeqCst),
        ),
    );

    // 100-record resolve_on (Manager, Reach::Team — expects 70 readable: 35 own + 35 teammate)
    reset_counters();
    let before_on = scan_snapshot(db).await?;
    let res_team = {
        let client = db.get_mut().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let out = records.resolve_on(&tx, &manager, &hundred_refs).await?;
        tx.commit().await?;
        out
    };
    let after_on = scan_snapshot(db).await?;
    let (delta_on, total_on) = scan_delta(&before_on, &after_on);
    let cases_scans_on = delta_on.get("batch_authz_cases").copied().unwrap_or(0);
    checks.check(
        "100-record resolve_on with Reach::Team stays O(1) and returns 70 rows",
        res_team.iter().filter(|r| r.label.is_some()).count() == 70
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && BATCH_AUTHZ.load(Ordering::SeqCst) == 1
            && cases_scans_on <= 4
            && total_on <= 500,
        format!(
            "named={}, single={}, batch={}, case_scans={cases_scans_on}, total_scans={total_on}",
            res_team.iter().filter(|r| r.label.is_some()).count(),
            SINGLE_AUTHZ.load(Ordering::SeqCst),
            BATCH_AUTHZ.load(Ordering::SeqCst),
        ),
    );

    // 100-record Domain API: Records::readable_many on caller's connection (Viewer, Reach::Own -> 35 rows)
    reset_counters();
    let before_rm = scan_snapshot(db).await?;
    let readable_own = {
        let client = db.get().await?;
        records
            .readable_many(&**client, &viewer, CASE_KIND, &hundred_ids)
            .await?
    };
    let after_rm = scan_snapshot(db).await?;
    let (delta_rm, total_rm) = scan_delta(&before_rm, &after_rm);
    let cases_scans_rm = delta_rm.get("batch_authz_cases").copied().unwrap_or(0);
    checks.check(
        "100-record Records::readable_many (Domain API, Reach::Own) uses 1 batch call and <= 2 owner scans",
        readable_own.len() == 35
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && BATCH_AUTHZ.load(Ordering::SeqCst) == 1
            && cases_scans_rm <= 2
            && total_rm <= 400,
        format!(
            "readable={}, single={}, batch={}, case_scans={cases_scans_rm}, total_scans={total_rm}",
            readable_own.len(),
            SINGLE_AUTHZ.load(Ordering::SeqCst),
            BATCH_AUTHZ.load(Ordering::SeqCst),
        ),
    );

    // 100-record Denied actor (Contractor lacks CASE_VIEW -> 0 visible, 0 owner scans)
    reset_counters();
    let before_denied = scan_snapshot(db).await?;
    let denied_resolved = records.resolve(db, &contractor, &hundred_refs).await?;
    let denied_many = {
        let client = db.get().await?;
        records
            .readable_many(&**client, &contractor, CASE_KIND, &hundred_ids)
            .await?
    };
    let after_denied = scan_snapshot(db).await?;
    let (delta_denied, total_denied) = scan_delta(&before_denied, &after_denied);
    let cases_scans_denied = delta_denied.get("batch_authz_cases").copied().unwrap_or(0);
    checks.check(
        "100-record denied actor sees 0 rows and performs 0 owner table scans",
        denied_resolved.iter().all(|r| r.label.is_none())
            && denied_many.is_empty()
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && cases_scans_denied == 0,
        format!(
            "resolved_named={}, readable_many={}, case_scans={cases_scans_denied}, total_scans={total_denied}",
            denied_resolved.iter().filter(|r| r.label.is_some()).count(),
            denied_many.len(),
        ),
    );

    // -------------------------------------------------------------------------
    // 2. Exact parity with single-record oracle across all actors & edge cases
    // -------------------------------------------------------------------------
    let mut mixed_ids: Vec<String> = (1..=108).map(|i| i.to_string()).collect();
    mixed_ids.push("01".into());
    mixed_ids.push("not-a-number".into());
    let mut mixed_refs: Vec<Reference> = mixed_ids
        .iter()
        .map(|id| Reference::new(CASE_KIND, id))
        .collect();
    mixed_refs.push(Reference::new("unmounted.kind", "1"));

    for (label, scope) in [
        ("admin (Reach::All)", &admin),
        ("manager (Reach::Team)", &manager),
        ("viewer (Reach::Own)", &viewer),
        ("contractor (denied list+view)", &contractor),
        ("staff (list allowed, view denied)", &staff),
    ] {
        let oracle = oracle_readable(db, &records, scope, CASE_KIND, &mixed_ids).await?;
        reset_counters();
        let batched_many = {
            let client = db.get().await?;
            records
                .readable_many(&**client, scope, CASE_KIND, &mixed_ids)
                .await?
        };
        let batched_refs = {
            let client = db.get().await?;
            records
                .readable_references(&**client, scope, &mixed_refs)
                .await?
        };
        let batched_refs_ids: BTreeSet<String> = batched_refs
            .into_iter()
            .filter(|r| r.kind == CASE_KIND)
            .map(|r| r.id)
            .collect();
        let resolved = records.resolve(db, scope, &mixed_refs).await?;
        let resolved_ids: BTreeSet<String> = resolved
            .iter()
            .filter(|r| r.reference.kind == CASE_KIND && r.label.is_some())
            .map(|r| r.reference.id.clone())
            .collect();
        let unmounted_ok = resolved
            .iter()
            .find(|r| r.reference.kind == "unmounted.kind")
            .is_some_and(|r| r.label.is_none());
        checks.check(
            &format!("parity with single-record oracle for {label}"),
            batched_many == oracle
                && batched_refs_ids == oracle
                && resolved_ids == oracle
                && unmounted_ok
                && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0,
            format!(
                "oracle={}, readable_many={}, readable_refs={}, resolved={}",
                oracle.len(),
                batched_many.len(),
                batched_refs_ids.len(),
                resolved_ids.len(),
            ),
        );
    }

    // -------------------------------------------------------------------------
    // 3. Picker search uses batched select_many and excludes retired cases
    // -------------------------------------------------------------------------
    reset_counters();
    let retired_hits = records.search(db, &admin, &[CASE_KIND], "Retired").await?;
    let active_hits = records.search(db, &viewer, &[CASE_KIND], "Case 0").await?;
    checks.check(
        "picker search uses select_many, excludes retired, enforces Reach::Own",
        retired_hits.is_empty()
            && !active_hits.is_empty()
            && active_hits.iter().all(|h| {
                let id: i64 = h.id.parse().unwrap_or(0);
                (36..=70).contains(&id)
            })
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && SINGLE_SELECT.load(Ordering::SeqCst) == 0
            && BATCH_SELECT.load(Ordering::SeqCst) >= 1,
        format!(
            "retired_hits={}, viewer_hits={}, single_select={}, batch_select={}",
            retired_hits.len(),
            active_hits.len(),
            SINGLE_SELECT.load(Ordering::SeqCst),
            BATCH_SELECT.load(Ordering::SeqCst),
        ),
    );

    reset_counters();
    let before_search = scan_snapshot(db).await?;
    let denied_hits = records.search(db, &staff, &[CASE_KIND], "Case 0").await?;
    let after_search = scan_snapshot(db).await?;
    let (search_delta, _) = scan_delta(&before_search, &after_search);
    let search_scans = search_delta.get("batch_authz_cases").copied().unwrap_or(0);
    checks.check(
        "picker search batches 99 listable candidates denied view",
        denied_hits.is_empty()
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && SINGLE_SELECT.load(Ordering::SeqCst) == 0
            && (2..=3).contains(&BATCH_AUTHZ.load(Ordering::SeqCst))
            && BATCH_SELECT.load(Ordering::SeqCst) == 0
            && search_scans <= 6,
        format!(
            "hits={}, single_authz={}, batch_authz={}, single_select={}, batch_select={}, case_scans={search_scans}",
            denied_hits.len(),
            SINGLE_AUTHZ.load(Ordering::SeqCst),
            BATCH_AUTHZ.load(Ordering::SeqCst),
            SINGLE_SELECT.load(Ordering::SeqCst),
            BATCH_SELECT.load(Ordering::SeqCst),
        ),
    );

    let candidates: Vec<String> = (100..=103).map(|id| id.to_string()).collect();
    let mut selectable = BTreeSet::new();
    {
        let client = db.get().await?;
        for id in &candidates {
            if CASES.select(&**client, &admin, id).await? == Access::Readable {
                selectable.insert(id.clone());
            }
        }
    }
    reset_counters();
    let hits = records.search(db, &admin, &[CASE_KIND], "Case 10").await?;
    let hit_ids: BTreeSet<String> = hits.iter().map(|hit| hit.id.clone()).collect();
    checks.check(
        "picker search matches single-record selection across active and retired candidates",
        selectable == BTreeSet::from(["100".to_owned()])
            && hit_ids == selectable
            && SINGLE_AUTHZ.load(Ordering::SeqCst) == 0
            && SINGLE_SELECT.load(Ordering::SeqCst) == 0
            && BATCH_SELECT.load(Ordering::SeqCst) >= 1,
        format!("hits={hit_ids:?}, oracle={selectable:?}"),
    );

    // -------------------------------------------------------------------------
    // 4. Grid report path (report_page + report_summary on 100-subject table) uses batched SubjectAccess
    // -------------------------------------------------------------------------
    let page_spec = PageSpec {
        bounds: Bounds::default(),
        filters: Vec::new(),
        sorts: Vec::new(),
        timezone: "UTC".into(),
        limit: 100,
        offset: 0,
    };
    for (label, scope, expected_page_rows, expected_total_rows) in [
        // 100 base tickets + 101 (merged->1) + 102 (merged->71) + 104 (NULL subject) = 103
        ("admin (Reach::All)", &admin, 100usize, 103i64),
        // 70 base tickets + 101 (merged->1, Manager's) + 104 (NULL subject) = 72
        ("manager (Reach::Team)", &manager, 72usize, 72i64),
        // 35 base tickets + 104 (NULL subject) = 36
        ("viewer (Reach::Own)", &viewer, 36usize, 36i64),
        // 0 base tickets + 104 (NULL subject) = 1
        ("contractor (denied)", &contractor, 1usize, 1i64),
        // 0 base tickets + 104 (NULL subject) = 1
        ("staff (list allowed, view denied)", &staff, 1usize, 1i64),
    ] {
        reset_counters();
        let (keys, proj, _) = bilibi_grid::report_page(
            db,
            scope,
            "batch_authz_tickets",
            &page_spec,
            &["title", "case_id"],
            &[],
            None,
        )
        .await?;
        let page_batch = BATCH_AUTHZ.load(Ordering::SeqCst);
        let page_single = SINGLE_AUTHZ.load(Ordering::SeqCst);

        reset_counters();
        let sum = bilibi_grid::report_summary(
            db,
            scope,
            "batch_authz_tickets",
            &SummarySpec {
                bounds: Bounds::default(),
                filters: Vec::new(),
                groupings: Vec::new(),
                measures: Vec::new(),
                min_count: None,
                timezone: "UTC".into(),
                max_groups: 1,
            },
        )
        .await?;
        let sum_batch = BATCH_AUTHZ.load(Ordering::SeqCst);
        let sum_single = SINGLE_AUTHZ.load(Ordering::SeqCst);

        checks.check(
            &format!("Grid report_page + report_summary with 100 subjects batched for {label}"),
            proj.rows.len() == expected_page_rows
                && keys.total == expected_total_rows
                && sum.total.rows == expected_total_rows
                && page_single == 0
                && (1..=4).contains(&page_batch)
                && sum_single == 0
                && (1..=2).contains(&sum_batch),
            format!(
                "page_rows={} (exp {expected_page_rows}), total={} (exp {expected_total_rows}), sum_rows={}, page_batch={page_batch}, sum_batch={sum_batch}",
                proj.rows.len(),
                keys.total,
                sum.total.rows,
            ),
        );
    }

    // -------------------------------------------------------------------------
    // 5. Core RecordOwner batching (100 companies + persons, products, teams, documents, activities)
    // -------------------------------------------------------------------------
    db.get().await?.batch_execute(
        "INSERT INTO companies(id,tenant_id,name,code,status,email)
         SELECT n, 1, 'Batch Company ' || n, 'batch_co_' || n, 'active', 'co' || n || '@example.test'
         FROM generate_series(101, 200) n ON CONFLICT DO NOTHING;
         INSERT INTO companies(id,tenant_id,name,code,status,email,deleted_at)
         VALUES (201, 1, 'Deleted Batch Co', 'deleted_batch_co', 'active', 'del@example.test', now()) ON CONFLICT DO NOTHING;
         INSERT INTO persons(id,tenant_id,code,name,kind,retired_at)
         SELECT n, 1, 'batch_person_' || n, 'Batch Person ' || n, 'human', CASE WHEN n = 200 THEN now() ELSE NULL END
         FROM generate_series(101, 200) n ON CONFLICT DO NOTHING;
         INSERT INTO core_products(id,tenant_id,code,name,kind,base_unit,status) OVERRIDING SYSTEM VALUE VALUES
            (101, 1, 'BP-ACT', 'Batch Active Product', 'goods', 'ea', 'active'),
            (102, 1, 'BP-RET', 'Batch Retired Product', 'goods', 'ea', 'retired')
         ON CONFLICT DO NOTHING;
         INSERT INTO core_teams(id,tenant_id,name,kind,company_id) OVERRIDING SYSTEM VALUE VALUES
            (201, 1, 'Tenant Wide Team', 'operations', NULL),
            (202, 1, 'Company 1 Team', 'operations', 1),
            (203, 1, 'Unreachable Company Team', 'operations', 101)
         ON CONFLICT DO NOTHING;
         INSERT INTO core_documents(id,tenant_id,company_id,name,publish_date,source,category,document_type,status,revision,last_revision_at,created_by) OVERRIDING SYSTEM VALUE VALUES
            (301, 1, 1, 'Visible Doc', CURRENT_DATE, 'internal', 'general', 'file', 'active', 1, now(), 4),
            (302, 1, 1, 'Private Doc', CURRENT_DATE, 'internal', 'general', 'file', 'active', 1, now(), 4)
         ON CONFLICT DO NOTHING;
         INSERT INTO core_document_access(tenant_id,document_id,user_id,can_view,granted_by) VALUES
            (1, 301, 4, true, 4), (1, 301, 2, true, 4), (1, 302, 4, true, 4)
         ON CONFLICT DO NOTHING;
         INSERT INTO core_activities(id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by) OVERRIDING SYSTEM VALUE VALUES
            (401, 1, 1, 'Viewer Own Activity', NULL, NULL, NULL, false, 2, 2),
            (402, 1, 1, 'Shared On Company', NULL, 'company', '1', true, 4, 4),
            (403, 1, 1, 'Private Admin Activity', NULL, NULL, NULL, false, 4, 4)
         ON CONFLICT DO NOTHING;
         INSERT INTO core_activity_tags(tenant_id,activity_id,code) VALUES (1,401,'note'),(1,402,'note'),(1,403,'note')
         ON CONFLICT DO NOTHING;",
    ).await?;

    // Grant viewer Core view capabilities so every Core RecordOwner batch path is exercised.
    let _ = create_role(
        db,
        &grants,
        &admin,
        "batch_core_reader",
        "Core Reader",
        &[
            ("admin.company.view", Reach::All),
            ("admin.person.view", Reach::All),
            ("admin.address.view", Reach::All),
            ("admin.user.view", Reach::All),
            ("products.view", Reach::All),
            ("teams.view", Reach::All),
            ("core.document.view", Reach::All),
            ("core.activity.view", Reach::All),
        ],
        viewer.user(),
    )
    .await?;

    let hundred_co_refs: Vec<Reference> = (101..=200)
        .map(|i| Reference::new("company", i.to_string()))
        .collect();
    let _ = records.resolve(db, &admin, &hundred_co_refs[..5]).await?;
    let before_co = scan_snapshot(db).await?;
    let resolved_co = records.resolve(db, &admin, &hundred_co_refs).await?;
    let after_co = scan_snapshot(db).await?;
    let (delta_co, total_co) = scan_delta(&before_co, &after_co);
    let co_scans = delta_co.get("companies").copied().unwrap_or(0);
    checks.check(
        "100 Core companies resolve stays O(1) in scans",
        resolved_co.iter().filter(|r| r.label.is_some()).count() == 100
            && co_scans <= 4
            && total_co <= 500,
        format!("named=100, company_scans={co_scans}, total_scans={total_co}"),
    );

    // Core parity across all 8 Core RecordOwner kinds for viewer
    for (kind, ids) in [
        (
            "company",
            vec!["1".into(), "101".into(), "201".into(), "100".into()],
        ),
        ("person", vec!["101".into(), "200".into(), "999999".into()]),
        ("address", vec!["1".into(), "999999".into()]),
        ("user", vec!["1".into(), "4".into(), "5".into()]),
        ("product", vec!["101".into(), "102".into(), "999999".into()]),
        ("team", vec!["201".into(), "202".into(), "203".into()]),
        ("core.document.document", vec!["301".into(), "302".into()]),
        (
            "core.activity.activity",
            vec!["401".into(), "402".into(), "403".into()],
        ),
    ] {
        let oracle = oracle_readable(db, &records, &viewer, kind, &ids).await?;
        let batched = {
            let client = db.get().await?;
            records
                .readable_many(&**client, &viewer, kind, &ids)
                .await?
        };
        checks.check(
            &format!("Core {kind} batched readable_many matches single-record oracle"),
            batched == oracle,
            format!("batched={batched:?}, oracle={oracle:?}"),
        );
    }

    // Verify ProductRecords::select_many excludes retired product 102 while keeping active 101.
    let product_hits = records.search(db, &viewer, &["product"], "Batch").await?;
    let product_hit_ids: BTreeSet<String> = product_hits.into_iter().map(|h| h.id).collect();
    checks.check(
        "Core product search (select_many) includes active 101 and excludes retired 102",
        product_hit_ids.contains("101") && !product_hit_ids.contains("102"),
        format!("product_hit_ids={product_hit_ids:?}"),
    );

    // Verify resolve_on refuses READ COMMITTED as before.
    let rc_err = {
        let client = db.get_mut().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let res = records.resolve_on(&tx, &admin, &ten_refs).await;
        tx.rollback().await?;
        res
    };
    checks.check(
        "resolve_on still refuses READ COMMITTED",
        matches!(rc_err, Err(Error::Invalid)),
        format!("result={rc_err:?}"),
    );

    if checks.failed > 0 {
        return Err(format!("{} check(s) failed", checks.failed).into());
    }
    println!("all batched record authorization checks passed");
    Ok(())
}
