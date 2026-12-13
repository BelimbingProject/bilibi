//! A grant-all legacy account with no Person and no desk, as an account can
//! still be in a multi-company tenant from before staff always got a desk.
//!
//! A missing desk does not stop a page, and the host draws no choose-a-desk
//! page. The menu still lists company-scoped routes. A signed-in staff error,
//! including an address no route matches, renders inside the workspace shell;
//! a signed-out visitor and a request that is not a page keep the standalone
//! card.
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn exchange(
    address: &str,
    token: Option<&str>,
    path: &str,
    accept_html: bool,
) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let cookie = match token {
        Some(token) => format!("Cookie: {}={token}\r\n", bilibi_web::STAFF_COOKIE),
        None => String::new(),
    };
    let accept = if accept_html {
        "Accept: text/html\r\n"
    } else {
        ""
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\n{cookie}{accept}Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no response head")?;
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return Err(format!("{path} answered in chunks, which this reader does not join").into());
    }
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or("no response status")?;
    Ok((status, body.to_owned()))
}

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}

fn excerpt(body: &str) -> String {
    let mut text = body.chars().take(240).collect::<String>();
    text.retain(|character| !character.is_control() || character == '\n');
    text
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_NO_DESK_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable database and set BILIBI_NO_DESK_DEMO=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let app = bilibi_web::App::new(&pool, &format!("http://{address}"))?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    {
        let client = db.get().await?;
        let identity = client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 90, kind, 'nodesk@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        require(identity == 1, "the invited identity was not inserted")?;
        let user = client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(90,1,90,'No Desk')",
                &[],
            )
            .await?;
        require(user == 1, "the invited account was not inserted")?;
        let role = client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1, 90, id FROM roles WHERE tenant_id = 1 AND grant_all AND name = 'admin'",
                &[],
            )
            .await?;
        require(
            role == 1,
            format!("expected one grant-all admin role, linked {role}"),
        )?;
        let person: Option<i64> = client
            .query_one("SELECT person_id FROM users WHERE id = 90", &[])
            .await?
            .get(0);
        require(person.is_none(), "the invited account must have no Person")?;
    }
    let nodesk = app
        .user
        .login(
            db,
            "nodesk@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    let manager = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    let viewer = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    {
        let client = db.get().await?;
        let scope = app.security.sessions.check(&**client, &nodesk).await?;
        require(
            scope.current_company().is_none(),
            "the invited session must have no desk",
        )?;
    }
    db.release();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    // The host does not replace a company-scoped page when the session has no
    // desk. The page runs inside the shell. A module that still refuses on its
    // own comes back as that module's in-shell error, not a choose-a-desk page.
    for path in ["/imports", "/exports", "/updates", "/dashboard"] {
        let (status, html) = exchange(&address, Some(&nodesk), path, true).await?;
        require(
            html.contains("id=\"app-sidebar\"") && !html.contains("id=\"no-desk\""),
            format!(
                "{path} with no desk left the shell or was replaced ({status}): {}",
                excerpt(&html)
            ),
        )?;
    }

    let (status, html) = exchange(&address, Some(&nodesk), "/dashboard", true).await?;
    require(
        status == 200 && html.contains("<title>Dashboard"),
        format!(
            "the dashboard did not open with no desk ({status}): {}",
            excerpt(&html)
        ),
    )?;
    require(
        html.contains("href=\"/imports\""),
        "company-scoped menu item was hidden",
    )?;
    require(
        !html.contains("id=\"app-company\""),
        "the top bar offered a desk when there are none",
    )?;

    // Search description parity owns the copy. Here, prove the Imports card
    // opens for authorized people with or without a desk.
    for (token, context) in [(&manager, "with a desk"), (&nodesk, "without a desk")] {
        let (status, html) = exchange(&address, Some(token), "/imports", true).await?;
        require(
            status == 200 && html.contains("id=\"imports-card\""),
            format!("imports {context} was {status}: {}", excerpt(&html)),
        )?;
    }

    let (status, html) = exchange(&address, Some(&viewer), "/imports", true).await?;
    require(
        status == 403
            && html.contains("id=\"error-forbidden\"")
            && html.contains("id=\"app-sidebar\""),
        format!("a missing grant was {status}: {}", excerpt(&html)),
    )?;

    // A query on the dashboard is not a record, so the page's own NotFound
    // stays a 404 instead of the missing-record redirect.
    let (status, html) = exchange(&address, Some(&nodesk), "/dashboard?missing=1", true).await?;
    require(
        status == 404
            && html.contains("id=\"error-not-found\"")
            && html.contains("id=\"app-sidebar\""),
        format!("a missing record was {status}: {}", excerpt(&html)),
    )?;

    let (status, html) = exchange(&address, Some(&nodesk), "/dashboard?missing=1", false).await?;
    require(
        status == 404 && html.contains("Not found") && !html.contains("id=\"app-sidebar\""),
        format!("a non-HTML error was {status}: {}", excerpt(&html)),
    )?;

    let (status, html) = exchange(&address, Some(&nodesk), "/this-page-is-not-real", true).await?;
    require(
        status == 404
            && html.contains("id=\"error-not-found\"")
            && html.contains("id=\"app-sidebar\""),
        format!(
            "an unknown address while signed in was {status}: {}",
            excerpt(&html)
        ),
    )?;

    let (status, html) = exchange(&address, None, "/this-page-is-not-real", true).await?;
    require(
        status == 404
            && html.contains("id=\"error-not-found\"")
            && !html.contains("id=\"app-sidebar\""),
        format!(
            "a signed-out unknown address was {status}: {}",
            excerpt(&html)
        ),
    )?;

    println!(
        "PASS: a missing desk does not replace a page, company pages stay in the menu, and signed-in staff errors stay in the shell"
    );
    Ok(())
}
