//! End-to-end proof of portal pre-route onboarding gates (issue #1030):
//! deterministic ordering, safe `return` parameter validation, exempt routes
//! (sign-out, credential recovery, 2FA, and the gate's own route), live socket
//! reload redirection, boot validation refusals, and zero execution on staff
//! routes.
use bilibi_authz::{CapabilityDefinition, VocabularyContribution, VOCABULARY};
use bilibi_base::session::session_id;
use bilibi_database::{Change, Db, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, Catalog, Consumer, Contribution, CredentialPath, Download, Method, Route,
        CREDENTIAL_PATHS, DOWNLOADS, ROUTES,
    },
    Layer, Module, Provenance, Service, Services,
};
use bilibi_portal::{
    portal_gates, safe_portal_return, with_portal_return, GateFuture, PortalGate, PortalGateCheck,
    PORTAL_ACCOUNT, PORTAL_GATES,
};
use bilibi_step_up::{Challenge, FactorAccount, Lifecycle, Provider, Purpose, Spent, StepUp};
use bilibi_tenancy::{PortalScope, ProofClient, ProofFuture, Scope};
use bilibi_ui::{
    download::{
        Download as FileDownload, DownloadFuture, DownloadRequest, DownloadService, FileBody,
    },
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PageService,
    },
    Card, Header, Html,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    future::IntoFuture,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/portal_gates_walkthrough";
const CAP: &str = "gates.portal.access";
const PAGES: &str = "extensions/portal_gates_walkthrough.pages";
const FIRST_PATH: &str = "/portal/onboarding-first";
const SECOND_PATH: &str = "/portal/onboarding-first/second";
const PROTECTED_PATH: &str = "/portal/onboarding-first/protected";
const FACTOR_PROMPT: &str = "/portal/security-key/confirm";
const RECHECK_PATH: &str = "/portal/gate-recheck";
const FACTOR_SETUP: &str = "/portal/security-key/setup";
const BEARER_PAGE: &str = "/portal/gate-fixture/{token}";
const BEARER_FILE: &str = "/portal/gate-fixture/{token}/file";
const BROAD_CREDENTIAL_PATH: &str = "/portal/redaction/{token}/{value}";
const LITERAL_CREDENTIAL_PATH: &str = "/portal/redaction/fixed/{token}";
const PROTECTED_FILE: &str = "/portal/onboarding-first/file";
const FILES: &str = "extensions/portal_gates_walkthrough.files";
const STEP_UP: &str = "extensions.portal_gates_walkthrough.protected.read";
const PROTECTED: Access = Access::StepUp {
    operation: STEP_UP,
    inner: &Access::Portal(PORTAL_ACCOUNT),
};

bilibi_step_up::declare!(
    "extensions/portal_gates_walkthrough",
    bilibi_step_up::Operation::new(STEP_UP, "Read protected onboarding walkthrough material")
        .always()
);
const STAFF_COOKIE: &str = "__Host-bilibi_session";
const CUSTOMER_COOKIE: &str = "__Host-bilibi_customer";

static FIRST_REQUIRED: AtomicBool = AtomicBool::new(true);
static GATE_READ_FAILS: AtomicBool = AtomicBool::new(false);
static SECOND_REQUIRED: AtomicBool = AtomicBool::new(true);
static CHECK_CALLS: AtomicUsize = AtomicUsize::new(0);
static FACTOR_LOOKUP_FAILS: AtomicBool = AtomicBool::new(false);

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

struct FlagGate(&'static AtomicBool);
impl PortalGateCheck for FlagGate {
    fn required<'a>(
        &'a self,
        _db: &'a Db,
        _services: &'a Services,
        _portal: &'a PortalScope,
    ) -> GateFuture<'a> {
        CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
        let needed = self.0.load(Ordering::SeqCst);
        Box::pin(async move {
            if GATE_READ_FAILS.load(Ordering::SeqCst) {
                return Err(Error::Internal);
            }
            Ok(needed)
        })
    }
}

static FIRST_GATE_CHECK: FlagGate = FlagGate(&FIRST_REQUIRED);
static SECOND_GATE_CHECK: FlagGate = FlagGate(&SECOND_REQUIRED);

struct FixtureFactor;

impl Provider for FixtureFactor {
    fn portal_routes(&self) -> &'static [&'static str] {
        &[FACTOR_PROMPT, FACTOR_SETUP]
    }

    fn available<'a>(&'a self, _: &'a dyn ProofClient, _: FactorAccount) -> ProofFuture<'a, bool> {
        Box::pin(async {
            if FACTOR_LOOKUP_FAILS.load(Ordering::SeqCst) {
                Err(Error::Internal)
            } else {
                Ok(true)
            }
        })
    }

    fn enrolled<'a>(&'a self, _: &'a dyn ProofClient, _: FactorAccount) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn start<'a>(&'a self, _: &'a Scope, _: Purpose<'a>) -> ProofFuture<'a, Challenge> {
        Box::pin(async { Err(Error::Forbidden) })
    }

    fn spend<'a>(&'a self, _: &'a Scope, _: &'a str, _: Purpose<'a>) -> ProofFuture<'a, Spent> {
        Box::pin(async { Ok(Spent::Rejected) })
    }

    fn prompt<'a>(&'a self, _: &'a Scope, _: &'a str) -> ProofFuture<'a, String> {
        Box::pin(async { Ok(FACTOR_PROMPT.to_owned()) })
    }

    fn setup<'a>(&'a self, _: &'a Scope, _: &'a str) -> ProofFuture<'a, String> {
        Box::pin(async { Ok(FACTOR_SETUP.to_owned()) })
    }

    fn lifecycle<'a>(
        &'a self,
        _: &'a tokio_postgres::Transaction<'_>,
        _: FactorAccount,
        _: Lifecycle,
    ) -> ProofFuture<'a, Vec<Change>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct GatePages;
impl Page<PortalScope, Error> for GatePages {
    fn mount<'a>(
        &'a self,
        request: PageRequest<'a, PortalScope>,
    ) -> MountFuture<'a, PortalScope, Error> {
        Box::pin(async move {
            Ok(
                (matches!(request.operation, "recheck" | "credential_overlap"))
                    .then(|| Box::new(GatePageState) as Box<dyn LiveState<PortalScope, Error>>),
            )
        })
    }

    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "first" => "Onboarding step 1",
            "second" => "Onboarding step 2",
            _ => "Onboarding",
        })
    }
    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let _portal = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation == "credential_overlap" {
                return Err(Error::Internal);
            }
            let mut body = Html::render(&Header {
                title: Html::text(self.title(request.operation).unwrap_or("Onboarding")),
                subtitle: "Complete this step to continue.",
                ..Header::default()
            })
            .map_err(|_| Error::Internal)?;
            let ret = request
                .query
                .get("return")
                .map(String::as_str)
                .unwrap_or("");
            body.push(
                &Html::render(&Card {
                    id: &format!("gate-{}", request.operation),
                    body: Html::text(&format!("step={} return={}", request.operation, ret)),
                    ..Card::default()
                })
                .map_err(|_| Error::Internal)?,
            );
            Ok(PageBody {
                html: body.as_str().to_owned(),
                live: false,
                title: None,
            })
        })
    }
}

struct GatePageState;

impl LiveState<PortalScope, Error> for GatePageState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if matches!(request.input, LiveInput::Event(_)) {
                FIRST_REQUIRED.store(true, Ordering::SeqCst);
                return Err(Error::StepUpRequired {
                    operation: STEP_UP,
                    reason: "window_expired",
                });
            }
            Ok(LiveBody {
                html: Html::text("Onboarding recheck fixture").as_str().to_owned(),
                ..LiveBody::default()
            })
        })
    }
}

impl FileDownload<PortalScope, Error> for GatePages {
    fn serve<'a>(
        &'a self,
        _request: DownloadRequest<'a, PortalScope>,
    ) -> DownloadFuture<'a, Error> {
        Box::pin(async {
            Ok(FileBody::attachment(
                b"protected".to_vec(),
                "text/plain",
                "protected.txt",
            ))
        })
    }
}

inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/database", "base/authz", "base/ui", "base/tenancy", "base/step_up", "core/portal"],
        migrations: &[],
        services: &[Service {
            id: PAGES,
            factory: |services| {
                services.get::<StepUp>(bilibi_step_up::SERVICE)?.register(
                    bilibi_step_up::Method::new("walkthrough.portal.factor", "Fixture security key"),
                    Arc::new(FixtureFactor),
                )?;
                Ok(Arc::new(PageService::<PortalScope, Error>(Arc::new(GatePages))))
            },
        }, Service {
            id: FILES,
            factory: |_| Ok(Arc::new(DownloadService::<PortalScope, Error>(Arc::new(GatePages)))),
        }],
    }
}
inventory::submit! { Contribution::new(VOCABULARY, "portal_gates.vocab", provenance!(), &VocabularyContribution {
    domains: &["gates"], verbs: &["access"],
    capabilities: &[CapabilityDefinition::portal(CAP)],
    roles: &[],
    system_principals: &[],
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.first", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: FIRST_PATH, service: PAGES, operation: "first",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.second", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: SECOND_PATH, service: PAGES, operation: "second",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.protected", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: PROTECTED_PATH, service: PAGES, operation: "protected",
    access: PROTECTED, framed: false,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "portal_gates.file", provenance!(), &Download {
    path: PROTECTED_FILE, service: FILES, operation: "protected", access: PROTECTED,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.factor_prompt", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: FACTOR_PROMPT, service: PAGES, operation: "factor_prompt",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.factor_setup", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: FACTOR_SETUP, service: PAGES, operation: "factor_setup",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.factor_setup_write", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Post, path: FACTOR_SETUP, service: PAGES, operation: "unrelated_write",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "portal_gates.factor_setup_sibling", provenance!(), &Download {
    path: "/portal/security-key/{report}", service: FILES, operation: "unrelated_download",
    access: Access::Portal(PORTAL_ACCOUNT),
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.recheck", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: RECHECK_PATH, service: PAGES, operation: "recheck",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.bearer_page", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: BEARER_PAGE, service: PAGES, operation: "bearer",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.overlap_broad", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: BROAD_CREDENTIAL_PATH, service: PAGES, operation: "credential_overlap",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_gates.overlap_literal", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: LITERAL_CREDENTIAL_PATH, service: PAGES, operation: "credential_overlap",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "portal_gates.overlap_broad", provenance!(), &CredentialPath { path: BROAD_CREDENTIAL_PATH }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "portal_gates.overlap_literal", provenance!(), &CredentialPath { path: LITERAL_CREDENTIAL_PATH }) }
inventory::submit! { Contribution::new(DOWNLOADS, "portal_gates.bearer_file", provenance!(), &Download {
    path: BEARER_FILE, service: FILES, operation: "bearer", access: Access::Portal(PORTAL_ACCOUNT),
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "portal_gates.case_variant", provenance!(), &Download {
    path: "/portal/SIGN-IN/report", service: FILES, operation: "case_variant",
    access: Access::Portal(PORTAL_ACCOUNT),
}) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "portal_gates.bearer_page", provenance!(), &CredentialPath { path: BEARER_PAGE }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "portal_gates.bearer_file", provenance!(), &CredentialPath { path: BEARER_FILE }) }
// Deliberately submit second (order 20) before first (order 10) to prove
// deterministic ordering by (order, id).
inventory::submit! { Contribution::new(PORTAL_GATES, "portal_gates.second", provenance!(), &PortalGate {
    order: 20, path: SECOND_PATH, check: &SECOND_GATE_CHECK,
}) }
inventory::submit! { Contribution::new(PORTAL_GATES, "portal_gates.first", provenance!(), &PortalGate {
    order: 10, path: FIRST_PATH, check: &FIRST_GATE_CHECK,
}) }

// Invalid gate contributions used only in catalog refusal checks below.
static BAD_OUTSIDE: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.outside",
    provenance!(),
    &PortalGate {
        order: 1,
        path: "/companies",
        check: &FIRST_GATE_CHECK,
    },
);
static BAD_HOME: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.home",
    provenance!(),
    &PortalGate {
        order: 1,
        path: "/portal",
        check: &FIRST_GATE_CHECK,
    },
);
static BAD_HOST: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.host",
    provenance!(),
    &PortalGate {
        order: 1,
        path: "/portal/sign-in",
        check: &FIRST_GATE_CHECK,
    },
);
static BAD_ACCOUNT: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.account",
    provenance!(),
    &PortalGate {
        order: 1,
        path: "/portal/account/two-factor",
        check: &FIRST_GATE_CHECK,
    },
);
static BAD_PARAM: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.param",
    provenance!(),
    &PortalGate {
        order: 1,
        path: "/portal/step/{id}",
        check: &FIRST_GATE_CHECK,
    },
);
static BAD_DUPLICATE: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.duplicate",
    provenance!(),
    &PortalGate {
        order: 5,
        path: FIRST_PATH,
        check: &FIRST_GATE_CHECK,
    },
);
static RESTRICTED_PATH: &str = "/portal/restricted-onboarding";
static RESTRICTED_ROUTE: Contribution = Contribution::new(
    ROUTES,
    "portal_gates.restricted",
    provenance!(),
    &Route {
        company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get,
        path: RESTRICTED_PATH,
        service: PAGES,
        operation: "restricted",
        access: Access::Portal(CAP),
        framed: false,
    },
);
static RESTRICTED_GATE: Contribution = Contribution::new(
    PORTAL_GATES,
    "bad.restricted",
    provenance!(),
    &PortalGate {
        order: 30,
        path: RESTRICTED_PATH,
        check: &FIRST_GATE_CHECK,
    },
);

fn check_catalog_refusals() -> Result<()> {
    let modules = bilibi_web::modules()?;
    let consumers: Vec<&Consumer> = inventory::iter::<Consumer>.into_iter().collect();
    for (label, extra) in [
        ("outside /portal", &BAD_OUTSIDE),
        ("bare /portal", &BAD_HOME),
        ("reserved host path", &BAD_HOST),
        ("account/2FA path", &BAD_ACCOUNT),
        ("parameterized path", &BAD_PARAM),
        ("duplicate path", &BAD_DUPLICATE),
    ] {
        let mut contributions: Vec<&Contribution> =
            inventory::iter::<Contribution>.into_iter().collect();
        contributions.push(extra);
        assert!(
            Catalog::build(&modules, consumers.clone(), contributions).is_err(),
            "expected refusal for {label}"
        );
    }
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.extend([&RESTRICTED_ROUTE, &RESTRICTED_GATE]);
    let catalog = Catalog::build(&modules, consumers, contributions)?;
    assert!(
        matches!(portal_gates(&catalog), Err(error) if error.to_string().contains(PORTAL_ACCOUNT)),
        "a gate must refuse to bind when it requires a nonstandard portal capability"
    );
    println!("ok   boot validation refuses invalid portal gate paths");
    Ok(())
}

fn check_safe_returns() {
    assert_eq!(safe_portal_return("/portal").as_deref(), Some("/portal"));
    assert_eq!(
        safe_portal_return("/portal/documents?related=case:1").as_deref(),
        Some("/portal/documents?related=case:1")
    );
    for bad in [
        "",
        "https://evil.test/portal",
        "//evil.test/portal",
        "/companies",
        "/portal-evil",
        "/portal/../companies",
        "/portal/%2e%2e/companies",
        "/portal/%2f/evil",
        "/portal/%5C/evil",
        "/portal\\evil",
        "/portal#frag",
        "/portal/sign-out",
        "/portal/sign-in",
        "/portal/account/two-factor",
        "/portal/account/two-factor/confirm",
    ] {
        assert!(safe_portal_return(bad).is_none(), "expected None for {bad}");
    }
    assert_eq!(
        with_portal_return(FIRST_PATH, Some("/portal/account")),
        "/portal/onboarding-first?return=%2Fportal%2Faccount"
    );
    assert_eq!(
        with_portal_return(FIRST_PATH, Some("/portal/onboarding-first?from=home")),
        FIRST_PATH,
    );
    assert_eq!(
        with_portal_return(FIRST_PATH, Some(SECOND_PATH)),
        "/portal/onboarding-first?return=%2Fportal%2Fonboarding-first%2Fsecond"
    );
    assert_eq!(
        with_portal_return(FIRST_PATH, Some("/companies")),
        FIRST_PATH
    );
    println!("ok   safe_portal_return validates and rejects unsafe destinations");
}

async fn http_req(
    port: u16,
    host: &str,
    method: &str,
    path: &str,
    cookie: Option<(&str, &str)>,
    body: Option<&str>,
    write: Option<(&str, &str)>,
) -> Result<(u16, Option<String>, String)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| Error::Internal)?;
    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/html\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
    }
    if let Some((origin, csrf)) = write {
        req.push_str(&format!("Origin: {origin}\r\nX-CSRF-Token: {csrf}\r\n"));
    }
    if let Some((name, token)) = cookie {
        req.push_str(&format!("Cookie: {name}={token}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|_| Error::Internal)?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|_| Error::Internal)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or(Error::Internal)?;
    let location = head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("location")
            .then(|| v.trim().to_owned())
    });
    Ok((status, location, body.to_owned()))
}

type PortalSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_mount(port: u16, host: &str, token: &str, path: &str) -> Result<PortalSocket> {
    let mut req = format!("ws://127.0.0.1:{port}/portal/live")
        .into_client_request()
        .map_err(|_| Error::Internal)?;
    let headers = req.headers_mut();
    headers.insert("Host", host.parse().map_err(|_| Error::Internal)?);
    headers.insert(
        "Origin",
        format!("http://{host}")
            .parse()
            .map_err(|_| Error::Internal)?,
    );
    headers.insert(
        "Cookie",
        format!("{CUSTOMER_COOKIE}={token}")
            .parse()
            .map_err(|_| Error::Internal)?,
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|_| Error::Internal)?;
    socket
        .send(Message::Text(
            json!({"type": "mount", "request_id": 1, "path": path, "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|_| Error::Internal)?;
    Ok(socket)
}

async fn ws_page_reply(socket: &mut PortalSocket) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let msg: Value = serde_json::from_str(&text).map_err(|_| Error::Internal)?;
            match msg["type"].as_str() {
                Some("page") => return Ok(msg),
                Some("error") => return Err(Error::Internal),
                _ => {}
            }
        }
        Err(Error::Internal)
    })
    .await
    .map_err(|_| Error::Internal)?
}

async fn ws_mount_reload(port: u16, host: &str, token: &str, path: &str) -> Result<String> {
    let mut socket = ws_mount(port, host, token, path).await?;
    ws_page_reply(&mut socket).await?["redirect"]
        .as_str()
        .map(str::to_owned)
        .ok_or(Error::Internal)
}

async fn capture(stage: &str, origin: &str, session: &str) -> Result<()> {
    let driver = std::env::var_os("PORTAL_CHROMIUM_DRIVER").ok_or(Error::Invalid)?;
    let mut command = tokio::process::Command::new("node");
    command
        .arg(driver)
        .env("PORTAL_STAGE", stage)
        .env("PORTAL_ORIGIN", origin)
        .env("PORTAL_BROWSER_SESSION", session)
        .kill_on_drop(true);
    let status = command.status().await.map_err(|_| Error::Internal)?;
    assert!(
        status.success(),
        "browser at {stage} stage exited with {status}"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    check_catalog_refusals()?;
    check_safe_returns();

    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let staff_host = "staff-gates.localhost";
    let public_hostname = "portal-gates.localhost";
    let public_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Error::Internal)?;
    let public_port = public_listener
        .local_addr()
        .map_err(|_| Error::Internal)?
        .port();
    let public_address = format!("{public_hostname}:{public_port}");
    let public_host = public_address.as_str();
    let (staff_origin, public_origin) = (
        format!("http://{staff_host}"),
        format!("http://{public_host}"),
    );
    let app = bilibi_web::App::new(&pool, &staff_origin)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    app.services
        .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?
        .bind_hostname(db, &app.mutations, 1, public_hostname, true)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    let (staff_token, customer_token, customer_csrf) = {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        let customer: i64 = tx
            .query_one(
                "WITH identity AS (
                    INSERT INTO user_identities(kind,tenant_id,email,password_hash,email_verified_at)
                    VALUES ('customer',1,'gates-customer@example.test','unused',now())
                    ON CONFLICT (tenant_id,lower(email)) WHERE deleted_at IS NULL AND kind='customer'
                    DO UPDATE SET email=EXCLUDED.email RETURNING id
                )
                INSERT INTO users(id,tenant_id,identity_id,kind,name,person_id)
                SELECT 903,1,id,'customer','Gates Customer',1 FROM identity
                ON CONFLICT (id) DO UPDATE SET name=EXCLUDED.name RETURNING id",
                &[],
            )
            .await?
            .get(0);
        tx.execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id)
             SELECT 1,$1,id FROM roles WHERE tenant_id=1 AND code=$2 ON CONFLICT DO NOTHING",
            &[&customer, &bilibi_portal::PORTAL_ROLE],
        )
        .await?;
        let staff_token = uuid::Uuid::new_v4().simple().to_string();
        let customer_token = uuid::Uuid::new_v4().simple().to_string();
        let customer_csrf = uuid::Uuid::new_v4().simple().to_string();
        tx.execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority)
             VALUES($1,1,4,$2,now()+interval '1 hour','portable')",
            &[
                &session_id(&staff_token),
                &uuid::Uuid::new_v4().simple().to_string(),
            ],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority)
             VALUES($1,1,$2,$3,now()+interval '1 hour','portable')",
            &[&session_id(&customer_token), &customer, &customer_csrf],
        )
        .await?;
        tx.commit().await?;
        (staff_token, customer_token, customer_csrf)
    };
    let staff_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Error::Internal)?;
    let staff_port = staff_listener
        .local_addr()
        .map_err(|_| Error::Internal)?
        .port();
    let staff_server = tokio::spawn(
        axum::serve(
            staff_listener,
            bilibi_web::staff_router(app.clone())
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let public_server = tokio::spawn(
        axum::serve(
            public_listener,
            bilibi_web::public_router(app.at_public_site(&public_origin))
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    db.release();

    capture("pending", &public_origin, &customer_token).await?;

    // 1. Staff routes never execute portal gates.
    CHECK_CALLS.store(0, Ordering::SeqCst);
    let (status, _, _) = http_req(
        staff_port,
        staff_host,
        "GET",
        "/companies",
        Some((STAFF_COOKIE, &staff_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 200);
    assert_eq!(CHECK_CALLS.load(Ordering::SeqCst), 0);
    println!("ok   staff routes never run portal gates");

    // 2. Both gates required: /portal, /portal/account, /portal/documents and
    //    the nested second gate all redirect to gate-first with safe return.
    FACTOR_LOOKUP_FAILS.store(true, Ordering::SeqCst);
    for (req_path, expected_loc) in [
        ("/portal", "/portal/onboarding-first?return=%2Fportal"),
        (
            "/portal/account",
            "/portal/onboarding-first?return=%2Fportal%2Faccount",
        ),
        (
            "/portal/documents?page=2",
            "/portal/onboarding-first?return=%2Fportal%2Fdocuments%3Fpage%3D2",
        ),
        (
            "/portal/documents/42/file?revision=3",
            "/portal/onboarding-first?return=%2Fportal%2Fdocuments%2F42%2Ffile%3Frevision%3D3",
        ),
        (
            PROTECTED_PATH,
            "/portal/onboarding-first?return=%2Fportal%2Fonboarding-first%2Fprotected",
        ),
        (
            "/portal/onboarding-first/file?revision=3",
            "/portal/onboarding-first?return=%2Fportal%2Fonboarding-first%2Ffile%3Frevision%3D3",
        ),
        ("/portal/gate-fixture/fixture-token", FIRST_PATH),
        (
            "/portal/gate-fixture/fixture-token/file?download=1",
            FIRST_PATH,
        ),
        (
            "/portal/SIGN-IN/report",
            "/portal/onboarding-first?return=%2Fportal%2FSIGN-IN%2Freport",
        ),
        (
            "/portal/security-key/%73etup",
            "/portal/onboarding-first?return=%2Fportal%2Fsecurity-key%2F%2573etup",
        ),
        (
            SECOND_PATH,
            "/portal/onboarding-first?return=%2Fportal%2Fonboarding-first%2Fsecond",
        ),
    ] {
        let (status, loc, _) = http_req(
            public_port,
            public_host,
            "GET",
            req_path,
            Some((CUSTOMER_COOKIE, &customer_token)),
            None,
            None,
        )
        .await?;
        assert_eq!(status, 303, "expected redirect for {req_path}");
        assert_eq!(
            loc.as_deref(),
            Some(expected_loc),
            "location for {req_path}"
        );
    }
    FACTOR_LOOKUP_FAILS.store(false, Ordering::SeqCst);
    println!("ok   pending gate redirects portal routes with safe return");

    // 3. Exempt routes stay reachable without redirect loops.
    for exempt in [
        FIRST_PATH,
        FACTOR_PROMPT,
        FACTOR_SETUP,
        "/portal/account/two-factor",
        "/portal/account/two-factor/confirm",
        "/portal/forgot",
    ] {
        let (status, _, _) = http_req(
            public_port,
            public_host,
            "GET",
            exempt,
            Some((CUSTOMER_COOKIE, &customer_token)),
            None,
            None,
        )
        .await?;
        assert_eq!(status, 200, "exempt route {exempt} must stay reachable");
    }
    let (status, _, chooser) = http_req(
        public_port,
        public_host,
        "GET",
        "/portal/account/two-factor/confirm?return=%2Fportal%2Fonboarding-first",
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 200);
    let setup = chooser
        .split("href=\"")
        .filter_map(|tail| tail.split_once('"').map(|(href, _)| href))
        .find(|href| *href == FACTOR_SETUP)
        .expect("the 2FA chooser offers the configured security key setup");
    let (status, _, _) = http_req(
        public_port,
        public_host,
        "GET",
        setup,
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(
        status, 200,
        "the chooser's factor setup opens during onboarding"
    );
    let (status, _, _) = http_req(
        public_port,
        public_host,
        "POST",
        FACTOR_SETUP,
        Some((CUSTOMER_COOKIE, &customer_token)),
        Some(""),
        Some((&public_origin, &customer_csrf)),
    )
    .await?;
    assert_eq!(status, 403, "an unrelated write at a factor path is gated");
    println!("ok   gate route, 2FA and credential recovery stay reachable");

    // 4. Live socket mount on a gated page reloads into the gate.
    for (path, expected) in [
        (
            "/portal/documents",
            "/portal/onboarding-first?return=%2Fportal%2Fdocuments",
        ),
        ("/portal/gate-fixture/fixture-token", FIRST_PATH),
        ("/portal/%67ate-fixture/fixture-token", FIRST_PATH),
        (
            PROTECTED_PATH,
            "/portal/onboarding-first?return=%2Fportal%2Fonboarding-first%2Fprotected",
        ),
    ] {
        let reload_path = ws_mount_reload(public_port, public_host, &customer_token, path).await?;
        assert_eq!(reload_path, expected);
    }
    println!("ok   /portal/live mount reloads into pending gate");

    // 5. Completing gate 1 advances to gate 2 in deterministic order.
    FIRST_REQUIRED.store(false, Ordering::SeqCst);
    let (status, loc, _) = http_req(
        public_port,
        public_host,
        "GET",
        "/portal",
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 303);
    assert_eq!(
        loc.as_deref(),
        Some("/portal/onboarding-first/second?return=%2Fportal")
    );
    let (status, _, _) = http_req(
        public_port,
        public_host,
        "GET",
        SECOND_PATH,
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 200);
    println!("ok   completing gate 1 advances to gate 2");

    capture("second", &public_origin, &customer_token).await?;

    // 6. Completing gate 2 opens /portal, /portal/account and /portal/documents.
    SECOND_REQUIRED.store(false, Ordering::SeqCst);
    for path in ["/portal", "/portal/account", "/portal/documents"] {
        let (status, _, _) = http_req(
            public_port,
            public_host,
            "GET",
            path,
            Some((CUSTOMER_COOKIE, &customer_token)),
            None,
            None,
        )
        .await?;
        assert_eq!(status, 200, "{path} opens once gates pass");
    }
    let (status, _, body) = http_req(
        public_port,
        public_host,
        "GET",
        PROTECTED_PATH,
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 200);
    assert!(
        body.contains("/portal/account/two-factor/setup?return="),
        "the page still asks for step-up"
    );
    let (status, _, _) = http_req(
        public_port,
        public_host,
        "GET",
        PROTECTED_FILE,
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(status, 403, "the download still requires step-up");
    assert_eq!(
        ws_mount_reload(public_port, public_host, &customer_token, PROTECTED_PATH).await?,
        PROTECTED_PATH,
        "the live mount still reloads through the page's step-up guard",
    );
    println!("ok   all portal routes open once gates complete");

    let (status, _, _) = http_req(
        public_port,
        public_host,
        "GET",
        "/portal/security-key/%73etup",
        Some((CUSTOMER_COOKIE, &customer_token)),
        None,
        None,
    )
    .await?;
    assert_eq!(
        status, 200,
        "the encoded address serves the download after onboarding"
    );
    if cfg!(debug_assertions) {
        for literal in ["fixed", "%66ixed"] {
            let (status, _, report) = http_req(
                public_port,
                public_host,
                "GET",
                &format!("/portal/redaction/{literal}/fixture-only-marker"),
                Some((CUSTOMER_COOKIE, &customer_token)),
                None,
                None,
            )
            .await?;
            assert_eq!(status, 500);
            assert!(report.contains("/portal/redaction/[redacted]/[redacted]"));
            assert!(!report.contains("fixture-only-marker"));
            assert!(!report.contains("%66ixed"));
        }
        println!("ok   overlapping credential paths mask both tokens in diagnostics");
    }
    capture("complete", &public_origin, &customer_token).await?;
    let mut error_socket = ws_mount(
        public_port,
        public_host,
        &customer_token,
        "/portal/redaction/fixed/fixture-only-live-marker",
    )
    .await?;
    assert!(ws_page_reply(&mut error_socket).await?["redirect"].is_null());
    GATE_READ_FAILS.store(true, Ordering::SeqCst);
    error_socket
        .send(Message::Text(
            json!({"type": "visibility", "hidden": false, "request_id": 2})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|_| Error::Internal)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = error_socket.next().await {
            let reply: Value = serde_json::from_str(&text).map_err(|_| Error::Internal)?;
            if reply["request_id"] == 2 {
                assert_eq!(reply["type"], "error");
                return Ok(());
            }
        }
        Err(Error::Internal)
    })
    .await
    .map_err(|_| Error::Internal)??;
    GATE_READ_FAILS.store(false, Ordering::SeqCst);
    println!("ok   gate storage error during live refresh reaches the client as an error");

    let mut socket = ws_mount(public_port, public_host, &customer_token, RECHECK_PATH).await?;
    assert!(ws_page_reply(&mut socket).await?["redirect"].is_null());
    socket
        .send(Message::Text(
            json!({"type": "event", "request_id": 2, "payload": {"type": "require_step_up"}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|_| Error::Internal)?;
    let response = ws_page_reply(&mut socket).await?;
    assert_eq!(
        response["redirect"], "/portal/onboarding-first?return=%2Fportal%2Fgate-recheck",
        "onboarding becomes mandatory during the action before its step-up recheck",
    );
    println!("ok   live step-up recheck preserves the onboarding reload");

    // 7. Sign-out works even while gates are required again.
    FIRST_REQUIRED.store(true, Ordering::SeqCst);
    let (status, loc, _) = http_req(
        public_port,
        public_host,
        "POST",
        "/portal/sign-out",
        Some((CUSTOMER_COOKIE, &customer_token)),
        Some(&format!("csrf={customer_csrf}")),
        Some((&public_origin, &customer_csrf)),
    )
    .await?;
    assert_eq!(status, 303);
    assert_eq!(loc.as_deref(), Some("/portal/sign-in"));
    println!("ok   POST /portal/sign-out works while gate is pending");

    staff_server.abort();
    public_server.abort();
    Ok(std::process::ExitCode::SUCCESS)
}
