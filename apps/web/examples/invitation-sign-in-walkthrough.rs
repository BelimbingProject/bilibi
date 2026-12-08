//! Issue 1231. Accepting a new invitation signs the person in and lands on
//! home, including when the browser already holds someone else's session.
//! A return page stays with the account that was sent to sign-in, is
//! cleared on sign-out, is ignored for a different sign-in, and a page that
//! person cannot open falls back to home instead of Access denied.
//!
//! Environment: `BILIBI_INVITATION_SIGN_IN_DEMO=disposable`, `DATABASE_URL`
//! (a freshly migrated disposable database) and `BILIBI_MAIL_DIR` (a private
//! folder for the development mailbox).
use bilibi_base::session::session_id;
use bilibi_database::{Error, Result};
use bilibi_mail::Mailbox;
use bilibi_user::{InvitationInput, UserService};
use std::{path::PathBuf, time::Duration};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MEMBER: &str = "fresh-member@example.test";
const HELD_MEMBER: &str = "held-member@example.test";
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
    let identity: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2",
                &[&inviter.tenant(), &inviter.user()],
            )
            .await?
            .get(0)
    };
    let mailbox = Mailbox::new(mailbox_dir(), 100);
    let before = mailbox.entries().map(|entries| entries.len()).unwrap_or(0);
    users
        .invite_member(
            db,
            &inviter,
            &InvitationInput {
                name: "Fresh Member".into(),
                email: MEMBER.into(),
                roles: Vec::new(),
                company: None,
            },
        )
        .await
        .map_err(|error| Error::Refused(format!("invite failed: {error}")))?;
    let token = invitation_token(&mailbox, before).await?;
    let held_before = mailbox.entries().map(|entries| entries.len()).unwrap_or(0);
    users
        .invite_member(
            db,
            &inviter,
            &InvitationInput {
                name: "Held Member".into(),
                email: HELD_MEMBER.into(),
                roles: Vec::new(),
                company: None,
            },
        )
        .await
        .map_err(|error| Error::Refused(format!("invite failed: {error}")))?;
    let held_token = invitation_token(&mailbox, held_before).await?;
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
    let joined = post(
        &addr,
        &origin,
        &format!("/accept/{token}"),
        "",
        &format!(
            "invitation%5Bpassword%5D={MEMBER_PASSWORD}&invitation%5Bpassword_confirmation%5D={MEMBER_PASSWORD}"
        ),
    )
    .await;
    let session = cookie(&joined, "__Host-bilibi_session");
    run.expect(
        "choosing a password signs the new member in and lands on home",
        joined.status == 303 && location(&joined) == "/dashboard" && !session.is_empty(),
        format!("status {} location {}", joined.status, location(&joined)),
    );
    let home = get(&addr, &origin, "/dashboard", &session_cookie(&session), "").await;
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
        &session_cookie(&manager_session),
        &format!(
            "invitation%5Bpassword%5D={MEMBER_PASSWORD}&invitation%5Bpassword_confirmation%5D={MEMBER_PASSWORD}"
        ),
    )
    .await;
    let held_session = cookie(&held, "__Host-bilibi_session");
    run.expect(
        "accepting while another person is signed in still signs the new member in",
        held.status == 303
            && location(&held) == "/dashboard"
            && !held_session.is_empty()
            && held_session != manager_session
            && session_row(db, &manager_session).await?,
        format!("status {} location {}", held.status, location(&held)),
    );
    idle_session(db, &manager_session).await?;
    let bounced = get(
        &addr,
        &origin,
        "/users",
        &session_cookie(&manager_session),
        "",
    )
    .await;
    let stored = decode_return(&cookie(&bounced, "bilibi_return"));
    run.expect(
        "an expired session binds its return page to that sign-in",
        bounced.status == 303
            && location(&bounced) == "/"
            && stored == format!("{identity}\n/users"),
        format!("status {} return {stored:?}", bounced.status),
    );
    let return_cookie = cookie(&bounced, "bilibi_return");
    let other = post(
        &addr,
        &origin,
        "/login",
        &format!("bilibi_return={return_cookie}"),
        &format!(
            "login%5Bemail%5D={}&login%5Bpassword%5D={MEMBER_PASSWORD}",
            MEMBER.replace('@', "%40")
        ),
    )
    .await;
    run.expect(
        "a different sign-in does not open the previous account's page",
        other.status == 303 && location(&other) == "/dashboard",
        location(&other),
    );
    let same = post(
        &addr,
        &origin,
        "/login",
        &format!("bilibi_return={return_cookie}"),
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
    let signed_out = post(
        &addr,
        &origin,
        "/logout",
        &session_cookie(&resumed),
        &format!("csrf={csrf}"),
    )
    .await;
    let cleared = signed_out.headers.iter().any(|line| {
        line.to_ascii_lowercase()
            .starts_with("set-cookie: bilibi_return=")
            && line.contains("Max-Age=0")
    });
    run.expect(
        "sign-out drops the return page",
        signed_out.status == 303 && cleared,
        signed_out.status,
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

async fn get(addr: &str, origin: &str, path: &str, cookie: &str, _unused: &str) -> Reply {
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
