//! Sign-in email confirmation through Profile and the credential card.
use super::*;

pub(super) async fn run(
    db: &mut Db,
    app: &bilibi_web::App,
    mailbox: &bilibi_mail::Mailbox,
) -> Result<()> {
    // Staff still has the fixture password. The recovery proof replaced the viewer's.
    let login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|error| format!("staff login: {error:?}"))?;
    ensure(!login.pending, "staff signs in without a second step")?;
    let scope = app.security.guard(db, &login.token).await?;
    db.get()
        .await?
        .execute(
            "UPDATE user_identities SET email_verified_at=NULL WHERE lower(email)='staff@example.test'",
            &[],
        )
        .await?;
    let page = app
        .services
        .get::<PageService<Scope, Error>>("core/user.profile")?;
    let mut live = page
        .0
        .mount(PageRequest {
            db,
            operation: "profile",
            scope: Some(&scope),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("mounted staff profile page")?;
    let shown = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    ensure(
        shown.html.contains("Email not confirmed")
            && shown.html.contains("profile-send-verification"),
        "an address that was never changed offers a confirmation link",
    )?;
    ensure(
        !shown
            .html
            .contains("Check your inbox to confirm your new email address."),
        "the save message is not shown before a change",
    )?;
    let before_send = mailbox.entries()?.len();
    let set_work_email = async |db: &Db, address: Option<&str>| -> Result<()> {
        db.get()
            .await?
            .execute(
                "UPDATE users SET work_email=$3 WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &scope.user(), &address],
            )
            .await?;
        Ok(())
    };
    set_work_email(db, Some("sam@work.example.test")).await?;
    let refused = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"send_verification"})),
        })
        .await?;
    ensure(
        refused
            .html
            .contains("The confirmation link could not be sent. Reload the page and try again.")
            && !refused.html.contains("profile-send-verification")
            && mailbox.entries()?.len() == before_send,
        "Profile stops offering a link the account can no longer request",
    )?;
    set_work_email(db, None).await?;
    let sent = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"send_verification"})),
        })
        .await?;
    ensure(
        sent.html
            .contains("Check your inbox for the confirmation link."),
        "Profile says the confirmation link was sent",
    )?;
    let first = wait_mail(mailbox, before_send).await?;
    let first_url = mail_link(&first).ok_or("confirmation link in the first email")?;
    ensure(
        first_url.contains("/verify-email/")
            && first
                .to
                .first()
                .is_some_and(|to| to.name.is_none() && to.email == "staff@example.test"),
        "the first link is a confirmation link for the current address",
    )?;
    ensure(
        app.user
            .send_email_verification(db, &login.token, &login.csrf)
            .await
            .is_err(),
        "the service shares the resend interval with Profile",
    )?;
    let before_reset = mailbox.entries()?.len();
    app.user
        .request_password_reset(db, "staff@example.test")
        .await?;
    let reset = wait_mail(mailbox, before_reset).await?;
    let reset_url = mail_link(&reset).ok_or("password reset link")?;
    let reset_token = reset_url
        .split_once("/reset-password/")
        .and_then(|(_, link)| link.split_once('?'))
        .ok_or("reset link token")?
        .0;
    ensure(
        app.user
            .reset_link_valid(db, "staff@example.test", reset_token)
            .await?,
        "the original mailbox has a current reset link",
    )?;
    db.get().await?.execute(
        "UPDATE user_identities SET verification_sent_at=now()-interval '2 minutes' WHERE email='staff@example.test'", &[]
    ).await?;
    let hidden = |html: &str, name: &str| -> Result<String> {
        html.split_once(&format!("name=\"profile[{name}]\" value=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value.to_owned())
            .ok_or_else(|| format!("{name} in the profile form").into())
    };
    let before_change = mailbox.entries()?.len();
    let mut edit = json!({
        "type":"save_profile",
        "profile[name]":"Sam Staff",
        "profile[email]":"viewer@example.test",
        "profile[landing_menu_id]":"",
        "profile[version]":hidden(&sent.html, "version")?,
        "profile[landing_version]":hidden(&sent.html, "landing_version")?,
    });
    for (password, error) in [
        ("", "Enter your current password."),
        ("wrong", "Current password is incorrect."),
    ] {
        edit["profile[current_password]"] = json!(password);
        let refused = live
            .update(LiveRequest {
                db,
                scope: &scope,
                credential: &login.token,
                input: LiveInput::Event(&edit),
            })
            .await?;
        ensure(
            refused.html.contains(error) && mailbox.entries()?.len() == before_change,
            "the password field explains a refused save without sending mail",
        )?;
    }
    let failures: i32 = db
        .get()
        .await?
        .query_one(
            "SELECT a.failures FROM user_credential_attempts a JOIN users u ON u.identity_id=a.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND a.kind='sign_in'",
            &[&scope.tenant(), &scope.user()],
        )
        .await?
        .get(0);
    ensure(
        failures == 1,
        "only the wrong password counts toward sign-in lockout",
    )?;
    let set_lock = async |db: &Db, active: bool| -> Result<()> {
        db.get()
            .await?
            .execute(
                "UPDATE user_credential_attempts a SET locked_until=CASE WHEN $3 THEN now()+interval '1 minute' END FROM users u WHERE u.tenant_id=$1 AND u.id=$2 AND a.identity_id=u.identity_id AND a.kind='sign_in'",
                &[&scope.tenant(), &scope.user(), &active],
            )
            .await?;
        Ok(())
    };
    set_lock(db, true).await?;
    edit["profile[current_password]"] = json!(bilibi_walkthrough_fixture::PASSWORD);
    let locked = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&edit),
        })
        .await?;
    ensure(
        locked.html.contains("Sign-in is locked.") && mailbox.entries()?.len() == before_change,
        "an active sign-in lock refuses an email change with the correct password",
    )?;
    set_lock(db, false).await?;
    let unavailable = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&edit),
        })
        .await?;
    ensure(
        unavailable
            .html
            .contains("This email address is already in use."),
        "the confirmed edit asks for another address",
    )?;
    edit["profile[email]"] = json!("sam.staff@example.test");
    let saved = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&edit),
        })
        .await?;
    if !saved
        .html
        .contains("Check your inbox to confirm your new email address.")
    {
        return Err("a lowercase email change must direct the user to their inbox".into());
    }
    ensure(
        saved.html.contains("profile-send-verification"),
        "Profile still offers another confirmation link after the change",
    )?;
    // Both deliveries run after commit and can arrive in either order.
    wait_mail(mailbox, before_change + 1).await?;
    let entries = mailbox.entries()?;
    let parse = |index: usize| -> Result<bilibi_mail::Parsed> {
        Ok(bilibi_mail::parse(
            mailbox.read(&entries[index].id)?.as_bytes(),
            &bilibi_mail::ParseLimits::default(),
        )?)
    };
    let (mut second, mut notice) = (parse(0)?, parse(1)?);
    if mail_link(&second).is_none() {
        std::mem::swap(&mut second, &mut notice);
    }
    ensure(
        notice.to.len() == 1
            && notice.to[0].name.is_none()
            && notice.to[0].email == "staff@example.test"
            && notice.from.len() == 1
            && notice.from[0].name.is_none()
            && notice.html.is_none()
            && notice.subject.as_deref() == Some("Your Bilibi sign-in email was changed")
            && notice.text.as_deref().map(str::trim)
                == Some("If you didn’t change your sign-in email, contact your administrator immediately."),
        "only a plain notice goes to the previous sign-in address",
    )?;
    let second_url = mail_link(&second).ok_or("confirmation link after the email change")?;
    ensure(
        second_url.contains("/verify-email/")
            && second
                .to
                .first()
                .is_some_and(|to| to.name.is_none() && to.email == "sam.staff@example.test"),
        "changing the email sends a confirmation link to the new address",
    )?;
    ensure(
        !app.user
            .reset_link_valid(db, "sam.staff@example.test", reset_token)
            .await?,
        "the changed address starts with no pending password reset",
    )?;
    let repeat = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"send_verification"})),
        })
        .await?;
    ensure(
        repeat.html.contains("Wait a minute"),
        "an immediate resend says when to try again",
    )?;
    let addr = serve(app).await?;
    let stale = request(&addr, &path_of(&first_url), Some("http://localhost:35588")).await?;
    ensure(
        stale.body.contains("Link unavailable") && !verified().await?,
        "a link for the previous address does not confirm the new one",
    )?;
    let opened = request(&addr, &path_of(&second_url), None).await?;
    ensure(
        opened.status == 200
            && opened.body.contains("Confirm my email address")
            && opened.headers.iter().any(|line| {
                line.to_ascii_lowercase()
                    .starts_with("referrer-policy: strict-origin")
            })
            && !verified().await?,
        "the card offers confirmation and masks the token path",
    )?;
    let path = path_of(&second_url);
    let refused = request(&addr, &path, Some("https://other.example.test")).await?;
    ensure(
        refused.status == 403 && !verified().await?,
        "the form belongs to this site",
    )?;
    let altered = altered_link(&second_url)?;
    let (_, altered_token) = altered
        .split_once("/verify-email/")
        .ok_or("altered confirmation link token")?;
    let held = bilibi_walkthrough_fixture::Held::open(
        &app.pool,
        "SELECT 1 FROM user_identities WHERE lower(email)='sam.staff@example.test' FOR UPDATE",
    )
    .await?;
    let answered = tokio::time::timeout(
        Duration::from_secs(5),
        app.user.verify_email(db, altered_token),
    )
    .await;
    held.release().await?;
    ensure(
        matches!(
            answered,
            Ok(Err(bilibi_user::CredentialError::InvalidOrExpiredToken))
        ) && !verified().await?,
        "an altered link is refused while another change holds the sign-in",
    )?;
    let (one, two) = tokio::try_join!(
        request(&addr, &path, Some("http://localhost:35588")),
        request(&addr, &path, Some("http://localhost:35588"))
    )?;
    ensure(
        [one, two]
            .iter()
            .filter(|reply| reply.body.contains("Email address confirmed"))
            .count()
            == 1
            && verified().await?,
        "two submissions confirm the address once",
    )?;
    let again = request(&addr, &path_of(&second_url), None).await?;
    ensure(
        again.body.contains("Email address already confirmed"),
        "opening the confirmation link again reports it is already confirmed",
    )?;
    let refused = request(&addr, &path_of(&altered), None).await?;
    ensure(
        refused.body.contains("Link unavailable") && verified().await?,
        "an altered confirmation link is refused and leaves the address verified",
    )?;
    let after = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"send_verification"})),
        })
        .await?;
    ensure(
        !after.html.contains("profile-send-verification"),
        "Profile hides the confirmation link once the address is verified",
    )?;
    let restored = app
        .user
        .update_profile(
            db,
            &login.token,
            &login.csrf,
            "Sam Staff",
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    ensure(restored.email_changed, "the original address is restored")?;
    let (_, first_token) = first_url
        .split_once("/verify-email/")
        .ok_or("original confirmation link token")?;
    ensure(
        matches!(
            app.user.email_verification_status(db, first_token).await,
            Err(bilibi_user::CredentialError::InvalidOrExpiredToken)
        ),
        "the earlier link stays unavailable after the address is restored",
    )?;
    ensure(
        matches!(
            app.user.verify_email(db, first_token).await,
            Err(bilibi_user::CredentialError::InvalidOrExpiredToken)
        ),
        "the earlier link cannot confirm the restored address",
    )?;
    println!("PASS changed sign-in email confirmation");
    Ok(())
}

fn mail_link(message: &bilibi_mail::Parsed) -> Option<String> {
    message
        .text
        .as_deref()?
        .lines()
        .find(|line| line.starts_with("http"))
        .map(str::to_owned)
}

fn altered_link(url: &str) -> Result<String> {
    let mut altered = url.to_owned();
    let last = altered.pop().ok_or("token character")?;
    altered.push(if last == '0' { '1' } else { '0' });
    Ok(altered)
}

fn path_of(url: &str) -> String {
    url.split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|index| rest[index..].to_owned()))
        .unwrap_or_else(|| url.to_owned())
}

async fn verified() -> Result<bool> {
    Ok(bilibi_walkthrough_fixture::checking()
        .await?
        .query_one(
            "SELECT email_verified_at IS NOT NULL FROM user_identities WHERE lower(email)='sam.staff@example.test'",
            &[],
        )
        .await?
        .get(0))
}

async fn serve(app: &bilibi_web::App) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    Ok(addr)
}

struct PageReply {
    status: u16,
    headers: Vec<String>,
    body: String,
}

async fn request(addr: &str, path: &str, origin: Option<&str>) -> Result<PageReply> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let (method, headers) = match origin {
        Some(site) => ("POST", format!("Origin: {site}\r\nContent-Length: 0\r\n")),
        None => ("GET", String::new()),
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:35588\r\n{headers}Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .unwrap_or(0);
    Ok(PageReply {
        status,
        headers: lines.map(str::to_owned).collect(),
        body: body.to_owned(),
    })
}
