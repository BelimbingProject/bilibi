//! Staff picker proof for explicit desks without an account-owned company.
use bilibi_company::{CompanyService, SERVICE as COMPANIES};
use bilibi_user::UserService;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_COMPANY_ACCOUNTS_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "use BILIBI_COMPANY_ACCOUNTS_DEMO=disposable and a migrated disposable DATABASE_URL"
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
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let manager_login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    println!(
        "Company 002: {:?}",
        users
            .list_company_accounts(db, &manager, 2)
            .await?
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    );
    users.set_desk(db, &manager, 1, 2, true).await?;
    users.set_desk(db, &manager, 2, 2, false).await?;
    println!(
        "Desk removed: {:?}",
        users
            .list_company_accounts(db, &manager, 2)
            .await?
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    );
    users.set_desk(db, &manager, 2, 2, true).await?;
    let account = users.company_account(db, &manager, 2, 7).await?;
    println!(
        "Desk restored: user {}, person {}, company {}",
        account.id,
        account.person.get(),
        account.organisation.get()
    );
    // Staff dropped on the company Access panel open the same review as Add
    // staff: the target re-reads the record under the person's own scope and
    // refuses a record of a kind it does not take.
    let records = app
        .services
        .get::<bilibi_records::Records>(bilibi_records::SERVICE)?;
    let target = "user.company_desks";
    println!(
        "Dropped staff accepted: {:?}",
        records
            .receive(db, &manager, target, "user:7")
            .await?
            .map(|dropped| dropped
                .iter()
                .map(|record| record.id.clone())
                .collect::<Vec<_>>())
            .map_err(|refusal| refusal.message())
    );
    println!(
        "Dropped company refused: {:?}",
        records
            .receive(db, &manager, target, "company:2")
            .await?
            .err()
            .map(|refusal| refusal.message())
    );
    println!(
        "Other tenant refused: {}",
        users.company_account(db, &manager, 100, 7).await.is_err()
    );
    // Tenant 2 has one company, so linking a Person gives the desk there.
    let other_login = users
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let other = app.security.guard(db, &other_login.token).await?;
    let persons = app
        .services
        .get::<bilibi_person::PersonService>(bilibi_person::SERVICE)?;
    let linked = persons
        .create(
            db,
            &other,
            &bilibi_person::PersonInput {
                name: "Other workspace manager".into(),
                kind: bilibi_person::PersonKind::Human,
                email: None,
                phone: None,
            },
        )
        .await?;
    users.link_person(db, &other, 5, linked.id).await?;
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let seated: bool = sql
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=2 AND person_id=$1 AND company_id=100)",
            &[&linked.id.get()],
        )
        .await?
        .get(0);
    assert!(seated, "linking in a one-company tenant gave no desk");
    println!("Linking in a one-company tenant gave the desk: {seated}");
    let contractor = bilibi_party_ids::PersonId::new(2)?;
    let version = persons.read(db, &manager, contractor).await?.version;
    persons.retire(db, &manager, contractor, version).await?;
    println!("A seated staff member's Person can still be retired: true");
    app.services
        .get::<CompanyService>(COMPANIES)?
        .archive_company(db, &manager, 2, Some("Disposable picker walkthrough"))
        .await?;
    println!(
        "Archived workplace: {:?}",
        users
            .list_company_accounts(db, &manager, 2)
            .await?
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    );
    Ok(())
}
