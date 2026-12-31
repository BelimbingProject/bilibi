//! Add User asks for a 2FA code on the same form, and only when the window
//! does not already hold.
//!
//! Against a disposable database on Staging (ordinary step-up is off in Dev):
//!
//! - before enrolment, the form offers setup and disables Send;
//! - changing roles on an open invitation locks the email with its hint;
//! - outside the window the invite form renders the six-box field;
//! - a missing code and a wrong code send nothing and keep the typed name;
//! - Cancel sends nothing;
//! - a valid code sends one invitation and lands on the success redirect;
//! - inside the window the field is absent and the invite succeeds;
//! - a window that expires after render and before submit sends nothing,
//!   shows the field, and says the check has expired;
//! - without JavaScript the same form posts, a wrong code stays on the page,
//!   and a valid code sends one invitation.
//!
//! Environment: BILIBI_DISPOSABLE_INLINE_STEP_UP=yes and DATABASE_URL.
use bilibi_authz::grants::Grants;
use bilibi_database::{Error, Result};
use live_two_factor::{ask, connect, html, internal, totp, Run};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[path = "support/live_two_factor.rs"]
mod live_two_factor;

const PATH: &str = "/users/invite";
/// The fixture's platform operator: ai@agent.my, grant-all in tenant 1.
const OPERATOR: i64 = 6;

fn shows_code(page: &str) -> bool {
    page.contains("name=\"step_up_code\"") && page.contains("2FA required")
}

async fn invitations(db: &mut bilibi_database::Db, email: &str) -> Result<i64> {
    let count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM user_invitations WHERE tenant_id=1 AND email=$1",
            &[&email],
        )
        .await?
        .get(0);
    db.release();
    Ok(count)
}

fn form_body(csrf: &str, name: &str, email: &str, role: i64, code: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("csrf", csrf)
        .append_pair("_event", "invite")
        .append_pair("invitation[name]", name)
        .append_pair("invitation[email]", email)
        .append_pair("invitation[companies][]", "1")
        .append_pair("invitation[roles][]", &role.to_string())
        .append_pair("step_up_code", code)
        .finish()
}

async fn post_form(
    addr: &str,
    origin: &str,
    token: &str,
    form: &str,
) -> Result<(u16, String, String)> {
    let mut stream = TcpStream::connect(addr).await.map_err(internal)?;
    let request = format!(
        "POST {PATH} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nCookie: __Host-bilibi_session={token}\r\nConnection: close\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
        form.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(internal)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.map_err(internal)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .unwrap_or(0);
    let location = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("location")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    Ok((status, location, body.to_owned()))
}

fn invite(request_id: i64, name: &str, email: &str, role: i64, code: Option<&str>) -> Value {
    let mut payload = json!({
        "type": "invite",
        "invitation[name]": name,
        "invitation[email]": email,
        "invitation[companies][]": ["1"],
        "invitation[roles][]": [role.to_string()],
    });
    if let Some(code) = code {
        payload["step_up_code"] = json!(code);
    }
    json!({"type":"event","target":"page","payload":payload,"request_id":request_id})
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_INLINE_STEP_UP").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_INLINE_STEP_UP=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    // Dev turns ordinary step-up off. Staging is the real window.
    bilibi_walkthrough_fixture::set_instance_role(db, "staging").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let host = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &host)?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(internal)?;
    let owner = app.security.guard(db, &login.token).await?;
    db.release();
    let router = bilibi_web::staff_router(app.clone());
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };
    {
        let mut socket = connect(&addr, &host, &login.token, "/live?framed=true").await?;
        let mounted = ask(
            &mut socket,
            json!({"type":"mount","path":PATH,"params":{},"request_id":1}),
        )
        .await?;
        let page = html(&mounted);
        run.expect(
            "before enrolment the inviter can set up 2FA and cannot send yet",
            page.contains("data-step-up-setup")
                && page.contains("Set up 2FA before you can send this invitation.")
                && page
                    .split_once("id=\"invitation-send\"")
                    .and_then(|(_, rest)| rest.split_once('>'))
                    .is_some_and(|(attrs, _)| attrs.contains(" disabled")),
            format!("type {}", mounted["type"]),
        );
    }
    let enrollment = app
        .user
        .begin_two_factor(db, &owner, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(internal)?;
    app.user
        .confirm_two_factor(db, &owner, &totp(&enrollment.key, -1))
        .await
        .map_err(internal)?;
    let staff: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='staff'",
            &[],
        )
        .await?
        .get(0);
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    let session = bilibi_base::session::session_id(&token);
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,$2,$3,now()+interval '24 hours','portable')",
        &[&session, &OPERATOR, &csrf],
    ).await?;
    // Enrolment's confirm opened a window. The first cases start outside it.
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=NULL, step_up_used_at=NULL, step_up_spent_at=NULL WHERE id=$1",
        &[&session],
    ).await?;
    db.release();
    let mut socket = connect(&addr, &host, &token, "/live?framed=true").await?;
    let mut request_id = 1i64;
    let mounted = ask(
        &mut socket,
        json!({"type":"mount","path":PATH,"params":{},"request_id":request_id}),
    )
    .await?;
    request_id += 1;
    let page = html(&mounted);
    run.expect(
        "outside the window the invite form shows the 2FA field",
        mounted["type"] == "page" && shows_code(page),
        format!("type {}", mounted["type"]),
    );
    run.expect(
        "the invite form posts its submit event with the session token",
        page.contains("method=\"post\"")
            && page.contains(&format!("name=\"csrf\" value=\"{csrf}\""))
            && page.contains("name=\"_event\" value=\"invite\""),
        "post",
    );
    let (status, _, body) = post_form(
        &addr,
        &host,
        &token,
        &form_body(
            &csrf,
            "Ada Posted",
            "ada-posted@example.test",
            staff,
            "000000",
        ),
    )
    .await?;
    run.expect(
        "a posted wrong code stays on the form and sends nothing",
        status == 200
            && body.contains("Ada Posted")
            && body.contains(
                "That code was not accepted. Enter the current code from your authenticator app.",
            )
            && invitations(db, "ada-posted@example.test").await? == 0,
        format!("status {status}"),
    );

    let missing = ask(
        &mut socket,
        invite(
            request_id,
            "Ada Refused",
            "ada-refused@example.test",
            staff,
            Some(""),
        ),
    )
    .await?;
    request_id += 1;
    let missing_html = html(&missing);
    run.expect(
        "an empty code keeps the name and asks for the code",
        missing_html.contains("Ada Refused")
            && missing_html.contains("Enter the current code from your authenticator app.")
            && shows_code(missing_html),
        "missing",
    );
    run.expect(
        "an empty code sends no invitation",
        invitations(db, "ada-refused@example.test").await? == 0,
        "rows",
    );

    let wrong = ask(
        &mut socket,
        invite(
            request_id,
            "Ada Refused",
            "ada-refused@example.test",
            staff,
            Some("000000"),
        ),
    )
    .await?;
    request_id += 1;
    let wrong_html = html(&wrong);
    run.expect(
        "a wrong code stays on the form and repeats the authenticator refusal",
        wrong_html.contains("Ada Refused")
            && wrong_html.contains(
                "That code was not accepted. Enter the current code from your authenticator app.",
            ),
        "wrong",
    );
    run.expect(
        "a wrong code sends no invitation",
        invitations(db, "ada-refused@example.test").await? == 0,
        "rows",
    );

    let cancelled = ask(
        &mut socket,
        json!({"type":"event","target":"page","payload":{"type":"cancel"},"request_id":request_id}),
    )
    .await?;
    request_id += 1;
    run.expect(
        "Cancel sends nothing and leaves the form",
        cancelled["redirect"] == "/users"
            && invitations(db, "ada-refused@example.test").await? == 0,
        format!("redirect {:?}", cancelled["redirect"]),
    );

    let sent = ask(
        &mut socket,
        invite(
            request_id,
            "Ada Sent",
            "ada-sent@example.test",
            staff,
            Some(&totp(&enrollment.key, 0)),
        ),
    )
    .await?;
    request_id += 1;
    run.expect(
        "a valid code sends one invitation",
        sent["redirect"]
            .as_str()
            .unwrap_or("")
            .starts_with("/users")
            && invitations(db, "ada-sent@example.test").await? == 1,
        format!("redirect {:?}", sent["redirect"]),
    );

    let sent_user: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT user_id FROM user_invitations WHERE tenant_id=1 AND email=$1",
            &[&"ada-sent@example.test"],
        )
        .await?
        .get(0);
    db.release();
    let replacing = ask(
        &mut socket,
        json!({"type":"mount","path":PATH,"params":{"user":sent_user.to_string()},"request_id":request_id}),
    )
    .await?;
    request_id += 1;
    let replacing_html = html(&replacing);
    run.expect(
        "changing roles on an open invitation locks the email with its hint",
        replacing["type"] == "page"
            && replacing_html
                .split_once("id=\"invitation-email\"")
                .and_then(|(_, rest)| rest.split_once('>'))
                .is_some_and(|(attrs, _)| {
                    attrs.contains("value=\"ada-sent@example.test\"")
                        && attrs.contains(" readonly")
                })
            && replacing_html.contains(
                "This address stays as it is. To use a different one, revoke this invitation and send a new one.",
            ),
        format!("type {}", replacing["type"]),
    );

    // The accepted code opened the window. A new mount omits the field.
    let open = ask(
        &mut socket,
        json!({"type":"mount","path":PATH,"params":{},"request_id":request_id}),
    )
    .await?;
    request_id += 1;
    run.expect(
        "inside the window the invite form has no 2FA field",
        open["type"] == "page" && !shows_code(html(&open)),
        "window",
    );
    let covered = ask(
        &mut socket,
        invite(
            request_id,
            "Ada Window",
            "ada-window@example.test",
            staff,
            None,
        ),
    )
    .await?;
    request_id += 1;
    run.expect(
        "inside the window the invite succeeds without a code",
        covered["redirect"]
            .as_str()
            .unwrap_or("")
            .starts_with("/users")
            && invitations(db, "ada-window@example.test").await? == 1,
        format!("redirect {:?}", covered["redirect"]),
    );

    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now(), step_up_used_at=now(), step_up_spent_at=NULL WHERE id=$1",
        &[&session],
    ).await?;
    db.release();
    let fresh = ask(
        &mut socket,
        json!({"type":"mount","path":PATH,"params":{},"request_id":request_id}),
    )
    .await?;
    request_id += 1;
    run.expect(
        "a fresh window still hides the field",
        !shows_code(html(&fresh)),
        "fresh",
    );
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now()-interval '2 hours', step_up_used_at=now()-interval '2 hours', step_up_spent_at=NULL WHERE id=$1",
        &[&session],
    ).await?;
    db.release();
    let expired = ask(
        &mut socket,
        invite(
            request_id,
            "Ada Expired",
            "ada-expired@example.test",
            staff,
            None,
        ),
    )
    .await?;
    let expired_html = html(&expired);
    run.expect(
        "a window that expires before submit shows the field and sends nothing",
        expired_html.contains("Enter the current code from your authenticator app.")
            && expired_html.contains("Ada Expired")
            && shows_code(expired_html)
            && invitations(db, "ada-expired@example.test").await? == 0,
        "expired",
    );
    let (status, location, _) = post_form(
        &addr,
        &host,
        &token,
        &form_body(
            &csrf,
            "Ada Post",
            "ada-post@example.test",
            staff,
            &totp(&enrollment.key, 1),
        ),
    )
    .await?;
    run.expect(
        "a posted valid code sends one invitation",
        status == 303
            && location.starts_with("/users")
            && invitations(db, "ada-post@example.test").await? == 1,
        format!("status {status} location {location}"),
    );

    if run.failures > 0 {
        eprintln!("{} check(s) failed", run.failures);
        return Err(Error::Invalid);
    }
    println!("PASS: inline 2FA on Add User");
    Ok(())
}
