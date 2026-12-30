//! Proof of `Searchable::checked()`: a kind whose owner's read rule is not a
//! row filter of its Grid source has each match put to that owner before it is
//! counted and listed, so the search box, a results page and
//! `base.search.records` never show or count a record the reader may not
//! open, pages stay full, and a count past the owner's bound says "or more".
//!
//! The fixture module's notes are all in its Grid source; its record owner
//! withholds a note from the one account named on it, a rule the source does
//! not express.
//!
//! ```sh
//! BILIBI_CHECKED_SEARCH=disposable cargo run -p bilibi-search --example checked-kinds-walkthrough --locked
//! ```
//!
//! on an empty disposable database: it migrates the fixture module with the
//! rest.
use bilibi_agent_api::Registry;
use bilibi_database::{Db, Error};
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_module_registry::{
    contributions::{Access, CompanyScope, Method, Route, ROUTES},
    Contribution, Layer, Module, Provenance, Service,
};
use bilibi_records::{RecordKind, RecordOwner};
use bilibi_search::{Found, Search, Searchable};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use bilibi_ui::page::{Page, PageBody, PageFuture, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
// The manager searches records, as Authz's built-in Staff role does.
inventory::submit! { Contribution::new(bilibi_authz::VOCABULARY, "walkthrough.checked_search", Provenance { module: "base/search", source: file!(), line: line!() }, &bilibi_authz::VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[], system_principals: &[],
    roles: &[bilibi_authz::RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false,
        capabilities: &[bilibi_search::SEARCH] }],
}) }

type Failure = Box<dyn std::error::Error>;

const MODULE: &str = "reference/checked_notes";
const NOTE_KIND: &str = "reference.checked_note";
const TABLE: &str = "reference_checked_notes";
const PAGES: &str = "reference/checked_notes.pages";
/// Held by the fixture's manager and admin roles.
const VIEW: &str = "companies.view";

macro_rules! here {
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
    dependencies: &["base/database", "base/grid", "base/records", "base/search", "base/tenancy", "base/ui"],
    migrations: &[(
        "reference-checked-notes-001-notes",
        "CREATE TABLE reference_checked_notes(id bigserial PRIMARY KEY, tenant_id bigint NOT NULL, title text NOT NULL, withheld_from bigint,
             search_vector tsvector GENERATED ALWAYS AS (to_tsvector('simple', bilibi_searchable(title))) STORED);
         CREATE INDEX reference_checked_notes_search ON reference_checked_notes USING gin (search_vector);",
    )],
    services: &[Service { id: PAGES, factory: |_| Ok(Arc::new(PageService::<Scope, Error>(Arc::new(NotePage)))) }],
} }

static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[TableDecl::new(
        TABLE,
        "Checked notes",
        VIEW,
        Source::tenant(
            "SELECT id,title,search_vector FROM reference_checked_notes WHERE tenant_id=$1",
        ),
        "id",
        &[
            Field::new("id", "ID", FieldType::Integer).protected(),
            Field::new("title", "Title", FieldType::String).protected(),
            Field::new("search_vector", "Search terms", FieldType::String).hidden(),
        ],
    )
    .label_field("title")
    .record_types(&[NOTE_KIND])],
    links: &[],
};
bilibi_grid::contribute!(
    "reference/checked_notes",
    "reference/checked_notes.grid",
    &GRID
);

/// Reads a note unless it is withheld from the reader.
struct Notes;
impl RecordOwner for Notes {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, bilibi_records::Access> {
        Box::pin(async move {
            use bilibi_records::Access;
            let Ok(id) = id.parse::<i64>() else {
                return Ok(Access::NotFound);
            };
            match bilibi_authz::authorize_proof(client, scope, VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(Access::Forbidden),
                Err(error) => return Err(error),
            }
            let row = client
                .query_opt(
                    "SELECT withheld_from IS DISTINCT FROM $3 AS open FROM reference_checked_notes WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &id, &scope.user()],
                )
                .await?;
            Ok(match row.map(|row| row.get::<_, bool>("open")) {
                Some(true) => Access::Readable,
                Some(false) => Access::Forbidden,
                None => Access::NotFound,
            })
        })
    }
    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(BTreeSet::new());
            }
            match bilibi_authz::authorize_proof(client, scope, VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(BTreeSet::new()),
                Err(error) => return Err(error),
            }
            let keys: Vec<i64> = ids.iter().filter_map(|id| id.parse().ok()).collect();
            let rows = client
                .query(
                    "SELECT id FROM reference_checked_notes WHERE tenant_id=$1 AND id=ANY($2) AND withheld_from IS DISTINCT FROM $3",
                    &[&scope.tenant(), &keys, &scope.user()],
                )
                .await?;
            Ok(rows
                .iter()
                .map(|row| row.get::<_, i64>("id").to_string())
                .collect())
        })
    }
}
static NOTES: Notes = Notes;
bilibi_records::declare!(
    "reference/checked_notes",
    RecordKind::new(NOTE_KIND, TABLE, &NOTES).page("/reference-checked-notes/{id}")
);

static SEARCH: Searchable = Searchable::new(
    TABLE,
    "title",
    "search_vector",
    "/reference-checked-notes/{id}",
)
.normalized()
.checked();
bilibi_search::contribute!(
    "reference/checked_notes",
    "reference/checked_notes.search",
    &SEARCH
);

struct NotePage;
impl Page<Scope, Error> for NotePage {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            Ok(PageBody {
                html: "<p>Note</p>".into(),
                live: false,
                title: None,
            })
        })
    }
}
inventory::submit! { Contribution::new(ROUTES, "reference/checked_notes.note", here!(), &Route {
    method: Method::Get, path: "/reference-checked-notes/{id}", service: PAGES, operation: "note",
    access: Access::Capability(VIEW), framed: true, company_scope: CompanyScope::Tenant,
}) }

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Failure> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

/// The note titles among `found`'s hits, in order.
fn titles(found: &Found) -> Vec<String> {
    found
        .hits
        .iter()
        .filter(|hit| hit.kind.id == TABLE)
        .map(|hit| hit.title.clone())
        .collect()
}

/// The notes' count on a results page, and whether it says "or more".
fn count(found: &Found) -> (u64, bool) {
    found
        .counts
        .iter()
        .find(|count| count.kind.id == TABLE)
        .map_or((0, false), |count| (count.matched, count.capped()))
}

/// The note titles `base.search.records` answers, and the notes' count.
async fn answered(
    db: &mut Db,
    registry: &Registry,
    scope: &Scope,
    q: &str,
) -> Result<(Vec<String>, Value), Failure> {
    let reply = registry
        .read(
            db,
            scope,
            "base.search.records",
            &json!({"q": q, "kind": TABLE}),
        )
        .await?;
    let result = &reply["result"];
    let titles = result["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit["title"].as_str().map(str::to_owned))
        .collect();
    let count = result["counts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|count| count["kind"] == TABLE)
        .cloned()
        .unwrap_or(Value::Null);
    Ok((titles, count))
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_CHECKED_SEARCH").as_deref() != Ok("disposable") {
        return Err("set BILIBI_CHECKED_SEARCH=disposable on an empty disposable DB".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43231")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let manager = login(db, &app, "manager@example.test").await?;
    let admin = login(db, &app, "admin@example.test").await?;
    let search = app.services.get::<Search>(bilibi_search::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    let (tenant, withheld) = (manager.tenant(), manager.user());
    // Two crane notes, one withheld from the manager; thirty ledger notes,
    // every other one withheld; 2,050 quarry notes all withheld but
    // "Quarry 1", so far fewer than the page's bound are readable after the
    // owner was asked about 2,000.
    client
        .execute(
            "INSERT INTO reference_checked_notes(tenant_id,title,withheld_from) VALUES
                 ($1,'Harbour crane survey',NULL),($1,'Harbour crane invoice',$2::bigint)",
            &[&tenant, &withheld],
        )
        .await?;
    client
        .execute(
            "INSERT INTO reference_checked_notes(tenant_id,title,withheld_from)
             SELECT $1, 'Ledger ' || n, CASE WHEN n % 2 = 0 THEN $2::bigint END FROM generate_series(1,30) n",
            &[&tenant, &withheld],
        )
        .await?;
    client
        .execute(
            "INSERT INTO reference_checked_notes(tenant_id,title,withheld_from)
             SELECT $1, 'Quarry ' || n, CASE WHEN n > 1 THEN $2::bigint END FROM generate_series(1,2050) n",
            &[&tenant, &withheld],
        )
        .await?;

    let suggested = search.suggest(db, &manager, "crane").await?;
    prove(
        "the search box shows the manager only the crane note they may open",
        titles(&suggested) == ["Harbour crane survey"],
    )?;
    let page = search.find(db, &manager, "crane", None, 1, 20).await?;
    prove(
        "a results page lists and counts only that note for the manager",
        titles(&page) == ["Harbour crane survey"] && count(&page) == (1, false),
    )?;
    let (hits, counted) = answered(db, &registry, &manager, "crane").await?;
    prove(
        "base.search.records answers the manager the same",
        hits == ["Harbour crane survey"] && counted["matched"] == 1 && counted["capped"] == false,
    )?;
    let page = search.find(db, &manager, "invoice", None, 1, 20).await?;
    prove(
        "a word only the withheld note has finds nothing for the manager",
        titles(&page).is_empty() && count(&page) == (0, false),
    )?;
    let page = search.find(db, &admin, "crane", None, 1, 20).await?;
    prove(
        "the admin, from whom nothing is withheld, finds and counts both",
        titles(&page).len() == 2 && count(&page) == (2, false),
    )?;

    let first = search
        .find(db, &manager, "ledger", Some(TABLE), 1, 10)
        .await?;
    let second = search
        .find(db, &manager, "ledger", Some(TABLE), 2, 10)
        .await?;
    prove(
        "the manager's ledger pages are full: 10 then 5, counted 15",
        titles(&first).len() == 10 && titles(&second).len() == 5 && count(&first) == (15, false),
    )?;
    prove(
        "no ledger note withheld from the manager is on either page",
        titles(&first).iter().chain(&titles(&second)).all(|title| {
            title
                .trim_start_matches("Ledger ")
                .parse::<u32>()
                .is_ok_and(|n| n % 2 == 1)
        }),
    )?;

    let page = search.find(db, &manager, "quarry", None, 1, 20).await?;
    let (_, counted) = answered(db, &registry, &manager, "quarry").await?;
    prove(
        "past the owner's bound the manager's quarry count says or more, with no withheld note listed",
        titles(&page).iter().all(|title| title == "Quarry 1")
            && count(&page).1
            && counted["capped"] == true,
    )?;
    let page = search.find(db, &admin, "quarry", None, 1, 20).await?;
    prove(
        "the admin's quarry count stops at the usual bound",
        count(&page) == (500, true) && titles(&page).len() == 20,
    )?;

    // Two activities of the manager's point at the withheld note: neither the
    // count on a page without them nor an excluded word may tell its name.
    let company = manager.current_company().ok_or("no company")?.get();
    client
        .execute(
            "INSERT INTO principal_capabilities (tenant_id,user_id,capability,is_allowed) VALUES ($1,$2,'core.activity.view',true)
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed = EXCLUDED.is_allowed",
            &[&tenant, &withheld],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_activities(tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
             SELECT $1,$2,'Site visit ' || n,'scheduled',$4,(SELECT id::text FROM reference_checked_notes WHERE title='Harbour crane invoice'),false,$3,$3,now()+interval '1 hour',now()+interval '2 hours' FROM generate_series(1,2) n",
            &[&tenant, &company, &withheld, &NOTE_KIND],
        )
        .await?;
    let past = search
        .find(db, &manager, "invoice", Some("activities"), 9, 20)
        .await?;
    prove(
        "a page past the end counts no activity by its withheld note's name",
        past.hits.is_empty() && past.total(Some("activities")) == 0,
    )?;
    let excluded = search
        .find(db, &manager, "visit -invoice", Some("activities"), 1, 20)
        .await?;
    prove(
        "excluding a word of the withheld note's name hides none of its activities",
        excluded.hits.len() == 2
            && excluded
                .hits
                .iter()
                .all(|hit| !hit.detail.iter().any(|line| line.contains("invoice"))),
    )?;
    println!("checked-kinds walkthrough: all checks passed");
    Ok(())
}
