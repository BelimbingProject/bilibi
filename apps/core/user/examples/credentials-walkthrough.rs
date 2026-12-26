//! Manual walkthrough of password, reset and verification flows against an
//! explicitly supplied disposable database, run after `migrate`.
//! Prints outcomes for inspection, checks single-use reset tokens, and reads
//! the dev mailbox exactly as a developer would to follow an emailed link. It
//! stores the development instance role first: the dev mailbox sends nowhere
//! else.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_database::Error;
use bilibi_mail::{parse, Mailbox, Mailer, ParseLimits, Parsed};
use bilibi_module_registry::Services;
use bilibi_session::Sessions;
use bilibi_tenancy::ProofFuture;
use bilibi_user::{CredentialError, UserService};
use std::{path::PathBuf, time::Duration};

fn outcome<T: std::fmt::Debug>(result: &std::result::Result<T, CredentialError>) -> String {
    match result {
        Ok(value) => format!("ok {value:?}"),
        Err(error) => format!("refused: {error}"),
    }
}
fn mailbox_dir() -> PathBuf {
    std::env::var("BILIBI_MAIL_DIR")
        .unwrap_or_else(|_| ".local/mailbox".into())
        .into()
}
fn count(mailbox: &Mailbox) -> usize {
    mailbox.entries().map(|entries| entries.len()).unwrap_or(0)
}
/// The newest message after `before` arrived, giving the sender a moment: reset
/// mail is delivered after the request returns.
async fn arrival(mailbox: &Mailbox, before: usize) -> Option<Parsed> {
    for _ in 0..50 {
        if count(mailbox) > before {
            let newest = mailbox.entries().ok()?.into_iter().next()?;
            let wire = mailbox.read(&newest.id).ok()?;
            return parse(wire.as_bytes(), &ParseLimits::default()).ok();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}
/// The first http link in a message body.
fn link(message: &Parsed) -> Option<String> {
    message
        .text
        .as_deref()?
        .lines()
        .find(|line| line.starts_with("http"))
        .map(str::to_owned)
}
fn show_mail(label: &str, message: &Parsed) {
    println!(
        "{label}: To={} Subject={} Link received={}",
        message.to.first().map_or("?", |to| to.email.as_str()),
        message.subject.as_deref().unwrap_or("?"),
        link(message).is_some()
    );
}

struct Browser<'a> {
    sessions: &'a Sessions,
    token: &'a str,
}

impl PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // The explicit opt-in protects normal development data from fixture writes.
    if std::env::var("BILIBI_DISPOSABLE_CREDENTIALS_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid.into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let users = services.get::<UserService>("core/user.accounts")?;
    let mailer = services.get::<Mailer>("base/mail.mailer")?;
    println!("transport: {}", mailer.describe());
    let mailbox = Mailbox::new(mailbox_dir(), 100);
    let client = bilibi_walkthrough_fixture::checking().await?;

    // Fixture account: Sam Staff, tenant 1. A rerun starts from the fixture password.
    let (email, seeded) = ("staff@example.test", "bilibi-dev");
    client
        .execute(
            "UPDATE user_identities SET password_hash=$1,email_verified_at=NULL WHERE kind='staff' AND email=$2",
            &[&bilibi_user::hash_password(seeded)?, &email],
        )
        .await?;
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;

    println!("\n== change password (signed in) ==");
    let first = users
        .login(db, email, seeded)
        .await
        .map_err(|_| Error::Unauthorized)?;
    let second = users
        .login(db, email, seeded)
        .await
        .map_err(|_| Error::Unauthorized)?;
    println!(
        "wrong current: {}",
        outcome(
            &users
                .change_password(db, &first.token, &first.csrf, "not-it", "new-secret-1")
                .await
        )
    );
    println!(
        "too short:     {}",
        outcome(
            &users
                .change_password(db, &first.token, &first.csrf, seeded, "short")
                .await
        )
    );
    println!(
        "bad csrf:      {}",
        outcome(
            &users
                .change_password(db, &first.token, "forged", seeded, "new-secret-1")
                .await
        )
    );
    println!(
        "changed:       {}",
        outcome(
            &users
                .change_password(db, &first.token, &first.csrf, seeded, "new-secret-1")
                .await
        )
    );
    let sessions = async |db: &bilibi_database::Db, token: &str| {
        db.get()
            .await?
            .query_one(
                "SELECT count(*) FROM sessions WHERE id=$1",
                &[&bilibi_session::session_id(token)],
            )
            .await
            .map(|row| row.get::<_, i64>(0))
            .map_err(bilibi_database::Error::from)
    };
    println!(
        "current session kept: {:?}; other session ended: {}",
        sessions(db, &first.token).await?,
        sessions(db, &second.token).await? == 0
    );
    println!(
        "old password login: {}",
        outcome(&users.login(db, email, seeded).await.map(|_| ()))
    );
    println!(
        "new password login: {}",
        outcome(&users.login(db, email, "new-secret-1").await.map(|_| ()))
    );

    println!("\n== forgotten password ==");
    let before = count(&mailbox);
    println!(
        "unknown address: {}",
        outcome(
            &users
                .request_password_reset(db, "nobody@example.test")
                .await
        )
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!(
        "mail sent for unknown address: {}",
        count(&mailbox) > before
    );
    println!(
        "known address:   {}",
        outcome(
            &users
                .request_password_reset(db, "  Staff@Example.test ")
                .await
        )
    );
    let Some(message) = arrival(&mailbox, before).await else {
        println!("no mail arrived");
        return Ok(());
    };
    show_mail("received", &message);
    let reset_url = link(&message).unwrap_or_default();
    let token = reset_url
        .split("/reset-password/")
        .nth(1)
        .and_then(|rest| rest.split('?').next())
        .unwrap_or_default()
        .to_owned();
    let after = count(&mailbox);
    println!(
        "second request within a minute: {}",
        outcome(&users.request_password_reset(db, email).await)
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!("throttled, no second mail: {}", count(&mailbox) == after);
    let stored = client
        .query_one("SELECT count(*),bool_and(octet_length(token_hash)=32),bool_or(encode(token_hash,'hex')=$1 OR encode(token_hash,'escape')=$1) FROM password_reset_tokens WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)", &[&token])
        .await?;
    println!(
        "stored rows for account: {} (hash only: {}, plaintext stored: {})",
        stored.get::<_, i64>(0),
        stored.get::<_, bool>(1),
        stored.get::<_, bool>(2)
    );

    println!("\n== reset ==");
    println!(
        "wrong token:      {}",
        outcome(
            &users
                .reset_password(db, email, "A".repeat(43).as_str(), "reset-secret-2")
                .await
        )
    );
    println!(
        "wrong email:      {}",
        outcome(
            &users
                .reset_password(db, "viewer@example.test", &token, "reset-secret-2")
                .await
        )
    );
    println!(
        "weak password:    {}",
        outcome(&users.reset_password(db, email, &token, "short").await)
    );
    println!(
        "valid reset:      {}",
        outcome(
            &users
                .reset_password(db, email, &token, "reset-secret-2")
                .await
        )
    );
    // A successful reset through the emailed link marks the sign-in address verified.
    let verified: bool = client
        .query_one(
            "SELECT email_verified_at IS NOT NULL FROM user_identities WHERE kind='staff' AND email=$1",
            &[&email],
        )
        .await?
        .get(0);
    assert!(
        verified,
        "a successful password reset marks the sign-in address verified"
    );
    println!(
        "token reuse:      {}",
        outcome(
            &users
                .reset_password(db, email, &token, "reset-secret-3")
                .await
        )
    );
    println!(
        "all sessions ended: {}",
        sessions(db, &first.token).await? == 0
    );
    println!(
        "login with reset password: {}",
        outcome(&users.login(db, email, "reset-secret-2").await.map(|_| ()))
    );
    println!(
        "login with previous password: {}",
        outcome(&users.login(db, email, "new-secret-1").await.map(|_| ()))
    );

    println!("\n== expiry, concurrency and storage bounds ==");
    // Age the throttle so a new request is allowed, then age the token past its hour.
    client.execute("UPDATE password_reset_tokens SET created_at=now()-interval '2 minutes',expires_at=now()+interval '58 minutes'", &[]).await?;
    let before = count(&mailbox);
    users
        .request_password_reset(db, email)
        .await
        .map_err(|_| Error::Invalid)?;
    let fresh = link(&arrival(&mailbox, before).await.unwrap_or_default()).unwrap_or_default();
    let fresh = fresh
        .split("/reset-password/")
        .nth(1)
        .and_then(|rest| rest.split('?').next())
        .unwrap_or_default()
        .to_owned();
    client.execute("UPDATE password_reset_tokens SET created_at=now()-interval '61 minutes',expires_at=now()-interval '1 minute' WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)", &[]).await?;
    println!(
        "expired token:  {}",
        outcome(
            &users
                .reset_password(db, email, &fresh, "expired-secret-4")
                .await
        )
    );
    assert!(!users.reset_link_valid(db, email, &fresh).await?);
    let before = count(&mailbox);
    users
        .request_password_reset(db, email)
        .await
        .map_err(|_| Error::Invalid)?;
    let racing = link(&arrival(&mailbox, before).await.unwrap_or_default()).unwrap_or_default();
    let racing = racing
        .split("/reset-password/")
        .nth(1)
        .and_then(|rest| rest.split('?').next())
        .unwrap_or_default()
        .to_owned();
    let rows: i64 = client
        .query_one(
            "SELECT count(*) FROM password_reset_tokens WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3) AND expires_at<now()",
            &[],
        )
        .await?
        .get(0);
    println!("the next request replaced the expired token: {}", rows == 0);
    assert!(rows == 0 && users.reset_link_valid(db, email, &racing).await?);
    let seconds: f64 = client.query_one("SELECT extract(epoch FROM expires_at-created_at)::float8 FROM password_reset_tokens WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)", &[]).await?.get(0);
    assert_eq!(seconds, 3.0 * 24.0 * 60.0 * 60.0);

    let (a, b) = tokio::join!(
        tokio::spawn({
            let mut db = pool.open();
            let users = users.clone();
            let racing = racing.clone();
            async move {
                users
                    .reset_password(&mut db, email, &racing, "race-secret-5")
                    .await
            }
        }),
        tokio::spawn({
            let mut db = pool.open();
            let users = users.clone();
            let racing = racing.clone();
            async move {
                users
                    .reset_password(&mut db, email, &racing, "race-secret-6")
                    .await
            }
        })
    );
    let (a, b) = (
        a.map_err(|_| Error::Internal)?,
        b.map_err(|_| Error::Internal)?,
    );
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(CredentialError::InvalidOrExpiredToken))
            | (Err(CredentialError::InvalidOrExpiredToken), Ok(_))
    ));
    println!(
        "two simultaneous resets with one token: {} / {}",
        outcome(&a),
        outcome(&b)
    );
    let total: i64 = client
        .query_one("SELECT count(*) FROM password_reset_tokens", &[])
        .await?
        .get(0);
    let identities: i64 = client
        .query_one("SELECT count(*) FROM user_identities", &[])
        .await?
        .get(0);
    println!("token rows {total} <= identities {identities} (one slot per sign-in identity)");
    // Leave a known password for the verification step below.
    client
        .execute(
            "UPDATE user_identities SET password_hash=$1 WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)",
            &[&bilibi_user::hash_password("reset-secret-2")?],
        )
        .await?;

    println!("\n== email verification ==");
    let session = users
        .login(db, email, "reset-secret-2")
        .await
        .map_err(|_| Error::Unauthorized)?;
    let before = count(&mailbox);
    println!(
        "send link: {}",
        outcome(
            &users
                .send_email_verification(db, &session.token, &session.csrf)
                .await
        )
    );
    match arrival(&mailbox, before).await {
        Some(message) => {
            show_mail("received", &message);
            let url = link(&message).unwrap_or_default();
            let token = url.rsplit('/').next().unwrap_or_default().to_owned();
            let mut tampered = token.clone();
            tampered.pop();
            tampered.push(if token.ends_with('0') { '1' } else { '0' });
            println!(
                "tampered link:  {}",
                outcome(&users.verify_email(db, &tampered).await)
            );
            println!(
                "genuine link:   {}",
                outcome(&users.verify_email(db, &token).await)
            );
            println!(
                "clicked again:  {}",
                outcome(&users.verify_email(db, &token).await)
            );
            println!(
                "send when verified: {}",
                outcome(
                    &users
                        .send_email_verification(db, &session.token, &session.csrf)
                        .await
                )
            );
        }
        None => println!("no verification mail arrived (is BILIBI_USER_SIGNING_KEY set?)"),
    }

    println!("\n== platform wording and workspace sender name ==");
    let admin = users
        .login(db, "admin@example.test", seeded)
        .await
        .map_err(|_| Error::Unauthorized)?;
    let sessions = services.get::<Sessions>("base/session.sessions")?;
    let plans = services.get::<Plans>("base/agent_api.plans")?;
    let browser = Browser {
        sessions: &sessions,
        token: &admin.token,
    };
    let result = plans
        .preview(
            db,
            &browser,
            &[PlannedOperation {
                key: "base.templates.template.publish".into(),
                input: serde_json::json!({
                    "key": "core.user.password_reset",
                    "language": "en",
                    "revision": 0,
                    "slots": {
                        "subject": "Reset your Example Trading password",
                        "intro": "Open this link to choose a new password:",
                        "closing": "Ask the Example Trading help desk if you did not request this.",
                    },
                }),
            }],
        )
        .await?;
    assert_eq!(result["valid"], false);
    assert_eq!(
        result["results"][0]["error"]["fields"]["key"][0],
        "This template uses platform-controlled wording.",
    );
    client
        .execute(
            "INSERT INTO base_settings (key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES ('mail.sender_name',1,'tenant',1,'\"Example Trading\"',false)",
            &[],
        )
        .await?;
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;
    let before = count(&mailbox);
    println!(
        "reset requested: {}",
        outcome(&users.request_password_reset(db, email).await)
    );
    let message = arrival(&mailbox, before).await.ok_or(Error::Internal)?;
    show_mail("received", &message);
    let text = message.text.as_deref().unwrap_or_default();
    let html = message.html.as_deref().unwrap_or_default();
    let checks = [
        (
            "sender name",
            message.from.first().and_then(|from| from.name.as_deref()) == Some("Example Trading"),
        ),
        (
            "subject",
            message.subject.as_deref() == Some("Reset your password"),
        ),
        (
            "platform wording in the plain-text alternative",
            text.contains("Reset your password by opening this link:")
                && text.contains("If you did not request this, you can ignore this email."),
        ),
        (
            "the same owner-built link is the only HTML action",
            link(&message).is_some_and(|url| {
                url.contains("/reset-password/")
                    && html.matches("href=").count() == 1
                    && html.contains(&format!("href=\"{url}\""))
            }),
        ),
    ];
    for (name, passed) in checks {
        println!("{}: {name}", if passed { "PASS" } else { "FAIL" });
    }
    if checks.iter().any(|(_, passed)| !passed) {
        return Err(Error::refused("the workspace's reset mail is wrong").into());
    }

    println!("\n== audit (secrets redacted) ==");
    for row in client
        .query("SELECT a.event,m.actor_type,m.new_values::text FROM base_audit_mutations m JOIN base_audit_actions a ON a.trace_id=m.trace_id AND a.tenant_id=m.tenant_id WHERE m.auditable_type='user_identity' AND a.event IN ('user.reset_requested','user.reset_withdrawn') ORDER BY m.id DESC LIMIT 3", &[])
        .await?
    {
        println!("{} by {} new={}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2));
    }
    for row in client
        .query("SELECT auditable_id,event,actor_type,actor_id,old_values::text,new_values::text FROM base_audit_mutations WHERE auditable_type='user' AND tenant_id=1 ORDER BY id DESC LIMIT 5", &[])
        .await?
    {
        println!("user#{} {} by {}#{} old={} new={}", row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2), row.get::<_, i64>(3), row.get::<_, String>(4), row.get::<_, String>(5));
    }
    Ok(())
}
