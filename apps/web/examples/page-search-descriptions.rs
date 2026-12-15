//! Proves that the top-bar search finds a page by the help line it shows.
//!
//! Signs in as the fixture's administrator on a disposable database, reads the
//! pages the search dialog lists and opens each one. The description search
//! matches must be the line under the page's title, less the installation's
//! name where the line carries it. A page that shows a line search cannot match
//! fails, unless `VARIES` names it because its line changes with the visit.
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Pages whose line under the title changes with the visit (it names the
/// tenant, the person, a company or live counts), so search has no fixed text
/// to match.
const VARIES: [&str; 3] = ["/dashboard", "/privacy/retention", "/tenant"];

async fn get(address: &str, token: &str, path: &str) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nCookie: {}={token}\r\nConnection: close\r\n\r\n",
        bilibi_web::STAFF_COOKIE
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

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = tag.split_once(&format!(" {name}=\""))?;
    rest.split_once('"').map(|(value, _)| value)
}

/// Each page row of the search dialog: its address and the description search
/// matches. A section row opens its page at an anchor and is left out.
fn listed(html: &str) -> Vec<(String, Option<String>)> {
    let mut pages: Vec<(String, Option<String>)> = Vec::new();
    for tag in html
        .split("<a ")
        .skip(1)
        .filter_map(|rest| rest.split_once('>').map(|(tag, _)| tag))
        .filter(|tag| tag.contains(" data-page-search-option"))
    {
        let Some(href) = attr(tag, "href") else {
            continue;
        };
        if href.contains('#') || pages.iter().any(|(seen, _)| seen == href) {
            continue;
        }
        pages.push((
            href.to_owned(),
            attr(tag, "data-page-search-description").map(str::to_owned),
        ));
    }
    pages
}

/// The line under the page's title, as the shared header renders it.
fn subtitle(html: &str) -> &str {
    let Some((_, rest)) = html.split_once("<header data-page-header") else {
        return "";
    };
    let header = rest
        .split_once("</header>")
        .map_or(rest, |(header, _)| header);
    header
        .split_once("<p class=\"text-sm text-ink-muted\">")
        .and_then(|(_, rest)| rest.split_once("</p>"))
        .map_or("", |(text, _)| text)
}

/// Whether search matches the line the page shows. A line that names the
/// installation is declared without the name, which each installation sets:
/// there the declared line is the shown one with a single stretch left out,
/// the stretch that holds the name.
fn describes(description: &str, shown: &str) -> bool {
    description == shown
        || (0..=description.len())
            .filter(|&at| description.is_char_boundary(at))
            .any(|at| {
                shown
                    .strip_prefix(&description[..at])
                    .and_then(|rest| rest.strip_suffix(&description[at..]))
                    .is_some_and(|left_out| left_out.contains(bilibi_ui::PRODUCT))
            })
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_PAGE_SEARCH_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable database and set BILIBI_PAGE_SEARCH_DEMO=disposable".into());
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
    let token = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?
        .token;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    db.release();
    let (status, shell) = get(&address, &token, "/dashboard").await?;
    assert_eq!(status, 200, "the administrator opens the dashboard");
    let pages = listed(&shell);
    assert!(!pages.is_empty(), "the search dialog lists pages");

    let mut failures = Vec::new();
    let mut unopened = Vec::new();
    let mut varying = Vec::new();
    let (mut described, mut plain) = (0, 0);
    for (href, description) in &pages {
        let (status, html) = get(&address, &token, href).await?;
        if status != 200 {
            unopened.push(format!("{href} ({status})"));
            continue;
        }
        let shown = subtitle(&html);
        match description.as_deref() {
            Some(description) if describes(description, shown) => described += 1,
            Some(description) => failures.push(format!(
                "{href}: search matches \"{description}\" but the page shows \"{shown}\""
            )),
            None if shown.is_empty() => plain += 1,
            None if VARIES.contains(&href.as_str()) => varying.push(href.as_str()),
            None => failures.push(format!(
                "{href}: the page shows \"{shown}\" and search cannot find it. Return that text from `Page::description`, or add the page to VARIES when its line changes with the visit"
            )),
        }
    }
    for href in VARIES {
        if !varying.contains(&href) {
            failures.push(format!(
                "{href}: named in VARIES but it shows no line search cannot match; remove it"
            ));
        }
    }
    if !unopened.is_empty() {
        println!(
            "Not checked, the page did not open: {}",
            unopened.join(", ")
        );
    }
    if !failures.is_empty() {
        return Err(failures.join("\n").into());
    }
    assert!(described > 0, "some page is found by its help line");
    println!(
        "PASS: {described} pages are found by the help line they show, {plain} show none and {} vary by visit",
        varying.len()
    );
    Ok(())
}
