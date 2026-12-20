//! The Consent panel on a person page, driven through its live events on a
//! migrated disposable database: recording a grant and a withdrawal in the
//! company the form chose saves a new decision, and only an archived company
//! answers that it is archived.
//!
//! The panel is mounted as the person page mounts it, refreshed so it lists the
//! operating companies, then sent the same event a save sends:
//! `edit_decision` for `marketing:email`, then `record` with the company, the
//! choice, where it was captured and the evidence.
//!
//! Environment: BILIBI_DISPOSABLE_CONSENT_DEMO=yes and DATABASE_URL.
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::json;
use std::collections::HashMap;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;
type ConsentPanel = Box<dyn LiveState<Scope, Error>>;

fn check(ok: bool, what: &str) -> Result<(), Failure> {
    if ok {
        println!("  ok: {what}");
        Ok(())
    } else {
        Err(format!("contract violated: {what}").into())
    }
}

/// The event a person's save sends: open the cell, then record what was chosen.
async fn save(
    panel: &mut ConsentPanel,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    company: i64,
    choice: &str,
) -> Result<String, Failure> {
    let open = json!({"type":"edit_decision","key":"marketing:email"});
    panel
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(&open),
        })
        .await?;
    let record = json!({
        "type":"record",
        "company":company.to_string(),
        "granted":choice,
        "captured_on":"web",
        "evidence":"Ticked the box on the form",
    });
    let answer = panel
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(&record),
        })
        .await?;
    Ok(answer.html)
}

/// The stored decision for a company, person 1, marketing email, if any.
async fn stored(db: &mut Db, scope: &Scope, company: i64) -> Result<Option<bool>, Failure> {
    let client = db.get().await?;
    let row = client
        .query_opt(
            "SELECT granted FROM core_consent_current WHERE tenant_id=$1 AND company_id=$2 AND person_id=1 AND purpose='marketing' AND channel='email'",
            &[&scope.tenant(), &company],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_DISPOSABLE_CONSENT_DEMO").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_CONSENT_DEMO=yes: this writes to the database it is given."
                .into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    db.release();
    // The consent purposes are pick-list values, so the production seeds run
    // first, in their own invocation: their App binding is one per process.
    if std::env::args().nth(1).as_deref() == Some("seed") {
        bilibi_web::seed::production(&pool).await?;
        return Ok(());
    }
    let app = bilibi_web::App::new(&pool, "http://localhost:35579")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &login.token).await?;

    println!("== the consent panel saves a grant and a withdrawal");
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("core/consent.pages")?;
    let path: HashMap<String, String> = [
        ("panel", "person-panel-core-consent-person"),
        ("id", "1"),
        ("person_id", "1"),
        ("kinds", "person"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    let query = HashMap::new();
    let mut panel = pages
        .0
        .mount(PageRequest {
            operation: "person",
            scope: Some(&scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
            db,
        })
        .await?
        .ok_or("the consent panel did not mount")?;
    panel
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;

    let html = save(&mut panel, db, &scope, &login.token, 1, "granted").await?;
    check(
        stored(db, &scope, 1).await? == Some(true),
        "recording Granted in company 1 stores a granted decision",
    )?;
    check(
        !html.contains("archived"),
        "company 1 is not archived, so the page does not say it is",
    )?;

    let html = save(&mut panel, db, &scope, &login.token, 1, "withdrawn").await?;
    check(
        stored(db, &scope, 1).await? == Some(false),
        "recording Withdrawn in company 1 stores a withdrawal",
    )?;
    check(
        !html.contains("archived"),
        "a withdrawal from a live company does not say archived either",
    )?;

    println!("== an archived company still says so");
    db.get()
        .await?
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?;
    db.release();
    let html = save(&mut panel, db, &scope, &login.token, 2, "granted").await?;
    check(
        html.contains("archived"),
        "recording in an archived company says the company is archived",
    )?;
    check(
        stored(db, &scope, 2).await?.is_none(),
        "nothing is stored in an archived company",
    )?;

    Ok(())
}
