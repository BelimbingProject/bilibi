//! A grant-all legacy account with no Person and no desk, as an account can
//! still be in a multi-company tenant from before staff always got a desk.
//!
//! A missing desk does not stop a page, and the host draws no choose-a-desk
//! page. The menu still lists company-scoped routes. A signed-in staff error,
//! including an address no route matches, renders inside the workspace shell;
//! a signed-out visitor and a request that is not a page keep the standalone
//! card.
use bilibi_database::Error;
use bilibi_module_registry::{
    contributions::{Access, CompanyScope, Method, Route, ROUTES},
    Contribution, Layer, Module, Provenance, Service,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{PageBody, PageFuture, PageRequest, PageService};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PROBE_MODULE: &str = "extensions/no_desk_probe";
const PROBE_SERVICE: &str = "extensions/no_desk_probe.pages";
const COMPANY_PROBE_PATH: &str = "/extensions/no-desk-company";
const UNAUTHORIZED_PROBE_PATH: &str = "/extensions/no-desk-unauthorized";
const POST_PROBE_PATH: &str = "/extensions/no-desk-post";

struct ProbePages;
impl bilibi_ui::page::Page<Scope, Error> for ProbePages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "company" => Some("Company probe"),
            "unauthorized" => Some("Unauthorized probe"),
            "post" => Some("Post probe"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            match request.operation {
                // Mirrors a company-scoped page that requires a desk and
                // returns `Error::Unauthorized` when none is selected.
                "company" => {
                    let company = scope.current_company().ok_or(Error::Unauthorized)?;
                    Ok(PageBody {
                        html: format!(
                            "<div id=\"company-probe-ok\">Company {}</div>",
                            company.get()
                        ),
                        live: false,
                        title: Some("Company probe".into()),
                    })
                }
                // Mirrors a handler that returns `Error::Unauthorized` even
                // though the user's session is still active.
                "unauthorized" => Err(Error::Unauthorized),
                "post" => Ok(PageBody {
                    html: "<div id=\"post-probe-ok\">ok</div>".into(),
                    live: false,
                    title: Some("Post probe".into()),
                }),
                _ => Err(Error::NotFound),
            }
        })
    }
}

inventory::submit! {
    Module {
        id: PROBE_MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/ui"],
        migrations: &[],
        services: &[Service {
            id: PROBE_SERVICE,
            factory: |_| Ok(Arc::new(PageService::<Scope, Error>(Arc::new(ProbePages)))),
        }],
    }
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "extensions/no_desk_probe.company",
        Provenance { module: PROBE_MODULE, source: file!(), line: line!() },
        &Route {
            company_scope: CompanyScope::Company,
            method: Method::Get,
            path: COMPANY_PROBE_PATH,
            service: PROBE_SERVICE,
            operation: "company",
            access: Access::SignedIn,
            framed: true,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "extensions/no_desk_probe.unauthorized",
        Provenance { module: PROBE_MODULE, source: file!(), line: line!() },
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: UNAUTHORIZED_PROBE_PATH,
            service: PROBE_SERVICE,
            operation: "unauthorized",
            access: Access::SignedIn,
            framed: true,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "extensions/no_desk_probe.company_delete",
        Provenance { module: PROBE_MODULE, source: file!(), line: line!() },
        &Route {
            company_scope: CompanyScope::Company,
            method: Method::Delete,
            path: COMPANY_PROBE_PATH,
            service: PROBE_SERVICE,
            operation: "post",
            access: Access::SignedIn,
            framed: false,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "extensions/no_desk_probe.post",
        Provenance { module: PROBE_MODULE, source: file!(), line: line!() },
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Post,
            path: POST_PROBE_PATH,
            service: PROBE_SERVICE,
            operation: "post",
            access: Access::SignedIn,
            framed: false,
        },
    )
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct HttpReply {
    status: u16,
    headers: Vec<String>,
    body: String,
}

async fn send(
    address: &str,
    method: &str,
    path: &str,
    cookies: Option<&str>,
    accept_html: bool,
    body: Option<&str>,
) -> Result<HttpReply> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let cookie = match cookies {
        Some(cookies) if !cookies.is_empty() => format!("Cookie: {cookies}\r\n"),
        _ => String::new(),
    };
    let accept = if accept_html {
        "Accept: text/html\r\n"
    } else {
        ""
    };
    let origin = format!("Origin: http://{address}\r\n");
    let (content_headers, payload) = match body {
        Some(payload) => (
            format!(
                "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
                payload.len()
            ),
            payload,
        ),
        None => (String::new(), ""),
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{origin}{cookie}{accept}{content_headers}Connection: close\r\n\r\n{payload}"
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
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse().ok())
        .ok_or("no response status")?;
    Ok(HttpReply {
        status,
        headers: lines.map(str::to_owned).collect(),
        body: body.to_owned(),
    })
}

fn header_value<'a>(reply: &'a HttpReply, name: &str) -> &'a str {
    reply
        .headers
        .iter()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
        .unwrap_or("")
}

fn set_cookie_value(reply: &HttpReply, name: &str) -> String {
    let prefix = format!("{name}=");
    reply
        .headers
        .iter()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("set-cookie")
                .then_some(value.trim())
        })
        .find_map(|cookie| {
            cookie
                .strip_prefix(&prefix)
                .map(|rest| rest.split(';').next().unwrap_or("").to_owned())
        })
        .unwrap_or_default()
}

async fn exchange(
    address: &str,
    token: Option<&str>,
    path: &str,
    accept_html: bool,
) -> Result<(u16, String)> {
    let cookie = token.map(|token| format!("{}={token}", bilibi_web::STAFF_COOKIE));
    let reply = send(address, "GET", path, cookie.as_deref(), accept_html, None).await?;
    Ok((reply.status, reply.body))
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
        // A second deskless account without `admin.user.desk.manage` or `/users`.
        let viewer_identity = client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 91, kind, 'nodesk-viewer@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        require(
            viewer_identity == 1,
            "the deskless viewer identity was not inserted",
        )?;
        let viewer_user = client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(91,1,91,'No Desk Viewer')",
                &[],
            )
            .await?;
        require(
            viewer_user == 1,
            "the deskless viewer account was not inserted",
        )?;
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
    let nodesk_viewer = app
        .user
        .login(
            db,
            "nodesk-viewer@example.test",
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
        status == 200
            && html.contains("<title>Dashboard")
            && html.contains("id=\"dashboard-no-desk-notice\"")
            && html.contains("id=\"widget-base-dashboard-company-stats\"")
            && html.contains("href=\"/users/90\"")
            && html.contains("href=\"/imports\"")
            && !html.contains("id=\"app-company\""),
        format!("deskless admin dashboard ({status}): {}", excerpt(&html)),
    )?;
    let (status, html) = exchange(&address, Some(&nodesk_viewer), "/dashboard", true).await?;
    require(
        status == 200
            && html.contains("id=\"dashboard-no-desk-notice\"")
            && html.contains("Ask your administrator for a desk")
            && !html.contains("id=\"widget-base-dashboard-company-stats\"")
            && !html.contains("href=\"/users"),
        format!("deskless viewer dashboard ({status}): {}", excerpt(&html)),
    )?;
    let (status, html) = exchange(&address, Some(&manager), "/dashboard", true).await?;
    require(
        status == 200
            && html.contains("id=\"widget-base-dashboard-company-stats\"")
            && html.contains("id=\"widget-recently-opened\"")
            && !html.contains("id=\"section-current-company\""),
        format!("manager dashboard ({status}): {}", excerpt(&html)),
    )?;
    let (status, html) = exchange(&address, Some(&viewer), "/dashboard", true).await?;
    require(
        status == 200
            && !html.contains("id=\"widget-base-dashboard-company-stats\"")
            && html.contains("id=\"widget-recently-opened\"")
            && !html.contains("id=\"section-current-company\""),
        format!("viewer dashboard ({status}): {}", excerpt(&html)),
    )?;
    let (status, _) = exchange(&address, Some(&nodesk), "/tenant", true).await?;
    require(status == 404, format!("/tenant must be 404, got {status}"))?;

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
            && html.contains("id=\"app-sidebar\"")
            && !html.contains("Your session has ended"),
        format!("a missing grant was {status}: {}", excerpt(&html)),
    )?;

    // A company-scoped page returning `Error::Unauthorized` for a deskless
    // account renders a 403 desk-required notice inside the shell (linking to
    // `/users` when the account may manage desks), never 401.
    for (token, who, expect_href, forbid_href) in [
        (&nodesk, "admin", "href=\"/users\"", "href=\"/tenant\""),
        (&nodesk_viewer, "viewer", "href=\"/\"", "href=\"/users\""),
    ] {
        let (status, html) = exchange(&address, Some(token), COMPANY_PROBE_PATH, true).await?;
        require(
            status == 403
                && html.contains("id=\"app-sidebar\"")
                && html.contains("id=\"error-desk-required\"")
                && html.contains("No desk assigned yet")
                && html.contains(expect_href)
                && !html.contains(forbid_href)
                && !html.contains("href=\"/tenant\"")
                && !html.contains("Your session has ended")
                && !html.contains("Sign in required"),
            format!(
                "deskless {who} on company probe ({status}): {}",
                excerpt(&html)
            ),
        )?;
    }
    let (status, body) = exchange(&address, Some(&nodesk), COMPANY_PROBE_PATH, false).await?;
    require(
        status == 403 && !body.contains("Your session has ended"),
        format!(
            "non-HTML deskless company probe was {status}: {}",
            excerpt(&body)
        ),
    )?;
    let (status, html) = exchange(&address, Some(&manager), COMPANY_PROBE_PATH, true).await?;
    require(
        status == 200 && html.contains("id=\"company-probe-ok\""),
        format!(
            "seated manager on company probe was {status}: {}",
            excerpt(&html)
        ),
    )?;

    // A handler returning `Error::Unauthorized` while the session is active
    // and seated must render 403 Access denied, never 401 "Your session has ended".
    let (status, html) = exchange(&address, Some(&manager), UNAUTHORIZED_PROBE_PATH, true).await?;
    require(
        status == 403
            && html.contains("id=\"app-sidebar\"")
            && html.contains("id=\"error-forbidden\"")
            && html.contains("Access denied")
            && !html.contains("Your session has ended")
            && !html.contains("Sign in required"),
        format!(
            "seated manager on unauthorized probe was {status}: {}",
            excerpt(&html)
        ),
    )?;
    let (status, body) = exchange(&address, Some(&manager), UNAUTHORIZED_PROBE_PATH, false).await?;
    require(
        status == 403,
        format!(
            "non-HTML seated unauthorized probe was {status}: {}",
            excerpt(&body)
        ),
    )?;

    // Genuine unauthenticated requests preserve the safe return path across sign-in.
    let unauth_get = send(&address, "GET", "/contacts?page=2", None, true, None).await?;
    let return_cookie = set_cookie_value(&unauth_get, "bilibi_return");
    require(
        unauth_get.status == 303
            && header_value(&unauth_get, "location") == "/"
            && return_cookie == "%2Fcontacts%3Fpage%3D2",
        format!(
            "unauthenticated GET /contacts?page=2 returned {} location={} bilibi_return={return_cookie}",
            unauth_get.status,
            header_value(&unauth_get, "location")
        ),
    )?;
    let login_from_cookie = send(
        &address,
        "POST",
        "/login",
        Some(&format!("bilibi_return={return_cookie}")),
        true,
        Some("login%5Bemail%5D=manager%40example.test&login%5Bpassword%5D=bilibi-dev"),
    )
    .await?;
    require(
        login_from_cookie.status == 303
            && header_value(&login_from_cookie, "location") == "/contacts?page=2",
        format!(
            "login via bilibi_return returned {} location={}",
            login_from_cookie.status,
            header_value(&login_from_cookie, "location")
        ),
    )?;

    // A standalone 401 Sign in required card on a POST-only route must NOT
    // attach `?next=` (which would 404/405 on GET after sign-in); it links to
    // plain `/login`. A 401 on a path with a GET route preserves `?next=`.
    let unauth_post = send(
        &address,
        "POST",
        &format!("{POST_PROBE_PATH}?tab=open"),
        None,
        true,
        Some(""),
    )
    .await?;
    require(
        unauth_post.status == 401
            && unauth_post.body.contains("Sign in required")
            && unauth_post.body.contains("href=\"/login\"")
            && !unauth_post.body.contains("href=\"/login?next="),
        format!(
            "standalone 401 card on POST-only route should point to plain /login ({}): {}",
            unauth_post.status,
            excerpt(&unauth_post.body)
        ),
    )?;
    let unauth_delete_with_get = send(
        &address,
        "DELETE",
        &format!("{COMPANY_PROBE_PATH}?tab=open"),
        None,
        true,
        None,
    )
    .await?;
    require(
        unauth_delete_with_get.status == 401
            && unauth_delete_with_get.body.contains("Sign in required")
            && unauth_delete_with_get
                .body
                .contains("href=\"/login?next=%2Fextensions%2Fno-desk-company%3Ftab%3Dopen\""),
        format!(
            "standalone 401 card on path with GET route did not preserve ?next= ({}): {}",
            unauth_delete_with_get.status,
            excerpt(&unauth_delete_with_get.body)
        ),
    )?;

    // `/login?next=<path>` carries the return path through GET and POST sign-in.
    let login_page = send(
        &address,
        "GET",
        "/login?next=%2Fcontacts%3Fpage%3D2",
        None,
        true,
        None,
    )
    .await?;
    require(
        login_page.status == 200
            && login_page.body.contains("name=\"login[next]\"")
            && login_page.body.contains("value=\"/contacts?page=2\"")
            && set_cookie_value(&login_page, "bilibi_return") == "%2Fcontacts%3Fpage%3D2",
        format!(
            "GET /login?next= did not carry return path ({}): {}",
            login_page.status,
            excerpt(&login_page.body)
        ),
    )?;
    let login_from_next = send(
        &address,
        "POST",
        "/login",
        None,
        true,
        Some("login%5Bemail%5D=manager%40example.test&login%5Bpassword%5D=bilibi-dev&login%5Bnext%5D=%2Fcontacts%3Fpage%3D2"),
    )
    .await?;
    require(
        login_from_next.status == 303
            && header_value(&login_from_next, "location") == "/contacts?page=2",
        format!(
            "POST /login with login[next] returned {} location={}",
            login_from_next.status,
            header_value(&login_from_next, "location")
        ),
    )?;

    // Already-signed-in visitor on `/login?next=<path>` returns to `<path>` when admitted.
    let manager_cookie = format!("{}={manager}", bilibi_web::STAFF_COOKIE);
    let signed_in_next = send(
        &address,
        "GET",
        "/login?next=%2Fcontacts%3Fpage%3D2",
        Some(&manager_cookie),
        true,
        None,
    )
    .await?;
    require(
        signed_in_next.status == 303
            && header_value(&signed_in_next, "location") == "/contacts?page=2",
        format!(
            "signed-in GET /login?next= returned {} location={}",
            signed_in_next.status,
            header_value(&signed_in_next, "location")
        ),
    )?;
    let viewer_cookie = format!("{}={viewer}", bilibi_web::STAFF_COOKIE);
    let signed_in_forbidden_next = send(
        &address,
        "GET",
        "/login?next=%2Fimports",
        Some(&viewer_cookie),
        true,
        None,
    )
    .await?;
    require(
        signed_in_forbidden_next.status == 303
            && header_value(&signed_in_forbidden_next, "location") == "/dashboard",
        format!(
            "signed-in GET /login?next= to forbidden route returned {} location={}",
            signed_in_forbidden_next.status,
            header_value(&signed_in_forbidden_next, "location")
        ),
    )?;

    // Open-redirect hardening: unsafe `?next=` targets (including raw, single-
    // and double-encoded separator spellings) are rejected both on storage and
    // before redirect, falling back safely to `/dashboard`.
    for bad in [
        "https%3A%2F%2Fevil.example",
        "%2F%2Fevil.example",
        "%2F%5Cevil",
        "%2Flogin",
        "%2F%252fevil.example",
        "%2F%252Fevil.example",
        "%2F%255cevil.example",
        "%2F%255Cevil.example",
        "%2F%25252fevil.example",
        "%2F%25255cevil.example",
    ] {
        let get_bad_unauth = send(
            &address,
            "GET",
            &format!("/login?next={bad}"),
            Some("bilibi_return=%2Fcontacts"),
            true,
            None,
        )
        .await?;
        require(
            get_bad_unauth.status == 200
                && !get_bad_unauth.body.contains("name=\"login[next]\"")
                && set_cookie_value(&get_bad_unauth, "bilibi_return").is_empty(),
            format!(
                "unauthenticated GET /login?next={bad} stored unsafe return path ({}): {}",
                get_bad_unauth.status,
                excerpt(&get_bad_unauth.body)
            ),
        )?;
        let signed_in_bad = send(
            &address,
            "GET",
            &format!("/login?next={bad}"),
            Some(&manager_cookie),
            true,
            None,
        )
        .await?;
        require(
            signed_in_bad.status == 303 && header_value(&signed_in_bad, "location") == "/dashboard",
            format!(
                "signed-in open-redirect probe {bad} returned {} location={}",
                signed_in_bad.status,
                header_value(&signed_in_bad, "location")
            ),
        )?;
    }
    // Also verify POST /login (both `login[next]` and forged `bilibi_return`
    // cookies) stays within the default per-sender sign-in throttle while
    // proving raw, single-encoded, double-encoded and loop targets fall back.
    for bad in [
        "https%3A%2F%2Fevil.example",
        "%2F%252fevil.example",
        "%2F%25255cevil.example",
    ] {
        let post_bad = send(
            &address,
            "POST",
            "/login",
            Some("bilibi_return=%2Fcontacts"),
            true,
            Some(&format!(
                "login%5Bemail%5D=manager%40example.test&login%5Bpassword%5D=bilibi-dev&login%5Bnext%5D={bad}"
            )),
        )
        .await?;
        require(
            post_bad.status == 303 && header_value(&post_bad, "location") == "/dashboard",
            format!(
                "POST /login open-redirect probe {bad} returned {} location={}",
                post_bad.status,
                header_value(&post_bad, "location")
            ),
        )?;
    }
    for bad in ["%2F%252Fevil.example", "%2F%255Cevil.example", "%2Flogin"] {
        let cookie_bad = send(
            &address,
            "POST",
            "/login",
            Some(&format!("bilibi_return={bad}")),
            true,
            Some("login%5Bemail%5D=manager%40example.test&login%5Bpassword%5D=bilibi-dev"),
        )
        .await?;
        require(
            cookie_bad.status == 303 && header_value(&cookie_bad, "location") == "/dashboard",
            format!(
                "POST /login forged bilibi_return probe {bad} returned {} location={}",
                cookie_bad.status,
                header_value(&cookie_bad, "location")
            ),
        )?;
    }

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
