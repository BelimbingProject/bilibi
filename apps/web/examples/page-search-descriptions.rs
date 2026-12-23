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
const VARIES: [&str; 2] = ["/dashboard", "/privacy/retention"];

/// Common first-week task queries and the page each must find directly
/// (without falling back to close-spelling matches).
const COMMON_TASKS: [(&str, &str); 20] = [
    ("company", "/companies"),
    ("companies", "/companies"),
    ("add a company", "/companies"),
    ("create company", "/companies"),
    ("currency", "/currencies"),
    ("currencies", "/currencies"),
    ("change password", "/settings/password"),
    ("my password", "/settings/password"),
    ("set up 2fa", "/settings/two-factor"),
    ("dark mode", "/settings/appearance"),
    ("log a call", "/activities"),
    ("add user", "/users"),
    ("assign desk", "/users"),
    ("add contact", "/contacts"),
    ("connect ai", "/settings/ai-connections"),
    ("permissions", "/authz/roles"),
    ("localization", "/system/localization"),
    ("suppressions", "/consent/suppressions"),
    ("data mutations", "/audit/mutations"),
    ("resident readers", "/system/readers"),
];

const PARITY_EXTRA: [&str; 3] = ["approvals", "roles", "custmr fields"];

const STOP_WORDS: [&str; 10] = ["a", "an", "the", "my", "to", "for", "of", "in", "on", "up"];

struct ListedPage {
    href: String,
    home: String,
    position: usize,
    labels: String,
    keywords: Option<String>,
    description: Option<String>,
}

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

async fn get_agent_search(address: &str, token: &str, query: &str) -> Result<Vec<String>> {
    let encoded: String = query
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request = format!(
        "GET /api/v1/search?q={encoded}&limit=50 HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no response head")?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = String::new();
        let mut rest = body;
        while let Some((size, tail)) = rest.split_once("\r\n") {
            let size = usize::from_str_radix(size.trim(), 16)?;
            if size == 0 {
                break;
            }
            out.push_str(&tail[..size]);
            rest = &tail[size + 2..];
        }
        out
    } else {
        body.to_owned()
    };
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or("no response status")?;
    if status != 200 {
        return Err(format!("/api/v1/search?q={query} returned {status}: {body}").into());
    }
    let json: serde_json::Value = serde_json::from_str(&body)?;
    Ok(json["pages"]
        .as_array()
        .ok_or("missing pages array")?
        .iter()
        .filter_map(|row| row["path"].as_str().map(str::to_owned))
        .collect())
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = tag.split_once(&format!(" {name}=\""))?;
    rest.split_once('"').map(|(value, _)| value)
}

fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Every row of the search dialog (pages and sections) in DOM order, as
/// `shell.js` reads it.
fn listed_all(html: &str) -> Vec<ListedPage> {
    let mut rows = Vec::new();
    for tag in html
        .split("<a ")
        .skip(1)
        .filter_map(|rest| rest.split_once('>').map(|(tag, _)| tag))
        .filter(|tag| tag.contains(" data-page-search-option"))
    {
        let Some(href) = attr(tag, "href") else {
            continue;
        };
        let Some(home) = attr(tag, "data-page-search-home") else {
            continue;
        };
        let position = attr(tag, "data-page-search-position")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        rows.push(ListedPage {
            href: unescape(href),
            home: home.to_owned(),
            position,
            labels: unescape(attr(tag, "data-page-search-labels").unwrap_or_default()),
            keywords: attr(tag, "data-page-search-keywords").map(unescape),
            description: attr(tag, "data-page-search-description").map(unescape),
        });
    }
    rows
}

/// Distinct page rows (skipping section anchors) for the subtitle check.
fn listed_pages(rows: &[ListedPage]) -> Vec<&ListedPage> {
    let mut pages: Vec<&ListedPage> = Vec::new();
    for row in rows {
        if row.href.contains('#') || pages.iter().any(|seen| seen.href == row.href) {
            continue;
        }
        pages.push(row);
    }
    pages
}

fn normalize_word(word: &str) -> String {
    let len = word.chars().count();
    if len > 4 {
        if let Some(stem) = word.strip_suffix("ies") {
            return format!("{stem}y");
        }
        if ["sses", "uses", "xes", "ches", "shes"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
        {
            return word[..word.len() - 2].to_owned();
        }
    }
    if len > 3
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        return word[..word.len() - 1].to_owned();
    }
    word.to_owned()
}

fn normalized_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(normalize_word)
        .collect()
}

fn query_words(query: &str) -> Vec<String> {
    let lower = query.to_lowercase();
    let raw: Vec<&str> = lower
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let kept: Vec<&str> = if raw.len() > 1 {
        let filtered: Vec<&str> = raw
            .iter()
            .copied()
            .filter(|word| !STOP_WORDS.contains(word))
            .collect();
        if filtered.is_empty() {
            raw
        } else {
            filtered
        }
    } else {
        raw
    };
    kept.into_iter().map(normalize_word).collect()
}

fn close_word(query: &str, label: &str) -> bool {
    if label.contains(query) {
        return true;
    }
    let from: Vec<char> = query.chars().collect();
    let to: Vec<char> = label.chars().collect();
    let limit = if from.len() >= 6 { 2 } else { 1 };
    if from.len() < 4 || from.len().abs_diff(to.len()) > limit {
        return false;
    }
    let mut previous: Vec<usize> = (0..=to.len()).collect();
    let mut before_previous = previous.clone();
    for (i, &a) in from.iter().enumerate() {
        let mut row = Vec::with_capacity(to.len() + 1);
        row.push(i + 1);
        for (j, &b) in to.iter().enumerate() {
            let mut best = (previous[j + 1] + 1)
                .min(row[j] + 1)
                .min(previous[j] + usize::from(a != b));
            if i > 0 && j > 0 && a == to[j - 1] && from[i - 1] == b {
                best = best.min(before_previous[j - 1] + 1);
            }
            row.push(best);
        }
        before_previous = previous;
        previous = row;
    }
    previous[to.len()] <= limit
}

/// Mirrors `pageSearchRank` in `apps/base/ui/assets/shell.js`.
fn shell_rank(page: &ListedPage, query: &str, words: &[String]) -> Option<u8> {
    if query.is_empty() {
        return None;
    }
    let labels = page.labels.to_lowercase();
    let names: Vec<&str> = labels.split('\n').collect();
    if names.contains(&query) {
        return Some(0);
    }
    if names.iter().any(|label| label.contains(query)) {
        return Some(1);
    }
    if !words.is_empty()
        && names.iter().any(|label| {
            let parts = normalized_words(label);
            words.iter().all(|word| parts.contains(word))
        })
    {
        return Some(1);
    }
    let keywords: Vec<String> = page
        .keywords
        .as_deref()
        .map(|k| k.to_lowercase().split('\n').map(str::to_owned).collect())
        .unwrap_or_default();
    if keywords.iter().any(|keyword| keyword.contains(query)) {
        return Some(2);
    }
    if !words.is_empty()
        && keywords.iter().any(|keyword| {
            let parts = normalized_words(keyword);
            words.iter().all(|word| parts.contains(word))
        })
    {
        return Some(2);
    }
    let description = page
        .description
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_default();
    if !words.is_empty() {
        let mut tokens = Vec::new();
        for label in &names {
            tokens.extend(normalized_words(label));
        }
        for keyword in &keywords {
            tokens.extend(normalized_words(keyword));
        }
        if !description.is_empty() {
            tokens.extend(normalized_words(&description));
        }
        if words
            .iter()
            .all(|word| tokens.iter().any(|token| token.starts_with(word.as_str())))
        {
            return Some(3);
        }
    }
    if !words.is_empty()
        && names
            .iter()
            .copied()
            .chain(keywords.iter().map(String::as_str))
            .any(|text| {
                let parts = normalized_words(text);
                words
                    .iter()
                    .all(|word| parts.iter().any(|part| close_word(word, part)))
            })
    {
        return Some(4);
    }
    None
}

fn shell_ordered_paths(rows: &[ListedPage], raw_query: &str) -> Vec<(String, u8)> {
    let query = raw_query
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let words = query_words(&query);
    let mut matched: Vec<(bool, bool, u8, usize, String)> = rows
        .iter()
        .filter_map(|row| {
            let rank = shell_rank(row, &query, &words)?;
            let close = rank == 4;
            let account = row.home == "account";
            Some((close, account, rank, row.position, row.href.clone()))
        })
        .collect();
    matched.sort_by_key(|(close, account, rank, pos, _)| (*close, *account, *rank, *pos));
    matched
        .into_iter()
        .take(50)
        .map(|(_, _, rank, _, href)| (href, rank))
        .collect()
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
    let guard = app.security.guard(db, &token).await?;
    let access = app
        .services
        .get::<bilibi_agent::AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, bilibi_agent::CLIENT_ID, "Page search descriptions")
        .await?;
    access
        .decide(
            db,
            &guard,
            &device.user_code,
            bilibi_agent::Decision::Approve,
        )
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let agent_token = access
        .exchange(db, bilibi_agent::CLIENT_ID, &device.device_code)
        .await?
        .access_token;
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
    let rows = listed_all(&shell);
    let pages = listed_pages(&rows);
    assert!(!pages.is_empty(), "the search dialog lists pages");

    let mut failures = Vec::new();
    let mut unopened = Vec::new();
    let mut varying = Vec::new();
    let (mut described, mut plain) = (0, 0);
    for page in &pages {
        let (status, html) = get(&address, &token, &page.href).await?;
        if status != 200 {
            unopened.push(format!("{} ({status})", page.href));
            continue;
        }
        let shown = subtitle(&html);
        match page.description.as_deref() {
            Some(description) if describes(description, shown) => described += 1,
            Some(description) => failures.push(format!(
                "{}: search matches \"{description}\" but the page shows \"{shown}\"",
                page.href
            )),
            None if shown.is_empty() => plain += 1,
            None if VARIES.contains(&page.href.as_str()) => varying.push(page.href.as_str()),
            None => failures.push(format!(
                "{}: the page shows \"{shown}\" and search cannot find it. Return that text from `Page::description`, or add the page to VARIES when its line changes with the visit",
                page.href
            )),
        }
    }
    const MUST_BE_FIRST: [&str; 10] = [
        "add a company",
        "currencies",
        "change password",
        "my password",
        "set up 2fa",
        "dark mode",
        "log a call",
        "add user",
        "assign desk",
        "connect ai",
    ];
    for (query, expected) in COMMON_TASKS {
        let shell_hits = shell_ordered_paths(&rows, query);
        match shell_hits.iter().find(|(href, _)| href == expected) {
            Some((_, rank)) if *rank < 4 => {
                if MUST_BE_FIRST.contains(&query)
                    && shell_hits.first().map(|(h, _)| h.as_str()) != Some(expected)
                {
                    failures.push(format!(
                        "common task query \"{query}\" expected {expected} first, got {:?}",
                        shell_hits.first()
                    ));
                }
            }
            Some((_, rank)) => failures.push(format!(
                "common task query \"{query}\" matched {expected} only via close fallback (rank {rank})"
            )),
            None => failures.push(format!(
                "common task query \"{query}\" did not match expected page {expected}"
            )),
        }
        let server_paths = get_agent_search(&address, &agent_token, query).await?;
        let shell_paths: Vec<String> = shell_hits.into_iter().map(|(href, _)| href).collect();
        if server_paths != shell_paths {
            failures.push(format!(
                "query \"{query}\" parity mismatch: server={server_paths:?} vs shell={shell_paths:?}"
            ));
        }
    }
    for query in PARITY_EXTRA {
        let shell_paths: Vec<String> = shell_ordered_paths(&rows, query)
            .into_iter()
            .map(|(href, _)| href)
            .collect();
        let server_paths = get_agent_search(&address, &agent_token, query).await?;
        if server_paths.is_empty() {
            failures.push(format!("parity query \"{query}\" returned no matches"));
        }
        if server_paths != shell_paths {
            failures.push(format!(
                "query \"{query}\" parity mismatch: server={server_paths:?} vs shell={shell_paths:?}"
            ));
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
