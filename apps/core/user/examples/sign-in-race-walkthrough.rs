//! Proves that two browsers signing one person in at the same moment both get
//! in (#1895), without 2FA and with it. A lock held on the table each sign-in
//! writes last stops both inside their transactions, so every round meets the
//! moment they could deadlock instead of hoping for it. Run it against a
//! migrated disposable database with `BILIBI_SIGN_IN_RACE_DEMO=disposable`.
use bilibi_database::Error;
use bilibi_user::UserService;
use bilibi_walkthrough_fixture::{race, Held, PASSWORD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use std::time::Duration;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const ROUNDS: usize = 25;
const STAFF: &str = "staff@example.test";
const AUTHENTICATOR: &str = "core.user.authenticator";

/// The authenticator code of the database's current 30-second step.
async fn code(client: &tokio_postgres::Client, key: &str) -> Result<String, Error> {
    let step: i64 = client
        .query_one(
            "SELECT floor(extract(epoch FROM clock_timestamp())/30)::bigint",
            &[],
        )
        .await?
        .get(0);
    let secret = data_encoding::BASE32_NOPAD
        .decode(key.replace(' ', "").as_bytes())
        .map_err(|_| Error::Invalid)?;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).map_err(|_| Error::Invalid)?;
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    Ok(format!("{:06}", binary % 1_000_000))
}

/// A code is accepted once; each round forgets the last one so it need not
/// wait for the next 30-second step.
async fn forget_code(client: &tokio_postgres::Client) -> Result<(), Error> {
    client
        .execute("UPDATE user_two_factor SET last_step=NULL", &[])
        .await?;
    Ok(())
}

/// Returns once `count` connections to this database wait for a lock.
async fn waiting(client: &tokio_postgres::Client, count: i64) -> Result<(), Error> {
    for _ in 0..1000 {
        let now: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND backend_type='client backend' AND wait_event_type='Lock'",
                &[],
            )
            .await?
            .get(0);
        if now >= count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err(Error::Internal)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_SIGN_IN_RACE_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable migrated database".into());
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
    let client = bilibi_walkthrough_fixture::checking().await?;

    for round in 1..=ROUNDS {
        let held = Held::open(&pool, "LOCK TABLE sessions IN SHARE MODE").await?;
        let (one, two) = (users.clone(), users.clone());
        let (both, released) = tokio::join!(
            race(
                &pool,
                move |mut db| async move { one.login(&mut db, STAFF, PASSWORD).await },
                move |mut db| async move { two.login(&mut db, STAFF, PASSWORD).await },
            ),
            async {
                let met = waiting(&client, 2).await;
                held.release().await.and(met)
            }
        );
        released?;
        let (first, second) = both?;
        for login in [first, second] {
            let login = login.map_err(|error| format!("round {round}, password: {error:?}"))?;
            assert!(!login.pending);
            app.security.guard(db, &login.token).await?;
        }
        db.release();
    }
    println!("PASS: {ROUNDS} times, two browsers signed one person in at the same moment and both got a session");

    let login = users.login(db, STAFF, PASSWORD).await?;
    let staff = app.security.guard(db, &login.token).await?;
    let key = users
        .begin_two_factor(db, &staff, PASSWORD)
        .await
        .map_err(|_| Error::Invalid)?
        .key;
    users
        .confirm_two_factor(db, &staff, &code(&client, &key).await?)
        .await
        .map_err(|_| Error::Invalid)?;
    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',1,'tenant',1,$1,false)", &[&json!({bilibi_user::SIGN_IN:"on"})]).await?;
    db.release();
    bilibi_walkthrough_fixture::set_instance_role(db, "production").await?;

    for round in 1..=ROUNDS {
        // One browser is at the 2FA step; the other gives its password while
        // the first one's code is being accepted.
        let earlier = users.login(db, STAFF, PASSWORD).await?;
        assert!(earlier.pending);
        db.release();
        forget_code(&client).await?;
        let now = code(&client, &key).await?;

        let held = Held::open(&pool, "LOCK TABLE user_sign_ins IN SHARE MODE").await?;
        let (mut unit, service) = (pool.open(), users.clone());
        let starting = tokio::spawn(async move { service.login(&mut unit, STAFF, PASSWORD).await });
        let first_met = waiting(&client, 1).await;
        let (mut unit, service) = (pool.open(), users.clone());
        let finishing = tokio::spawn(async move {
            service
                .complete_sign_in(
                    &mut unit,
                    &earlier.token,
                    &earlier.csrf,
                    AUTHENTICATOR,
                    &now,
                )
                .await
        });
        let both_met = waiting(&client, 2).await;
        held.release().await?;
        first_met.and(both_met)?;

        let finished = finishing
            .await?
            .map_err(|error| format!("round {round}, finishing 2FA: {error:?}"))?
            .ok_or("the first browser's code was refused")?;
        app.security.guard(db, &finished.token).await?;
        let later = starting
            .await?
            .map_err(|error| format!("round {round}, starting beside 2FA: {error:?}"))?;
        assert!(later.pending);
        forget_code(&client).await?;
        let later = users
            .complete_sign_in(
                db,
                &later.token,
                &later.csrf,
                AUTHENTICATOR,
                &code(&client, &key).await?,
            )
            .await?
            .ok_or("the second browser's code was refused")?;
        app.security.guard(db, &later.token).await?;
        db.release();
    }
    println!("PASS: {ROUNDS} times, one browser finished 2FA while another gave the password, and both got a session");
    Ok(())
}
