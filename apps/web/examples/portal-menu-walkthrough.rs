//! End-to-end proof of the portal menu on a phone and its visibility checks
//! (issues #1708 and #1709):
//!
//! - below `sm` the portal menu is one "Menu" button that opens the whole list,
//!   so every item is reachable (every link sits in the list the button
//!   controls, which is a row again from `sm` up);
//! - a menu item whose `PortalMenuVisibility` check answers no is left out of
//!   the menu, and boot refuses a check that names no portal menu item;
//! - a signed-in customer's 404 (a part turned off, an address no route
//!   matches) is drawn inside the portal layout with its menu and a way back
//!   to the portal home, with no menu item marked current, while a visitor
//!   without a session, a framed request and a customer without the portal
//!   account keep the bare card (the last without a decision log row).
use bilibi_base::menu::{MenuItem, Requirement, ITEMS, PORTAL_ROOT};
use bilibi_base::session::session_id;
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Catalog, Consumer, Contribution, Method, Route, ROUTES},
    Layer, Module, Provenance, Service, Services,
};
use bilibi_portal::{
    portal_menu_checks, GateFuture, PortalMenuCheck, PortalMenuVisibility, PORTAL_ACCOUNT,
    PORTAL_MENU_VISIBILITY,
};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    page::{Page, PageBody, PageFuture, PageRequest, PageService},
    Card, Html,
};
use std::{
    future::IntoFuture,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/portal_menu_walkthrough";
const PAGES: &str = "extensions/portal_menu_walkthrough.pages";
const PART_PATH: &str = "/portal/menu-part";
const OTHER_PATH: &str = "/portal/menu-other";
const PART_ITEM: &str = "portal.menu_walkthrough_part";
const PART_LINK: &str = "id=\"portal-nav-portal-menu_walkthrough_part\"";
const OTHER_LINK: &str = "id=\"portal-nav-portal-menu_walkthrough_other\"";
const CUSTOMER_COOKIE: &str = "__Host-bilibi_customer";

/// The walkthrough's stand-in for a Domain's own tenant setting.
static PART_ON: AtomicBool = AtomicBool::new(true);

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

struct PartOn;
impl PortalMenuCheck for PartOn {
    fn visible<'a>(
        &'a self,
        _db: &'a Db,
        _services: &'a Services,
        _portal: &'a PortalScope,
    ) -> GateFuture<'a> {
        let on = PART_ON.load(Ordering::SeqCst);
        Box::pin(async move { Ok(on) })
    }
}
static PART_CHECK: PartOn = PartOn;

struct MenuPages;
impl Page<PortalScope, Error> for MenuPages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "part" => "Part",
            _ => "Other",
        })
    }
    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            request.scope.ok_or(Error::Unauthorized)?;
            // The owner's route refuses a part its tenant turned off.
            if request.operation == "part" && !PART_ON.load(Ordering::SeqCst) {
                return Err(Error::NotFound);
            }
            let body = Html::render(&Card {
                id: &format!("menu-{}", request.operation),
                body: Html::text(request.operation),
                ..Card::default()
            })
            .map_err(|_| Error::Internal)?;
            Ok(PageBody {
                html: body.as_str().to_owned(),
                live: false,
                title: None,
            })
        })
    }
}

inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/database", "base/authz", "base/ui", "base/menu", "base/tenancy", "core/portal"],
        migrations: &[],
        services: &[Service {
            id: PAGES,
            factory: |_| Ok(Arc::new(PageService::<PortalScope, Error>(Arc::new(MenuPages)))),
        }],
    }
}
inventory::submit! { Contribution::new(ROUTES, "portal_menu.part", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: PART_PATH, service: PAGES, operation: "part",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "portal_menu.other", provenance!(), &Route {
    company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: OTHER_PATH, service: PAGES, operation: "other",
    access: Access::Portal(PORTAL_ACCOUNT), framed: false,
}) }
inventory::submit! { Contribution::new(ITEMS, PART_ITEM, provenance!(), &MenuItem::page(PART_ITEM, "Part", PART_PATH)
.under(PORTAL_ROOT).icon("document").requires(Requirement::Capability(PORTAL_ACCOUNT)).order(500)) }
inventory::submit! { Contribution::new(ITEMS, "portal.menu_walkthrough_other", provenance!(), &MenuItem::page("portal.menu_walkthrough_other", "Other", OTHER_PATH)
.under(PORTAL_ROOT).icon("document").requires(Requirement::Capability(PORTAL_ACCOUNT)).order(510)) }
inventory::submit! { Contribution::new(PORTAL_MENU_VISIBILITY, "portal_menu.part", provenance!(), &PortalMenuVisibility {
    item: PART_ITEM, check: &PART_CHECK,
}) }

// Invalid checks, used only by the boot refusals below.
static BAD_ROOT: Contribution = Contribution::new(
    PORTAL_MENU_VISIBILITY,
    "bad.root",
    provenance!(),
    &PortalMenuVisibility {
        item: PORTAL_ROOT,
        check: &PART_CHECK,
    },
);
static BAD_DUPLICATE: Contribution = Contribution::new(
    PORTAL_MENU_VISIBILITY,
    "bad.duplicate",
    provenance!(),
    &PortalMenuVisibility {
        item: PART_ITEM,
        check: &PART_CHECK,
    },
);
static BAD_STAFF: Contribution = Contribution::new(
    PORTAL_MENU_VISIBILITY,
    "bad.staff",
    provenance!(),
    &PortalMenuVisibility {
        item: "admin",
        check: &PART_CHECK,
    },
);
static BAD_UNKNOWN: Contribution = Contribution::new(
    PORTAL_MENU_VISIBILITY,
    "bad.unknown",
    provenance!(),
    &PortalMenuVisibility {
        item: "portal.no_such_item",
        check: &PART_CHECK,
    },
);

fn catalog_with(extra: &'static Contribution) -> Result<Catalog> {
    let modules = bilibi_web::modules()?;
    let consumers: Vec<&Consumer> = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.push(extra);
    Ok(Catalog::build(&modules, consumers, contributions)?)
}

fn check_boot_refusals() -> Result<()> {
    for (label, extra) in [
        ("the portal root itself", &BAD_ROOT),
        ("a second check for one item", &BAD_DUPLICATE),
    ] {
        assert!(catalog_with(extra).is_err(), "expected refusal for {label}");
    }
    for (label, extra) in [
        ("a staff menu item", &BAD_STAFF),
        ("an unknown item", &BAD_UNKNOWN),
    ] {
        let catalog = catalog_with(extra)?;
        assert!(
            portal_menu_checks(&catalog).is_err(),
            "expected refusal for {label}"
        );
    }
    println!("ok   boot refuses a menu visibility check that names no portal menu item");
    Ok(())
}

async fn get(port: u16, host: &str, path: &str, cookie: Option<&str>) -> Result<(u16, String)> {
    get_with(port, host, path, cookie, "").await
}

/// `get` with `extra` header lines, each ending in `\r\n`.
async fn get_with(
    port: u16,
    host: &str,
    path: &str,
    cookie: Option<&str>,
    extra: &str,
) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| Error::Internal)?;
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/html\r\nConnection: close\r\n"
    );
    if let Some(token) = cookie {
        req.push_str(&format!("Cookie: {CUSTOMER_COOKIE}={token}\r\n"));
    }
    req.push_str(extra);
    req.push_str("\r\n");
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
    Ok((status, body.to_owned()))
}

/// The portal menu of `html`: everything from `<nav id="portal-nav"` to its
/// end.
fn nav(html: &str) -> &str {
    let start = html
        .find("<nav id=\"portal-nav\"")
        .expect("the portal menu is drawn");
    let end = start + html[start..].find("</nav>").expect("the portal menu ends");
    &html[start..end]
}

/// Below `sm` the menu is one "Menu" button controlling the list, and every
/// link is inside that list, so opening it reaches every item.
fn assert_collapses(html: &str) {
    let nav = nav(html);
    let toggle = nav
        .find("id=\"portal-nav-toggle\"")
        .expect("the phone menu has its Menu button");
    let button = &nav[..nav[toggle..].find("</button>").unwrap() + toggle];
    assert!(button.contains("aria-expanded=\"false\""));
    assert!(button.contains("aria-controls=\"portal-nav-items\""));
    assert!(
        button.contains("sm:hidden"),
        "the button is for phones only"
    );
    assert!(button.contains("<span>Menu</span>"));
    let list = nav
        .find("id=\"portal-nav-items\"")
        .expect("the list the button opens");
    let list_tag = &nav[list..list + nav[list..].find('>').unwrap()];
    assert!(
        list_tag.contains("hidden") && list_tag.contains("peer-aria-expanded:flex"),
        "the list is closed on a phone until the button opens it"
    );
    assert!(
        list_tag.contains("sm:flex") && list_tag.contains("sm:flex-row"),
        "the list is a row again from sm up"
    );
    let links = nav.matches("id=\"portal-nav-portal-").count();
    assert!(links >= 3, "the menu has its items");
    assert_eq!(
        nav[list..].matches("id=\"portal-nav-portal-").count(),
        links,
        "every menu link is inside the list the Menu button opens"
    );
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    check_boot_refusals()?;

    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let (staff_host, public_host) = ("staff-menu.localhost", "portal-menu.localhost");
    let app = bilibi_web::App::new(&pool, &format!("http://{staff_host}"))?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    app.services
        .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?
        .bind_hostname(db, &app.mutations, 1, public_host, true)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    let token = {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        let customer: i64 = tx
            .query_one(
                "WITH identity AS (
                    INSERT INTO user_identities(kind,tenant_id,email,password_hash,email_verified_at)
                    VALUES ('customer',1,'menu-customer@example.test','unused',now())
                    ON CONFLICT (tenant_id,lower(email)) WHERE deleted_at IS NULL AND kind='customer'
                    DO UPDATE SET email=EXCLUDED.email RETURNING id
                )
                INSERT INTO users(id,tenant_id,identity_id,kind,name,person_id)
                SELECT 904,1,id,'customer','Menu Customer',1 FROM identity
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
        token
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Error::Internal)?;
    let port = listener.local_addr().map_err(|_| Error::Internal)?.port();
    let server = tokio::spawn(
        axum::serve(
            listener,
            bilibi_web::public_router(app.at_public_site(&format!("http://{public_host}")))
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    db.release();

    // 1. On a phone the menu is one "Menu" button over the whole list.
    let (status, html) = get(port, public_host, OTHER_PATH, Some(&token)).await?;
    assert_eq!(status, 200, "{html}");
    assert_collapses(&html);
    assert!(
        nav(&html).contains(
            "id=\"portal-nav-current\" class=\"min-w-0 truncate text-ink-muted\">· Other</span>"
        ),
        "the Menu button names the current page"
    );
    println!("ok   below sm the portal menu is one Menu button that opens every item");

    // 2. A part that is on is in the menu and opens.
    assert!(nav(&html).contains(PART_LINK) && nav(&html).contains(OTHER_LINK));
    let (status, _) = get(port, public_host, PART_PATH, Some(&token)).await?;
    assert_eq!(status, 200);
    println!("ok   a part whose visibility check answers yes is in the menu");

    // 3. The tenant turns the part off: it leaves the menu, everything else stays.
    PART_ON.store(false, Ordering::SeqCst);
    let (status, html) = get(port, public_host, OTHER_PATH, Some(&token)).await?;
    assert_eq!(status, 200);
    assert!(
        !html.contains(PART_LINK),
        "a hidden part is not in the menu"
    );
    assert!(nav(&html).contains(OTHER_LINK));
    assert!(nav(&html).contains("id=\"portal-nav-portal-account\""));
    println!("ok   a part whose visibility check answers no leaves the menu");

    // 4. Opening the part that is off answers 404 inside the portal layout.
    for path in [PART_PATH, "/portal/no-such-page"] {
        let (status, html) = get(port, public_host, path, Some(&token)).await?;
        assert_eq!(status, 404, "{path}");
        assert!(html.contains("id=\"portal-topbar\""), "{path}: the top bar");
        assert_collapses(&html);
        assert!(!html.contains(PART_LINK), "{path}: still hidden");
        assert!(html.contains("id=\"error-not-found\""), "{path}: the card");
        assert!(
            html.contains("href=\"/portal\"") && html.contains("Return to the portal"),
            "{path}: the way back to the portal home"
        );
        assert!(html.contains("<title>404 Page not found · "), "{path}");
        assert!(
            !nav(&html).contains("aria-current") && !nav(&html).contains("portal-nav-current"),
            "{path}: no menu item (not even Home) is marked current on the 404 page"
        );
    }
    println!("ok   a signed-in customer's portal 404 is drawn inside the portal layout");

    // 5. Without a customer session the 404 stays the standalone card.
    let (status, html) = get(port, public_host, "/portal/no-such-page", None).await?;
    assert_eq!(status, 404);
    assert!(!html.contains("id=\"portal-nav\""));
    assert!(!html.contains("id=\"portal-topbar\""));
    println!("ok   a visitor without a session keeps the standalone 404 card");

    // 6. A framed request for an unknown portal address gets the bare 404.
    let (status, html) = get_with(
        port,
        public_host,
        "/portal/no-such-page",
        Some(&token),
        "Sec-Fetch-Dest: iframe\r\n",
    )
    .await?;
    assert_eq!(status, 404);
    assert!(!html.contains("id=\"portal-nav\""));
    assert!(!html.contains("id=\"portal-topbar\""));
    println!("ok   a framed request keeps the standalone 404 card");

    // 7. A customer without the portal account gets no signed-in layout on a
    // mistyped address, and the check writes no decision log row.
    let mut unit = pool.open();
    let db = &mut unit;
    let logs = {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=904",
                &[],
            )
            .await?;
        let logs: i64 = client
            .query_one(
                "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=904",
                &[],
            )
            .await?
            .get(0);
        logs
    };
    let (status, html) = get(port, public_host, "/portal/typo", Some(&token)).await?;
    assert_eq!(status, 404);
    assert!(!html.contains("id=\"portal-nav\""), "{html}");
    assert!(!html.contains("id=\"portal-topbar\""), "{html}");
    let after: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=904",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(after, logs, "a mistyped address writes no decision log row");
    db.release();
    println!("ok   a customer without the portal account keeps the standalone 404 card");

    server.abort();
    Ok(std::process::ExitCode::SUCCESS)
}
