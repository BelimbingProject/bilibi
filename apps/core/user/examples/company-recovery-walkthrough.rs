//! Recovery of company sign-in accounts after their connection is disabled,
//! against a disposable migrated database. A stand-in identity provider signs
//! people in through the real facade; an administrator's recovery and "Forgot
//! password" are then followed from the dev mailbox to a successful sign-in,
//! and every check stops the run when it fails.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_mail::{parse, Mailbox, ParseLimits, Parsed};
use bilibi_session::Sessions;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_user::{
    ExternalIdentity, ExternalLogout, IdentityConfiguration, IdentityFuture, IdentityOutcome,
    IdentityProvider, IdentityPurpose, IdentityRequest, TwoFactorEmailError, TwoFactorEmailReset,
    UserService,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

const SHARED: &str = "shared@company.test";

/// Stands in for a company's provider: it answers with whatever claims the
/// walkthrough last set.
#[derive(Clone, Default)]
struct Provider(Arc<Mutex<Value>>);

impl IdentityProvider for Provider {
    fn start<'a>(&'a self, request: IdentityRequest<'a>) -> IdentityFuture<'a, String> {
        let url = format!("https://provider.company.test/?state={}", request.state);
        Box::pin(async move { Ok(url) })
    }
    fn finish<'a>(
        &'a self,
        _request: IdentityRequest<'a>,
        _response: &'a str,
    ) -> IdentityFuture<'a, ExternalIdentity> {
        Box::pin(async move {
            let claims = self
                .0
                .lock()
                .map_err(|_| bilibi_database::Error::Internal)?
                .clone();
            Ok(ExternalIdentity {
                issuer: "https://provider.company.test".into(),
                subject: claims["sub"].as_str().unwrap_or_default().into(),
                claims,
                session_id: None,
                logout_hint: None,
            })
        })
    }
    fn logout<'a>(
        &'a self,
        _configuration: &'a Value,
        _hint: Option<&'a str>,
        _back: &'a str,
    ) -> IdentityFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
    fn backchannel<'a>(
        &'a self,
        _configuration: &'a Value,
        _token: &'a str,
    ) -> IdentityFuture<'a, ExternalLogout> {
        Box::pin(async { Err(bilibi_database::Error::Unauthorized) })
    }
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

fn check(passed: bool, name: &str) -> Outcome<()> {
    println!("{}: {name}", if passed { "PASS" } else { "FAIL" });
    if passed {
        Ok(())
    } else {
        Err(format!("failed: {name}").into())
    }
}

/// The `expected` messages that arrive after `before`, then nothing more.
async fn mails(mailbox: &Mailbox, before: usize, expected: usize) -> Outcome<Vec<Parsed>> {
    for _ in 0..50 {
        if mailbox.entries()?.len() >= before + expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let entries = mailbox.entries()?;
    let mut parsed = Vec::new();
    for entry in entries.iter().take(entries.len() - before) {
        let wire = mailbox.read(&entry.id)?;
        parsed.push(parse(wire.as_bytes(), &ParseLimits::default())?);
    }
    Ok(parsed)
}

fn recipients(mail: &[Parsed]) -> Vec<&str> {
    mail.iter()
        .flat_map(|message| message.to.iter().map(|to| to.email.as_str()))
        .collect()
}

/// The reset token in a message's link.
fn token(message: &Parsed) -> Outcome<String> {
    message
        .text
        .as_deref()
        .and_then(|text| text.lines().find(|line| line.starts_with("http")))
        .and_then(|link| link.split("/reset-password/").nth(1))
        .and_then(|rest| rest.split('?').next())
        .map(str::to_owned)
        .ok_or_else(|| "no reset link".into())
}

struct World {
    users: Arc<UserService>,
    provider: Provider,
    connection: String,
}

impl World {
    async fn callback(
        &self,
        db: &mut bilibi_database::Db,
        purpose: IdentityPurpose,
        scope: Option<&Scope>,
    ) -> bilibi_database::Result<IdentityOutcome> {
        let redirect = self
            .users
            .begin_external_sign_in(db, &self.connection, purpose, scope, "/")
            .await?;
        let state = redirect
            .url
            .split("state=")
            .nth(1)
            .ok_or(bilibi_database::Error::Invalid)?;
        self.users
            .finish_external_sign_in(db, state, &redirect.browser_binding, "accepted", scope)
            .await
    }

    /// One company sign-in with these claims; the account it lands in.
    async fn company_sign_in(
        &self,
        db: &mut bilibi_database::Db,
        subject: &str,
        email: &str,
        verified: bool,
    ) -> Outcome<bilibi_user::Login> {
        *self.provider.0.lock().map_err(|_| "claims")? =
            json!({"sub": subject, "email": email, "email_verified": verified, "name": subject});
        match self.callback(db, IdentityPurpose::SignIn, None).await? {
            IdentityOutcome::SignIn(login) => Ok(login),
            _ => Err("company sign-in did not sign in".into()),
        }
    }

    async fn lands_in(
        &self,
        db: &mut bilibi_database::Db,
        scope_of: &bilibi_web::App,
        email: &str,
        password: &str,
    ) -> Option<(i64, i64)> {
        let login = self.users.login(db, email, password).await.ok()?;
        let scope = scope_of.security.guard(db, &login.token).await.ok()?;
        Some((scope.tenant(), scope.user()))
    }
}

/// Wait for the two operations to meet before letting either proceed.
async fn waiting(client: &tokio_postgres::Client, count: i64) -> Outcome<()> {
    for _ in 0..500 {
        let row = client.query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'",
            &[],
        ).await?;
        if row.get::<_, i64>(0) == count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err(format!("expected {count} waiting operations").into())
}

async fn company_account_changes(
    pool: &bilibi_database_pool::Pool,
    world: &World,
    scope: &Scope,
    provider: i64,
    client: &tokio_postgres::Client,
    writer: &mut tokio_postgres::Client,
) -> Outcome<()> {
    let user = scope.user();
    let mut db = pool.open();
    let tx = writer.transaction().await?;
    tx.query_one(
        "SELECT id FROM users WHERE tenant_id=1 AND id=$1 FOR NO KEY UPDATE",
        &[&user],
    )
    .await?;
    let link = tokio::time::timeout(
        Duration::from_secs(5),
        world.callback(&mut db, IdentityPurpose::Link, Some(scope)),
    )
    .await;
    tx.rollback().await?;
    check(
        matches!(link, Ok(Ok(IdentityOutcome::Linked(_)))),
        "linking completes alongside a 2FA account lock",
    )?;

    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',1,'tenant',1,$1,false)", &[&json!({(bilibi_user::SIGN_IN): "on"})]).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "production").await?;
    for pending in [false, true] {
        *world.provider.0.lock().map_err(|_| "claims")? =
            json!({"sub":"pat","amr":if pending {vec![]} else {vec!["mfa"]}});
        // Pause role mapping in the first transaction. Queue an account change
        // so it gets the account before the second transaction admits anyone.
        let gate = bilibi_walkthrough_fixture::Held::open(
            pool,
            "LOCK TABLE authz_identity_policies IN EXCLUSIVE MODE",
        )
        .await?;
        let change = async {
            waiting(client, 1).await?;
            let tx = writer.transaction().await?;
            tokio::try_join!(
                async {
                    tx.query_one(
                        "SELECT id FROM users WHERE tenant_id=1 AND id=$1 FOR UPDATE",
                        &[&user],
                    )
                    .await?;
                    Outcome::Ok(())
                },
                async {
                    waiting(client, 2).await?;
                    gate.release().await?;
                    Outcome::Ok(())
                }
            )?;
            if pending {
                tx.execute("UPDATE users SET status='deleted',deleted_at=now() WHERE tenant_id=1 AND id=$1", &[&user]).await?;
            } else {
                tx.execute("INSERT INTO user_scim_users(tenant_id,provider_id,resource_id,user_id,person_id,affiliation_id,document,active) SELECT 1,$1,'pat',u.id,u.person_id,a.id,'{}',false FROM users u JOIN person_affiliations a ON a.tenant_id=u.tenant_id AND a.person_id=u.person_id WHERE u.tenant_id=1 AND u.id=$2", &[&provider,&user]).await?;
            }
            waiting(client, 1).await?;
            tx.commit().await?;
            Outcome::Ok(())
        };
        let (changed, login) = tokio::join!(
            change,
            world.callback(&mut db, IdentityPurpose::SignIn, None)
        );
        changed?;
        check(
            matches!(login, Err(bilibi_database::Error::Unauthorized)),
            if pending {
                "a removed account cannot start 2FA"
            } else {
                "a deactivated account cannot sign in"
            },
        )?;
        let counts = client.query_one(
            "SELECT (SELECT count(*) FROM sessions WHERE tenant_id=1 AND user_id=$1),
                    (SELECT count(*) FROM user_sign_ins WHERE tenant_id=1 AND user_id=$1 AND state='pending'),
                    (SELECT count(*) FROM user_external_sessions WHERE tenant_id=1 AND user_id=$1)",
            &[&user],
        ).await?;
        // Only the original company sign-in remains.
        assert_eq!(
            (
                counts.get::<_, i64>(0),
                counts.get::<_, i64>(1),
                counts.get::<_, i64>(2)
            ),
            (1, 0, 1)
        );
        if pending {
            client
                .execute(
                    "UPDATE users SET status='active',deleted_at=NULL WHERE tenant_id=1 AND id=$1",
                    &[&user],
                )
                .await?;
        } else {
            client
                .execute(
                    "DELETE FROM user_scim_users WHERE tenant_id=1 AND user_id=$1",
                    &[&user],
                )
                .await?;
        }
    }
    client
        .execute(
            "DELETE FROM base_settings WHERE key='step_up.policy' AND tenant_id=1",
            &[],
        )
        .await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    Ok(())
}

async fn recover(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    browser: &Browser<'_>,
    scope: &Scope,
    user: i64,
) -> Outcome<bool> {
    let operation = [PlannedOperation {
        key: "core.user.recovery.send".into(),
        input: json!({"user_id": user}),
    }];
    let preview = plans.preview(db, browser, &operation).await?;
    if preview["valid"] != true {
        return Ok(false);
    }
    plans.commit(db, scope, browser, &operation).await?;
    Ok(true)
}

#[tokio::main]
async fn main() -> Outcome<()> {
    if std::env::var("BILIBI_COMPANY_RECOVERY_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_COMPANY_RECOVERY_DEMO=disposable with a fresh migrated DATABASE_URL".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_module_registry::discover()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let sessions = app.services.get::<Sessions>("base/session.sessions")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let mailbox = Mailbox::new(std::env::var("BILIBI_MAIL_DIR")?.into(), 100);
    let client = bilibi_walkthrough_fixture::checking().await?;

    let admin = users
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &admin.token).await?;
    let browser = Browser {
        sessions: &sessions,
        token: &admin.token,
    };

    let viewer: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='viewer'",
            &[],
        )
        .await?
        .get(0);
    let provider = Provider::default();
    users.register_identity_provider("walkthrough", Arc::new(provider.clone()))?;
    let config = IdentityConfiguration {
        label: "Company recovery walkthrough".into(),
        method: "walkthrough".into(),
        enabled: true,
        just_in_time: true,
        default_role: Some(viewer),
        allowed_email_domains: vec!["company.test".into()],
        protocol: json!({}),
        ..IdentityConfiguration::default()
    };
    let (id, connection) = users
        .save_identity_configuration(db, &scope, 1, None, config.clone(), Some("secret".into()))
        .await?;
    let world = World {
        users: users.clone(),
        provider,
        connection,
    };
    let account_of = async |subject: &str| -> Outcome<i64> {
        Ok(client
            .query_one(
                "SELECT user_id FROM user_external_identities WHERE tenant_id=1 AND subject=$1",
                &[&subject],
            )
            .await?
            .get(0))
    };
    let sign_in_of = async |user: i64| -> Outcome<String> {
        Ok(client
            .query_one(
                "SELECT i.email FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=$1",
                &[&user],
            )
            .await?
            .get(0))
    };
    let recovery_of = async |user: i64| -> Outcome<Option<String>> {
        Ok(client
            .query_one("SELECT recovery_email FROM users WHERE id=$1", &[&user])
            .await?
            .get(0))
    };

    println!("\n== company sign-in records the verified address ==");
    let signed_in = world
        .company_sign_in(db, "pat", "Shared@company.test", true)
        .await?;
    let pat = account_of("pat").await?;
    let holder = app.security.guard(db, &signed_in.token).await?;
    db.release();
    let mut writer = bilibi_walkthrough_fixture::checking().await?;
    company_account_changes(&pool, &world, &holder, id, &client, &mut writer).await?;
    drop(writer);
    check(
        recovery_of(pat).await?.as_deref() == Some(SHARED),
        "the verified address is kept for this account",
    )?;
    let account = users.account(db, &scope, pat).await?;
    check(account.email_verified, "the account reads as verified")?;
    world
        .company_sign_in(db, "pat", "changed@company.test", false)
        .await?;
    check(
        recovery_of(pat).await?.as_deref() == Some(SHARED),
        "an unverified claim does not move it",
    )?;

    // As SCIM leaves an account: a contact address no provider verified.
    world
        .company_sign_in(db, "sky", "sky@company.test", true)
        .await?;
    let sky = account_of("sky").await?;
    client
        .execute(
            "UPDATE users SET work_email='sky-contact@company.test',recovery_email=NULL,recovery_verified_at=NULL WHERE id=$1",
            &[&sky],
        )
        .await?;

    println!("\n== a shared contact mailbox blocks nobody ==");
    client
        .execute(
            "UPDATE person_affiliations SET work_email='team@company.test' WHERE person_id=(SELECT person_id FROM users WHERE id=$1)",
            &[&pat],
        )
        .await?;
    world
        .company_sign_in(db, "team", "team@company.test", true)
        .await?;
    check(
        account_of("team").await? != pat,
        "another person signs in with a mailbox an affiliation lists",
    )?;

    // An unrelated portable account elsewhere, under the very same mailbox.
    client
        .execute(
            "UPDATE user_identities SET email=$1 WHERE id=(SELECT identity_id FROM users WHERE id=5)",
            &[&SHARED],
        )
        .await?;
    users
        .save_identity_configuration(
            db,
            &scope,
            1,
            Some(id),
            IdentityConfiguration {
                enabled: false,
                ..config.clone()
            },
            None,
        )
        .await?;
    let password_of = async |user: i64| -> Outcome<String> {
        Ok(client
            .query_one(
                "SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=$1",
                &[&user],
            )
            .await?
            .get(0))
    };
    let unrelated = password_of(5).await?;

    println!("\n== administrator recovery ==");
    let before = mailbox.entries()?.len();
    check(
        recover(db, &plans, &browser, &scope, pat).await?,
        "recovery is offered for the company account",
    )?;
    let sent = mails(&mailbox, before, 1).await?;
    check(
        recipients(&sent) == [SHARED],
        "one mail, to the verified company address",
    )?;
    let internal = sign_in_of(pat).await?;
    check(
        users
            .reset_link_valid(db, &internal, &token(&sent[0])?)
            .await?,
        "the company sign-in address can name the provider mailbox's reset link",
    )?;
    users
        .reset_password(db, &internal, &token(&sent[0])?, "first-company-pass")
        .await?;
    let session = users.login(db, SHARED, "first-company-pass").await?;
    check(
        client
            .query_one(
                "SELECT email_verified_at IS NULL FROM user_identities WHERE email=$1",
                &[&internal],
            )
            .await?
            .get(0)
            && users
                .send_email_verification(db, &session.token, &session.csrf)
                .await
                .is_err(),
        "company accounts confirm their address with the provider",
    )?;
    check(
        world.lands_in(db, &app, SHARED, "first-company-pass").await == Some((1, pat)),
        "the new password signs in to the company account",
    )?;
    check(
        world
            .lands_in(db, &app, SHARED, bilibi_walkthrough_fixture::PASSWORD)
            .await
            == Some((2, 5))
            && password_of(5).await? == unrelated,
        "the unrelated account keeps its password and its own workspace",
    )?;
    let before = mailbox.entries()?.len();
    check(
        !recover(db, &plans, &browser, &scope, sky)
            .await
            .unwrap_or(false)
            && mails(&mailbox, before, 0).await?.is_empty(),
        "no recovery to an address no provider verified",
    )?;

    println!("\n== forgot password ==");
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;
    let before = mailbox.entries()?.len();
    users.request_password_reset(db, SHARED).await?;
    let sent = mails(&mailbox, before, 2).await?;
    check(
        recipients(&sent) == [SHARED, SHARED],
        "each sign-in under the mailbox gets its own link",
    )?;
    let workspace: String = client
        .query_one("SELECT name FROM tenants WHERE id=1", &[])
        .await?
        .get(0);
    let company = sent
        .iter()
        .find(|mail| {
            mail.subject
                .as_deref()
                .is_some_and(|subject| subject.ends_with(&format!("({workspace})")))
        })
        .ok_or("no mail names the company workspace")?;
    users
        .reset_password(db, SHARED, &token(company)?, "second-company-pass")
        .await?;
    check(
        world
            .lands_in(db, &app, SHARED, "second-company-pass")
            .await
            == Some((1, pat)),
        "the link signs in to the company account",
    )?;
    check(
        password_of(5).await? == unrelated,
        "the company link leaves the unrelated account alone",
    )?;
    let before = mailbox.entries()?.len();
    users
        .request_password_reset(db, "sky-contact@company.test")
        .await?;
    users
        .request_password_reset(db, "changed@company.test")
        .await?;
    check(
        mails(&mailbox, before, 0).await?.is_empty(),
        "unverified addresses receive nothing",
    )?;

    println!("\n== lock ==");
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;
    let before = mailbox.entries()?.len();
    for _ in 0..30 {
        if mailbox.entries()?.len() > before {
            break;
        }
        let _ = users.login(db, SHARED, "wrong-guess").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let sent = mails(&mailbox, before, 1).await?;
    check(
        !sent.is_empty() && recipients(&sent).iter().all(|to| *to == SHARED),
        "the lock notice reaches the verified address",
    )?;
    check(
        world
            .lands_in(db, &app, SHARED, "second-company-pass")
            .await
            .is_none(),
        "a locked account refuses the right password",
    )?;

    println!("\n== a sign-in that gains a second workspace ==");
    client
        .execute("DELETE FROM user_credential_attempts", &[])
        .await?;
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;
    let before = mailbox.entries()?.len();
    users.request_password_reset(db, SHARED).await?;
    let sent = mails(&mailbox, before, 2).await?;
    let earlier = sent
        .iter()
        .find(|mail| {
            mail.subject
                .as_deref()
                .is_some_and(|subject| subject.ends_with(&format!("({workspace})")))
        })
        .ok_or("no company link")?;
    let second: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,name,status,identity_id) SELECT 2,name,'active',identity_id FROM users WHERE id=$1 RETURNING id",
            &[&pat],
        )
        .await?
        .get(0);
    let held = password_of(pat).await?;
    let mut refused = true;
    for address in [SHARED, internal.as_str()] {
        refused &= users
            .reset_password(db, address, &token(earlier)?, "third-company-pass")
            .await
            .is_err();
    }
    check(
        refused && password_of(pat).await? == held,
        "a link issued before cannot be used",
    )?;
    let before = mailbox.entries()?.len();
    check(
        !recover(db, &plans, &browser, &scope, pat)
            .await
            .unwrap_or(false)
            && mails(&mailbox, before, 0).await?.is_empty(),
        "administrator recovery is not offered",
    )?;
    client
        .execute("DELETE FROM password_reset_tokens", &[])
        .await?;
    let before = mailbox.entries()?.len();
    users.request_password_reset(db, SHARED).await?;
    users.request_password_reset(db, &internal).await?;
    let sent = mails(&mailbox, before, 1).await?;
    check(
        recipients(&sent) == [SHARED]
            && !sent[0]
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains(&workspace)),
        "only the independent sign-in is mailed",
    )?;
    let mut refused = true;
    for address in [SHARED, internal.as_str()] {
        refused &= world
            .lands_in(db, &app, address, "second-company-pass")
            .await
            .is_none();
    }
    check(refused, "the company password no longer signs in")?;
    check(
        world
            .lands_in(db, &app, SHARED, bilibi_walkthrough_fixture::PASSWORD)
            .await
            == Some((2, 5))
            && password_of(5).await? == unrelated,
        "the independent sign-in is unaffected",
    )?;
    client
        .execute("UPDATE users SET deleted_at=now() WHERE id=$1", &[&second])
        .await?;
    client
        .execute("DELETE FROM user_credential_attempts", &[])
        .await?;
    check(
        world
            .lands_in(db, &app, SHARED, "second-company-pass")
            .await
            == Some((1, pat)),
        "with one workspace again it signs in",
    )?;

    println!("\n== two-step verification by the address people see ==");
    let login = users.login(db, SHARED, "second-company-pass").await?;
    let session = app.security.guard(db, &login.token).await?;
    let enrollment = users
        .begin_two_factor(db, &session, "second-company-pass")
        .await?;
    check(
        enrollment.account == SHARED,
        "the authenticator entry shows the work email",
    )?;
    let team = account_of("team").await?;
    client
        .execute(
            "UPDATE users SET work_email='team-contact@company.test' WHERE id=$1",
            &[&team],
        )
        .await?;
    check(
        !users.account(db, &scope, team).await?.email_verified
            && matches!(
                users
                    .reset_two_factor_by_email(db, "team-contact@company.test")
                    .await,
                Err(TwoFactorEmailError::NotFound)
            ),
        "the directory contact is still unverified and cannot select the account",
    )?;
    check(
        matches!(
            users
                .reset_two_factor_by_email(db, "team@company.test")
                .await,
            Ok(TwoFactorEmailReset::AlreadyOff)
        ),
        "the server reset finds the provider-verified address even when the contact differs",
    )?;
    check(
        matches!(
            users.reset_two_factor_by_email(db, SHARED).await,
            Err(TwoFactorEmailError::Ambiguous)
        ),
        "an address two accounts use selects neither",
    )?;
    check(
        matches!(
            users
                .reset_two_factor_by_email(db, "sky-contact@company.test")
                .await,
            Err(TwoFactorEmailError::NotFound)
        ),
        "an unverified address selects nobody",
    )?;
    let team_sign_in = sign_in_of(team).await?;
    client
        .execute(
            "INSERT INTO users(tenant_id,name,status,identity_id) SELECT 2,name,'active',identity_id FROM users WHERE id=$1",
            &[&team],
        )
        .await?;
    check(
        matches!(
            users
                .reset_two_factor_by_email(db, "team@company.test")
                .await,
            Err(TwoFactorEmailError::NotFound)
        ) && matches!(
            users.reset_two_factor_by_email(db, &team_sign_in).await,
            Ok(TwoFactorEmailReset::AlreadyOff)
        ),
        "with two workspaces only the sign-in address selects it",
    )?;

    println!("\n== unlinking a provider ==");
    users
        .save_identity_configuration(db, &scope, 1, Some(id), config.clone(), None)
        .await?;
    let (other_id, other) = users
        .save_identity_configuration(
            db,
            &scope,
            1,
            None,
            IdentityConfiguration {
                label: "Second provider".into(),
                ..config
            },
            Some("secret".into()),
        )
        .await?;
    let second_world = World {
        users: users.clone(),
        provider: world.provider.clone(),
        connection: other,
    };
    // A wrong subject was linked and its holder set a password.
    let mut accounts = Vec::new();
    for (subject, wrong) in [
        ("lee", "stranger@company.test"),
        ("kim", "outsider@company.test"),
    ] {
        world.company_sign_in(db, subject, wrong, true).await?;
        let user = account_of(subject).await?;
        let before = mailbox.entries()?.len();
        users.request_password_reset(db, wrong).await?;
        let sent = mails(&mailbox, before, 1).await?;
        users
            .reset_password(db, wrong, &token(&sent[0])?, "stranger-password")
            .await?;
        let before = mailbox.entries()?.len();
        users.request_password_reset(db, wrong).await?;
        let pending = token(&mails(&mailbox, before, 1).await?[0])?;
        accounts.push((user, wrong, pending));
    }
    let (lee, wrong, pending) = accounts.remove(0);
    let (kim, outsider, _) = accounts.remove(0);
    client
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) SELECT tenant_id,$2,company_id,user_id,issuer,'kim-2' FROM user_external_identities WHERE tenant_id=1 AND user_id=$1",
            &[&kim, &other_id],
        )
        .await?;
    second_world
        .company_sign_in(db, "kim-2", "kim@company.test", true)
        .await?;
    let stranger = users.login(db, wrong, "stranger-password").await?;
    users
        .unlink_external_identity(db, &scope, &world.connection, lee)
        .await?;
    check(
        recovery_of(lee).await?.is_none() && !users.account(db, &scope, lee).await?.email_verified,
        "unlinking removes the address the provider supplied",
    )?;
    check(
        app.security.guard(db, &stranger.token).await.is_err()
            && password_of(lee).await? == "!unlinked"
            && users.login(db, wrong, "stranger-password").await.is_err()
            && users
                .reset_password(db, wrong, &pending, "stranger-again")
                .await
                .is_err(),
        "the session, password and pending link all stop working",
    )?;
    let before = mailbox.entries()?.len();
    users.request_password_reset(db, wrong).await?;
    check(
        mails(&mailbox, before, 0).await?.is_empty(),
        "the unlinked mailbox receives nothing",
    )?;
    users
        .unlink_external_identity(db, &scope, &world.connection, kim)
        .await?;
    check(
        recovery_of(kim).await?.as_deref() == Some("kim@company.test")
            && password_of(kim).await? == "!unlinked"
            && users
                .login(db, outsider, "stranger-password")
                .await
                .is_err(),
        "another provider's recovery address stays",
    )?;

    println!("\n== identity recovery replaces the work email ==");
    client
        .execute(
            "UPDATE users SET work_email='team@company.test' WHERE identity_id=(SELECT identity_id FROM users WHERE id=$1)",
            &[&team],
        )
        .await?;
    client
        .execute(
            "UPDATE user_identities SET password_hash=(SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=5) WHERE id=(SELECT identity_id FROM users WHERE id=$1)",
            &[&team],
        )
        .await?;
    users
        .recover_identity_email(db, &team_sign_in, "team-new@company.test")
        .await?;
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM users WHERE identity_id=(SELECT identity_id FROM users WHERE id=$1) AND (work_email IS NOT NULL OR recovery_email IS NOT NULL)",
            &[&team],
        )
        .await?
        .get(0);
    check(
        left == 0 && users.account(db, &scope, team).await?.email == "team-new@company.test",
        "people see the recovered address in every workspace",
    )?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = mailbox.entries()?.len();
    users
        .request_password_reset(db, "team@company.test")
        .await?;
    check(
        mails(&mailbox, before, 0).await?.is_empty(),
        "the former mailbox cannot recover it",
    )?;
    let before = mailbox.entries()?.len();
    users
        .request_password_reset(db, "team-new@company.test")
        .await?;
    let sent = mails(&mailbox, before, 1).await?;
    check(
        recipients(&sent) == ["team-new@company.test"],
        "mail goes to the recovered address",
    )?;
    check(
        users
            .login(
                db,
                "team-new@company.test",
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await
            .is_err(),
        "the previous password no longer signs in",
    )?;
    users
        .reset_password(
            db,
            "team-new@company.test",
            &token(&sent[0])?,
            "new-holder-pass",
        )
        .await?;
    check(
        users
            .login(db, "team-new@company.test", "new-holder-pass")
            .await
            .is_ok(),
        "the new holder sets a password and signs in",
    )?;

    // The command exits when recovery returns. Check the mailbox without polling.
    let notice = |address: &str| -> Outcome<String> {
        for entry in mailbox.entries()? {
            let wire = mailbox.read(&entry.id)?;
            let mail = parse(wire.as_bytes(), &ParseLimits::default())?;
            if mail.to.iter().any(|to| to.email == address) {
                return mail.text.ok_or_else(|| "no recovery instructions".into());
            }
        }
        Err("no recovery notice before the command exits".into())
    };
    let sky_sign_in = sign_in_of(sky).await?;
    users
        .recover_identity_email(db, &sky_sign_in, "sky-contact@company.test")
        .await?;
    check(
        notice("sky-contact@company.test")?.contains("/forgot-password"),
        "an active member gets the password reset page",
    )?;
    let account = users.account(db, &scope, sky).await?;
    check(
        account.email == "sky-contact@company.test" && account.email_verified,
        "recovery to the existing work email shows it as verified",
    )?;
    users.remove_membership(db, &scope, sky).await?;
    users
        .recover_identity_email(db, "sky-contact@company.test", "sky-new@company.test")
        .await?;
    let body = notice("sky-new@company.test")?;
    check(
        body.contains("invite you") && !body.contains("/forgot-password"),
        "after the last membership is removed, the notice asks for an invitation",
    )?;
    Ok(())
}
