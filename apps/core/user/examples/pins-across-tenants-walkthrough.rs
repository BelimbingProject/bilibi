//! Manual proof that a person with a membership in two tenants can unpin a page
//! whichever tenant holds the pin: only this one, only the other one, or both.
//! Run it against a migrated disposable database with
//! `BILIBI_PINS_ACROSS_TENANTS_DEMO=disposable`.
use bilibi_database::{Error, Result};
use bilibi_user::UserService;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PAGE: &str = "/settings/appearance";

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_PINS_ACROSS_TENANTS_DEMO").as_deref() != Ok("disposable") {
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
    let client = bilibi_walkthrough_fixture::checking().await?;

    let session = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|_| Error::Unauthorized)?;
    let scope = app.security.guard(db, &session.token).await?;
    let here = (scope.tenant(), scope.user());
    let other_tenant: i64 = client
        .query_one(
            "SELECT id FROM tenants WHERE id<>$1 AND status='active' AND deleted_at IS NULL ORDER BY id LIMIT 1",
            &[&here.0],
        )
        .await?
        .get(0);
    let other_user: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,name,identity_id) SELECT $1,'Second membership',identity_id FROM users WHERE tenant_id=$2 AND id=$3 RETURNING id",
            &[&other_tenant, &here.0, &here.1],
        )
        .await?
        .get(0);
    let other = (other_tenant, other_user);

    for (held, holders) in [
        ("only this tenant", vec![here]),
        ("only the other tenant", vec![other]),
        ("both tenants", vec![here, other]),
    ] {
        for (tenant, user) in holders {
            client
                .execute(
                    "INSERT INTO user_pins(tenant_id,user_id,label,url,url_hash,sort_order) VALUES($1,$2,'Appearance',$3,md5($3),0)",
                    &[&tenant, &user, &PAGE],
                )
                .await?;
        }
        let shown = users.list_portable_pins(&**client, &scope).await?;
        assert_eq!(shown.iter().filter(|pin| pin.url == PAGE).count(), 1);
        let pinned = users
            .toggle_pin(db, &session.token, &scope.csrf, "Appearance", PAGE, None)
            .await
            .unwrap_or_else(|_| panic!("unpin refused while held by {held}"));
        assert!(!pinned);
        let left: i64 = client
            .query_one("SELECT count(*) FROM user_pins WHERE url=$1", &[&PAGE])
            .await?
            .get(0);
        assert_eq!(left, 0, "pin left behind while held by {held}");
        println!("held by {held}: unpinned everywhere");
    }

    let pinned = users
        .toggle_pin(db, &session.token, &scope.csrf, "Appearance", PAGE, None)
        .await
        .unwrap_or_else(|_| panic!("pin refused after the unpins"));
    assert!(pinned);
    println!("pinned again");
    Ok(())
}
