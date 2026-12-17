//! Running proof of a public page's embed origins and external thank-you,
//! and of the daily abuse-count sweep (`base/public`).
//!
//! Run with a migrated, disposable DATABASE_URL and APP_ORIGIN; no one signs
//! in. The walkthrough fixture's tenants 1 and 2 each get a public site.
//!
//! Through the real public router:
//!
//! - a page with no allowance is refused when framed and keeps
//!   `frame-ancestors 'none'` and `form-action 'self'`;
//! - a page that names `https://embed.example.test` is served in a frame and
//!   its policy names that origin and `https://thanks.example.test`;
//! - an accepted submission and a trap-field spam submission redirect to
//!   `https://thanks.example.test/done`;
//! - a refused submission stays on the form;
//! - a repeat of a ticket, also one sent while the first is still being
//!   taken, goes where the first went;
//! - an allowance that fails after a submission leaves the visitor on a
//!   receipt that opens;
//! - a host holding a policy delimiter, a trailing slash, surrounding
//!   whitespace or port 0 is not an origin;
//! - a page whose thank-you address is not one of its named origins stays on
//!   the form;
//! - `Public::prune_abuse` deletes an abuse-count hour older than 30 days,
//!   leaves the current hour, and a second call deletes nothing.
//!
//! `--refusals` prints the refusal of two allowances for one path. It needs
//! no database.
use bilibi_base::public::{
    Acted, Action, ActionFuture, ActionRequest, ActionService, Allow, AllowanceFuture,
    AllowanceRequest, AllowanceService, Checks, Framing, Origin, Public, PublicAction,
    PublicAllowance, PublicPage, PublicScope, SenderBudget, Target, PUBLIC_ACTIONS,
    PUBLIC_ALLOWANCES, PUBLIC_PAGES,
};
use bilibi_database::{Error, Result};
use bilibi_module_registry::{
    contributions::Catalog, Consumer, Contribution, Layer, Module, Provenance, Service,
};
use bilibi_ui::{
    page::{Page, PageBody, PageFuture, PageRequest},
    Field, FlashMap, Html, PortalCard, PortalForm,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const FORM: &str = "allowance_form/contact";
const PAGES: &str = "allowance_form/contact.pages";
const OWNER: &str = "allowance_form/contact.owner";
const ALLOW: &str = "allowance_form/contact.allowance";
const EMBED_ACTION: &str = "allowance_form.embed";
const EMBED_PATH: &str = "/reference/embed";
const BAD_ACTION: &str = "allowance_form.bad";
const BAD_PATH: &str = "/reference/bad";
const PLAIN_ACTION: &str = "allowance_form.plain";
const PLAIN_PATH: &str = "/reference/plain";
const ONE: &str = "one.allowance.localhost";
const TWO: &str = "two.allowance.localhost";
const EMBED_ORIGIN: &str = "https://embed.example.test";
const THANKS_ORIGIN: &str = "https://thanks.example.test";
const THANKS: &str = "https://thanks.example.test/done";
const EVIL: &str = "https://evil.example.test/phish";
static CALLS: AtomicUsize = AtomicUsize::new(0);
/// The owner takes a second over this address.
const SLOW: &str = "slow@example.test";
/// This address closes the form, so its allowance stops answering.
const LAST: &str = "last@example.test";
static CLOSED: AtomicBool = AtomicBool::new(false);

macro_rules! provenance {
    () => {
        Provenance {
            module: FORM,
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
            let action = match request.operation {
                "embed" => EMBED_ACTION,
                "bad" => BAD_ACTION,
                _ => PLAIN_ACTION,
            };
            let mut fields = self
                .0
                .ticket(request.db, scope, action, "contact:1")
                .await?
                .fields()?;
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
                summary: bilibi_ui::ErrorSummary::default(),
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
            match request.fields.get("contact[email]").map(String::as_str) {
                Some(SLOW) => tokio::time::sleep(Duration::from_secs(1)).await,
                Some(LAST) => CLOSED.store(true, Ordering::SeqCst),
                _ => {}
            }
            if request
                .fields
                .get("contact[email]")
                .is_some_and(|email| !email.trim().is_empty())
            {
                Ok(Acted::Accepted)
            } else {
                Ok(Acted::Refused("Email: enter an email address.".into()))
            }
        })
    }
}

struct Named {
    ancestors: &'static [&'static str],
    actions: &'static [&'static str],
    redirect: &'static str,
}
impl Allow for Named {
    fn framing<'a>(&'a self, _: AllowanceRequest<'a>) -> AllowanceFuture<'a, Framing> {
        Box::pin(async move {
            if CLOSED.load(Ordering::SeqCst) {
                return Err(Error::NotFound);
            }
            let parse = |raw: &str| Origin::parse(raw).ok_or(Error::Internal);
            Ok(Framing {
                frame_ancestors: self
                    .ancestors
                    .iter()
                    .copied()
                    .map(parse)
                    .collect::<Result<_>>()?,
                form_actions: self
                    .actions
                    .iter()
                    .copied()
                    .map(parse)
                    .collect::<Result<_>>()?,
            })
        })
    }
    fn redirect<'a>(&'a self, _: AllowanceRequest<'a>) -> AllowanceFuture<'a, Option<Target>> {
        Box::pin(async move { Ok(Target::parse(self.redirect)) })
    }
}

const BUDGET: SenderBudget = SenderBudget {
    per_minute: 100,
    per_hour: 1000,
};
const CHECKS: Checks = Checks {
    trap_field: true,
    min_fill_seconds: 0,
    places_per_hour: None,
    challenge: false,
};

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
            Service {
                id: ALLOW,
                factory: |_| Ok(Arc::new(AllowanceService(Arc::new(Named {
                    ancestors: &[EMBED_ORIGIN],
                    actions: &[THANKS_ORIGIN],
                    redirect: THANKS,
                })))),
            },
            Service {
                id: "allowance_form/contact.bad",
                factory: |_| Ok(Arc::new(AllowanceService(Arc::new(Named {
                    ancestors: &[],
                    actions: &[THANKS_ORIGIN],
                    redirect: EVIL,
                })))),
            },
        ],
    }
}
inventory::submit! { Contribution::new(PUBLIC_PAGES, "allowance_form.embed_page", provenance!(), &PublicPage {
    path: EMBED_PATH, service: PAGES, operation: "embed", budget: BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_ACTIONS, EMBED_ACTION, provenance!(), &PublicAction {
    path: EMBED_PATH, service: OWNER, operation: "embed", budget: BUDGET, checks: CHECKS, carry: &[],
}) }
inventory::submit! { Contribution::new(PUBLIC_ALLOWANCES, "allowance_form.embed_allowance", provenance!(), &PublicAllowance {
    path: EMBED_PATH, service: ALLOW,
}) }
inventory::submit! { Contribution::new(PUBLIC_PAGES, "allowance_form.bad_page", provenance!(), &PublicPage {
    path: BAD_PATH, service: PAGES, operation: "bad", budget: BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_ACTIONS, BAD_ACTION, provenance!(), &PublicAction {
    path: BAD_PATH, service: OWNER, operation: "bad", budget: BUDGET, checks: CHECKS, carry: &[],
}) }
inventory::submit! { Contribution::new(PUBLIC_ALLOWANCES, "allowance_form.bad_allowance", provenance!(), &PublicAllowance {
    path: BAD_PATH, service: "allowance_form/contact.bad",
}) }
inventory::submit! { Contribution::new(PUBLIC_PAGES, "allowance_form.plain_page", provenance!(), &PublicPage {
    path: PLAIN_PATH, service: PAGES, operation: "plain", budget: BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_ACTIONS, PLAIN_ACTION, provenance!(), &PublicAction {
    path: PLAIN_PATH, service: OWNER, operation: "plain", budget: BUDGET, checks: CHECKS, carry: &[],
}) }

static EXTRA: PublicAllowance = PublicAllowance {
    path: EMBED_PATH,
    service: ALLOW,
};
static DUPLICATE: Contribution = Contribution::new(
    PUBLIC_ALLOWANCES,
    "allowance_form.duplicate",
    provenance!(),
    &EXTRA,
);

fn refusals() -> std::process::ExitCode {
    let modules = match bilibi_web::modules() {
        Ok(modules) => modules,
        Err(error) => {
            eprintln!("UNEXPECTED refusal of valid catalog: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.push(&DUPLICATE);
    match Catalog::build(&modules, consumers, contributions) {
        Err(error) => {
            println!("refused two allowances for one path: {error}");
            std::process::ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!("UNEXPECTEDLY accepted two allowances for one path");
            std::process::ExitCode::FAILURE
        }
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
    framed: bool,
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
    if framed {
        wire.push_str("Sec-Fetch-Dest: iframe\r\n");
    }
    wire.push_str("\r\n");
    wire.push_str(body);
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

fn check(label: &str, ok: bool) -> Result<()> {
    println!("{} {label}", if ok { "ok  " } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::Internal)
    }
}

fn form(ticket: &str, email: &str, trap: bool) -> String {
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    body.append_pair("public[ticket]", ticket);
    if trap {
        body.append_pair("public[check]", "filled");
    }
    body.append_pair("contact[email]", email);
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
    db.release();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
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

    let plain = request(&address, ONE, "GET", PLAIN_PATH, None, true, "").await?;
    check(
        "a page with no allowance is refused in a frame and keeps the usual policy",
        plain.status == 403
            && plain.csp.contains("frame-ancestors 'none'")
            && plain.csp.contains("form-action 'self'")
            && !plain.csp.contains(EMBED_ORIGIN),
    )?;
    let open = request(&address, ONE, "GET", PLAIN_PATH, None, false, "").await?;
    check(
        "that page still opens outside a frame",
        open.status == 200 && ticket_of(&open.body).is_ok(),
    )?;

    let framed = request(&address, ONE, "GET", EMBED_PATH, None, true, "").await?;
    check(
        "a page that names an embed origin is served in a frame, and the policy names that origin and the thank-you origin",
        framed.status == 200
            && framed
                .csp
                .contains(&format!("frame-ancestors {EMBED_ORIGIN}"))
            && framed
                .csp
                .contains(&format!("form-action 'self' {THANKS_ORIGIN}"))
            && ticket_of(&framed.body).is_ok(),
    )?;
    let ticket = ticket_of(&framed.body)?;
    let calls = CALLS.load(Ordering::SeqCst);
    let accepted = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        true,
        &form(&ticket, "ada@example.test", false),
    )
    .await?;
    check(
        "an accepted submission redirects to the stored thank-you page",
        accepted.status == 303
            && accepted.location == THANKS
            && CALLS.load(Ordering::SeqCst) == calls + 1,
    )?;

    let calls = CALLS.load(Ordering::SeqCst);
    let repeat = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        true,
        &form(&ticket, "ada@example.test", false),
    )
    .await?;
    check(
        "a repeat of an accepted submission goes to the thank-you again without reaching the owner",
        repeat.status == 303 && repeat.location == THANKS && CALLS.load(Ordering::SeqCst) == calls,
    )?;

    let again = request(&address, ONE, "GET", EMBED_PATH, None, false, "").await?;
    let ticket = ticket_of(&again.body)?;
    let calls = CALLS.load(Ordering::SeqCst);
    let body = form(&ticket, SLOW, false);
    let copy = || {
        request(
            &address,
            ONE,
            "POST",
            EMBED_PATH,
            origin.as_deref(),
            false,
            &body,
        )
    };
    let later = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        copy().await
    };
    let (first, second) = tokio::join!(copy(), later);
    let (first, second) = (first?, second?);
    check(
        "a copy sent while the first is still being taken waits and goes to the thank-you too",
        first.location == THANKS
            && second.location == THANKS
            && CALLS.load(Ordering::SeqCst) == calls + 1,
    )?;

    let again = request(&address, ONE, "GET", EMBED_PATH, None, false, "").await?;
    let ticket = ticket_of(&again.body)?;
    let calls = CALLS.load(Ordering::SeqCst);
    let spam = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &form(&ticket, "ada@example.test", true),
    )
    .await?;
    check(
        "spam takes the same thank-you redirect and does not reach the owner",
        spam.status == 303 && spam.location == THANKS && CALLS.load(Ordering::SeqCst) == calls,
    )?;
    let repeat = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &form(&ticket, "ada@example.test", false),
    )
    .await?;
    check(
        "a repeat of a spam ticket goes to the thank-you again",
        repeat.location == THANKS && CALLS.load(Ordering::SeqCst) == calls,
    )?;

    let again = request(&address, ONE, "GET", EMBED_PATH, None, false, "").await?;
    let ticket = ticket_of(&again.body)?;
    let calls = CALLS.load(Ordering::SeqCst);
    let refused = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &form(&ticket, "", false),
    )
    .await?;
    check(
        "a refused submission stays on the form",
        refused.status == 303
            && refused.location.contains("receipt=")
            && !refused.location.contains("thanks.example.test")
            && CALLS.load(Ordering::SeqCst) == calls + 1,
    )?;
    let repeat = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &form(&ticket, "", false),
    )
    .await?;
    check(
        "a repeat of a refused submission stays on the same receipt",
        repeat.location == refused.location,
    )?;

    let again = request(&address, ONE, "GET", EMBED_PATH, None, false, "").await?;
    let ticket = ticket_of(&again.body)?;
    let body = form(&ticket, LAST, false);
    let last = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &body,
    )
    .await?;
    let repeat = request(
        &address,
        ONE,
        "POST",
        EMBED_PATH,
        origin.as_deref(),
        false,
        &body,
    )
    .await?;
    let receipt = request(&address, ONE, "GET", &last.location, None, false, "").await?;
    CLOSED.store(false, Ordering::SeqCst);
    check(
        "when the allowance fails after the last submission, it and its repeat stay on a receipt that opens",
        last.status == 303
            && last.location.contains("receipt=")
            && repeat.location == last.location
            && receipt.status == 200
            && receipt.csp.contains("frame-ancestors 'none'"),
    )?;
    check(
        "an origin with a policy delimiter, a trailing slash, surrounding whitespace or port 0 is not an origin",
        [
            "https://a.example,",
            "https://a.example;script-src-elem",
            "https://a.example'",
            "https://a.example/",
            " https://a.example",
            "https://a.example ",
            "https://a.example:0",
        ]
        .iter()
        .all(|raw| Origin::parse(raw).is_none()),
    )?;
    check(
        "an explicit default port parses to the same origin as none",
        Origin::parse("https://a.example:443") == Origin::parse("https://a.example")
            && Origin::parse("https://a.example:8443") != Origin::parse("https://a.example"),
    )?;

    let bad = request(&address, ONE, "GET", BAD_PATH, None, true, "").await?;
    check(
        "a page that names no embed origin is still refused in a frame",
        bad.status == 403,
    )?;
    let bad = request(&address, ONE, "GET", BAD_PATH, None, false, "").await?;
    let ticket = ticket_of(&bad.body)?;
    let posted = request(
        &address,
        ONE,
        "POST",
        BAD_PATH,
        origin.as_deref(),
        false,
        &form(&ticket, "bea@example.test", false),
    )
    .await?;
    check(
        "a thank-you address whose origin was not named stays on the form",
        posted.status == 303
            && posted.location.contains("receipt=")
            && !posted.location.contains("evil.example.test"),
    )?;

    db.get()
        .await?
        .execute(
            "INSERT INTO public_abuse_counts(tenant_id,action,subject,hour,trap) VALUES (1,'allowance_form.embed','contact:1',date_trunc('hour',now()-interval '31 days'),4)",
            &[],
        )
        .await?;
    let removed = public.prune_abuse(db).await?;
    let (old, current): (i64, i64) = {
        let row = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FILTER (WHERE hour<now()-interval '30 days'), count(*) FILTER (WHERE hour>=date_trunc('hour',now())) FROM public_abuse_counts WHERE tenant_id=1 AND action='allowance_form.embed'",
                &[],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    let again = public.prune_abuse(db).await?;
    check(
        "the daily sweep deletes abuse hours older than 30 days and leaves the current hour",
        removed >= 1 && old == 0 && current == 1 && again == 0,
    )?;

    let _ = stop.send(());
    let _ = server.await;
    Ok(std::process::ExitCode::SUCCESS)
}
