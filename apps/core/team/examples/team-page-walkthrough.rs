//! Running-database proof of the Teams page's form hints and required marks:
//! the record page shows the Label value without the create form's
//! "Example: Sales team" hint, the create dialog keeps that hint where it
//! belongs, and Leads carries the required mark before the first submit
//! (#1376, #1377). Explicit disposable DB with the walkthrough fixture only;
//! fails the executable when a check does not hold.
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, MutationBoundary};
use bilibi_team::{TeamInput, Teams, SERVICE};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::json;
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

async fn login(db: &mut Db, app: &bilibi_web::App) -> Result<Scope, Failure> {
    let login = app
        .user
        .login(db, "admin@example.test", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_TEAM_PAGE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_TEAM_PAGE=disposable on a freshly migrated disposable DB".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43234")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let admin = login(db, &app).await?;
    let teams = app.services.get::<Teams>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let team = {
        let mut tx = boundary
            .begin(db.get_mut().await?, admin.mutation_context("walkthrough.team"))
            .await?;
        let team = teams
            .create(
                &mut tx,
                &admin,
                &TeamInput {
                    name: "Sales team".into(),
                    kind: "team".into(),
                    leads: vec![3],
                    ..TeamInput::default()
                },
            )
            .await?
            .map_err(|errors| format!("create Sales team: {errors:?}"))?;
        tx.commit().await?;
        team
    };

    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/team.pages")?;
    let path = HashMap::from([("id".to_owned(), team.id.to_string())]);
    let query = HashMap::new();
    let record = pages
        .0
        .render(PageRequest {
            operation: "record",
            scope: Some(&admin),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
            db,
        })
        .await?;
    prove(
        "the record page shows the Label value without the form hint",
        record.html.contains("Sales team") && !record.html.contains("Example: Sales team"),
    )?;
    prove(
        "the record page draws no hint under the Label fact",
        !record.html.contains("team-name-hint"),
    )?;

    let mut state = pages
        .0
        .mount(PageRequest {
            operation: "list",
            scope: Some(&admin),
            path: &HashMap::new(),
            query: &query,
            body: &[],
            framed: false,
            db,
        })
        .await?
        .ok_or("the Teams list mounts no live state")?;
    let event = json!({"type": "new"});
    let dialog = state
        .update(LiveRequest {
            db,
            scope: &admin,
            credential: "",
            input: LiveInput::Event(&event),
        })
        .await?;
    prove(
        "the create dialog keeps the Label form hint",
        dialog.html.contains("Example: Sales team"),
    )?;
    prove(
        "Leads carries the required mark before the first submit",
        dialog.html.contains(
            ">Leads<span aria-hidden=\"true\" class=\"ml-0.5\">*</span></label>"
        ) && dialog.html.contains("aria-required=\"true\""),
    )?;
    prove(
        "the People picker of Add members is not marked required",
        {
            let mut add = pages
                .0
                .mount(PageRequest {
                    operation: "record",
                    scope: Some(&admin),
                    path: &path,
                    query: &query,
                    body: &[],
                    framed: false,
                    db,
                })
                .await?
                .ok_or("the team record mounts no live state")?;
            let event = json!({"type": "add_open"});
            let html = add
                .update(LiveRequest {
                    db,
                    scope: &admin,
                    credential: "",
                    input: LiveInput::Event(&event),
                })
                .await?
                .html;
            html.contains("team-add-people")
                && !html.contains(
                    ">People<span aria-hidden=\"true\" class=\"ml-0.5\">*</span></label>",
                )
        },
    )?;
    println!("Teams page hints and required marks are proven.");
    Ok(())
}
