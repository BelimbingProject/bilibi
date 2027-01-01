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
    users.set_desk(db, &manager, 1, 7, true).await?;
    users.set_desk(db, &manager, 2, 7, false).await?;
    println!(
        "Desk removed: {:?}",
        users
            .list_company_accounts(db, &manager, 2)
            .await?
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    );
    users.set_desk(db, &manager, 2, 7, true).await?;
    let account = users.company_account(db, &manager, 2, 7).await?;
    println!(
        "Desk restored: user {}, person {:?}, company {}",
        account.id,
        account.person.map(|id| id.get()),
        account.organisation.get()
    );
    // Labels name only the supplied references with a proven desk in the
    // requested company. They never turn a former account into a choice.
    let sql = bilibi_walkthrough_fixture::checking().await?;
    let live = users
        .company_account_labels(db, &manager, 2, &[7, 5, 999999])
        .await?;
    assert_eq!(live.get(&7), Some(&account.name));
    assert!(
        !live.contains_key(&5),
        "another tenant's account is unnamed"
    );
    assert!(!live.contains_key(&999999), "unknown accounts are unnamed");
    sql.execute(
        "UPDATE users SET deleted_at=now(),status='deleted' WHERE tenant_id=1 AND id=7",
        &[],
    )
    .await?;
    let removed = users
        .company_account_labels(db, &manager, 2, &[7, 7])
        .await?;
    assert_eq!(removed.len(), 1);
    assert_eq!(
        removed.get(&7),
        Some(&format!("{} (no longer active)", account.name))
    );
    assert!(
        users
            .company_account_labels(db, &manager, 3, &[7])
            .await?
            .is_empty(),
        "another company's former account is unnamed"
    );
    assert!(
        users
            .company_account_labels(db, &manager, 100, &[5, 7])
            .await?
            .is_empty(),
        "another tenant's company is unnamed"
    );
    assert!(
        users.company_account(db, &manager, 2, 7).await.is_err(),
        "removed staff cannot be selected"
    );
    assert!(
        !users
            .list_company_accounts(db, &manager, 2)
            .await?
            .iter()
            .any(|a| a.id == 7),
        "removed staff are absent from the picker"
    );
    assert!(
        UserService::assignable_in_company_on(&**sql, &manager, 2, 7)
            .await
            .is_err(),
        "removed staff cannot be assigned"
    );
    let person = account.person.expect("fixture staff has a Person").get();
    sql.execute(
        "UPDATE persons SET erased_at=now() WHERE tenant_id=1 AND id=$1",
        &[&person],
    )
    .await?;
    assert!(
        users
            .company_account_labels(db, &manager, 2, &[7])
            .await?
            .is_empty(),
        "an erased Person is unnamed even if an account is retained"
    );
    sql.execute(
        "UPDATE persons SET erased_at=NULL WHERE tenant_id=1 AND id=$1",
        &[&person],
    )
    .await?;
    sql.execute(
        "UPDATE users SET anonymised_at=now() WHERE tenant_id=1 AND id=7",
        &[],
    )
    .await?;
    assert!(
        users
            .company_account_labels(db, &manager, 2, &[7])
            .await?
            .is_empty(),
        "an erased account is unnamed"
    );
    sql.execute("UPDATE users SET deleted_at=NULL,anonymised_at=NULL,status='active' WHERE tenant_id=1 AND id=7", &[]).await?;
    println!("Existing company references name removed staff without offering them; erased and other-company accounts remain unnamed");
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
    // Linking a Person does not touch desks; seating is direct on user_id.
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
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=2 AND user_id=5 AND company_id=100)",
            &[],
        )
        .await?
        .get(0);
    assert!(!seated, "linking a Person must not assign desks");
    println!("Linking a Person did not alter desks: {seated}");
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
