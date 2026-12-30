//! How a change reads in History, on a disposable migrated database, through
//! the panel the host mounts and the operation AI connections read: names in
//! place of ids and never a name the reader may not see, dates without a time,
//! saves that changed nothing left out, hidden fields, lists row by row, and
//! rows another module keeps beside the record. Who may open a History at all
//! is `page-history`. Each line is `ok` or `FAIL`; the run fails if any does.
//!
//!   BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes DATABASE_URL=... APP_ORIGIN=... \
//!     cargo run -p bilibi-audit-views --example history-reading
//!
//! The walkthrough's own pages and audit kinds stand for a Domain's.
use bilibi_authz::history::{
    holds_any, Editors, HistoryOwner, PartOwner, Reader as Reads, Shows, Trail, TrailSet,
};
use bilibi_database::{Db, MutationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[path = "support/history.rs"]
mod support;
use support::{refused, shows, write, Failure, Proof, Reader};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PAGES: &str = "base/audit_views.walkthrough";
const EDIT: &str = "admin.company.update";
const ORDER: &str = "walkthrough.order";
const LINE: &str = "walkthrough.line";
const NOTE: &str = "walkthrough.note";

bilibi_authz::page_history!(
    "base/audit_views",
    PAGES,
    ["order"],
    Shows::Record {
        kinds: &[ORDER],
        id: "id",
        editors: Editors::AnyOf {
            keys: &[EDIT],
            table: "companies"
        },
    },
    hiding: ["request_id"],
);
bilibi_authz::page_history!(
    "base/audit_views",
    PAGES,
    ["lines"],
    Shows::Owner {
        owner: &Lines,
        query: &[]
    }
);
bilibi_authz::history_names!(
    "base/audit_views",
    [ORDER],
    [
        ("unit", "company_department_types"),
        ("opened_by", "users"),
        ("branch", "companies"),
    ]
);
bilibi_authz::history_part!("base/audit_views", ORDER, &Notes);

/// The lines of the order on the page, found by a field the page hides.
struct Lines;
impl HistoryOwner for Lines {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reads,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(order) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
                return Ok(None);
            };
            if reader == Reads::Editor && !holds_any(db, scope, &[EDIT]).await? {
                return Ok(None);
            }
            let lines = TrailSet::new(LINE, "Line", &["item", "opened_by_user_id"])
                .holding("order", order)
                .overriding();
            Ok(Some(Trail::listing(vec![lines]).hiding(&["order"])))
        })
    }
}

/// Another module's notes on an order, under ids of their own.
struct Notes;
impl PartOwner for Notes {
    fn sets<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        id: &'a str,
        reader: Reads,
    ) -> ProofFuture<'a, Vec<TrailSet>> {
        Box::pin(async move {
            let Ok(order) = id.parse::<i64>() else {
                return Ok(Vec::new());
            };
            if reader == Reads::Editor && !holds_any(db, scope, &["admin.address.list"]).await? {
                return Ok(Vec::new());
            }
            Ok(vec![
                TrailSet::new(NOTE, "Note", &["subject"]).holding("order", order)
            ])
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_DISPOSABLE_AUDIT_FIXTURE").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes and point DATABASE_URL at a disposable database."
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES
             (1,1,'admin.address.list',true),(1,3,'admin.audit.log.list',true),
             (1,7,'admin.address.list',false),(1,7,'admin.company.list',false) ON CONFLICT DO NOTHING",
        )
        .await?;
    let admin = Reader::sign_in(&app, db, "admin@example.test").await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let viewer = Reader::sign_in(&app, db, "viewer@example.test").await?;
    let contractor = Reader::sign_in(&app, db, "contractor@example.test").await?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let mut names = Vec::new();
    for id in [1_i64, 2, 100] {
        let row = db
            .get()
            .await?
            .query_one("SELECT name FROM companies WHERE id=$1", &[&id])
            .await?;
        names.push(row.get::<_, String>(0));
    }
    let [first, second, foreign] = &names[..] else {
        return Err("the fixture has three companies".into());
    };
    let mut proof = Proof::default();
    let change = async |db: &mut Db, kind: &'static str, id: i64, old: Value, new: Value| {
        write(db, &boundary, &admin.scope, kind, id, old, new).await
    };
    let page = async |reader: &Reader<'_>, db: &mut Db, operation: &'static str, id: i64| {
        reader
            .page(db, PAGES, operation, json!({"id": id.to_string()}))
            .await
    };

    println!("-- a page without a change yet");
    let empty = page(&manager, db, "order", 1).await?;
    proof.check(
        "whoever may edit has the control, with no number",
        shows(&empty, "No history yet") && shows(&empty, "History</button>"),
    );
    proof.check(
        "and whoever may not has none",
        refused(&page(&viewer, db, "order", 1).await?),
    );

    println!("-- names in place of ids");
    change(
        db,
        ORDER,
        1,
        json!({"worker_user_id": 2, "opened_by": 3, "unit": 1, "branch": 1, "sold_to_company_id": 1, "customer": {"kind": "organisation", "id": 1}, "partner_company_id": 1}),
        json!({"worker_user_id": 7, "opened_by": 4, "unit": 2, "branch": 2, "sold_to_company_id": 2, "customer": {"kind": "organisation", "id": 2}, "partner_company_id": 100}),
    )
    .await?;
    let trail = page(&manager, db, "order", 1).await?;
    proof.check(
        "an account in any role is named, under the role",
        shows(&trail, "Lee Viewer")
            && shows(&trail, "Kim Contractor")
            && shows(&trail, "Worker")
            && !shows(&trail, "Worker user"),
    );
    proof.check(
        "so is one whose field the owner declared",
        shows(&trail, "Sam Staff") && shows(&trail, "Alex Admin"),
    );
    proof.check(
        "a record is named by what the owner of the table says",
        shows(&trail, "Engineering") && shows(&trail, "Operations"),
    );
    proof.check(
        "a company the reader may see is named",
        shows(&trail, first) && shows(&trail, second),
    );
    proof.check(
        "a company of another workspace keeps its number",
        !shows(&trail, foreign) && shows(&trail, "Company #100"),
    );
    let theirs = page(&contractor, db, "order", 1).await?;
    proof.check(
        "a company the reader may not see keeps its number, in every field",
        !shows(&theirs, first) && shows(&theirs, "Company #1"),
    );
    change(
        db,
        "company",
        2,
        json!({"parent_id": null}),
        json!({"parent_id": 1}),
    )
    .await?;
    let read = contractor.ai(db, "/companies/2").await?;
    proof.check(
        "and an AI reads no more",
        has(&read, "Company #1") && !has(&read, first),
    );

    println!("-- dates and times");
    change(
        db,
        ORDER,
        2,
        json!({"due_on": "2025-02-01", "sent_at": "2025-02-01T00:30:00Z", "closed_at": null}),
        json!({"due_on": "2025-02-03", "sent_at": "2025-02-04T00:30:00Z", "closed_at": std::time::SystemTime::UNIX_EPOCH}),
    )
    .await?;
    change(
        db,
        "company",
        2,
        json!({"founded_on": "2025-02-01"}),
        json!({"founded_on": "2025-02-03"}),
    )
    .await?;
    let trail = page(&manager, db, "order", 2).await?;
    proof.check(
        "a date has no time",
        shows(&trail, "03 Feb 2025<") || shows(&trail, "3 Feb 2025<"),
    );
    proof.check(
        "a time follows the page's clock in either stored shape",
        !shows(&trail, "1970-01-01T00:00:00Z<")
            && !shows(&trail, "2025-02-04T00:30:00Z<")
            && shows(&trail, "<time"),
    );
    let read = manager.ai(db, "/companies/2").await?;
    proof.check(
        "and an AI reads the date alone",
        has(&read, "\"2025-02-03\"") && !has(&read, "2025-02-03T"),
    );

    println!("-- saves that changed nothing");
    change(
        db,
        ORDER,
        3,
        json!({"status": "open"}),
        json!({"status": "REAL-CHANGE"}),
    )
    .await?;
    for _ in 0..60 {
        change(
            db,
            ORDER,
            3,
            json!({"status": "same", "note": null, "version": 1, "request_id": 5}),
            json!({"status": "same", "note": "", "version": 2, "request_id": 6}),
        )
        .await?;
    }
    let trail = page(&manager, db, "order", 3).await?;
    proof.check(
        "are left out, with those that changed only a hidden field",
        shows(&trail, "History (1)")
            && !shows(&trail, "No field changes")
            && !shows(&trail, "Request"),
    );
    proof.check(
        "and do not push out a real change",
        shows(&trail, "REAL-CHANGE"),
    );

    println!("-- a record found by a hidden field");
    change(
        db,
        LINE,
        9001,
        Value::Null,
        json!({"order": 4, "item": "BOLT", "opened_by_user_id": 2, "quantity": 12}),
    )
    .await?;
    change(
        db,
        LINE,
        9001,
        json!({"order": 4, "item": "BOLT", "opened_by_user_id": 2, "quantity": 12}),
        json!({"order": 4, "item": "BOLT", "opened_by_user_id": 2, "quantity": 15}),
    )
    .await?;
    change(
        db,
        LINE,
        9002,
        json!({"order": 4, "item": "DISCARDED", "quantity": 1}),
        Value::Null,
    )
    .await?;
    let trail = page(&manager, db, "lines", 4).await?;
    proof.check(
        "keeps its heading, with the name behind an id",
        shows(&trail, "Line · BOLT · Lee Viewer"),
    );
    proof.check(
        "and shows the hidden field nowhere",
        !shows(&trail, ">Order<"),
    );
    proof.check(
        "an added row reads Added, not Set",
        shows(&trail, "Added") && !shows(&trail, ">Set<"),
    );
    proof.check(
        "a removed row stays",
        shows(&trail, "Line · DISCARDED") && shows(&trail, "Deleted"),
    );
    proof.check(
        "an empty page of an editor has the control",
        shows(&page(&manager, db, "lines", 5).await?, "No history yet"),
    );

    println!("-- lists");
    change(
        db,
        ORDER,
        5,
        json!({"parts": [
            {"key": "a", "title": "Revenue", "sign": "plus"},
            {"key": "b", "title": "Unchanged", "sign": "plus"},
            {"key": "c", "title": "Removed part", "sign": "plus"}]}),
        json!({"parts": [
            {"key": "b", "title": "Unchanged", "sign": "plus"},
            {"key": "a", "title": "Revenue", "sign": "minus"},
            {"key": "d", "title": "Added part", "starts_on": "2025-02-03", "api_token": "TOP-SECRET"}]}),
    )
    .await?;
    change(
        db,
        ORDER,
        6,
        json!([{"day": "Monday", "worker_user_id": 2}]),
        json!([{"day": "Monday", "worker_user_id": 7}, {"day": "Friday", "worker_user_id": 3}]),
    )
    .await?;
    let trail = page(&manager, db, "order", 5).await?;
    proof.check(
        "a changed row shows what changed in it",
        shows(&trail, "Parts › Revenue › Sign") && shows(&trail, "minus"),
    );
    proof.check(
        "an added and a removed row show whole, and an unchanged one does not",
        shows(&trail, "Parts › Added part")
            && shows(&trail, "Parts › Removed part")
            && !shows(&trail, "Parts › Unchanged"),
    );
    proof.check(
        "beside its name, with dates as dates",
        shows(&trail, "Starts on: 03 Feb 2025") || shows(&trail, "Starts on: 3 Feb 2025"),
    );
    proof.check("a new order shows", shows(&trail, "Parts › Order"));
    proof.check("a secret in a row does not", !shows(&trail, "TOP-SECRET"));
    let trail = page(&manager, db, "order", 6).await?;
    proof.check(
        "values that are a list show their rows, with names",
        shows(&trail, "Kim Contractor") && shows(&trail, "Friday") && shows(&trail, "Sam Staff"),
    );

    println!("-- rows another module keeps beside the record");
    change(
        db,
        NOTE,
        9101,
        Value::Null,
        json!({"order": 1, "subject": "NOTE-ONE", "text": "NOTE-TEXT"}),
    )
    .await?;
    change(
        db,
        NOTE,
        9102,
        Value::Null,
        json!({"order": 2, "subject": "NOTE-TWO"}),
    )
    .await?;
    let trail = page(&manager, db, "order", 1).await?;
    proof.check(
        "join it under a heading, those of this record only",
        shows(&trail, "Note · NOTE-ONE")
            && shows(&trail, "NOTE-TEXT")
            && !shows(&trail, "NOTE-TWO"),
    );
    proof.check(
        "for whoever the other module admits",
        !shows(&page(&contractor, db, "order", 1).await?, "NOTE-ONE"),
    );

    if proof.failed.is_empty() {
        println!("History reading walkthrough passed");
        Ok(())
    } else {
        Err(format!("{} checks failed: {:?}", proof.failed.len(), proof.failed).into())
    }
}

fn has(answer: &Option<String>, text: &str) -> bool {
    answer.as_ref().is_some_and(|answer| answer.contains(text))
}
