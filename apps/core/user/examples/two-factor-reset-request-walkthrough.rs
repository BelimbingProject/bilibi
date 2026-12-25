//! Proves the lost-phone request and administrator reset on a disposable database.
use bilibi_agent_api::page::Call;
use bilibi_base::queue::{Config, Executor};
use bilibi_database::Error;
use bilibi_user::UserService;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

fn code(key: &str, offset: i64) -> String {
    let secret = data_encoding::BASE32_NOPAD
        .decode(key.replace(' ', "").as_bytes())
        .expect("base32 key");
    let step = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
        / 30
        + offset) as u64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_TWO_FACTOR_RESET_REQUEST_DEMO").as_deref() != Ok("disposable") {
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
    let password = bilibi_walkthrough_fixture::PASSWORD;

    let admin_login = users.login(db, "admin@example.test", password).await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let admin_enrollment = users
        .begin_two_factor(db, &admin, password)
        .await
        .map_err(|_| Error::Invalid)?;
    users
        .confirm_two_factor(db, &admin, &code(&admin_enrollment.key, -1))
        .await
        .map_err(|_| Error::Invalid)?;

    let staff_login = users.login(db, "staff@example.test", password).await?;
    let staff = app.security.guard(db, &staff_login.token).await?;
    let staff_enrollment = users
        .begin_two_factor(db, &staff, password)
        .await
        .map_err(|_| Error::Invalid)?;
    users
        .confirm_two_factor(db, &staff, &code(&staff_enrollment.key, -1))
        .await
        .map_err(|_| Error::Invalid)?;
    let manager_login = users.login(db, "manager@example.test", password).await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let manager_enrollment = users
        .begin_two_factor(db, &manager, password)
        .await
        .map_err(|_| Error::Invalid)?;
    users
        .confirm_two_factor(db, &manager, &code(&manager_enrollment.key, -1))
        .await
        .map_err(|_| Error::Invalid)?;

    let viewer_login = users.login(db, "viewer@example.test", password).await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;
    let viewer_enrollment = users
        .begin_two_factor(db, &viewer, password)
        .await
        .map_err(|_| Error::Invalid)?;
    users
        .confirm_two_factor(db, &viewer, &code(&viewer_enrollment.key, -1))
        .await
        .map_err(|_| Error::Invalid)?;

    let client = db.get().await?;
    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',1,'tenant',1,$1,false)", &[&json!({bilibi_user::SIGN_IN:"on"})]).await?;
    db.release();
    bilibi_walkthrough_fixture::set_instance_role(db, "production").await?;

    let pending = users.login(db, "viewer@example.test", password).await?;
    assert!(pending.pending && app.security.guard(db, &pending.token).await.is_err());
    let first = users
        .request_sign_in_two_factor_reset(db, &pending.token, &pending.csrf)
        .await?;
    let repeat = users
        .request_sign_in_two_factor_reset(db, &pending.token, &pending.csrf)
        .await?;
    assert!(first.created && !repeat.created && first.requested_at == repeat.requested_at);
    assert_eq!(first.recipient, "your administrators");
    let client = db.get().await?;
    let request: (String, bool) = client.query_one("SELECT recipient_kind,closed_at IS NULL FROM user_two_factor_reset_requests WHERE tenant_id=1 AND user_id=$1", &[&viewer.user()]).await.map(|row|(row.get(0),row.get(1)))?;
    assert_eq!(request, ("tenant_administrators".into(), true));
    assert!(client.query_one("SELECT EXISTS(SELECT 1 FROM notifications WHERE tenant_id=1 AND type='two_factor_reset_request')", &[]).await?.get::<_,bool>(0));
    assert!(client.query_one("SELECT EXISTS(SELECT 1 FROM base_audit_actions WHERE tenant_id=1 AND event='user.two_factor.reset_requested')", &[]).await?.get::<_,bool>(0));
    println!("PASS: a password-proved sign-in filed one audited request in 24 hours and notified tenant administrators without admission");
    db.release();

    let contracts = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let presented = admin.clone().presenting_step_up(&format!(
        "core.user.authenticator:{}",
        code(&admin_enrollment.key, 0)
    ));
    contracts
        .submit(
            db,
            &Call {
                scope: &presented,
                credential: &admin_login.token,
                service: "core/user.administration-pages",
                event: "reset_two_factor",
                contract: "core.user.two_factor.reset",
            },
            json!({"user_id":viewer.user()}),
        )
        .await?;
    let client = db.get().await?;
    let state: (bool, bool) = client.query_one("SELECT NOT EXISTS(SELECT 1 FROM user_two_factor WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=$1)),NOT EXISTS(SELECT 1 FROM user_two_factor_reset_requests WHERE tenant_id=1 AND user_id=$1 AND closed_at IS NULL)", &[&viewer.user()]).await.map(|row|(row.get(0),row.get(1)))?;
    assert_eq!(state, (true, true));
    assert!(app.security.guard(db, &viewer_login.token).await.is_err());
    assert!(users
        .request_sign_in_two_factor_reset(db, &pending.token, &pending.csrf)
        .await
        .is_err());
    println!("PASS: the reviewed administrator operation spent fresh 2FA, reset the factor, closed the request and ended every session and pending sign-in");

    db.get()
        .await?
        .execute(
            "UPDATE users SET status='suspended' WHERE tenant_id=1 AND id IN (1,3)",
            &[],
        )
        .await?;
    let presented = admin.clone().presenting_step_up(&format!(
        "core.user.authenticator:{}",
        code(&admin_enrollment.key, 1)
    ));
    contracts
        .submit(
            db,
            &Call {
                scope: &presented,
                credential: &admin_login.token,
                service: "core/user.administration-pages",
                event: "reset_two_factor",
                contract: "core.user.two_factor.reset",
            },
            json!({"user_id":staff.user()}),
        )
        .await?;
    users
        .reset_two_factor_by_email(db, "manager@example.test")
        .await?;

    // The manager owns this installation; an administrator's own request goes
    // to them, in the same tenant.
    let client = db.get().await?;
    client
        .execute(
            "UPDATE users SET status='active' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    client.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) VALUES(1,'Example Labs','Company 001','company_001','manager@example.test',1,1,1)", &[]).await?;
    db.release();
    let pending = users.login(db, "admin@example.test", password).await?;
    let request = users
        .request_sign_in_two_factor_reset(db, &pending.token, &pending.csrf)
        .await?;
    assert_eq!(request.recipient, "Ada Manager");

    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(100),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let until = Instant::now() + Duration::from_secs(60);
    while db
        .get()
        .await?
        .query_one("SELECT EXISTS(SELECT 1 FROM base_queue_jobs WHERE args ? 'email' AND state<>'completed')", &[])
        .await?
        .get::<_, bool>(0)
    {
        assert!(Instant::now() < until, "the 2FA emails did not end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true)?;
    worker.await??;
    let mailbox = bilibi_mail::Mailbox::new(std::env::var("BILIBI_MAIL_DIR")?.into(), 100);
    let mut mails = Vec::new();
    for entry in mailbox.entries()? {
        let mail = bilibi_mail::parse(
            mailbox.read(&entry.id)?.as_bytes(),
            &bilibi_mail::ParseLimits::default(),
        )?;
        let reset = mail
            .text
            .unwrap_or_default()
            .contains("/settings/two-factor");
        mails.push((mail.to[0].email.clone(), reset));
    }
    mails.sort();
    assert_eq!(
        mails,
        [
            // The same-tenant owner's one request email, and their own reset.
            ("manager@example.test".to_owned(), false),
            ("manager@example.test".to_owned(), true),
            ("staff@example.test".to_owned(), true),
            ("viewer@example.test".to_owned(), true),
        ]
    );
    println!("PASS: suspended accounts reset from the page and the server are emailed, and a same-tenant owner gets one request email");
    Ok(())
}
