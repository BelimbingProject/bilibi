//! Running specimen of the public site's pages and links (`base/public`'s
//! `PUBLIC_PAGES` and `PUBLIC_LINKS`), separate from product routes. Run with
//! a migrated, disposable DATABASE_URL, APP_ORIGIN and BIND_ADDR; no one
//! signs in. The walkthrough fixture's tenants 1 and 2 each get a public site
//! on its own hostname (`one.` and `two.reference.localhost`).
//!
//! A reference mail module owns three token links, as an email Domain would:
//! - `GET /reference/mail/o/{token}`: the open pixel, the same 1×1 GIF for
//!   any token (an unknown one records nothing);
//! - `GET /reference/mail/c/{token}`: the click link, a 302 to the address the
//!   token's message stored, once `Target::parse` accepts it, and only for a
//!   message of the site's own tenant;
//! - `POST /reference/mail/u/{token}`: RFC 8058 one-click unsubscribe, sent by
//!   a mail provider with no `Origin`; 204 for any token whose body says
//!   `List-Unsubscribe=One-Click` (an unknown one changes nothing).
//! - a public page and its POST link at `/reference/form/{token}`, with a
//!   one-request-per-minute sender budget, and a second pair at
//!   `/reference/hourly-form/{token}` whose hourly limit still refuses a
//!   sender after the minute resets.
//!
//! Tokens are held as SHA-256 digests and found by digest, never compared raw.
//! `click-1` stores a valid address, `click-js` a `javascript:` URL and
//! `click-proto` a protocol-relative one: both of those and an unknown token
//! get the same refusal, and so does `click-other`, a message of tenant 2.
//! The owner never sees a query string, so `?to=` on a click link changes
//! nothing. The owner prints one line per action it took.
//!
//! `--sender-admission` proves the route budgets (refusal, sender isolation,
//! minute and hour limits, minute reset), the webhook sender budget shared by
//! an IPv6 /64 with its refusals counted instead of written one by one,
//! hostname resolution (each hostname
//! names its tenant; an unknown hostname and a site that is off answer a bare
//! 404), the cross-tenant refusal and the listener budget through the real
//! HTTP host. `--refusals` adds each wrong
//! shape to the real catalog and prints its refusal; it needs no database.
use bilibi_base::integration::webhooks::{
    Challenge, Delivery, DeliveryError, Verified, Webhook, WebhookFuture, WebhookHandler,
    WebhookService, WEBHOOKS,
};
use bilibi_base::public::{
    Link, LinkFuture, LinkRequest, LinkService, Local, Public, PublicLink, PublicPage, PublicScope,
    Reply, SenderBudget, Target, LOOKUPS_PER_MINUTE, PUBLIC_LINKS, PUBLIC_PAGES, SENDER_PER_MINUTE,
};
use bilibi_database::{Error, Result};
use bilibi_module_registry::{
    contributions::{Catalog, CredentialPath, Method, CREDENTIAL_PATHS},
    Consumer, Contribution, Layer, Module, Provenance, Service,
};
use bilibi_ui::{
    page::{Page, PageBody, PageFuture, PageRequest},
    Header, Html, Page as PageLayout, PageVariant,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MODULE: &str = "extensions/public_reference";
const LINKS: &str = "extensions/public_reference.links";
const PAGES: &str = "extensions/public_reference.pages";
const CHALLENGE_WEBHOOK: &str = "extensions/public_reference.challenge-webhook";
const CHALLENGE_ID: &str = "reference-challenge";
const CHALLENGE_TOKEN: &str = "verify-secret-tenant-1";
const OPEN: &str = "/reference/mail/o/{token}";
const CLICK: &str = "/reference/mail/c/{token}";
const UNSUBSCRIBE: &str = "/reference/mail/u/{token}";
const FORM: &str = "/reference/form/{token}";
const HOURLY_FORM: &str = "/reference/hourly-form/{token}";
/// Mail providers fetch for many readers from few addresses.
const MAIL_BUDGET: SenderBudget = SenderBudget {
    per_minute: 600,
    per_hour: 10_000,
};
const FORM_BUDGET: SenderBudget = SenderBudget {
    per_minute: 1,
    per_hour: 4,
};
const HOUR_BUDGET: SenderBudget = SenderBudget {
    per_minute: 2,
    per_hour: 2,
};

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

/// What each token's message stored: its tenant, the recipient and, for a
/// click link, the address it was written with.
const MESSAGES: [(&str, i64, &str, &str); 6] = [
    ("open-1", 1, "reader@example.test", ""),
    (
        "click-1",
        1,
        "reader@example.test",
        "https://example.com/offer?from=mail",
    ),
    ("click-js", 1, "reader@example.test", "javascript:alert(1)"),
    (
        "click-proto",
        1,
        "reader@example.test",
        "//evil.example/landing",
    ),
    (
        "click-other",
        2,
        "someone@example.test",
        "https://example.com/other-tenant",
    ),
    ("unsubscribe-1", 1, "reader@example.test", ""),
];
type Message = (&'static str, i64, &'static str, &'static str);

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// The owner: links keyed by the digest of their token, so a lookup never
/// compares the secret itself, and found in the site's tenant only.
struct Links {
    by_digest: HashMap<[u8; 32], Message>,
}
impl Links {
    fn new() -> Self {
        Self {
            by_digest: MESSAGES
                .iter()
                .map(|message| (digest(message.0), *message))
                .collect(),
        }
    }
    fn find(&self, scope: &PublicScope, token: &str) -> Option<&Message> {
        self.by_digest
            .get(&digest(token))
            .filter(|message| message.1 == scope.tenant())
    }
}
impl Link<Error> for Links {
    fn answer<'a>(&'a self, request: LinkRequest<'a>) -> LinkFuture<'a, Error> {
        Box::pin(async move {
            let found = self.find(request.scope, request.token());
            match request.operation {
                "open" => {
                    if let Some((id, _, recipient, _)) = found {
                        println!("link: open of {id} by {recipient}");
                    }
                    Ok(Reply::pixel())
                }
                "click" => {
                    let (id, _, _, stored) = found.ok_or(Error::NotFound)?;
                    let target = Target::parse(stored).ok_or(Error::NotFound)?;
                    println!("link: click of {id} to {}", target.as_str());
                    Ok(Reply::Redirect(target))
                }
                "unsubscribe" => {
                    let one_click = form_fields(request.body)
                        .any(|(key, value)| key == "List-Unsubscribe" && value == "One-Click");
                    if !one_click {
                        return Err(Error::Invalid);
                    }
                    if let Some((id, _, recipient, _)) = found {
                        println!("link: {recipient} unsubscribed through {id}");
                    }
                    Ok(Reply::NoContent)
                }
                // Back to the page on this same site, as a form's save does.
                "submit" => Local::parse(&format!("/reference/form/{}?sent=1", request.token()))
                    .map(Reply::SeeOther)
                    .ok_or(Error::NotFound),
                _ => Err(Error::NotFound),
            }
        })
    }
}

struct FormPage;
impl Page<PublicScope, Error> for FormPage {
    fn render<'a>(&'a self, _request: PageRequest<'a, PublicScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let header = Html::render(&Header {
                title: Html::text("Sender admission reference"),
                subtitle: "This disposable page proves the public form boundary.",
                ..Header::default()
            })
            .map_err(|_| Error::Internal)?;
            let html = Html::render(&PageLayout {
                id: "sender-admission-reference",
                variant: PageVariant::Form,
                body: header,
                ..PageLayout::default()
            })
            .map_err(|_| Error::Internal)?
            .to_string();
            Ok(PageBody {
                html,
                live: false,
                title: None,
            })
        })
    }

    fn title(&self, _operation: &str) -> Option<&'static str> {
        Some("Sender admission reference")
    }
}

/// `key=value` pairs of an urlencoded body (the RFC 8058 body is one pair).
fn form_fields(body: &[u8]) -> impl Iterator<Item = (&str, &str)> {
    std::str::from_utf8(body)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
}

struct ChallengeWebhook;
impl WebhookHandler for ChallengeWebhook {
    fn challenge<'a>(
        &'a self,
        _db: &'a bilibi_database::Db,
        challenge: &'a Challenge<'a>,
    ) -> WebhookFuture<'a, String> {
        Box::pin(async move {
            if challenge.tenant != Some(1)
                || challenge.query_param("hub.mode") != Some("subscribe")
                || challenge.query_param("hub.verify_token") != Some(CHALLENGE_TOKEN)
            {
                return Err(DeliveryError::Refused);
            }
            let token = challenge
                .query_param("hub.challenge")
                .ok_or(DeliveryError::Refused)?;
            Ok(token.to_owned())
        })
    }
    fn verify<'a>(
        &'a self,
        _db: &'a bilibi_database::Db,
        _delivery: &'a Delivery<'a>,
        _tenant: i64,
    ) -> WebhookFuture<'a, Verified> {
        Box::pin(async { Err(DeliveryError::Refused) })
    }
    fn handle<'a>(
        &'a self,
        _db: &'a mut bilibi_database::Db,
        _scope: &'a bilibi_tenancy::Scope,
        _delivery: &'a Delivery<'a>,
        _verified: Verified,
    ) -> WebhookFuture<'a, ()> {
        Box::pin(async { Err(DeliveryError::Refused) })
    }
}

inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/ui", "base/public", "base/integration"],
        migrations: &[],
        services: &[
            Service {
                id: LINKS,
                factory: |_| Ok(Arc::new(LinkService::<Error>(Arc::new(Links::new())))),
            },
            Service {
                id: PAGES,
                factory: |_| Ok(Arc::new(bilibi_ui::page::PageService::<PublicScope, Error>(Arc::new(FormPage)))),
            },
            Service {
                id: CHALLENGE_WEBHOOK,
                factory: |_| Ok(Arc::new(WebhookService(Arc::new(ChallengeWebhook)))),
            },
        ],
    }
}
inventory::submit! { Contribution::new(WEBHOOKS, "public_reference.challenge", provenance!(), &Webhook {
    identifier: CHALLENGE_ID, name: "Reference challenge", service: CHALLENGE_WEBHOOK, receives_deliveries: false,
    default_verified_delivery_limit: None,
}) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "public_reference.open", provenance!(), &CredentialPath { path: OPEN }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "public_reference.click", provenance!(), &CredentialPath { path: CLICK }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "public_reference.unsubscribe", provenance!(), &CredentialPath { path: UNSUBSCRIBE }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "public_reference.form", provenance!(), &CredentialPath { path: FORM }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "public_reference.hourly_form", provenance!(), &CredentialPath { path: HOURLY_FORM }) }
inventory::submit! { Contribution::new(PUBLIC_PAGES, "public_reference.form", provenance!(), &PublicPage {
    path: FORM, service: PAGES, operation: "form", budget: FORM_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_PAGES, "public_reference.hourly_form", provenance!(), &PublicPage {
    path: HOURLY_FORM, service: PAGES, operation: "form", budget: HOUR_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_LINKS, "public_reference.open", provenance!(), &PublicLink {
    method: Method::Get, path: OPEN, service: LINKS, operation: "open", budget: MAIL_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_LINKS, "public_reference.click", provenance!(), &PublicLink {
    method: Method::Get, path: CLICK, service: LINKS, operation: "click", budget: MAIL_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_LINKS, "public_reference.unsubscribe", provenance!(), &PublicLink {
    method: Method::Post, path: UNSUBSCRIBE, service: LINKS, operation: "unsubscribe", budget: MAIL_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_LINKS, "public_reference.form", provenance!(), &PublicLink {
    method: Method::Post, path: FORM, service: LINKS, operation: "submit", budget: FORM_BUDGET,
}) }
inventory::submit! { Contribution::new(PUBLIC_LINKS, "public_reference.hourly_form", provenance!(), &PublicLink {
    method: Method::Post, path: HOURLY_FORM, service: LINKS, operation: "submit", budget: HOUR_BUDGET,
}) }

/// Wrong shapes, each added alone to the real catalog.
macro_rules! link {
    ($name:ident, $method:expr, $path:expr, $budget:expr) => {
        static $name: Contribution = Contribution::new(
            PUBLIC_LINKS,
            concat!("public_reference.", stringify!($name)),
            provenance!(),
            &PublicLink {
                method: $method,
                path: $path,
                service: LINKS,
                operation: "open",
                budget: $budget,
            },
        );
    };
}
link!(
    NO_TOKEN,
    Method::Post,
    "/reference/mail/everyone",
    MAIL_BUDGET
);
link!(WRONG_METHOD, Method::Delete, UNSUBSCRIBE, MAIL_BUDGET);
link!(PORTAL, Method::Get, "/portal/mail/{token}", MAIL_BUDGET);
link!(
    NO_BUDGET,
    Method::Get,
    "/reference/mail/free/{token}",
    SenderBudget {
        per_minute: 0,
        per_hour: 0
    }
);
link!(
    MINUTE_OVER_HOUR,
    Method::Get,
    "/reference/mail/odd/{token}",
    SenderBudget {
        per_minute: 10,
        per_hour: 5
    }
);
link!(
    NO_CREDENTIAL,
    Method::Get,
    "/reference/mail/x/{token}",
    MAIL_BUDGET
);
static PORTAL_CREDENTIAL: Contribution = Contribution::new(
    CREDENTIAL_PATHS,
    "public_reference.portal",
    provenance!(),
    &CredentialPath {
        path: "/portal/mail/{token}",
    },
);
static PAGE_WITHOUT_BUDGET: Contribution = Contribution::new(
    PUBLIC_PAGES,
    "public_reference.free_page",
    provenance!(),
    &PublicPage {
        path: "/reference/free",
        service: PAGES,
        operation: "form",
        budget: SenderBudget {
            per_minute: 0,
            per_hour: 10,
        },
    },
);

fn refusals() -> std::process::ExitCode {
    let modules = match bilibi_web::modules() {
        Ok(modules) => modules,
        Err(error) => {
            eprintln!("UNEXPECTED refusal of valid catalog: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let cases: [(&str, &[&Contribution]); 7] = [
        ("link without {token}", &[&NO_TOKEN]),
        ("link with DELETE", &[&WRONG_METHOD]),
        ("link under /portal", &[&PORTAL, &PORTAL_CREDENTIAL]),
        ("link without a budget", &[&NO_BUDGET]),
        (
            "link whose minute limit is above its hour's",
            &[&MINUTE_OVER_HOUR],
        ),
        ("page without a budget", &[&PAGE_WITHOUT_BUDGET]),
        ("link without a credential path", &[&NO_CREDENTIAL]),
    ];
    let mut failed = false;
    for (case, extra) in cases {
        let consumers = inventory::iter::<Consumer>.into_iter().collect();
        let mut contributions: Vec<&Contribution> =
            inventory::iter::<Contribution>.into_iter().collect();
        contributions.extend(extra.iter().copied());
        // Shapes fail discovery; the credential rule fails when the host
        // binds the public site (`Public::declared`).
        let refused = Catalog::build(&modules, consumers, contributions)
            .map_err(|error| error.to_string())
            .and_then(|catalog| {
                Public::declared(&catalog)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            });
        match refused {
            Err(error) => println!("refused {case}: {error}"),
            Ok(()) => {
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

async fn request_to_body(
    address: &str,
    host: &str,
    method: &str,
    path: &str,
    sender: &str,
) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|_| Error::Internal)?;
    // A site's hostname at the listener's own port, as a browser sends it.
    let host = match (host.contains(':'), address.rsplit_once(':')) {
        (false, Some((_, port))) => format!("{host}:{port}"),
        _ => host.to_owned(),
    };
    let body = if method == "POST" {
        "List-Unsubscribe=One-Click"
    } else {
        ""
    };
    let wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: {sender}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(wire.as_bytes())
        .await
        .map_err(|_| Error::Internal)?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .map_err(|_| Error::Internal)?;
    // The status line only: a pixel's body is not text.
    let response = String::from_utf8_lossy(&response);
    let line = response.lines().next().ok_or(Error::Internal)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or(Error::Internal)?;
    let body = response
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    Ok((status, body))
}
/// One request to the public listener at `address`, for the site named by
/// `host`, as `sender` behind the local proxy: its status.
async fn request_to(
    address: &str,
    host: &str,
    method: &str,
    path: &str,
    sender: &str,
) -> Result<u16> {
    request_to_body(address, host, method, path, sender)
        .await
        .map(|(status, _)| status)
}

/// Tenant 1's public site; tenant 2's is [`TWO`].
const ONE: &str = "one.reference.localhost";
const TWO: &str = "two.reference.localhost";
async fn request(address: &str, method: &str, path: &str, sender: &str) -> Result<u16> {
    request_to(address, ONE, method, path, sender).await
}

async fn webhook_request(
    address: &str,
    sender: &str,
    timestamp: i64,
    nonce: &str,
    signature: &str,
    body: &str,
) -> Result<u16> {
    webhook_request_to(address, ONE, sender, timestamp, nonce, signature, body).await
}

async fn webhook_request_to(
    address: &str,
    host: &str,
    sender: &str,
    timestamp: i64,
    nonce: &str,
    signature: &str,
    body: &str,
) -> Result<u16> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|_| Error::Internal)?;
    let port = address.rsplit_once(':').ok_or(Error::Invalid)?.1;
    let wire = format!(
        "POST /webhooks/integration-reference HTTP/1.1\r\nHost: {host}:{port}\r\nX-Forwarded-For: {sender}\r\nX-Bilibi-Timestamp: {timestamp}\r\nX-Bilibi-Nonce: {nonce}\r\nX-Bilibi-Signature: {signature}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(wire.as_bytes())
        .await
        .map_err(|_| Error::Internal)?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .map_err(|_| Error::Internal)?;
    String::from_utf8_lossy(&response)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse().ok())
        .ok_or(Error::Internal)
}

fn expect(label: &str, actual: u16, expected: u16) -> Result<()> {
    if actual != expected {
        eprintln!("{label}: expected {expected}, got {actual}");
        return Err(Error::Internal);
    }
    println!("{label}: {actual}");
    Ok(())
}

fn second_now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Internal)?
        .as_secs())
}

/// What the tenant's Public site page and `base.public.callback.list` read:
/// whether the address was checked, whether a message arrived, and the reason
/// of a refusal newer than the success it follows.
async fn expect_callback(
    db: &bilibi_database::Db,
    tenant: i64,
    identifier: &str,
    expected: (bool, bool, Option<&str>),
    what: &str,
) -> Result<()> {
    let row = db
        .get()
        .await?
        .query_opt(
            "SELECT checked_at IS NOT NULL,received_at IS NOT NULL,CASE WHEN refused_at>COALESCE(CASE refusal WHEN 'check' THEN checked_at ELSE received_at END,'-infinity') THEN refusal END FROM base_integration_callback_status WHERE tenant_id=$1 AND identifier=$2",
            &[&tenant, &identifier],
        )
        .await?;
    let found = row
        .as_ref()
        .map(|row| (row.get(0), row.get(1), row.get::<_, Option<&str>>(2)));
    if found != Some(expected) {
        eprintln!("callback {identifier} of tenant {tenant}: expected {expected:?}, got {found:?}");
        return Err(Error::Internal);
    }
    println!("tenant {tenant}'s callback {identifier} shows {what}");
    Ok(())
}

/// The tenant's API exchanges at one callback address, as (operation, status,
/// error, count). Every row names that address alone, with no query, person,
/// header or body.
async fn expect_exchanges(
    db: &bilibi_database::Db,
    tenant: i64,
    identifier: &str,
    expected: &[(&str, i16, Option<&str>, i64)],
    what: &str,
) -> Result<()> {
    let rows = db
        .get()
        .await?
        .query(
            "SELECT operation,response_status,error_class,count(*),bool_and(endpoint='/webhooks/'||$2::text AND method=CASE operation WHEN 'webhook.check' THEN 'GET' ELSE 'POST' END AND user_id IS NULL AND num_nonnulls(request_headers,request_body,response_headers,response_body)=0) FROM base_integration_exchanges WHERE tenant_id=$1 AND direction='incoming' AND path='/webhooks/'||$2::text GROUP BY 1,2,3 ORDER BY 1,2,3",
            &[&tenant, &identifier],
        )
        .await?;
    let found: Vec<(&str, i16, Option<&str>, i64)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    if found != expected || !rows.iter().all(|row| row.get::<_, bool>(4)) {
        eprintln!(
            "exchanges at {identifier} of tenant {tenant}: expected {expected:?}, got {found:?}"
        );
        return Err(Error::Internal);
    }
    println!("tenant {tenant}'s exchanges at {identifier} hold {what}");
    Ok(())
}

async fn sender_admission() -> Result<std::process::ExitCode> {
    let webhook_secret = std::env::var(bilibi_base::integration::reference_webhook::SECRET_ENV)
        .map_err(|_| Error::Invalid)?;
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let origin = std::env::var("APP_ORIGIN").map_err(|_| Error::Invalid)?;
    let parsed = url::Url::parse(&origin).map_err(|_| Error::Invalid)?;
    let address = format!(
        "{}:{}",
        parsed.host_str().ok_or(Error::Invalid)?,
        parsed.port_or_known_default().ok_or(Error::Invalid)?
    );
    // Two workspaces (the walkthrough fixture's tenants 1 and 2), each with
    // a public site on its own hostname; the hostname alone names the tenant.
    bilibi_walkthrough_fixture::install(db).await?;
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('webhooks.window_ms',0,'global',0,'30000'::jsonb,false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[],
            )
            .await?;
    }
    let app = bilibi_web::App::new(&pool, &origin)?;
    let public = app.services.get::<Public>(bilibi_base::public::SERVICE)?;
    for (tenant, host) in [(1, ONE), (2, TWO)] {
        public
            .bind_hostname(db, &app.mutations, tenant, host, true)
            .await?
            .map_err(|_| Error::Invalid)?;
    }
    let app = app.at_public_site(&origin);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|_| Error::Internal)?;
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

    db.release();
    let webhook_body = r#"{"from":"+60123456789","text":"private message"}"#;
    let burst_timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    for delivery in 0..500_u16 {
        let burst_nonce = format!("status-{burst_timestamp}-{delivery}");
        let burst_signature = bilibi_base::integration::reference_webhook::sign(
            webhook_secret.as_bytes(),
            1,
            burst_timestamp,
            &burst_nonce,
            webhook_body.as_bytes(),
        );
        let sender = format!("198.18.{}.{}", delivery / 256, delivery % 256);
        let status = webhook_request(
            &address,
            &sender,
            burst_timestamp,
            &burst_nonce,
            &burst_signature,
            webhook_body,
        )
        .await?;
        if status != 202 {
            eprintln!(
                "declared 500-delivery burst: delivery {delivery} expected 202, got {status}"
            );
            return Err(Error::Internal);
        }
    }
    println!("declared verified-delivery default admitted a burst of 500: 202");
    let overflow_nonce = format!("status-{burst_timestamp}-overflow");
    let overflow_signature = bilibi_base::integration::reference_webhook::sign(
        webhook_secret.as_bytes(),
        1,
        burst_timestamp,
        &overflow_nonce,
        webhook_body.as_bytes(),
    );
    expect(
        "declared verified-delivery default stops at 500",
        webhook_request(
            &address,
            "198.18.2.1",
            burst_timestamp,
            &overflow_nonce,
            &overflow_signature,
            webhook_body,
        )
        .await?,
        503,
    )?;
    tokio::time::sleep(Duration::from_secs(31)).await;
    let timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    let nonce = format!("verified-{timestamp}");
    let signature = bilibi_base::integration::reference_webhook::sign(
        webhook_secret.as_bytes(),
        1,
        timestamp,
        &nonce,
        webhook_body.as_bytes(),
    );
    expect(
        "verified webhook writes synchronously",
        webhook_request(
            &address,
            "198.51.100.2",
            timestamp,
            &nonce,
            &signature,
            webhook_body,
        )
        .await?,
        202,
    )?;
    let refused_nonce = format!("unverified-{timestamp}");
    expect(
        "bad signature cannot write",
        webhook_request(
            &address,
            "198.51.100.3",
            timestamp,
            &refused_nonce,
            &"0".repeat(64),
            webhook_body,
        )
        .await?,
        403,
    )?;
    expect(
        "verified repeat is refused without a second write",
        webhook_request(
            &address,
            "198.51.100.4",
            timestamp,
            &nonce,
            &signature,
            webhook_body,
        )
        .await?,
        403,
    )?;
    {
        let client = db.get().await?;
        let receipt = client
            .query_one(
                "SELECT count(*),bool_and(signed_at IS NULL AND body_bytes IS NULL AND body_sha256 IS NULL) FROM base_integration_reference_webhook WHERE tenant_id=1 AND nonce=$1",
                &[&nonce],
            )
            .await?;
        let receipts: i64 = receipt.get(0);
        let payload_free: Option<bool> = receipt.get(1);
        if receipts != 1 || payload_free != Some(true) {
            return Err(Error::Internal);
        }
        println!("verified webhook kept one payload-free repeat receipt");
        let unverified: i64 = client
            .query_one(
                "SELECT count(*) FROM base_integration_reference_webhook WHERE tenant_id=1 AND nonce=$1",
                &[&refused_nonce],
            )
            .await?
            .get(0);
        if unverified != 0 {
            return Err(Error::Internal);
        }
        println!("unverified webhook kept no receipt");
        let attributed: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND actor_type='system' AND system_principal='integration-reference' AND auditable_type='base/integration.reference-webhook' AND new_values='{\"received\":true}'::jsonb",
                &[],
            )
            .await?
            .get(0);
        if attributed != 501 {
            return Err(Error::Internal);
        }
        println!("webhook mutation attributed to its declared receiving principal");
    }
    expect_callback(
        db,
        1,
        "integration-reference",
        (false, true, Some("signature")),
        "the accepted message and the later bad signature",
    )
    .await?;
    expect_exchanges(
        db,
        1,
        "integration-reference",
        &[
            ("webhook.delivery", 202, None, 501),
            ("webhook.delivery", 403, Some("handler_refused"), 1),
        ],
        "each proven delivery, and neither the bad signature nor the one over the limit",
    )
    .await?;
    let audit_failure_timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    let audit_failure_nonce = format!("audit-failure-{audit_failure_timestamp}");
    let audit_failure_signature = bilibi_base::integration::reference_webhook::sign(
        webhook_secret.as_bytes(),
        1,
        audit_failure_timestamp,
        &audit_failure_nonce,
        webhook_body.as_bytes(),
    );
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "CREATE FUNCTION walkthrough_refuse_webhook_action() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.event='webhook.delivery' THEN RAISE EXCEPTION 'walkthrough: host webhook action unavailable'; END IF; RETURN NEW; END $$; CREATE TRIGGER walkthrough_refuse_webhook_action BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION walkthrough_refuse_webhook_action();",
            )
            .await?;
    }
    db.release();
    expect(
        "owner commit remains accepted when the later host action audit fails",
        webhook_request(
            &address,
            "198.51.100.5",
            audit_failure_timestamp,
            &audit_failure_nonce,
            &audit_failure_signature,
            webhook_body,
        )
        .await?,
        202,
    )?;
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "DROP TRIGGER walkthrough_refuse_webhook_action ON base_audit_actions; DROP FUNCTION walkthrough_refuse_webhook_action();",
            )
            .await?;
        let committed: i64 = client
            .query_one(
                "SELECT count(*) FROM base_integration_reference_webhook WHERE tenant_id=1 AND nonce=$1",
                &[&audit_failure_nonce],
            )
            .await?
            .get(0);
        if committed != 1 {
            return Err(Error::Internal);
        }
        println!("accepted response retained the committed owner receipt");
    }
    let unlogged_timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    let unlogged_nonce = format!("unlogged-{unlogged_timestamp}");
    let unlogged_signature = bilibi_base::integration::reference_webhook::sign(
        webhook_secret.as_bytes(),
        1,
        unlogged_timestamp,
        &unlogged_nonce,
        webhook_body.as_bytes(),
    );
    db.get()
        .await?
        .batch_execute(
            "CREATE FUNCTION walkthrough_refuse_exchange() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'walkthrough: exchange log unavailable'; END $$; CREATE TRIGGER walkthrough_refuse_exchange BEFORE INSERT ON base_integration_exchanges FOR EACH ROW EXECUTE FUNCTION walkthrough_refuse_exchange();",
        )
        .await?;
    db.release();
    expect(
        "a delivery whose exchange cannot be written is answered as usual",
        webhook_request(
            &address,
            "198.51.100.6",
            unlogged_timestamp,
            &unlogged_nonce,
            &unlogged_signature,
            webhook_body,
        )
        .await?,
        202,
    )?;
    db.get()
        .await?
        .batch_execute(
            "DROP TRIGGER walkthrough_refuse_exchange ON base_integration_exchanges; DROP FUNCTION walkthrough_refuse_exchange();",
        )
        .await?;
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('webhooks.rate_limit',0,'global',0,'1'::jsonb,false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[],
            )
            .await?;
    }
    db.release();
    tokio::time::sleep(Duration::from_secs(31)).await;
    let override_timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    let mismatch_nonce = format!("operator-limit-{override_timestamp}-0");
    let mismatch_signature = bilibi_base::integration::reference_webhook::sign(
        webhook_secret.as_bytes(),
        1,
        override_timestamp,
        &mismatch_nonce,
        webhook_body.as_bytes(),
    );
    expect(
        "tenant-mismatched proof is refused before verified admission",
        webhook_request_to(
            &address,
            TWO,
            "198.19.0.1",
            override_timestamp,
            &mismatch_nonce,
            &mismatch_signature,
            webhook_body,
        )
        .await?,
        403,
    )?;
    for (delivery, expected) in [(0_u8, 202_u16), (1, 503)] {
        let override_nonce = format!("operator-limit-{override_timestamp}-{delivery}");
        let override_signature = bilibi_base::integration::reference_webhook::sign(
            webhook_secret.as_bytes(),
            2,
            override_timestamp,
            &override_nonce,
            webhook_body.as_bytes(),
        );
        expect(
            if delivery == 0 {
                "operator limit overrides receiver default: first delivery"
            } else {
                "operator limit overrides receiver default: second delivery"
            },
            webhook_request_to(
                &address,
                TWO,
                &format!("198.19.0.{}", delivery + 1),
                override_timestamp,
                &override_nonce,
                &override_signature,
                webhook_body,
            )
            .await?,
            expected,
        )?;
    }
    // Attempts that prove nothing: every address in one IPv6 /64 spends one
    // sender budget, and the lot is counted, never a row each.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('webhooks.sender_rate_limit',0,'global',0,'3'::jsonb,false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[],
            )
            .await?;
    }
    db.release();
    tokio::time::sleep(Duration::from_secs(31)).await;
    let audit_from: i64 = db
        .get()
        .await?
        .query_one("SELECT coalesce(max(id),0) FROM base_audit_actions", &[])
        .await?
        .get(0);
    db.release();
    let unproven_timestamp = i64::try_from(second_now()?).map_err(|_| Error::Internal)?;
    for (n, expected) in [(1_u8, 403_u16), (2, 403), (3, 403), (4, 503), (5, 503)] {
        expect(
            &format!("bad signature {n} of 5, each from a fresh address in one IPv6 /64"),
            webhook_request(
                &address,
                &format!("2001:db8:7::{n:x}"),
                unproven_timestamp,
                &format!("unproven-{unproven_timestamp}-{n}"),
                &"0".repeat(64),
                webhook_body,
            )
            .await?,
            expected,
        )?;
    }
    let unproven_rows = "SELECT payload->>'reason',(payload->>'count')::bigint FROM base_audit_actions WHERE id>$1 AND event='webhook.delivery' ORDER BY 1";
    {
        let client = db.get().await?;
        if !client
            .query(unproven_rows, &[&audit_from])
            .await?
            .is_empty()
        {
            eprintln!("an attempt that proved nothing wrote its own audit row");
            return Err(Error::Internal);
        }
        println!("five attempts that proved nothing wrote no audit row of their own");
        expect_exchanges(
            db,
            1,
            "integration-reference",
            &[
                ("webhook.delivery", 202, None, 502),
                ("webhook.delivery", 403, Some("handler_refused"), 1),
            ],
            "nothing for the five that proved nothing",
        )
        .await?;
        expect_exchanges(
            db,
            2,
            "integration-reference",
            &[("webhook.delivery", 202, None, 1)],
            "its own delivery only",
        )
        .await?;
        client
            .execute(
                "DELETE FROM base_settings WHERE key='webhooks.sender_rate_limit' AND tenant_id=0 AND scope_type='global' AND scope_id=0",
                &[],
            )
            .await?;
    }
    db.release();
    tokio::time::sleep(Duration::from_secs(31)).await;
    {
        let client = db.get().await?;
        let counted: Vec<(String, Option<i64>)> = client
            .query(unproven_rows, &[&audit_from])
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        if counted
            != [
                ("rate_limited".to_owned(), Some(2)),
                ("verification_refused".to_owned(), Some(3)),
            ]
        {
            eprintln!("refusals counted when the window closed: {counted:?}");
            return Err(Error::Internal);
        }
        println!("the window closed with two counted rows: 3 refused verifications, 2 over the sender budget");
    }
    db.release();
    let second_in_hour = second_now()? % 3600;
    let second = second_in_hour % 60;
    if second_in_hour > 58 * 60 + 50 {
        tokio::time::sleep(Duration::from_secs(3601 - second_in_hour)).await;
    } else if second > 50 {
        tokio::time::sleep(Duration::from_secs(61 - second)).await;
    }

    let sender = "198.51.100.10";
    expect(
        "GET page: first sender admitted",
        request(&address, "GET", "/reference/form/form-1", sender).await?,
        200,
    )?;
    expect(
        "GET page: first sender refused past its budget",
        request(&address, "GET", "/reference/form/form-1", sender).await?,
        429,
    )?;
    expect(
        "GET page: second sender admitted",
        request(&address, "GET", "/reference/form/form-1", "198.51.100.11").await?,
        200,
    )?;
    expect(
        "POST link: first sender admitted, sent back to the page (303)",
        request(&address, "POST", "/reference/form/form-1", sender).await?,
        303,
    )?;
    expect(
        "POST link: first sender refused past its budget",
        request(&address, "POST", "/reference/form/form-1", sender).await?,
        429,
    )?;
    expect(
        "POST link: second sender admitted",
        request(&address, "POST", "/reference/form/form-1", "198.51.100.11").await?,
        303,
    )?;
    for (method, admitted) in [("GET", 200), ("POST", 303)] {
        for n in ["first", "second"] {
            expect(
                &format!("{method} hourly pair: {n} request admitted"),
                request(&address, method, "/reference/hourly-form/form-1", sender).await?,
                admitted,
            )?;
        }
        expect(
            &format!("{method} hourly pair: refused past its budget"),
            request(&address, method, "/reference/hourly-form/form-1", sender).await?,
            429,
        )?;
    }

    // The hostname names the tenant, and a tenant's link answers only on
    // that tenant's site.
    let reader = "198.51.100.20";
    expect(
        "click of tenant 1's message on tenant 1's hostname",
        request(&address, "GET", "/reference/mail/c/click-1", reader).await?,
        302,
    )?;
    expect(
        "click of tenant 2's message on tenant 1's hostname: refused like an unknown token",
        request(&address, "GET", "/reference/mail/c/click-other", reader).await?,
        404,
    )?;
    expect(
        "click of tenant 2's message on tenant 2's hostname",
        request_to(
            &address,
            TWO,
            "GET",
            "/reference/mail/c/click-other",
            reader,
        )
        .await?,
        302,
    )?;
    expect(
        "click of tenant 1's message on tenant 2's hostname: refused",
        request_to(&address, TWO, "GET", "/reference/mail/c/click-1", reader).await?,
        404,
    )?;
    expect(
        "a hostname no site has: a bare 404 for every path",
        request_to(
            &address,
            "nobody.reference.localhost",
            "GET",
            "/favicon.svg",
            reader,
        )
        .await?,
        404,
    )?;
    expect(
        "the listener's own address as the hostname: a bare 404",
        request_to(&address, &address, "GET", "/favicon.svg", reader).await?,
        404,
    )?;
    expect(
        "click of an unknown token",
        request(&address, "GET", "/reference/mail/c/nothing", reader).await?,
        404,
    )?;
    expect(
        "click whose stored address is javascript:",
        request(&address, "GET", "/reference/mail/c/click-js", reader).await?,
        404,
    )?;

    tokio::time::sleep(Duration::from_secs(61 - second_now()? % 60)).await;
    for (method, admitted) in [("GET", 200), ("POST", 303)] {
        expect(
            &format!("{method} form pair: admitted after the minute reset"),
            request(&address, method, "/reference/form/form-1", sender).await?,
            admitted,
        )?;
        expect(
            &format!("{method} hourly pair: still refused by its hour after the minute reset"),
            request(&address, method, "/reference/hourly-form/form-1", sender).await?,
            429,
        )?;
    }

    // Webhook GET challenge verification: tenant-scoped, exact challenge echo,
    // duplicate/wrong parameters and POST-only handlers refused with 403.
    let (status, body) = request_to_body(
        &address,
        ONE,
        "GET",
        &format!("/webhooks/{CHALLENGE_ID}?hub.mode=subscribe&hub.verify_token={CHALLENGE_TOKEN}&hub.challenge=987654"),
        reader,
    )
    .await?;
    if status != 200 || body != "987654" {
        eprintln!("webhook challenge on tenant 1: expected 200 '987654', got {status} '{body}'");
        return Err(Error::Internal);
    }
    println!("webhook challenge on tenant 1: 200");
    expect_callback(
        db,
        1,
        CHALLENGE_ID,
        (true, false, None),
        "the provider's check of the address",
    )
    .await?;
    expect(
        "webhook address opened in a browser refused",
        request(
            &address,
            "GET",
            &format!("/webhooks/{CHALLENGE_ID}"),
            reader,
        )
        .await?,
        403,
    )?;
    expect_callback(
        db,
        1,
        CHALLENGE_ID,
        (true, false, None),
        "no refusal for an address only opened in a browser",
    )
    .await?;
    expect(
        "webhook challenge with wrong verify_token refused",
        request(
            &address,
            "GET",
            &format!("/webhooks/{CHALLENGE_ID}?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=987654"),
            reader,
        )
        .await?,
        403,
    )?;
    expect(
        "webhook challenge with duplicate verify_token refused",
        request(
            &address,
            "GET",
            &format!("/webhooks/{CHALLENGE_ID}?hub.mode=subscribe&hub.verify_token={CHALLENGE_TOKEN}&hub.verify_token=other&hub.challenge=987654"),
            reader,
        )
        .await?,
        403,
    )?;
    expect(
        "webhook challenge for tenant 1 refused on tenant 2's hostname",
        request_to(
            &address,
            TWO,
            "GET",
            &format!("/webhooks/{CHALLENGE_ID}?hub.mode=subscribe&hub.verify_token={CHALLENGE_TOKEN}&hub.challenge=987654"),
            reader,
        )
        .await?,
        403,
    )?;
    expect_callback(
        db,
        1,
        CHALLENGE_ID,
        (true, false, Some("check")),
        "the wrong verify token",
    )
    .await?;
    expect_callback(
        db,
        2,
        CHALLENGE_ID,
        (false, false, Some("check")),
        "only its own refused check",
    )
    .await?;
    expect_exchanges(
        db,
        1,
        CHALLENGE_ID,
        &[("webhook.check", 200, None, 1)],
        "the accepted check, not the refused ones",
    )
    .await?;
    expect_exchanges(db, 2, CHALLENGE_ID, &[], "nothing").await?;
    expect(
        "webhook challenge on POST-only handler refused",
        request(
            &address,
            "GET",
            "/webhooks/integration-reference?hub.mode=subscribe&hub.verify_token=x&hub.challenge=1",
            reader,
        )
        .await?,
        403,
    )?;
    expect(
        "webhook HEAD to challenge route refused",
        request(
            &address,
            "HEAD",
            &format!("/webhooks/{CHALLENGE_ID}?hub.mode=subscribe&hub.verify_token={CHALLENGE_TOKEN}&hub.challenge=987654"),
            reader,
        )
        .await?,
        403,
    )?;

    // A site that is off answers nothing at all, like an unknown hostname.
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE public_sites SET enabled=false WHERE tenant_id=2",
                &[],
            )
            .await?;
    }
    db.release();
    // A hostname's answer is reused for a few seconds.
    tokio::time::sleep(Duration::from_secs(6)).await;
    expect(
        "tenant 2's site switched off: its hostname answers 404",
        request_to(&address, TWO, "GET", "/favicon.svg", reader).await?,
        404,
    )?;
    expect(
        "tenant 1's site still answers",
        request(&address, "GET", "/favicon.svg", reader).await?,
        200,
    )?;

    // The listener budget counts every request of one sender to the whole
    // site, assets included, before any route's own budget.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,'3'::jsonb,false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[&SENDER_PER_MINUTE],
            )
            .await?;
    }
    db.release();
    // A reading of the setting is reused for a few seconds.
    tokio::time::sleep(Duration::from_secs(6)).await;
    if second_now()? % 60 > 50 {
        tokio::time::sleep(Duration::from_secs(61 - second_now()? % 60)).await;
    }
    let flood = "203.0.113.7";
    for path in [
        "/favicon.svg",
        "/reference/mail/o/open-1",
        "/reference/mail/o/open-1",
    ] {
        expect(
            &format!("listener budget of 3: {path} admitted"),
            request(&address, "GET", path, flood).await?,
            200,
        )?;
    }
    expect(
        "listener budget of 3: a fourth request, to a link with room in its own budget, refused",
        request(&address, "GET", "/reference/mail/o/open-1", flood).await?,
        429,
    )?;
    expect(
        "listener budget of 3: another sender admitted",
        request(&address, "GET", "/reference/mail/o/open-1", "203.0.113.8").await?,
        200,
    )?;

    // A registered signed webhook is a machine with its own limits
    // (`base/integration`): past the visitor's listener budget every delivery
    // still reaches the webhook boundary, which answers with its own refusal
    // (403 for no signature here, 503 past its own rate limit), never the
    // listener's 429; any other path under /webhooks/ is counted like a
    // visitor's.
    expect(
        "listener budget spent: a path under /webhooks/ that is no webhook is refused",
        request(&address, "POST", "/webhooks/no-such-hook", flood).await?,
        429,
    )?;
    for n in 1..=5 {
        expect(
            &format!("listener budget spent: delivery {n} to the registered webhook reaches its boundary"),
            request(&address, "POST", "/webhooks/integration-reference", flood).await?,
            403,
        )?;
    }

    // Made-up hostnames: each one the server has not read in the last few
    // seconds costs its sender one database lookup, on any path, before any
    // other count; past the lookup budget the answer is 429 without a
    // lookup. With a lookup budget of 5 a minute, a sender rotating fake
    // hostnames on /webhooks/x gets five 404s (five lookups), then 429 for
    // every new name, while another sender's lookup still answers.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,'5'::jsonb,false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
                &[&LOOKUPS_PER_MINUTE],
            )
            .await?;
    }
    db.release();
    tokio::time::sleep(Duration::from_secs(6)).await;
    if second_now()? % 60 > 45 {
        tokio::time::sleep(Duration::from_secs(61 - second_now()? % 60)).await;
    }
    let rotating = "203.0.113.60";
    for n in 0..5 {
        expect(
            &format!("lookup budget of 5: made-up hostname {n} on /webhooks/x looked up, 404"),
            request_to(
                &address,
                &format!("fake-{n}.example"),
                "POST",
                "/webhooks/x",
                rotating,
            )
            .await?,
            404,
        )?;
    }
    for n in 5..25 {
        expect(
            &format!(
                "lookup budget of 5: made-up hostname {n} on /webhooks/x refused without a lookup"
            ),
            request_to(
                &address,
                &format!("fake-{n}.example"),
                "POST",
                "/webhooks/x",
                rotating,
            )
            .await?,
            429,
        )?;
    }
    expect(
        "lookup budget of 5: another sender's made-up hostname is still looked up",
        request_to(
            &address,
            "fake-99.example",
            "POST",
            "/webhooks/x",
            "203.0.113.61",
        )
        .await?,
        404,
    )?;
    expect(
        "another sender reads tenant 1's hostname",
        request_to(&address, ONE, "GET", "/favicon.svg", "203.0.113.63").await?,
        200,
    )?;
    expect(
        "lookup budget spent: a hostname read in the last few seconds still answers without a lookup",
        request_to(&address, ONE, "GET", "/favicon.svg", rotating).await?,
        200,
    )?;
    expect(
        "a Host whose port is not a number names nothing",
        request_to(
            &address,
            &format!("{ONE}:garbage"),
            "GET",
            "/favicon.svg",
            "203.0.113.62",
        )
        .await?,
        404,
    )?;

    let _ = stop.send(());
    server
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    Ok(std::process::ExitCode::SUCCESS)
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    if std::env::args().any(|arg| arg == "--refusals") {
        return Ok(refusals());
    }
    if std::env::args().any(|arg| arg == "--sender-admission") {
        return sender_admission().await;
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let _db = &mut unit;
    let origin = std::env::var("APP_ORIGIN").map_err(|_| Error::Invalid)?;
    let bind = std::env::var("BIND_ADDR").map_err(|_| Error::Invalid)?;
    // Bind a hostname to a tenant's site first (`bilibi-web public-hostname`).
    let app = bilibi_web::App::new(&pool, &origin)?.at_public_site(&origin);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|_| Error::Internal)?;
    println!("Public site reference listening at {origin}");
    axum::serve(
        listener,
        bilibi_web::public_router(app)
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .map_err(|_| Error::Internal)?;
    Ok(std::process::ExitCode::SUCCESS)
}
