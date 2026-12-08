//! Exact contact-name lookup past the panel's 300-row window on a disposable
//! DB. The company panel offers the first 300 people; the server must still
//! link an exact name it did not show instead of creating a duplicate.
use bilibi_person::{DuplicateQuery, PersonInput, PersonKind, PersonService};
use bilibi_tenancy::Scope;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_AFFILIATION_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_AFFILIATION_DEMO=disposable for a migrated disposable DB".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35579")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let persons = app.services.get::<PersonService>(bilibi_person::SERVICE)?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope: Scope = app.security.guard(db, &login.token).await?;

    let mut last = None;
    for index in 0..301 {
        let person = persons
            .create(
                db,
                &scope,
                &PersonInput {
                    name: format!("Scale Contact {index:03}"),
                    kind: PersonKind::Human,
                    email: None,
                    phone: None,
                },
            )
            .await
            .map_err(|error| format!("create {index}: {error}"))?;
        last = Some(person.id);
    }

    // Case-insensitive, trimmed, and the 301st name is outside a 300 window.
    let query = DuplicateQuery {
        name: Some("  scale CONTACT 300  ".trim().to_owned()),
        limit: 100,
        ..DuplicateQuery::default()
    };
    println!("created 301 contacts");
    let found = persons
        .duplicates(db, &scope, &query)
        .await
        .map_err(|error| format!("duplicates: {error}"))?;
    assert_eq!(found.len(), 1, "one exact contact beyond the first 300");
    assert_eq!(Some(found[0].id), last);
    println!("exact contact past 300 linked: {:?}", found[0].id);
    Ok(())
}
