//! Running specimen of the customer portal's route space (issue 137, ADR 16),
//! separate from product routes. A small Extension contributes a portal
//! capability and role for each of two portal home embeds, plus a portal page,
//! download and menu item. The owner takes a `PortalScope` and
//! reads "my records" from the proof (the Person, and the company only when
//! there is one).
//!
//! `--refusals` needs no database: it builds the catalog once with the valid
//! contributions, then once more with each wrong one added, and prints the
//! refusal, which names the contribution's source line. It exits non-zero if
//! a wrong contribution is accepted or the valid ones are refused.
//!
//! `--home-embeds` uses a disposable, migrated `DATABASE_URL` and starts a
//! local public listener. It checks the HTTP home page and live socket with
//! zero, one and two authorized panels.
//!
//! Without arguments it serves the app, as the other reference fixtures do,
//! with an isolated, migrated DATABASE_URL, APP_ORIGIN and BIND_ADDR. A portal
//! page needs a customer session in the `__Host-bilibi_customer` cookie; a staff session
//! or none is sent to the portal sign-in.
use bilibi_authz::{
    authorize_portal, CapabilityDefinition, RoleDefinition, Vocabulary, VocabularyContribution,
    VOCABULARY,
};
use bilibi_base::menu::{MenuItem, Requirement, ITEMS, PORTAL_ROOT};
use bilibi_base::session::session_id;
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, Catalog, Consumer, Contribution, Download, Embed, EmbedContext, Method, Moved,
        Route, DOWNLOADS, EMBEDS, MOVED, ROUTES,
    },
    Layer, Module, Provenance, Service,
};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    download::{self, DownloadFuture, DownloadRequest, DownloadService, FileBody},
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PageService,
    },
    Card, Header, Html, SectionHeading,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{future::IntoFuture, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/portal_reference";
const VIEW: &str = "reference.portal.view";
const EXTRA: &str = "reference.portal.extra";
const PAGES: &str = "extensions/portal_reference.pages";
const FILES: &str = "extensions/portal_reference.files";
const CUSTOMER_COOKIE: &str = "__Host-bilibi_customer";

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(VOCABULARY, "portal_reference.vocabulary", provenance!(), &VocabularyContribution {
    domains: &["reference"], verbs: &["view", "extra"],
    capabilities: &[CapabilityDefinition::portal(VIEW), CapabilityDefinition::portal(EXTRA)],
    roles: &[
        RoleDefinition { code: "portal_reference_member", name: "Portal reference member", description: "Fixture portal role", grant_all: false, capabilities: &[VIEW] },
        RoleDefinition { code: "portal_reference_extra", name: "Portal reference extra", description: "Second fixture portal role", grant_all: false, capabilities: &[EXTRA] },
    ],
    system_principals: &[],
}) }

/// The customer's own records, from the proof alone.
fn mine(portal: &PortalScope) -> String {
    match portal.organisation() {
        Some(company) => format!(
            "person {} of company {}",
            portal.person().get(),
            company.get()
        ),
        None => format!("person {}, an individual", portal.person().get()),
    }
}

struct Reference {}
impl Reference {
    async fn authorize(&self, db: &Db, portal: &PortalScope, key: &str) -> Result<()> {
        let client = db.get().await?;
        authorize_portal(&**client, portal, key).await
    }
}

struct HomeEmbed {
    anchor: String,
    operation: &'static str,
    capability: &'static str,
    heading: &'static str,
}

impl LiveState<PortalScope, Error> for HomeEmbed {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if matches!(request.input, LiveInput::Event(_)) {
                return Err(Error::Invalid);
            }
            {
                let client = request.db.get().await?;
                authorize_portal(&**client, request.scope, self.capability).await?;
            }
            let heading_id = format!("{}-heading", self.anchor);
            let mut body = Html::render(&SectionHeading {
                id: &heading_id,
                title: self.heading,
                description: "Contributed portal.home embed.",
                ..SectionHeading::default()
            })
            .map_err(|_| Error::Internal)?;
            body.push(&Html::text(&format!(
                "{}: {}",
                self.operation,
                mine(request.scope)
            )));
            let card = Html::render(&Card {
                id: &self.anchor,
                role: "region",
                labelledby: &heading_id,
                body,
                ..Card::default()
            })
            .map_err(|_| Error::Internal)?;
            Ok(LiveBody {
                html: card.as_str().to_owned(),
                ..LiveBody::default()
            })
        })
    }
}

impl Page<PortalScope, Error> for Reference {
    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal, VIEW).await?;
            let mut body = Html::render(&Header {
                title: Html::text("Portal reference"),
                subtitle: "Records of the signed-in customer only.",
                ..Header::default()
            })
            .map_err(|_| Error::Internal)?;
            body.push(
                &Html::render(&Card {
                    id: "portal-reference-records",
                    body: Html::text(&format!("{}: {}", request.operation, mine(portal))),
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
    fn mount<'a>(
        &'a self,
        request: PageRequest<'a, PortalScope>,
    ) -> MountFuture<'a, PortalScope, Error> {
        Box::pin(async move {
            let (operation, capability, heading) = match request.operation {
                "home" => ("home", VIEW, "Portal reference"),
                "extra" => ("extra", EXTRA, "Portal extra"),
                _ => return Ok(None),
            };
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal, capability).await?;
            let anchor = request.path.get("panel").ok_or(Error::Invalid)?.to_owned();
            Ok(Some(Box::new(HomeEmbed {
                anchor,
                operation,
                capability,
                heading,
            })
                as Box<dyn LiveState<PortalScope, Error>>))
        })
    }
    fn title(&self, _operation: &str) -> Option<&'static str> {
        Some("Portal reference")
    }
}
impl download::Download<PortalScope, Error> for Reference {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, PortalScope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            self.authorize(request.db, request.scope, VIEW).await?;
            println!("download: served a statement for {}", mine(request.scope));
            Ok(FileBody::attachment(
                format!("Statement for {}\n", mine(request.scope)).into_bytes(),
                "text/plain",
                "statement.txt",
            ))
        })
    }
}

fn reference() -> bilibi_module_registry::Result<Arc<Reference>> {
    Ok(Arc::new(Reference {}))
}
inventory::submit! {
    Module {id: MODULE, layer: Layer::Extensions,
        dependencies: &["base/database", "base/authz", "base/ui", "base/tenancy"], migrations: &[], services: &[
            Service { id: PAGES, factory: |_| Ok(Arc::new(PageService::<PortalScope, Error>(reference()?))) },
            Service { id: FILES, factory: |_| Ok(Arc::new(DownloadService::<PortalScope, Error>(reference()?))) },
        ],
    }
}
inventory::submit! { Contribution::new(ROUTES, "portal_reference.page", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/portal/reference", service: PAGES, operation: "page",
    access: Access::Portal(VIEW), framed: false,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "portal_reference.statement", provenance!(), &Download {
    path: "/portal/reference/statement", service: FILES, operation: "statement", access: Access::Portal(VIEW),
}) }
inventory::submit! { Contribution::new(EMBEDS, "portal_reference.home-embeds-with-contribution-identifiers-long-enough-to-exceed-the-web-live-panel-target-length-limit-on-the-customer-home-page", provenance!(), &Embed {
    slot: "portal.home", context: EmbedContext::Portal, service: PAGES, operation: "home", access: Access::Portal(VIEW),
}) }
inventory::submit! { Contribution::new(EMBEDS, "portal_reference-home.embeds-with-contribution-identifiers-long-enough-to-exceed-the-web-live-panel-target-length-limit-on-the-customer-home-page", provenance!(), &Embed {
    slot: "portal.home", context: EmbedContext::Portal, service: PAGES, operation: "extra", access: Access::Portal(EXTRA),
}) }
inventory::submit! { Contribution::new(ITEMS, "portal.reference", provenance!(), &MenuItem::page("portal.reference", "Reference", "/portal/reference")
.under(PORTAL_ROOT).icon("document").requires(Requirement::Capability(VIEW))) }

// Each wrong contribution behaviour 2 of issue 137 refuses. They are statics,
// never submitted, so only `--refusals` adds them, one at a time.
macro_rules! route {
    ($id:literal, $path:literal, $access:expr, $framed:literal) => {
        Contribution::new(
            ROUTES,
            $id,
            provenance!(),
            &Route {
                company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
                method: Method::Get,
                path: $path,
                service: PAGES,
                operation: "page",
                access: $access,
                framed: $framed,
            },
        )
    };
}
static OUTSIDE: Contribution = route!(
    "wrong.outside",
    "/reference/outside",
    Access::Portal(VIEW),
    false
);
static STAFF_INSIDE: Contribution = route!(
    "wrong.staff-inside",
    "/portal/reference/staff",
    Access::SignedIn,
    false
);
static HOST_PATH: Contribution = route!(
    "wrong.host-path",
    "/portal/sign-in/reference",
    Access::Portal(VIEW),
    false
);
static OWNER_PATH: Contribution = route!(
    "wrong.owner-path",
    "/portal/account/reference",
    Access::Portal(VIEW),
    false
);
static HOME_PATH: Contribution = route!("wrong.home-path", "/portal", Access::Portal(VIEW), false);
static CAPTURE: Contribution = route!(
    "wrong.capture",
    "/portal/{section}",
    Access::Portal(VIEW),
    false
);
static FRAMED: Contribution = route!(
    "wrong.framed",
    "/portal/reference/framed",
    Access::Portal(VIEW),
    true
);
static STAFF_KEY: Contribution = route!(
    "wrong.staff-key",
    "/portal/reference/staff-key",
    Access::Portal("companies.view"),
    false
);
static PORTAL_KEY: Contribution = route!(
    "wrong.portal-key",
    "/reference/portal-key",
    Access::Capability(VIEW),
    false
);
static EMBED_CONTEXT: Contribution = Contribution::new(
    EMBEDS,
    "wrong.embed-context",
    provenance!(),
    &Embed {
        slot: "dashboard.portal-reference",
        context: EmbedContext::Dashboard,
        service: PAGES,
        operation: "home",
        access: Access::Portal(VIEW),
    },
);
static EMBED_ACCESS: Contribution = Contribution::new(
    EMBEDS,
    "wrong.embed-access",
    provenance!(),
    &Embed {
        slot: "portal.home",
        context: EmbedContext::Portal,
        service: PAGES,
        operation: "home",
        access: Access::SignedIn,
    },
);
static DOWNLOAD_OUTSIDE: Contribution = Contribution::new(
    DOWNLOADS,
    "wrong.download-outside",
    provenance!(),
    &Download {
        path: "/reference/statement",
        service: FILES,
        operation: "statement",
        access: Access::Portal(VIEW),
    },
);
static MOVED_IN: Contribution = Contribution::new(
    MOVED,
    "wrong.moved-in",
    provenance!(),
    &Moved {
        from: "/reference/old",
        to: "/portal/reference",
    },
);
static MIXED_ROLE: Contribution = Contribution::new(
    VOCABULARY,
    "wrong.mixed-role",
    provenance!(),
    &VocabularyContribution {
        domains: &[],
        verbs: &[],
        capabilities: &[],
        roles: &[RoleDefinition {
            code: "portal_reference_mixed",
            name: "Mixed",
            description: "Portal and staff keys",
            grant_all: false,
            capabilities: &[VIEW, "companies.view"],
        }],
        system_principals: &[],
    },
);
static GRANT_ALL_PORTAL: Contribution = Contribution::new(
    VOCABULARY,
    "wrong.grant-all-portal",
    provenance!(),
    &VocabularyContribution {
        domains: &[],
        verbs: &[],
        capabilities: &[],
        roles: &[RoleDefinition {
            code: "portal_reference_all",
            name: "All",
            description: "Grant-all portal role",
            grant_all: true,
            capabilities: &[VIEW],
        }],
        system_principals: &[],
    },
);
static MENU_STAFF_INTO_PORTAL: Contribution = Contribution::new(
    ITEMS,
    "wrong.menu-staff",
    provenance!(),
    &MenuItem::page("wrong.menu-staff", "Staff into portal", "/portal/reference"),
);
static MENU_OPEN_PORTAL: Contribution = Contribution::new(
    ITEMS,
    "portal.wrong-open",
    provenance!(),
    &MenuItem::page("portal.wrong-open", "Open portal page", "/portal/reference")
        .under(PORTAL_ROOT),
);
static MENU_ESCAPE: Contribution = Contribution::new(
    ITEMS,
    "portal.wrong-escape",
    provenance!(),
    &MenuItem::page("portal.wrong-escape", "Escape", "/portal/../companies")
        .under(PORTAL_ROOT)
        .requires(Requirement::Capability(VIEW)),
);
static MENU_STAFF_KEY: Contribution = Contribution::new(
    ITEMS,
    "portal.wrong-key",
    provenance!(),
    &MenuItem::page("portal.wrong-key", "Staff key", "/portal/reference")
        .under(PORTAL_ROOT)
        .requires(Requirement::Capability("companies.view")),
);

/// The catalog the host would boot with, plus `extra`, then the vocabulary's
/// reference checks, as `Vocabulary::from_inventory` runs them at boot.
fn boot(extra: Option<&'static Contribution>) -> bilibi_module_registry::Result<()> {
    let modules = bilibi_web::modules()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.extend(extra);
    let catalog = Catalog::build(&modules, consumers, contributions)?;
    Vocabulary::from_catalog(&catalog)?.validate_references(&catalog)
}

fn refusals() -> std::process::ExitCode {
    let mut failed = false;
    match boot(None) {
        Ok(()) => println!("accepted: the valid portal page, download, embed, menu item and role"),
        Err(error) => {
            println!("UNEXPECTED refusal of the valid contributions: {error}");
            failed = true;
        }
    }
    let cases: [(&str, &'static Contribution); 19] = [
        ("portal access outside /portal/", &OUTSIDE),
        ("other access under /portal", &STAFF_INSIDE),
        ("a host credential path", &HOST_PATH),
        ("the portal owner's account path", &OWNER_PATH),
        ("the portal owner's home", &HOME_PATH),
        ("a parameter capturing reserved paths", &CAPTURE),
        ("a framed portal route", &FRAMED),
        ("a portal route naming a staff capability", &STAFF_KEY),
        ("a staff route naming a portal capability", &PORTAL_KEY),
        ("a portal embed outside the portal context", &EMBED_CONTEXT),
        (
            "a portal-context embed without portal access",
            &EMBED_ACCESS,
        ),
        ("a portal download outside /portal/", &DOWNLOAD_OUTSIDE),
        ("a moved path into the portal", &MOVED_IN),
        ("a role mixing portal and staff keys", &MIXED_ROLE),
        ("a grant-all portal role", &GRANT_ALL_PORTAL),
        (
            "a staff menu item routing into /portal",
            &MENU_STAFF_INTO_PORTAL,
        ),
        (
            "a portal menu item that asks for nothing",
            &MENU_OPEN_PORTAL,
        ),
        (
            "a portal menu item naming a staff capability",
            &MENU_STAFF_KEY,
        ),
        (
            "a portal menu route leaving /portal through ..",
            &MENU_ESCAPE,
        ),
    ];
    for (case, contribution) in cases {
        match boot(Some(contribution)) {
            Err(error) => println!("refused {case}: {error}"),
            Ok(()) => {
                println!("UNEXPECTEDLY accepted {case}");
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

async fn http_get(port: u16, host: &str, path: &str, token: &str) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| Error::Internal)?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {CUSTOMER_COOKIE}={token}\r\nConnection: close\r\n\r\n"
    );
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
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or(Error::Internal)?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    Ok((status, body))
}

fn home_anchors(html: &str) -> Vec<&str> {
    let mut anchors = Vec::new();
    for slot in html.split("data-live-panel-slot").skip(1) {
        let (_, inner) = slot.split_once('>').expect("panel slot opening tag");
        let (id, _) = inner
            .trim_start()
            .strip_prefix("<div id=\"")
            .and_then(|element| element.split_once('"'))
            .expect("panel slot contains an anchor");
        assert!(!id.is_empty() && id.len() <= 128, "invalid panel ID length");
        assert!(
            id.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
            "invalid panel ID characters"
        );
        assert!(!anchors.contains(&id), "duplicate panel anchor {id}");
        anchors.push(id);
    }
    anchors
}

async fn mount_portal_home(
    port: u16,
    host: &str,
    token: &str,
    expected: &[(&str, &str)],
) -> Result<()> {
    const REQUEST_ID: u64 = 1;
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
            json!({"type": "mount", "request_id": REQUEST_ID, "path": "/portal", "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|_| Error::Internal)?;
    let (mut saw_page, mut fragments) = (false, 0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let wait_until = if saw_page && fragments == expected.len() {
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(200))
        } else {
            deadline
        };
        let text = match tokio::time::timeout_at(wait_until, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Close(_))) | None) | Err(_) => break,
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => return Err(Error::Internal),
        };
        let msg: Value = serde_json::from_str(&text).map_err(|_| Error::Internal)?;
        match msg.get("type").and_then(Value::as_str) {
            Some("error") => panic!("portal mount failed: {msg}"),
            Some("page") => {
                assert!(!saw_page, "duplicate portal mount page");
                assert_eq!(msg["request_id"].as_u64(), Some(REQUEST_ID));
                assert_eq!(msg["target"], "app");
                let html = msg["html"].as_str().expect("mount page HTML");
                assert!(html.contains("id=\"portal-home-welcome\""));
                let anchors = home_anchors(html);
                assert!(
                    anchors
                        .iter()
                        .copied()
                        .eq(expected.iter().map(|entry| entry.0)),
                    "unexpected mount page anchors: {anchors:?}"
                );
                saw_page = true;
            }
            Some("fragment") => {
                assert!(saw_page, "fragment arrived before the mount page");
                let &(target, text) = expected.get(fragments).expect("unexpected mount fragment");
                assert_eq!(msg["request_id"].as_u64(), Some(REQUEST_ID));
                assert_eq!(msg["target"], target);
                let html = msg["html"].as_str().expect("mount fragment HTML");
                let (opening_tag, _) = html.trim_start().split_once('>').expect("fragment root");
                let root_id = format!("id=\"{target}\"");
                assert!(opening_tag
                    .split_ascii_whitespace()
                    .any(|attr| attr == root_id));
                assert!(html.contains(text), "wrong content for panel {target}");
                fragments += 1;
            }
            _ => {}
        }
    }
    let _ = socket.close(None).await;
    assert!(saw_page, "mount page reply arrived on /portal/live");
    assert_eq!(fragments, expected.len(), "missing portal mount fragments");
    Ok(())
}

async fn grant_portal_role(db: &Db, customer_id: i64, code: &str) -> Result<()> {
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id)
             SELECT 1,$1,id FROM roles WHERE tenant_id=1 AND code=$2
             ON CONFLICT DO NOTHING",
            &[&customer_id, &code],
        )
        .await?;
    Ok(())
}

async fn home_embeds() -> Result<std::process::ExitCode> {
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let (host, origin) = (
        "portal-home-embeds.localhost",
        "http://portal-home-embeds.localhost",
    );
    let app = bilibi_web::App::new(&pool, origin)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    app.services
        .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?
        .bind_hostname(db, &app.mutations, 1, host, true)
        .await?
        .map_err(|errors| {
            for error in errors {
                eprintln!("{}: {}", error.field, error.message);
            }
            Error::Invalid
        })?;
    let (customer_id, token) = {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        let customer: i64 = tx
            .query_one(
                "WITH identity AS (
                    INSERT INTO user_identities(kind,tenant_id,email,password_hash,email_verified_at)
                    VALUES ('customer',1,'home-embeds@example.test','unused',now())
                    ON CONFLICT (tenant_id,lower(email)) WHERE deleted_at IS NULL AND kind='customer'
                    DO UPDATE SET email=EXCLUDED.email RETURNING id
                )
                INSERT INTO users(id,tenant_id,identity_id,kind,name,person_id)
                SELECT 902,1,id,'customer','Home Embeds Customer',1 FROM identity
                ON CONFLICT (id) DO UPDATE SET name=EXCLUDED.name RETURNING id",
                &[],
            )
            .await?
            .get(0);
        tx.execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=$1",
            &[&customer],
        )
        .await?;
        tx.execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id)
             SELECT 1,$1,id FROM roles WHERE tenant_id=1 AND code='portal_customer' ON CONFLICT DO NOTHING",
            &[&customer],
        )
        .await?;
        // Keep the default customer role for portal admission and isolate the reference panels.
        tx.execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             VALUES(1,$1,$2,false)
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&customer, &bilibi_knowledge::PORTAL_VIEW],
        )
        .await?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        tx.execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority)
             VALUES($1,1,$2,$3,now()+interval '1 hour','portable')",
            &[
                &session_id(&token),
                &customer,
                &uuid::Uuid::new_v4().simple().to_string(),
            ],
        )
        .await?;
        tx.commit().await?;
        (customer, token)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Error::Internal)?;
    let port = listener.local_addr().map_err(|_| Error::Internal)?.port();
    let server = tokio::spawn(
        axum::serve(
            listener,
            bilibi_web::public_router(app.at_public_site(origin)),
        )
        .into_future(),
    );

    // 1. Customer without embed capabilities sees only the welcome card.
    db.release();
    let (code, body) = http_get(port, host, "/portal", &token).await?;
    assert_eq!(code, 200);
    assert!(
        body.contains("data-live-socket=\"/portal/live\"") && body.contains("portal-home-welcome")
    );
    assert!(home_anchors(&body).is_empty());
    mount_portal_home(port, host, &token, &[]).await?;
    println!("ok   portal.home omits unauthorized embeds");

    // 2. Customer with reference.portal.view sees only the home panel.
    grant_portal_role(db, customer_id, "portal_reference_member").await?;
    db.release();
    let (code, body) = http_get(port, host, "/portal", &token).await?;
    assert_eq!(code, 200);
    let [home_anchor] = home_anchors(&body)[..] else {
        panic!("expected one authorized home anchor");
    };
    let home = (home_anchor, "home: person 1, an individual");
    mount_portal_home(port, host, &token, &[home]).await?;
    println!("ok   portal.home mounts authorized embed live");

    // 3. Customer with both capabilities sees both panels in deterministic order.
    grant_portal_role(db, customer_id, "portal_reference_extra").await?;
    db.release();
    let (code, both_body) = http_get(port, host, "/portal", &token).await?;
    assert_eq!(code, 200);
    let [extra_anchor, second_anchor] = home_anchors(&both_body)[..] else {
        panic!("expected two distinct authorized home anchors");
    };
    assert_eq!(second_anchor, home_anchor);
    let extra = (extra_anchor, "extra: person 1, an individual");
    mount_portal_home(port, host, &token, &[extra, home]).await?;
    println!("ok   portal.home orders multiple embeds deterministically");

    server.abort();
    Ok(std::process::ExitCode::SUCCESS)
}

#[tokio::main]
async fn main() -> std::result::Result<std::process::ExitCode, Error> {
    if std::env::args().any(|arg| arg == "--refusals") {
        return Ok(refusals());
    }
    if std::env::args().any(|arg| arg == "--home-embeds") {
        return home_embeds().await;
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let origin = std::env::var("APP_ORIGIN").map_err(|_| Error::Invalid)?;
    let bind = std::env::var("BIND_ADDR").map_err(|_| Error::Invalid)?;
    // Tenant 1's public site answers at the origin's hostname.
    let app = bilibi_web::App::new(&pool, &origin)?;
    if let Some(name) = url::Url::parse(&origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    {
        if let Ok(Err(_)) | Err(_) = app
            .services
            .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?
            .bind_hostname(db, &app.mutations, 1, &name, true)
            .await
        {
            eprintln!("{name} cannot name a public site; use an APP_ORIGIN with a hostname such as reference.localhost");
        }
    }
    let app = app.at_public_site(&origin);
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|_| Error::Internal)?;
    println!("Portal reference listening at {origin}");
    db.release();
    axum::serve(listener, bilibi_web::public_router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|_| Error::Internal)?;
    Ok(std::process::ExitCode::SUCCESS)
}
