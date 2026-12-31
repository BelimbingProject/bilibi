//! Issue 1231. Accepting a new invitation signs the person in and lands on
//! home, including when the browser already holds someone else's session or a
//! pending workspace switch. When that sign-in is refused, the card names the
//! invited address and posts to sign-in.
//!
//! After a session expires or is swept, the page asked for is followed by
//! whoever signs in next and may open it; anyone else gets home. After an
//! explicit sign-out, the other open pages are sent to `/` and, for ten
//! minutes, no page asked for is kept except an invitation link.
//!
//! Environment: `BILIBI_INVITATION_SIGN_IN_DEMO=disposable`, `DATABASE_URL`
//! (a freshly migrated disposable database) and `BILIBI_MAIL_DIR` (a private
//! folder for the development mailbox).
use bilibi_base::session::session_id;
use bilibi_database::{Error, Result};
use bilibi_mail::Mailbox;
use bilibi_user::{InvitationInput, UserService};
use futures_util::{SinkExt, StreamExt};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MEMBER: &str = "fresh-member@example.test";
const HELD_MEMBER: &str = "held-member@example.test";
const LOCKED_MEMBER: &str = "locked-member@example.test";
const MEMBER_PASSWORD: &str = "fresh-member-password";

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_INVITATION_SIGN_IN_DEMO").as_deref() != Ok("disposable") {
        eprintln!("Set BILIBI_INVITATION_SIGN_IN_DEMO=disposable. This writes to DATABASE_URL.");
        return Err(Error::Invalid);
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let origin = format!("http://{addr}");
    // The mailed link and the sign-in origin are this listener.
    std::env::set_var("APP_ORIGIN", &origin);
    let app = bilibi_web::App::new(&pool, &origin)?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,'admin.user.invite',true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
                &[],
            )
            .await?;
    }
    let manager = users
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|_| Error::Unauthorized)?;
    let inviter = app.security.guard(db, &manager.token).await?;
    let mailbox = Mailbox::new(mailbox_dir(), 100);
    let mut tokens = Vec::new();
    for (name, email) in [
        ("Fresh Member", MEMBER),
        ("Held Member", HELD_MEMBER),
        ("Locked Member", LOCKED_MEMBER),
        ("Joining Viewer", "viewer@example.test"),
        ("Late Member", "late@example.test"),
        ("Office One", "office-one@example.test"),
        ("Office Two", "office-two@example.test"),
        ("Office Three", "office-three@example.test"),
        ("Office Four", "office-four@example.test"),
    ] {
        let before = mailbox.entries().map(|entries| entries.len()).unwrap_or(0);
        users
            .invite_member(
                db,
                &inviter,
                &InvitationInput {
                    name: name.into(),
                    email: email.into(),
                    roles: Vec::new(),
                    companies: Vec::new(),
                },
            )
            .await
            .map_err(|error| Error::Refused(format!("invite failed: {error}")))?;
        tokens.push(invitation_token(&mailbox, before).await?);
    }
    let [token, held_token, locked_token, joining_token, late_token, office @ .., waiting] =
        tokens.as_slice()
    else {
        return Err(Error::Internal);
    };
    db.get()
        .await?
        .execute(
            "UPDATE user_invitations v SET expires_at=clock_timestamp() FROM users u \
             WHERE u.tenant_id=v.tenant_id AND u.id=v.user_id AND u.name='Late Member'",
            &[],
        )
        .await?;
    {
        let client = db.get().await?;
        client
            .batch_execute(&format!(
                "CREATE FUNCTION walkthrough_lock_sign_in() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                   INSERT INTO user_credential_attempts(identity_id,kind,failures,locked_until)
                   VALUES(NEW.id,'sign_in',0,now()+interval '1 hour');
                   RETURN NULL;
                 END $$;
                 CREATE TRIGGER walkthrough_lock_sign_in AFTER INSERT ON user_identities
                 FOR EACH ROW WHEN (NEW.email='{LOCKED_MEMBER}')
                 EXECUTE FUNCTION walkthrough_lock_sign_in();
                 INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
                 VALUES(1,2,'admin.system.instance.manage',true)
                 ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true;
                 -- More sign-ins than one address may make in a minute by default.
                 INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
                 VALUES('user.sign_in.per_sender_per_minute',0,'global',0,'100',false),
                       ('user.invitation.per_sender_per_minute',0,'global',0,'6',false)"
            ))
            .await?;
    }
    let app_for_server = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app_for_server)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    db.release();

    let mut run = Run { failures: 0 };
    // The expected sentences on this page and the sign-in page below are the
    // wording the maintainer picked for the copy PR #1800 changed.
    let late = get(&addr, &origin, &format!("/accept/{late_token}"), "").await;
    run.expect(
        "an expired invitation says so and offers a new link",
        late.status == 200
            && late.body.contains("This invitation link has expired.")
            && late.body.contains("Send me a new link")
            && !late.body.contains("late@example.test")
            && !late.body.contains("Other Manager"),
        late.status,
    );
    let invitation = get(&addr, &origin, &format!("/accept/{token}"), "").await;
    run.expect(
        "the password form identifies the invited address and inviter",
        invitation.status == 200
            && invitation.body.contains(MEMBER)
            && invitation.body.contains("Other Manager"),
        invitation.status,
    );
    // Keep the six first passwords and the next request in one fixed minute.
    let second = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(internal)?
        .as_secs()
        % 60;
    if second > 40 {
        tokio::time::sleep(Duration::from_secs(61 - second)).await;
    }
    let password_form = format!(
        "invitation%5Bpassword%5D={MEMBER_PASSWORD}&invitation%5Bpassword_confirmation%5D={MEMBER_PASSWORD}"
    );
    let expired = post(
        &addr,
        &origin,
        &format!("/accept/{late_token}"),
        "",
        &password_form,
    )
    .await;
    run.expect(
        "an expired link cannot take a place in the group",
        expired.status == 200 && expired.body.contains("This invitation link has expired."),
        expired.status,
    );
    let mismatch = post(
        &addr,
        &origin,
        &format!("/accept/{token}"),
        "",
        &format!("{password_form}x"),
    )
    .await;
    run.expect(
        "a mismatched confirmation can be corrected without spending the invitation",
        mismatch.status == 422
            && mismatch.body.contains(MEMBER)
            && mismatch.body.contains("Other Manager")
            && mismatch.body.contains("Type the same password again."),
        mismatch.status,
    );
    let joined = post(
        &addr,
        &origin,
        &format!("/accept/{token}"),
        "",
        &password_form,
    )
    .await;
    let session = cookie(&joined, "__Host-bilibi_session");
    run.expect(
        "choosing a password signs the new member in and lands on home",
        joined.status == 303 && location(&joined) == "/dashboard" && !session.is_empty(),
        format!("status {} location {}", joined.status, location(&joined)),
    );
    let used = get(&addr, &origin, &format!("/accept/{token}"), "").await;
    run.expect(
        "a used link no longer identifies either person",
        used.status == 404 && !used.body.contains(MEMBER) && !used.body.contains("Other Manager"),
        used.status,
    );
    let home = get(&addr, &origin, "/dashboard", &session_cookie(&session)).await;
    run.expect(
        "home is the workspace, not Access denied",
        home.status == 200 && !home.body.contains("Access denied"),
        home.status,
    );

    let manager_http = post(
        &addr,
        &origin,
        "/login",
        "",
        "login%5Bemail%5D=manager%40other.example.test&login%5Bpassword%5D=bilibi-dev",
    )
    .await;
    let manager_session = cookie(&manager_http, "__Host-bilibi_session");
    run.expect(
        "the manager signs in",
        manager_http.status == 303 && !manager_session.is_empty(),
        manager_http.status,
    );
    let held = post(
        &addr,
        &origin,
        &format!("/accept/{held_token}"),
        &format!(
            "{}; bilibi_tenant_entry=1",
            session_cookie(&manager_session)
        ),
        &password_form,
    )
    .await;
    let held_session = cookie(&held, "__Host-bilibi_session");
    run.expect(
        "accepting over another session and workspace switch signs the new member in",
        held.status == 303
            && location(&held) == "/dashboard"
            && !held_session.is_empty()
            && held_session != manager_session
            && session_row(db, &manager_session).await?,
        format!("status {} location {}", held.status, location(&held)),
    );
    let refused = post(
        &addr,
        &origin,
        &format!("/accept/{locked_token}"),
        &format!(
            "{}; bilibi_tenant_entry=1",
            session_cookie(&manager_session)
        ),
        &password_form,
    )
    .await;
    run.expect(
        "a refused sign-in shows the invited address, why, and posts to sign-in",
        refused.status == 200
            && refused.body.contains("id=\"login-notice\"")
            && refused.body.contains("action=\"/login\"")
            && refused.body.contains(LOCKED_MEMBER)
            && clears(&refused, "bilibi_tenant_entry"),
        refused.status,
    );
    for link in office {
        let colleague = post(
            &addr,
            &origin,
            &format!("/accept/{link}"),
            "",
            &password_form,
        )
        .await;
        run.expect(
            "colleagues sharing an address can join beyond the password recovery limit",
            colleague.status == 303
                && location(&colleague) == "/dashboard"
                && !cookie(&colleague, "__Host-bilibi_session").is_empty(),
            colleague.status,
        );
    }
    let wait = post(
        &addr,
        &origin,
        &format!("/accept/{waiting}"),
        "",
        &password_form,
    )
    .await;
    run.expect(
        "the seventh join gets a form notice and keeps its invitation",
        wait.status == 429
            && wait
                .headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("retry-after: 60"))
            && wait
                .body
                .split_once("id=\"invitation-form\"")
                .is_some_and(|(before, fields)| {
                    before.contains("office-four@example.test")
                        && before.contains("Other Manager")
                        && before.contains("Your invitation is still valid. Try again in a minute.")
                        && !fields.contains("aria-invalid=\"true\"")
                        && !fields.contains(MEMBER_PASSWORD)
                })
            && users.member_invitation(db, waiting).await.is_ok(),
        wait.status,
    );
    let recovery = post(
        &addr,
        &origin,
        "/forgot-password",
        "",
        "forgot%5Bemail%5D=unknown%40example.test",
    )
    .await;
    run.expect(
        "the group has not used up password recovery",
        recovery.status == 200,
        recovery.status,
    );
    db.get()
        .await?
        .execute("DELETE FROM user_credential_attempts", &[])
        .await?;
    db.release();
    let unlocked = post(
        &addr,
        &origin,
        "/login",
        &session_cookie(&manager_session),
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            LOCKED_MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "that card's sign-in opens home",
        unlocked.status == 303 && location(&unlocked) == "/dashboard",
        location(&unlocked),
    );

    // A hidden tab: it hears of the expiry only from the sweep.
    let mut tab = open_page(&addr, &origin, &manager_session, "/settings/password").await?;
    idle_session(db, &manager_session).await?;
    let idle = get(&addr, &origin, "/users", &session_cookie(&manager_session)).await;
    let users_return = cookie(&idle, "bilibi_return");
    run.expect(
        "an expired session keeps its return page",
        idle.status == 303 && location(&idle) == "/" && decode_return(&users_return) == "/users",
        decode_return(&users_return),
    );
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    app.security.sessions.prune_expired(db, &boundary).await?;
    db.release();
    let sent = next_frame(&mut tab)
        .await
        .and_then(|frame| frame["redirect"].as_str().map(str::to_owned))
        .unwrap_or_default();
    run.expect(
        "the sweep sends an open tab back through its page",
        sent == "/settings/password",
        &sent,
    );
    let swept = get(
        &addr,
        &origin,
        "/settings/password",
        &session_cookie(&manager_session),
    )
    .await;
    let password_return = cookie(&swept, "bilibi_return");
    run.expect(
        "a swept session keeps its return page",
        swept.status == 303 && decode_return(&password_return) == "/settings/password",
        decode_return(&password_return),
    );
    let denied = post(
        &addr,
        &origin,
        "/login",
        &format!("bilibi_return={users_return}"),
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "a page the person cannot open falls back to home",
        denied.status == 303 && location(&denied) == "/dashboard",
        location(&denied),
    );
    let allowed = post(
        &addr,
        &origin,
        "/login",
        &format!("bilibi_return={password_return}"),
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "a different sign-in follows a page it may open",
        allowed.status == 303 && location(&allowed) == "/settings/password",
        location(&allowed),
    );
    let without_view = post(
        &addr,
        &origin,
        "/login",
        "bilibi_return=%2Fworkflow%2Fapprovals",
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "approvals without their view capability fall back to home",
        without_view.status == 303 && location(&without_view) == "/dashboard",
        location(&without_view),
    );
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             SELECT u.tenant_id,u.id,'workflow.approvals.view',true
             FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE i.email=$1",
            &[&HELD_MEMBER],
        )
        .await?;
    db.release();
    let with_view = post(
        &addr,
        &origin,
        "/login",
        "bilibi_return=%2Fworkflow%2Fapprovals",
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            HELD_MEMBER.replace('@', "%40")
        ),
    )
    .await;
    let approvals = get(
        &addr,
        &origin,
        "/workflow/approvals",
        &session_cookie(&cookie(&with_view, "__Host-bilibi_session")),
    )
    .await;
    run.expect(
        "a holder of the view capability resumes approvals and they open",
        location(&with_view) == "/workflow/approvals" && approvals.status == 200,
        format!(
            "location {} page {}",
            location(&with_view),
            approvals.status
        ),
    );
    let viewer = post(
        &addr,
        &origin,
        "/login",
        "bilibi_return=%2Fsystem%2Fsettings",
        "login%5Bemail%5D=viewer%40example.test&login%5Bpassword%5D=bilibi-dev",
    )
    .await;
    run.expect(
        "system settings need settings access, not only instance management",
        viewer.status == 303 && location(&viewer) == "/dashboard",
        location(&viewer),
    );
    let same = post(
        &addr,
        &origin,
        "/login",
        &format!("bilibi_return={users_return}"),
        "login%5Bemail%5D=manager%40other.example.test&login%5Bpassword%5D=bilibi-dev",
    )
    .await;
    run.expect(
        "the same sign-in resumes the page it can open",
        same.status == 303 && location(&same) == "/users",
        location(&same),
    );
    let resumed = cookie(&same, "__Host-bilibi_session");
    let csrf = session_csrf(db, &resumed).await?;
    db.release();
    // A second tab, open on a page while the first one signs out.
    let mut tab = open_page(&addr, &origin, &resumed, "/settings/password").await?;
    let signed_out = post(
        &addr,
        &origin,
        "/logout",
        &session_cookie(&resumed),
        &format!("csrf={csrf}"),
    )
    .await;
    run.expect(
        "sign-out drops the return page",
        signed_out.status == 303 && clears(&signed_out, "bilibi_return"),
        signed_out.status,
    );
    run.expect(
        "the sign-out marker lasts ten minutes, not past them",
        signed_out.headers.iter().any(|line| {
            line.to_ascii_lowercase()
                .starts_with("set-cookie: bilibi_signed_out=1;")
                && line.contains("Max-Age=600")
        }),
        signed_out.status,
    );
    let sent = next_frame(&mut tab)
        .await
        .and_then(|frame| frame["redirect"].as_str().map(str::to_owned))
        .unwrap_or_default();
    run.expect(
        "sign-out sends the other tab to sign-in",
        sent == "/",
        &sent,
    );
    // Back, or a tab that missed the notice, asks for the old page again.
    let stale = get(
        &addr,
        &origin,
        "/settings/password",
        &browser(&[&same, &signed_out]),
    )
    .await;
    run.expect(
        "a page asked for after sign-out is not kept",
        stale.status == 303 && cookie(&stale, "bilibi_return").is_empty(),
        decode_return(&cookie(&stale, "bilibi_return")),
    );
    let connecting = get(
        &addr,
        &origin,
        "/oauth/device?user_code=ABCD-EFGH",
        &browser(&[&same, &signed_out, &stale]),
    )
    .await;
    run.expect(
        "an app's connection link opened after sign-out is kept for whoever signs in",
        connecting.status == 303
            && decode_return(&cookie(&connecting, "bilibi_return"))
                == "/oauth/device?user_code=ABCD-EFGH",
        decode_return(&cookie(&connecting, "bilibi_return")),
    );
    let invited = get(
        &addr,
        &origin,
        &format!("/accept/{joining_token}"),
        &browser(&[&same, &signed_out, &stale]),
    )
    .await;
    let joining = post(
        &addr,
        &origin,
        "/login",
        &browser(&[&same, &signed_out, &stale, &invited]),
        "login%5Bemail%5D=viewer%40example.test&login%5Bpassword%5D=bilibi-dev",
    )
    .await;
    run.expect(
        "an invitation link opened after sign-out is still followed",
        joining.status == 303 && location(&joining) == format!("/accept/{joining_token}"),
        joining.status,
    );
    let next = post(
        &addr,
        &origin,
        "/login",
        &browser(&[&same, &signed_out, &stale]),
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "the next person gets home, not the signed-out person's page",
        next.status == 303 && location(&next) == "/dashboard",
        location(&next),
    );
    let next_session = cookie(&next, "__Host-bilibi_session");
    idle_session(db, &next_session).await?;
    db.release();
    let later = get(
        &addr,
        &origin,
        "/settings/password",
        &browser(&[&same, &signed_out, &stale, &next]),
    )
    .await;
    run.expect(
        "after that sign-in an expired session keeps its page again",
        decode_return(&cookie(&later, "bilibi_return")) == "/settings/password",
        decode_return(&cookie(&later, "bilibi_return")),
    );
    let ended = users
        .login(db, MEMBER, MEMBER_PASSWORD)
        .await
        .map_err(|_| Error::Unauthorized)?;
    db.release();
    let mut tab = open_page(&addr, &origin, &ended.token, "/settings/password").await?;
    {
        let operator = users
            .login(
                db,
                "manager@other.example.test",
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await
            .map_err(|_| Error::Unauthorized)?;
        let scope = app.security.guard(db, &operator.token).await?;
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, scope.mutation_context("session.terminate"))
            .await?;
        app.security
            .sessions
            .terminate_maybe_current(
                &mut tx,
                &session_id(&ended.token),
                Some(&session_id(&operator.token)),
            )
            .await?;
        tx.commit().await?;
    }
    db.release();
    let sent = next_frame(&mut tab)
        .await
        .and_then(|frame| frame["redirect"].as_str().map(str::to_owned))
        .unwrap_or_default();
    run.expect(
        "an operator ending a session sends its tab back through its page",
        sent == "/settings/password",
        &sent,
    );
    let reloaded = get(&addr, &origin, &sent, &session_cookie(&ended.token)).await;
    run.expect(
        "that reload says the session expired and keeps the page",
        reloaded.status == 303
            && cookie(&reloaded, "bilibi_flash") == "expired"
            && decode_return(&cookie(&reloaded, "bilibi_return")) == "/settings/password",
        format!(
            "flash {} return {}",
            cookie(&reloaded, "bilibi_flash"),
            decode_return(&cookie(&reloaded, "bilibi_return"))
        ),
    );
    let sign_in = get(&addr, &origin, "/", "bilibi_flash=expired").await;
    run.expect(
        "the sign-in page tells an expired session what to do",
        sign_in
            .body
            .contains("Your session expired. Sign in to continue."),
        sign_in.status,
    );

    if run.failures > 0 {
        eprintln!("{} check(s) failed", run.failures);
        return Err(Error::Internal);
    }
    println!("all checks passed");
    Ok(())
}

fn mailbox_dir() -> PathBuf {
    std::env::var("BILIBI_MAIL_DIR")
        .unwrap_or_else(|_| ".local/mailbox".into())
        .into()
}

async fn invitation_token(mailbox: &Mailbox, before: usize) -> Result<String> {
    for _ in 0..50 {
        if mailbox.entries().map(|entries| entries.len()).unwrap_or(0) > before {
            let newest = mailbox
                .entries()
                .map_err(|_| Error::Internal)?
                .into_iter()
                .next()
                .ok_or(Error::Internal)?;
            let wire = mailbox.read(&newest.id).map_err(|_| Error::Internal)?;
            let message = bilibi_mail::parse(wire.as_bytes(), &bilibi_mail::ParseLimits::default())
                .map_err(|_| Error::Internal)?
                .text
                .ok_or(Error::Internal)?;
            return message
                .lines()
                .filter_map(|line| line.rsplit('/').next())
                .find(|token| {
                    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .map(str::to_owned)
                .ok_or(Error::Internal);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(Error::Internal)
}

async fn session_row(db: &mut bilibi_database::Db, token: &str) -> Result<bool> {
    let client = db.get().await?;
    Ok(client
        .query_opt("SELECT 1 FROM sessions WHERE id=$1", &[&session_id(token)])
        .await?
        .is_some())
}

async fn idle_session(db: &mut bilibi_database::Db, token: &str) -> Result<()> {
    let client = db.get().await?;
    client
        .execute(
            "UPDATE sessions SET last_activity = now() - interval '30 days' WHERE id=$1",
            &[&session_id(token)],
        )
        .await?;
    Ok(())
}

async fn session_csrf(db: &mut bilibi_database::Db, token: &str) -> Result<String> {
    let client = db.get().await?;
    Ok(client
        .query_one(
            "SELECT csrf FROM sessions WHERE id=$1",
            &[&session_id(token)],
        )
        .await?
        .get(0))
}

fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}

struct Run {
    failures: u32,
}
impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}

struct Reply {
    status: u16,
    headers: Vec<String>,
    body: String,
}

fn location(reply: &Reply) -> String {
    reply
        .headers
        .iter()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("location"))
                .map(|(_, value)| value.trim().to_owned())
        })
        .unwrap_or_default()
}

fn cookie(reply: &Reply, name: &str) -> String {
    let prefix = format!("{name}=");
    reply
        .headers
        .iter()
        .find_map(|line| {
            let (header, value) = line.split_once(':')?;
            header
                .trim()
                .eq_ignore_ascii_case("set-cookie")
                .then_some(value.trim())?
                .strip_prefix(&prefix)
                .map(|rest| rest.split(';').next().unwrap_or("").trim().to_owned())
        })
        .unwrap_or_default()
}

/// The `Cookie` header a browser sends after these replies, in order.
fn browser(replies: &[&Reply]) -> String {
    let mut jar = std::collections::BTreeMap::new();
    for line in replies.iter().flat_map(|reply| &reply.headers) {
        let Some((header, value)) = line.split_once(':') else {
            continue;
        };
        if !header.trim().eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let pair = value.split(';').next().unwrap_or("").trim();
        let Some((name, content)) = pair.split_once('=') else {
            continue;
        };
        if value.contains("Max-Age=0") {
            jar.remove(name);
        } else {
            jar.insert(name.to_owned(), content.to_owned());
        }
    }
    jar.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

type Tab = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// A live socket of `session` with `path` mounted, as an open tab holds.
async fn open_page(addr: &str, origin: &str, session: &str, path: &str) -> Result<Tab> {
    let mut request = format!("ws://{addr}/live?framed=true")
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", origin.parse().map_err(internal)?);
    headers.insert("Cookie", session_cookie(session).parse().map_err(internal)?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?;
    let mount = serde_json::json!({"type": "mount", "path": path, "params": {}, "request_id": 1});
    socket
        .send(Message::text(mount.to_string()))
        .await
        .map_err(internal)?;
    match next_frame(&mut socket).await {
        Some(frame) if frame["type"] == "page" => Ok(socket),
        other => Err(internal(other)),
    }
}

/// The next JSON frame, `None` when none came or the socket closed.
async fn next_frame(socket: &mut Tab) -> Option<serde_json::Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return serde_json::from_str(&text).ok(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => return None,
        }
    }
}

fn clears(reply: &Reply, name: &str) -> bool {
    let prefix = format!("set-cookie: {name}=;");
    reply
        .headers
        .iter()
        .any(|line| line.to_ascii_lowercase().starts_with(&prefix) && line.contains("Max-Age=0"))
}

fn decode_return(value: &str) -> String {
    let pair = format!("return={value}");
    url::form_urlencoded::parse(pair.as_bytes())
        .find_map(|(key, decoded)| (key == "return").then(|| decoded.into_owned()))
        .unwrap_or_default()
}

fn session_cookie(token: &str) -> String {
    format!("__Host-bilibi_session={token}")
}

async fn post(addr: &str, origin: &str, path: &str, cookie: &str, form: &str) -> Reply {
    exchange(addr, "POST", path, origin, cookie, Some(form)).await
}

async fn get(addr: &str, origin: &str, path: &str, cookie: &str) -> Reply {
    exchange(addr, "GET", path, origin, cookie, None).await
}

async fn exchange(
    addr: &str,
    method: &str,
    path: &str,
    origin: &str,
    cookie: &str,
    form: Option<&str>,
) -> Reply {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let cookie = if cookie.is_empty() {
        String::new()
    } else {
        format!("Cookie: {cookie}\r\n")
    };
    let body = form.unwrap_or("");
    let length = if form.is_some() {
        format!(
            "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
            body.len()
        )
    } else {
        String::new()
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nConnection: close\r\n{cookie}{length}\r\n{body}"
    );
    stream.write_all(request.as_bytes()).await.expect("write");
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
    Reply {
        status,
        headers: lines.map(str::to_owned).collect(),
        body: body.to_owned(),
    }
}
