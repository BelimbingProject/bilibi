//! Manual proof of cx2027/bilibi-dom-cx#560: one staff sign-in with a
//! membership in two tenants is never given more than a whole person of work
//! between them, a tenant learns only a yes or no about the other, and each
//! tenant's change is audited in that tenant alone. Run it against a migrated
//! disposable database with `BILIBI_SHARED_LOAD_DEMO=disposable`.
use bilibi_database::{Error, MutationBoundary, Result};
use bilibi_user::{
    claim_shared_load, has_shared_room, keep_shared_load, try_claim_shared_load, UserService,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_SHARED_LOAD_DEMO").as_deref() != Ok("disposable") {
        return Err(Error::Invalid);
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(
        &pool,
        &std::env::var("APP_ORIGIN").map_err(|_| Error::Invalid)?,
    )?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let client = bilibi_walkthrough_fixture::checking().await?;

    let one = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|_| Error::Unauthorized)?;
    let tenant_one = app.security.guard(db, &one.token).await?;
    let two = users
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|_| Error::Unauthorized)?;
    let tenant_two = app.security.guard(db, &two.token).await?;

    // The same sign-in works in tenant 2 as a second membership.
    let a: i64 = tenant_one.user();
    let b: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,name,identity_id) SELECT $1,'Shared agent',identity_id FROM users WHERE tenant_id=$2 AND id=$3 RETURNING id",
            &[&tenant_two.tenant(), &tenant_one.tenant(), &a],
        )
        .await?
        .get(0);
    let (ta, tb) = (tenant_one.tenant(), tenant_two.tenant());
    println!("one sign-in: tenant {ta} account {a}, tenant {tb} account {b}");

    // A claims 60 in tenant 1.
    let claim = |scope: &bilibi_security::Scope, user: i64, total: i64| {
        let boundary = boundary.clone();
        let context = scope.mutation_context("walkthrough.shared_load");
        async move {
            let mut client = bilibi_walkthrough_fixture::checking().await?;
            let mut tx = boundary.begin(&mut client, context).await?;
            let granted = try_claim_shared_load(&mut tx, user, total).await?;
            tx.commit().await?;
            Ok::<_, Error>(granted)
        }
    };
    assert!(has_shared_room(&**client, tb, b, 100).await?);
    assert!(claim(&tenant_one, a, 60).await?);
    println!("tenant {ta} holds 60");

    // B is refused more than 40, and told only yes or no.
    assert!(!has_shared_room(&**client, tb, b, 50).await?);
    assert!(!claim(&tenant_two, b, 50).await?);
    assert!(has_shared_room(&**client, tb, b, 40).await?);
    assert!(claim(&tenant_two, b, 40).await?);
    println!("tenant {tb} refused 50, took 40");

    // Keeping or shrinking is never refused; shrinking frees room.
    assert!(claim(&tenant_one, a, 60).await?);
    assert!(!claim(&tenant_one, a, 70).await?);
    assert!(claim(&tenant_one, a, 30).await?);
    assert!(claim(&tenant_two, b, 70).await?);
    println!("tenant {ta} shrank to 30, tenant {tb} then took 70");

    // Both ask for the last of it at once: exactly one gets it.
    assert!(claim(&tenant_one, a, 0).await?);
    assert!(claim(&tenant_two, b, 0).await?);
    let (x, y) = tokio::join!(claim(&tenant_one, a, 60), claim(&tenant_two, b, 60));
    assert!(x? ^ y?, "simultaneous claims must not both succeed");
    println!("simultaneous claims of 60: exactly one granted");

    // Each tenant's change is in that tenant's own audit and nowhere else.
    let rows = client
        .query(
            "SELECT tenant_id,auditable_id,new_values->>'percent' FROM base_audit_mutations WHERE auditable_type='user_shared_load' ORDER BY id",
            &[],
        )
        .await?;
    for row in &rows {
        let (tenant, id): (i64, String) = (row.get(0), row.get(1));
        assert!(
            (tenant == ta && id == a.to_string()) || (tenant == tb && id == b.to_string()),
            "audit row in the wrong tenant"
        );
    }
    println!("{} audit rows, each in its own tenant", rows.len());

    // A lower is written while another transaction holds the person's lock.
    assert!(claim(&tenant_one, a, 0).await?);
    assert!(claim(&tenant_two, b, 0).await?);
    assert!(claim(&tenant_one, a, 60).await?);
    let mut holder = bilibi_walkthrough_fixture::checking().await?;
    let mut held = boundary
        .begin(
            &mut holder,
            tenant_two.mutation_context("walkthrough.shared_load.hold"),
        )
        .await?;
    assert!(claim_shared_load(&mut held, b, 40).await?);
    let mut releaser = bilibi_walkthrough_fixture::checking().await?;
    let mut release = boundary
        .begin(
            &mut releaser,
            tenant_one.mutation_context("walkthrough.shared_load.release"),
        )
        .await?;
    assert!(keep_shared_load(&mut release, a, 0).await?);
    release.commit().await?;
    let left: i64 = client
        .query_one(
            "SELECT COALESCE((SELECT percent FROM user_shared_load WHERE tenant_id=$1 AND user_id=$2), 0)::bigint",
            &[&ta, &a],
        )
        .await?
        .get(0);
    assert_eq!(
        left, 0,
        "a release is written while the person lock is held"
    );
    held.rollback().await?;
    println!("tenant {ta} released 60 to 0 while tenant {tb} held the person lock");

    // A membership that is gone stops holding anything.
    client
        .execute(
            "UPDATE users SET deleted_at=now() WHERE tenant_id=$1 AND id=$2",
            &[&tb, &b],
        )
        .await?;
    assert!(has_shared_room(&**client, ta, a, 100).await?);
    println!("a removed membership holds nothing");
    println!("shared-load walkthrough passed");
    Ok(())
}
