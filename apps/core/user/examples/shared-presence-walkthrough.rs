//! Manual proof of cx2027/bilibi-dom-cx#719: one staff sign-in with a
//! membership in two tenants is marked occupied by either tenant, the other
//! learns only a yes or no, and each tenant's report is audited in that tenant
//! alone. Run it against a migrated disposable database with
//! `BILIBI_SHARED_PRESENCE_DEMO=disposable`.
use bilibi_database::{Error, MutationBoundary, Result};
use bilibi_user::{
    UserService, occupied_among, occupied_elsewhere, set_shared_presence, works_elsewhere,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_SHARED_PRESENCE_DEMO").as_deref() != Ok("disposable") {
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
    assert!(!works_elsewhere(&**client, tenant_one.tenant(), a).await?);
    let b: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,name,identity_id) SELECT $1,'Shared agent',identity_id FROM users WHERE tenant_id=$2 AND id=$3 RETURNING id",
            &[&tenant_two.tenant(), &tenant_one.tenant(), &a],
        )
        .await?
        .get(0);
    let (ta, tb) = (tenant_one.tenant(), tenant_two.tenant());
    assert!(works_elsewhere(&**client, ta, a).await?);
    assert!(works_elsewhere(&**client, tb, b).await?);
    println!("one sign-in: tenant {ta} account {a}, tenant {tb} account {b}");

    let set = |scope: &bilibi_security::Scope, user: i64, occupied: bool| {
        let boundary = boundary.clone();
        let context = scope.mutation_context("walkthrough.shared_presence");
        async move {
            let mut client = bilibi_walkthrough_fixture::checking().await?;
            let mut tx = boundary.begin(&mut client, context).await?;
            set_shared_presence(&mut tx, user, occupied).await?;
            tx.commit().await?;
            Ok::<_, Error>(())
        }
    };

    // Nobody occupied: each tenant sees itself as free and the other too.
    assert!(!occupied_elsewhere(&**client, ta, a).await?);
    assert!(!occupied_elsewhere(&**client, tb, b).await?);
    println!("both tenants free");

    // Tenant 1 marks its membership occupied: tenant 2 sees it, tenant 1 does
    // not count itself.
    set(&tenant_one, a, true).await?;
    assert!(!occupied_elsewhere(&**client, ta, a).await?);
    assert!(occupied_elsewhere(&**client, tb, b).await?);
    assert_eq!(
        occupied_among(&**client, tb, &[b]).await?,
        [b].into_iter().collect(),
        "one read answers for a page of accounts"
    );
    println!("tenant {ta} occupied; tenant {tb} told yes, and only yes");

    // Both occupied: each still learns only that the other is.
    set(&tenant_two, b, true).await?;
    assert!(occupied_elsewhere(&**client, ta, a).await?);
    assert!(occupied_elsewhere(&**client, tb, b).await?);

    // Clearing one leaves the other occupied, and each still asks only about
    // the others.
    set(&tenant_one, a, false).await?;
    assert!(occupied_elsewhere(&**client, ta, a).await?);
    assert!(!occupied_elsewhere(&**client, tb, b).await?);
    set(&tenant_two, b, false).await?;
    assert!(!occupied_elsewhere(&**client, ta, a).await?);
    assert!(!occupied_elsewhere(&**client, tb, b).await?);
    println!("clearing one tenant leaves the other's report standing");

    // Setting the same state again writes nothing (no second audit row).
    let count = "SELECT count(*)::bigint FROM base_audit_mutations WHERE auditable_type='user_shared_presence'";
    let before: i64 = client.query_one(count, &[]).await?.get(0);
    set(&tenant_one, a, false).await?;
    let after: i64 = client.query_one(count, &[]).await?.get(0);
    assert_eq!(after, before, "an unchanged state writes nothing");

    // Each tenant's change is in that tenant's own audit and nowhere else.
    let rows = client
        .query(
            "SELECT tenant_id,auditable_id,new_values->>'occupied' FROM base_audit_mutations WHERE auditable_type='user_shared_presence' ORDER BY id",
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

    // A customer account has no portable staff identity: it writes nothing
    // and is never occupied.
    let customer_person: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES($1,'portal_customer','Portal customer','human') RETURNING id",
            &[&ta],
        )
        .await?
        .get(0);
    let customer_identity: i64 = client
        .query_one(
            "INSERT INTO user_identities(kind,tenant_id,email,password_hash) VALUES('customer',$1,'customer@example.test','x') RETURNING id",
            &[&ta],
        )
        .await?
        .get(0);
    let customer: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,name,kind,person_id,identity_id) VALUES($1,'Portal customer','customer',$2,$3) RETURNING id",
            &[&ta, &customer_person, &customer_identity],
        )
        .await?
        .get(0);
    set(&tenant_one, customer, true).await?;
    assert!(!occupied_elsewhere(&**client, tb, b).await?);
    assert!(
        client
            .query_opt(
                "SELECT 1 FROM user_shared_presence WHERE user_id=$1",
                &[&customer]
            )
            .await?
            .is_none()
    );
    println!("a customer account never reports presence");

    // A membership that is gone stops counting.
    set(&tenant_one, a, true).await?;
    assert!(occupied_elsewhere(&**client, tb, b).await?);
    client
        .execute(
            "UPDATE users SET deleted_at=now() WHERE tenant_id=$1 AND id=$2",
            &[&ta, &a],
        )
        .await?;
    assert!(!occupied_elsewhere(&**client, tb, b).await?);
    assert!(!works_elsewhere(&**client, tb, b).await?);
    println!("a removed membership counts nothing, and leaves no other tenant");
    println!("shared-presence walkthrough passed");
    Ok(())
}
