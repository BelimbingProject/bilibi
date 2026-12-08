//! Running proof of the public challenge port (`base/public`).
//! Run with a migrated, disposable DATABASE_URL and APP_ORIGIN; no one signs
//! in. The walkthrough fixture's tenants 1 and 2 each get a public site on
//! its own hostname.
//!
//! A reference form (`/reference/challenge`) stands in for a Domain: it asks
//! `Public::challenge` and posts to its action. It never names a vendor. A
//! reference Extension answers the port. Its pass token is the value it
//! embeds, and its script and frame load from `https://checks.example.test`.
//! Through the real public router the walkthrough proves:
//!
//! - with the tenant setting off, the page embeds nothing, the content-security
//!   policy does not name the provider, and a submission with no token reaches
//!   the owner;
//! - with the setting on, the page embeds the provider's markup and the policy
//!   names its origins;
//! - a missing or wrong token comes back as `?challenge=1` with the carried
//!   field, the owner is not called and the ticket stays unused;
//! - that same ticket with the embedded token then reaches the owner once, and
//!   the owner does not see `public[challenge]`;
//! - the other tenant, whose setting is still off, embeds nothing and accepts
//!   a submission with no token;
//! - a plain form (`/reference/plain`) whose action does not set
//!   `Checks::challenge` and whose page never asks keeps the usual policy and
//!   still accepts a submission with no token while the setting is on;
//! - two copies of one ticket posted at once with a token the provider takes
//!   only once both answer with its one receipt, the owner is called once and
//!   the waiting copy waits outside the database, although the provider
//!   releases the connection as it would before an HTTP call;
//! - a copy still waiting after 10 seconds comes back as `?busy=1`.
//!
//! `--refusals` adds each wrong provider to the real catalog and prints its
//! refusal. It needs no database.
use bilibi_base::public::{
    Acted, Action, ActionFuture, ActionRequest, ActionService, Challenge, ChallengeFuture,
    ChallengeOffer, ChallengeService, Checks, Public, PublicAction, PublicPage, PublicScope,
    SenderBudget, Verdict, PUBLIC_ACTIONS, PUBLIC_CHALLENGES, PUBLIC_PAGES,
};
use bilibi_database::{Error, Result};
use bilibi_module_registry::{
    contributions::Catalog, Consumer, Contribution, Layer, Module, Provenance, Service,
};
use bilibi_ui::{
    page::{Page, PageBody, PageFuture, PageRequest},
    Field, FlashMap, Html, InputKind, PortalCard, PortalForm,
};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const FORM: &str = "challenge_form/contact";
const PROVIDER: &str = "challenge_check/provider";
const PAGES: &str = "challenge_form/contact.pages";
const OWNER: &str = "challenge_form/contact.owner";
const CHECK: &str = "challenge_check/provider.check";
const ACTION: &str = "challenge_form.contact";
const PATH: &str = "/reference/challenge";
const PLAIN_ACTION: &str = "challenge_form.plain";
const PLAIN_PATH: &str = "/reference/plain";
const ONE: &str = "one.challenge.localhost";
const TWO: &str = "two.challenge.localhost";
const ORIGIN_HOST: &str = "https://checks.example.test";
const PASS: &str = "reference-pass";
const ONCE: &str = "reference-once";
static SPENT: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static LEAKED: AtomicBool = AtomicBool::new(false);

macro_rules! provenance {
    () => {
        Provenance {
            module: FORM,
            source: file!(),
            line: line!(),
        }
    };
}
macro_rules! provider_provenance {
    () => {
        Provenance {
            module: PROVIDER,
            source: file!(),
            line: line!(),
        }
    };
}

struct ContactPage(Arc<Public>);
impl Page<PublicScope, Error> for ContactPage {
    fn title(&self, _: &str) -> Option<&'static str> {
        Some("Contact us")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, PublicScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::NotFound)?;
            let asks = request.operation == "contact";
            let action = if asks { ACTION } else { PLAIN_ACTION };
            let mut fields = self
                .0
                .ticket(request.db, scope, action, "contact:1")
                .await?
                .fields()?;
            if asks {
                if let Some(embed) = self.0.challenge(request.db, scope).await? {
                    fields.push(embed);
                }
            }
            fields.push(
                Html::render(
                    &Field::in_form("contact", "email")
                        .id("contact-email")
                        .label("Email"),
                )
                .map_err(|_| Error::Internal)?,
            );
            let body = Html::render(&PortalForm {
                action: "",
                id: "contact",
                heading: "Contact us",
                intro: "",
                success: "",
                error: "",
                fields,
                submit: "Send",
                working: "Sending…",
                links: &[],
            })
            .map_err(|_| Error::Internal)?;
            let html = Html::render(&PortalCard {
                title: "Reference",
                logo: None,
                body,
                flash: FlashMap::default(),
            })
            .map_err(|_| Error::Internal)?;
            Ok(PageBody {
                html: html.to_string(),
                live: false,
                title: None,
            })
        })
    }
}

struct Contact;
impl Action<Error> for Contact {
    fn act<'a>(&'a self, request: ActionRequest<'a>) -> ActionFuture<'a, Error> {
        Box::pin(async move {
            CALLS.fetch_add(1, Ordering::SeqCst);
            if request
                .fields
                .keys()
                .any(|name| name.starts_with("public["))
            {
                LEAKED.store(true, Ordering::SeqCst);
            }
            Ok(Acted::Accepted)
        })
    }
}

#[derive(askama::Template)]
#[template(
    source = r#"<div id="bot-check"></div><script src="{{ origin }}/challenge.js"></script>"#,
    ext = "html"
)]
struct BotWidget<'a> {
    origin: &'a str,
}

struct ReferenceChallenge;
impl Challenge for ReferenceChallenge {
    fn render<'a>(
        &'a self,
        _: &'a mut bilibi_database::Db,
        _: &'a PublicScope,
    ) -> ChallengeFuture<'a, Html> {
        Box::pin(async move {
            let mut html = Html::render(&BotWidget {
                origin: ORIGIN_HOST,
            })
            .map_err(|_| Error::Internal)?;
            html.push(
                &Html::render(
                    &Field::in_form("public", "challenge")
                        .id("public-challenge")
                        .kind(InputKind::Hidden)
                        .value(PASS),
                )
                .map_err(|_| Error::Internal)?,
            );
            Ok(html)
        })
    }
    fn verify<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        _: &'a PublicScope,
        token: &'a str,
    ) -> ChallengeFuture<'a, Verdict> {
        Box::pin(async move {
            db.release();
            Ok(
                if token == PASS || (token == ONCE && !SPENT.swap(true, Ordering::SeqCst)) {
                    Verdict::Pass
                } else {
                    Verdict::Fail
                },
            )
        })
    }
}

inventory::submit! {
    Module {
        id: FORM,
        layer: Layer::Domains,
        dependencies: &["base/ui", "base/public"],
        migrations: &[],
        services: &[
            Service {
                id: PAGES,
                factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<PublicScope, Error>(Arc::new(ContactPage(services.get(bilibi_base::public::SERVICE)?))))),
            },
            Service {
                id: OWNER,
                factory: |_| Ok(Arc::new(ActionService::<Error>(Arc::new(Contact)))),
            },
        ],
    }
}
inventory::submit! {
    Module {
        id: PROVIDER,
        layer: Layer::Extensions,
        dependencies: &["base/public"],
        migrations: &[],
        services: &[
            Service {
                id: CHECK,
                factory: |_| Ok(Arc::new(ChallengeService(Arc::new(ReferenceChallenge)))),
            },
        ],
    }
}
inventory::submit! { Contribution::new(PUBLIC_PAGES, "challenge_form.contact_page", provenance!(), &PublicPage {
    path: PATH, service: PAGES, operation: "contact", budget: SenderBudget { per_minute: 100, per_hour: 1000 },
}) }
inventory::submit! { Contribution::new(PUBLIC_ACTIONS, ACTION, provenance!(), &PublicAction {
    path: PATH, service: OWNER, operation: "contact",
    budget: SenderBudget { per_minute: 100, per_hour: 1000 },
    checks: Checks { trap_field: false, min_fill_seconds: 0, places_per_hour: None, challenge: true },
    carry: &["utm_source"],
}) }
inventory::submit! { Contribution::new(PUBLIC_PAGES, "challenge_form.plain_page", provenance!(), &PublicPage {
    path: PLAIN_PATH, service: PAGES, operation: "plain", budget: SenderBudget { per_minute: 100, per_hour: 1000 },
}) }
inventory::submit! { Contribution::new(PUBLIC_ACTIONS, PLAIN_ACTION, provenance!(), &PublicAction {
    path: PLAIN_PATH, service: OWNER, operation: "plain",
    budget: SenderBudget { per_minute: 100, per_hour: 1000 },
    checks: Checks { trap_field: false, min_fill_seconds: 0, places_per_hour: None, challenge: false },
    carry: &["utm_source"],
}) }
inventory::submit! { Contribution::new(PUBLIC_CHALLENGES, "challenge_check.provider", provider_provenance!(), &ChallengeOffer {
    service: CHECK,
    script: &[ORIGIN_HOST],
    frame: &[ORIGIN_HOST],
    connect: &[],
    style: &[],
    img: &[],
}) }

static VALID: ChallengeOffer = ChallengeOffer {
    service: CHECK,
    script: &[ORIGIN_HOST],
    frame: &[],
    connect: &[],
    style: &[],
    img: &[],
};
static WILD: ChallengeOffer = ChallengeOffer {
    service: CHECK,
    script: &["https://*.example.test"],
    frame: &[],
    connect: &[],
    style: &[],
    img: &[],
};
static EXTRA_ONE: Contribution = Contribution::new(
    PUBLIC_CHALLENGES,
    "challenge_check.extra_one",
    provider_provenance!(),
    &VALID,
);
static EXTRA_TWO: Contribution = Contribution::new(
    PUBLIC_CHALLENGES,
    "challenge_check.extra_two",
    provider_provenance!(),
    &VALID,
);
static NOT_EXTENSION: Contribution = Contribution::new(
    PUBLIC_CHALLENGES,
    "challenge_check.not_extension",
    Provenance {
        module: "base/public",
        source: file!(),
        line: line!(),
    },
    &VALID,
);
static WILDCARD: Contribution = Contribution::new(
    PUBLIC_CHALLENGES,
    "challenge_check.wildcard",
    provider_provenance!(),
    &WILD,
);

fn refusals() -> std::process::ExitCode {
    let modules = match bilibi_web::modules() {
        Ok(modules) => modules,
        Err(error) => {
            eprintln!("UNEXPECTED refusal of valid catalog: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let cases: [(&str, &[&Contribution]); 3] = [
        ("two challenge providers", &[&EXTRA_ONE, &EXTRA_TWO]),
        ("a provider that is not an Extension", &[&NOT_EXTENSION]),
        ("an origin that is not a bare https address", &[&WILDCARD]),
    ];
    let mut failed = false;
    for (case, extra) in cases {
        let consumers = inventory::iter::<Consumer>.into_iter().collect();
        let mut contributions: Vec<&Contribution> =
            inventory::iter::<Contribution>.into_iter().collect();
        contributions.extend(extra.iter().copied());
        match Catalog::build(&modules, consumers, contributions) {
            Err(error) => println!("refused {case}: {error}"),
            Ok(_) => {
                eprintln!("UNEXPECTEDLY accepted {case}");
                failed = true;
            }
        }
    }
    if failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

struct Reply {
    status: u16,
    location: String,
    csp: String,
    body: String,
}

async fn request(
    address: &str,
    host: &str,
    method: &str,
    path: &str,
    origin: Option<&str>,
    body: &str,
) -> Result<Reply> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|_| Error::Internal)?;
    let port = address.rsplit_once(':').map_or("", |(_, port)| port);
    let mut wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(origin) = origin {
        wire.push_str(&format!("Origin: {origin}\r\n"));
    }
    wire.push_str("\r\n");
    wire.push_str(body);
    stream
        .write_all(wire.as_bytes())
        .await
        .map_err(|_| Error::Internal)?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|_| Error::Internal)?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse().ok())
        .ok_or(Error::Internal)?;
    let header = |name: &str| {
        head.lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default()
    };
    Ok(Reply {
        status,
        location: header("location"),
        csp: header("content-security-policy"),
        body: rest.to_owned(),
    })
}

fn ticket_of(html: &str) -> Result<String> {
    let at = html
        .find("name=\"public[ticket]\"")
        .ok_or(Error::Internal)?;
    let tag_start = html[..at].rfind('<').ok_or(Error::Internal)?;
    let tag = &html[tag_start..at + html[at..].find('>').ok_or(Error::Internal)?];
    let value = tag.split("value=\"").nth(1).ok_or(Error::Internal)?;
    Ok(value[..value.find('"').ok_or(Error::Internal)?].to_owned())
}

fn challenge_of(html: &str) -> Option<String> {
    let at = html.find("name=\"public[challenge]\"")?;
    let tag_start = html[..at].rfind('<')?;
    let tag = html.get(tag_start..at + html[at..].find('>')?)?;
    let value = tag.split("value=\"").nth(1)?;
    Some(value[..value.find('"')?].to_owned())
}

fn check(label: &str, ok: bool) -> Result<()> {
    println!("{} {label}", if ok { "ok  " } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}

fn form(ticket: &str, email: &str, challenge: Option<&str>) -> String {
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    body.append_pair("public[ticket]", ticket);
    if let Some(token) = challenge {
        body.append_pair("public[challenge]", token);
    }
    body.append_pair("contact[email]", email);
    body.append_pair("utm_source", "walkthrough");
    body.finish()
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    if std::env::args().any(|arg| arg == "--refusals") {
        return Ok(refusals());
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Error::Internal)?;
    let address = listener
        .local_addr()
        .map_err(|_| Error::Internal)?
        .to_string();
    let port = address
        .rsplit_once(':')
        .map_or("", |(_, port)| port)
        .to_owned();
    let staff = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:3999".into());
    let app = bilibi_web::App::new(&pool, &staff)?;
    let public = app.services.get::<Public>(bilibi_base::public::SERVICE)?;
    for (tenant, host) in [(1, ONE), (2, TWO)] {
        public
            .bind_hostname(db, &app.mutations, tenant, host, true)
            .await?
            .map_err(|_| Error::Invalid)?;
    }
    let one = format!("http://{ONE}:{port}");
    let app = app.at_public_site(&one);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            bilibi_web::public_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
    });
    let origin = Some(one.clone());
    db.release();

    let shown = request(&address, ONE, "GET", PATH, None, "").await?;
    check(
        "with the setting off the page shows a ticket and no challenge, under the usual policy",
        shown.status == 200
            && ticket_of(&shown.body).is_ok()
            && challenge_of(&shown.body).is_none()
            && !shown.body.contains("bot-check")
            && !shown.csp.contains(ORIGIN_HOST)
            && shown.csp.contains("script-src 'self'"),
    )?;
    let ticket = ticket_of(&shown.body)?;
    let posted = request(
        &address,
        ONE,
        "POST",
        PATH,
        origin.as_deref(),
        &form(&ticket, "ada@example.test", None),
    )
    .await?;
    check(
        "a submission with no token reaches the owner while the setting is off",
        posted.status == 303
            && posted.location.contains("receipt=")
            && CALLS.load(Ordering::SeqCst) == 1
            && !LEAKED.load(Ordering::SeqCst),
    )?;

    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key, tenant_id, scope_type, scope_id, value, is_encrypted) VALUES('public.challenge', 1, 'tenant', 1, 'true'::jsonb, false)",
            &[],
        )
        .await?;
    db.release();

    let shown = request(&address, ONE, "GET", PATH, None, "").await?;
    let embedded = challenge_of(&shown.body);
    check(
        "with the setting on the page embeds the extension and the policy names its origins",
        shown.status == 200
            && shown.body.contains("id=\"bot-check\"")
            && embedded.as_deref() == Some(PASS)
            && shown
                .csp
                .contains(&format!("script-src 'self' {ORIGIN_HOST}"))
            && shown
                .csp
                .contains(&format!("frame-src 'self' {ORIGIN_HOST}")),
    )?;
    let ticket = ticket_of(&shown.body)?;
    let calls = CALLS.load(Ordering::SeqCst);
    let missing = request(
        &address,
        ONE,
        "POST",
        PATH,
        origin.as_deref(),
        &form(&ticket, "ada@example.test", None),
    )
    .await?;
    check(
        "a missing token comes back to the form and does not call the owner",
        missing.status == 303
            && missing.location == format!("{PATH}?challenge=1&utm_source=walkthrough")
            && CALLS.load(Ordering::SeqCst) == calls,
    )?;
    let wrong = request(
        &address,
        ONE,
        "POST",
        PATH,
        origin.as_deref(),
        &form(&ticket, "ada@example.test", Some("wrong-token")),
    )
    .await?;
    check(
        "a wrong token comes back the same way, and the ticket is still unused",
        wrong.location == missing.location && CALLS.load(Ordering::SeqCst) == calls,
    )?;
    let passed = request(
        &address,
        ONE,
        "POST",
        PATH,
        origin.as_deref(),
        &form(&ticket, "ada@example.test", Some(PASS)),
    )
    .await?;
    check(
        "the same ticket with the embedded token reaches the owner once",
        passed.status == 303
            && passed.location.contains("receipt=")
            && CALLS.load(Ordering::SeqCst) == calls + 1
            && !LEAKED.load(Ordering::SeqCst),
    )?;

    let plain = request(&address, ONE, "GET", PLAIN_PATH, None, "").await?;
    let ticket = ticket_of(&plain.body)?;
    let posted = request(
        &address,
        ONE,
        "POST",
        PLAIN_PATH,
        origin.as_deref(),
        &form(&ticket, "cy@example.test", None),
    )
    .await?;
    check(
        "with the setting on, a form whose action does not ask embeds nothing, keeps the usual policy and accepts a submission with no token",
        plain.status == 200
            && challenge_of(&plain.body).is_none()
            && !plain.csp.contains(ORIGIN_HOST)
            && plain.csp.contains("script-src 'self'")
            && posted.status == 303
            && posted.location.starts_with(&format!("{PLAIN_PATH}?receipt="))
            && CALLS.load(Ordering::SeqCst) == calls + 2
            && !LEAKED.load(Ordering::SeqCst),
    )?;

    let other = request(&address, TWO, "GET", PATH, None, "").await?;
    let two = format!("http://{TWO}:{port}");
    let ticket = ticket_of(&other.body)?;
    let posted = request(
        &address,
        TWO,
        "POST",
        PATH,
        Some(&two),
        &form(&ticket, "bea@example.test", None),
    )
    .await?;
    check(
        "the other tenant, with the setting off, embeds nothing and accepts a submission with no token",
        challenge_of(&other.body).is_none()
            && !other.csp.contains(ORIGIN_HOST)
            && posted.status == 303
            && posted.location.contains("receipt=")
            && CALLS.load(Ordering::SeqCst) == calls + 3
            && !LEAKED.load(Ordering::SeqCst),
    )?;

    // Writes to the receipts are held back so the first copy cannot finish
    // while the second arrives: for a second, then past the 10 second wait.
    for (label, token, seconds) in [
        ("two copies of one ticket at once with a single-use token both answer with its one receipt", ONCE, 1),
        ("a copy still waiting after 10 seconds comes back as busy while the first is accepted", PASS, 11),
    ] {
        let shown = request(&address, ONE, "GET", PATH, None, "").await?;
        let body = form(&ticket_of(&shown.body)?, "dee@example.test", Some(token));
        let calls = CALLS.load(Ordering::SeqCst);
        let copy = || request(&address, ONE, "POST", PATH, origin.as_deref(), &body);
        let gate = pool.open();
        let held = gate.get().await?;
        held.batch_execute("BEGIN; LOCK TABLE public_receipts IN EXCLUSIVE MODE")
            .await?;
        let release = async {
            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
            let waiting: i64 = held
                .query_one(
                    "SELECT count(DISTINCT pid) FROM pg_locks WHERE NOT granted AND pid IN (SELECT pid FROM pg_stat_activity WHERE datname=current_database())",
                    &[],
                )
                .await?
                .get(0);
            held.batch_execute("COMMIT").await?;
            Ok::<_, Error>(waiting)
        };
        let (first, second, waiting) = tokio::join!(copy(), copy(), release);
        let (first, second) = (first?, second?);
        println!(
            "answers: {} {:?} and {} {:?}",
            first.status, first.location, second.status, second.location
        );
        let busy = format!("{PATH}?busy=1&utm_source=walkthrough");
        let answered = if token == ONCE {
            first.location.contains("?receipt=") && first.location == second.location
        } else {
            [&first, &second].iter().any(|reply| reply.location == busy)
                && [&first, &second]
                    .iter()
                    .any(|reply| reply.location.contains("?receipt="))
        };
        check(
            label,
            waiting? == 1
                && first.status == 303
                && second.status == 303
                && answered
                && CALLS.load(Ordering::SeqCst) == calls + 1,
        )?;
    }

    let _ = stop.send(());
    server
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    println!("public challenge: setting, embed, policy, fail, pass, the plain form, the other tenant and a double submit passed");
    Ok(std::process::ExitCode::SUCCESS)
}
