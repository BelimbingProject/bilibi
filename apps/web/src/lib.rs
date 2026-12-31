//! Axum host: routes and downloads, cookie/Origin boundary, and one server-held
//! page per socket.
mod agent_targets;
mod api;
mod api_gate;
mod application_version;
mod auth;
mod composition;
mod create_owner;
mod errors;
mod form_post;
mod handler;
mod health;
mod identity_lifecycle;
mod impersonation;
mod landing;
mod live;
mod live_frame;
mod mcp;
mod media;
mod page_compression;
mod page_outcome;
mod page_search;
mod pdf;
mod perf;
mod portal;
mod portal_auth;
mod portal_outcome;
mod protected_deflate;
mod provision;
mod proxies;
mod public;
mod recents;
mod routes;
mod scim;
mod shell;
mod software_update;
mod two_factor_reset;
mod verify_email;
mod visitor;
mod watch;
mod webhooks;
use askama::Template;
use axum::{
    extract::{DefaultBodyLimit, Form, Query, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{any, get, post},
    Router,
};
use bilibi_database::{Db, Error, Result};
use bilibi_database_pool::Pool;
use bilibi_ui::Document;
use handler::boxed;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

pub use create_owner::create_owner;
pub use identity_lifecycle::{
    delete as delete_identity, recover as recover_identity, retention as retain_identities,
};
pub use provision::provision;
pub use software_update::{follow_job, software_update};
pub use two_factor_reset::two_factor_reset;
pub use watch::watch;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Site {
    Staff,
    Public,
}
pub const STAFF_COOKIE: &str = "__Host-bilibi_session";

/// The host's handle on everything a request needs. Cloning it copies one
/// pointer.
///
/// It holds [`Parts`] behind a trait object on purpose. The router needs its
/// state to be `Send + Sync` and asks again for every handler and every layer
/// around one. With the parts held directly the compiler walked every service
/// in them each time; behind the trait object it makes that proof once, in
/// `impl Held for Parts`.
#[derive(Clone)]
pub struct App(Arc<dyn Held>);

trait Held: Send + Sync + 'static {
    fn parts(&self) -> &Parts;
}
impl Held for Parts {
    fn parts(&self) -> &Parts {
        self
    }
}
impl std::ops::Deref for App {
    type Target = Parts;
    fn deref(&self) -> &Parts {
        self.0.parts()
    }
}

/// What [`App`] holds, read through it: `app.pool`, `app.user`.
#[derive(Clone)]
pub struct Parts {
    routes: Arc<routes::Pages>,
    downloads: Arc<routes::Downloads>,
    public_routes: Arc<public::PublicRoutes>,
    /// The public site's listener budget and scope (`base/public`).
    public: Arc<bilibi_base::public::Public>,
    moved: Arc<routes::MovedRoutes>,
    credential_paths: Arc<CredentialPaths>,
    /// The process pool: the host opens one unit of work per request,
    /// live event, job attempt and command from it (ADR 38).
    pub pool: Pool,
    pub origin: Arc<str>,
    pub site: Site,
    settings: Arc<bilibi_base::settings::Settings>,
    pub step_up: Arc<bilibi_base::step_up::StepUp>,
    pub services: Arc<bilibi_module_registry::Services>,
    pub company: Arc<bilibi_company::CompanyService>,
    pub user: Arc<bilibi_user::UserService>,
    /// The installation's own name, logo and accent, or Bilibi's.
    pub branding: Arc<bilibi_base::branding::Branding>,
    pub security: Arc<bilibi_security::Security>,
    pub renderer: Arc<bilibi_ui::Renderer>,
    pub menu: Arc<bilibi_base::menu::Menu>,
    pub display: Arc<bilibi_base::datetime::DisplayPolicy>,
    pub mutations: Arc<bilibi_database::MutationBoundary>,
    pub perf: Arc<bilibi_base::perf::Recorder>,
    /// Messages a live redirect carries to the page it lands on.
    pub landing: Arc<landing::Landing>,
    /// The live boundary's socket and message counts (`live::Limits`).
    pub(crate) live: Arc<live::Limits>,
    /// Validated, ordered pre-route onboarding gates for signed-in portal
    /// customers (`core/portal.gates`). Never run on staff routes.
    pub(crate) portal_gates: Arc<[bilibi_portal::RegisteredPortalGate]>,
    pub(crate) portal_menu_checks: Arc<[bilibi_portal::RegisteredPortalMenuCheck]>,
    portal_factor_routes: Arc<[&'static str]>,
    api: Arc<api::Edge>,
    webhooks: Arc<webhooks::Boundary>,
    visitor: Arc<visitor::Boundary>,
    proxies: Arc<proxies::Proxies>,
}
impl App {
    /// Which instance this is (`bilibi_system_instance::Instance::resolve`):
    /// the stored role and canonical address, read where behavior depends on
    /// them.
    pub async fn instance(&self, db: &Db) -> Result<bilibi_system_instance::Instance> {
        let client = db.get().await?;
        bilibi_system_instance::Instance::resolve(&self.settings, &**client).await
    }
    /// Tells every open live page this server is stopping on purpose, so the
    /// page says "Bilibi is updating" instead of a lost connection.
    pub fn announce_stop(&self) {
        self.live.announce_stop();
    }
    /// Public OAuth origin policy. Rechecked at issuance so a live role change
    /// cannot keep issuing tokens on a development HTTP origin.
    /// `Ok(false)` is a policy refusal; instance settings that cannot be read
    /// are an `Err`, so callers can report that separately.
    pub async fn secure_origin(&self, db: &Db) -> Result<bool> {
        let instance = self.instance(db).await?;
        let uri: axum::http::Uri = self.origin.parse().map_err(|_| Error::Invalid)?;
        let host = uri.host().ok_or(Error::Invalid)?.trim_matches(['[', ']']);
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        let bare = uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
            && uri.path_and_query().is_none_or(|path| path.as_str() == "/");
        Ok(bare
            && (uri.scheme_str() == Some("https")
                || (instance.role == bilibi_system_instance::Role::Dev
                    && uri.scheme_str() == Some("http")
                    && loopback)))
    }
    pub fn new(pool: &Pool, origin: &str) -> Result<Self> {
        Self::build(pool, origin, false)
    }
    pub fn new_server(pool: &Pool, origin: &str) -> Result<Self> {
        Self::build(pool, origin, true)
    }
    fn build(pool: &Pool, origin: &str, capture_logs: bool) -> Result<Self> {
        let modules = modules()?;
        let mut services = bilibi_module_registry::Services::default();
        // Modules get the named separate connections, never the pool (ADR 38).
        services.provide("bootstrap.independent", Arc::new(pool.independent()))?;
        services.provide("bootstrap.background", Arc::new(pool.background()))?;
        services.provide(
            bilibi_database::NOTIFICATIONS,
            Arc::new(pool.notifications()),
        )?;
        // What this program is made of, for Base Software's status and reviews.
        services.provide("bootstrap.composition", Arc::new(composition()))?;
        services.install(&modules)?;
        let company = services.get("core/company.companies")?;
        let user = services.get("core/user.accounts")?;
        let security = services.get("base/security.guard")?;
        let branding = services.get(bilibi_base::branding::SERVICE)?;
        let step_up: Arc<bilibi_base::step_up::StepUp> =
            services.get(bilibi_base::step_up::SERVICE)?;
        let settings: Arc<bilibi_base::settings::Settings> = services.get("base/settings.store")?;
        let renderer = services.get("base/ui.renderer")?;
        let perf = services.get::<bilibi_base::perf::Recorder>("base/perf.recorder")?;
        if capture_logs {
            perf.capture_server_logs();
        }
        for entry in services
            .catalog()?
            .entries::<bilibi_base::menu::MenuItem>(bilibi_base::menu::ITEMS)?
        {
            let item = entry.get::<bilibi_base::menu::MenuItem>()?;
            if let Some(icon) = item.icon {
                bilibi_ui::Icons::check_menu(icon, entry.provenance.module);
            }
        }
        let menu = bilibi_base::menu::Menu::from_catalog(services.catalog()?)?;
        let display = services.get("base/datetime.display")?;
        let mutations = services.get("base/database.mutations")?;
        for dropped in menu.dropped() {
            bilibi_module_registry::server_log!(
                Warning,
                "warning: a menu entry was dropped: {dropped}"
            );
        }
        let routes = Arc::new(routes::bind(&services)?);
        let downloads = Arc::new(routes::bind_downloads(&services, &routes)?);
        let public_routes = Arc::new(public::bind(&services, &routes, &downloads)?);
        let moved = Arc::new(routes::bind_moved(
            &services,
            &routes,
            &downloads,
            &public_routes,
        )?);
        let public = services.get(bilibi_base::public::SERVICE)?;
        let portal_gates: Arc<[bilibi_portal::RegisteredPortalGate]> =
            bilibi_portal::portal_gates(services.catalog()?)?.into();
        let portal_menu_checks: Arc<[bilibi_portal::RegisteredPortalMenuCheck]> =
            bilibi_portal::portal_menu_checks(services.catalog()?)?.into();
        let portal_factor_routes: Arc<[&'static str]> = step_up.portal_factor_routes()?.into();
        for &path in portal_factor_routes.iter() {
            if !path.starts_with("/portal/")
                || path.contains('{')
                || !routes.portal.iter().any(|bound| {
                    let route = bound.route;
                    route.method == bilibi_module_registry::contributions::Method::Get
                        && route.path == path
                        && route.access.step_up().is_none()
                })
                || portal_gates.iter().any(|gate| gate.path == path)
            {
                return Err(bilibi_module_registry::RegistryError::Contribution(format!(
                    "portal factor path {path} must be a fixed portal GET route without step-up or onboarding"
                )).into());
            }
        }
        let credential_paths = Arc::new(CredentialPaths::from_catalog(services.catalog()?)?);
        let api = Arc::new(api::Edge::new(&services)?);
        let webhooks = Arc::new(webhooks::Boundary::bind(&services, pool)?);
        let visitor = Arc::new(visitor::Boundary::bind(&services)?);
        let proxies = Arc::new(proxies::Proxies::new(&settings));
        let parts = Parts {
            routes,
            downloads,
            public_routes,
            public,
            moved,
            credential_paths,
            pool: pool.clone(),
            origin: origin.into(),
            site: Site::Staff,
            settings,
            step_up,
            company,
            user,
            branding,
            security,
            renderer,
            menu: Arc::new(menu),
            display,
            mutations,
            perf,
            landing: Arc::default(),
            live: Arc::default(),
            portal_gates,
            portal_menu_checks,
            portal_factor_routes,
            api,
            webhooks,
            visitor,
            proxies,
            services: Arc::new(services),
        };
        Ok(Self(Arc::new(parts)))
    }

    /// The public site the request being served reached, found by its
    /// hostname at the public listener's door (`public_host`); none on the
    /// staff listener.
    fn public_scope(&self) -> Result<bilibi_base::public::PublicScope> {
        public::site()
    }
    /// The browser origin of the public site the request reached: this
    /// listener's scheme and port with the request's own hostname, which the
    /// door already proved names a live site.
    fn public_origin(&self, headers: &HeaderMap) -> Option<String> {
        let scheme = self.origin.split_once("://")?.0;
        let host = headers.get(header::HOST)?.to_str().ok()?;
        Some(format!("{scheme}://{host}"))
    }

    /// The public listener's app: `origin` gives its scheme and port; each
    /// request's hostname names the tenant's site (`base/public`).
    pub fn at_public_site(self, origin: &str) -> Self {
        let mut parts = Parts::clone(&self);
        parts.site = Site::Public;
        parts.origin = origin.into();
        Self(Arc::new(parts))
    }
}

pub fn modules() -> Result<Vec<&'static bilibi_module_registry::Module>> {
    bilibi_base::link();
    bilibi_core::link();
    bilibi_domains::link();
    bilibi_extensions::link();
    Ok(bilibi_module_registry::discover()?)
}

/// The product binary's boot check: the linked Domain and Extension descriptors
/// must be exactly the mounted crates discovery found. Examples that link their
/// own reference Extensions call `modules` instead.
pub async fn verify_composition(db: &mut bilibi_database::Db) -> Result<()> {
    use bilibi_base::settings::{Definitions, Encryption, Settings};

    verify_descriptors()?;
    let modules = modules()?;
    // Preflight reads only a non-secret global setting. Installing application
    // services here would bind process-wide services again during dispatch.
    let catalog = bilibi_module_registry::Catalog::discover(&modules)?;
    let settings = Settings::new(
        Definitions::from_catalog(&catalog)?,
        Encryption::from_hex(None),
        Arc::default(),
    );
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    tx.execute(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))",
        &[&"base/system.installation-mode"],
    )
    .await?;
    let mode = bilibi_system_instance::InstallationMode::resolve(&settings, &*tx).await?;
    Ok(bilibi_module_registry::verify_composition(
        &modules,
        bilibi_domains::MODULES,
        bilibi_extensions::MODULES,
        bilibi_extensions::CODE,
        mode.as_str(),
    )?)
}

pub fn verify_descriptors() -> Result<()> {
    Ok(bilibi_module_registry::verify_descriptors(
        &modules()?,
        bilibi_domains::MODULES,
        bilibi_extensions::MODULES,
        bilibi_extensions::CODE,
    )?)
}

/// What this program is made of (docs/versions.md): the Platform version, its
/// commit and release tag, and each mounted Domain or Extension with its
/// version, as `scripts/discover-modules.py --pin` recorded them at build time.
pub fn composition() -> bilibi_module_registry::Composition {
    composition::composition()
}

/// `bilibi-web status`: the composition as plain text, one line per part.
pub fn status() -> String {
    use bilibi_module_registry::{Layer, PinState};
    let made = composition();
    let mut text = format!("Bilibi {}", made.version);
    match (&made.pin, made.tag, made.commit) {
        (PinState::Pinned, Some(tag), Some(commit)) => {
            text.push_str(&format!(", release {tag}, commit {commit}"))
        }
        (PinState::Pinned, None, Some(commit)) => {
            text.push_str(&format!(", unreleased, commit {commit}"))
        }
        (_, _, Some(commit)) => text.push_str(&format!(", built from commit {commit}")),
        (_, _, None) => {}
    }
    text.push('\n');
    text.push_str(match &made.pin {
        PinState::Pinned => "Pin: .local/composition, compiled in at build time\n",
        PinState::Unpinned => {
            "Pin: none; built without scripts/discover-modules.py --pin, so Domain versions are unknown\n"
        }
        PinState::Stale(_) => "",
    });
    if let PinState::Stale(reason) = &made.pin {
        text.push_str(&format!("Pin: stale, {reason}\n"));
    }
    for (layer, heading) in [
        (Layer::Domains, "Domains"),
        (Layer::Extensions, "Extensions"),
    ] {
        let mounted: Vec<_> = made
            .containers
            .iter()
            .filter(|container| container.layer == layer)
            .collect();
        if mounted.is_empty() {
            text.push_str(&format!("{heading}: none mounted\n"));
            continue;
        }
        text.push_str(&format!("{heading}:\n"));
        for container in mounted {
            let at = match (container.version, container.commit) {
                (Some(version), Some(commit)) => format!("{version}, commit {commit}"),
                (None, Some(commit)) => format!("untagged, commit {commit}"),
                (_, None) => "unpinned".to_owned(),
            };
            let code = container
                .extension_code
                .map(|code| format!(", code: {}", code.as_str()))
                .unwrap_or_default();
            text.push_str(&format!(
                "  {} {at}{code}, modules: {}\n",
                container.id,
                container.modules.join(", ")
            ));
        }
    }
    text
}

pub async fn migrate(db: &mut Db) -> Result<bilibi_database::Migrated> {
    bilibi_database::migrate(db, &modules()?).await
}

/// `media-cleanup` command: one tenant's abandoned private attachment drafts.
pub async fn media_cleanup(pool: &Pool, tenant: i64, hours: u64) -> Result<()> {
    media::cleanup(pool, tenant, hours).await
}

/// `media-reconcile` command: files no row needs and assets whose file is gone.
pub async fn media_reconcile(pool: &Pool) -> Result<()> {
    media::reconcile(pool).await
}

pub fn staff_router(app: App) -> Router {
    debug_assert_eq!(app.site, Site::Staff);
    let perf = app.perf.clone();
    let pages = routes::install_staff(Router::new(), &app.routes, &app.downloads);
    let router = routes::install_moved(pages, &app.moved.staff)
        .merge(api::router(app.clone()))
        .merge(scim::router())
        .route("/", get(boxed(auth::home)).post(boxed(auth::login)))
        .route("/login", get(boxed(auth::home)).post(boxed(auth::login)))
        .route(
            "/login/challenge",
            get(boxed(auth::challenge_page)).post(boxed(auth::challenge)),
        )
        .route(
            "/forgot-password",
            get(boxed(auth::forgot_page)).post(boxed(auth::forgot)),
        )
        .route(
            "/reset-password/{token}",
            get(boxed(auth::reset_page)).post(boxed(auth::reset)),
        )
        .route(
            "/verify-email/{token}",
            get(boxed(verify_email::page)).post(boxed(verify_email::page)),
        )
        .route(
            "/accept/{token}",
            get(boxed(auth::invitation_page)).post(boxed(auth::accept_invitation)),
        )
        .route(
            "/accept/{token}/resend",
            post(boxed(auth::resend_invitation)),
        )
        .route("/login/sso/{provider}/start", get(boxed(auth::sso_start)))
        .route("/login/sso/callback", get(boxed(auth::sso_callback)))
        .route(
            "/login/sso/backchannel/{provider}",
            post(boxed(auth::sso_backchannel)),
        )
        .route("/logout", post(boxed(logout)))
        // The portal is served on the public site; its addresses here say so.
        .route("/portal", any(boxed(page_outcome::portal_address)))
        .route("/portal/{*rest}", any(boxed(page_outcome::portal_address)))
        .route(impersonation::LEAVE, post(boxed(impersonation::leave)))
        .route(impersonation::ENTER, post(boxed(impersonation::enter)))
        .route("/preferences", post(boxed(shell::save)))
        .route(shell::COMPANY_PATH, post(boxed(shell::choose_company)))
        .route(shell::TENANT_PATH, post(boxed(shell::choose_tenant)))
        .route("/api/pins", get(boxed(shell::pins)))
        .route("/api/pins/toggle", post(boxed(shell::toggle_pin)))
        .route("/api/pins/reorder", post(boxed(shell::reorder_pins)))
        .route("/api/feedback", post(boxed(shell::submit_feedback)))
        .route("/live", get(boxed(upgrade)))
        .route(health::PATH, get(boxed(health::check)))
        .route(media::STREAM, get(boxed(media::stream)))
        .route(media::ATTACHMENT, get(boxed(media::attachment)))
        .route(pdf::RENDER, get(boxed(pdf::render)))
        .route("/fonts/{name}", get(boxed(embedded_asset)))
        .route("/assets/{name}", get(boxed(embedded_asset)))
        .route(
            "/assets/ui-components.html",
            get(boxed(components_specimen)),
        )
        .route("/assets/ui-feedback.html", get(boxed(feedback_specimen)))
        .route("/favicon.svg", get(boxed(embedded_asset)))
        .route("/favicon.ico", get(boxed(embedded_asset)))
        .fallback(boxed(page_outcome::unrouted));
    finish_router(router, app, perf)
}

pub fn public_router(app: App) -> Router {
    debug_assert_eq!(app.site, Site::Public);
    let perf = app.perf.clone();
    let pages = routes::install_public(Router::new(), &app.routes, &app.downloads);
    let pages = public::install(pages, &app.public_routes);
    let router = routes::install_moved(pages, &app.moved.public)
        .merge(webhooks::router())
        .merge(visitor::router())
        .route(
            "/portal/sign-in",
            get(boxed(portal_auth::sign_in_page)).post(boxed(portal_auth::sign_in)),
        )
        .route(
            "/portal/sign-in/challenge",
            get(boxed(portal_auth::challenge_page)).post(boxed(portal_auth::challenge)),
        )
        .route(
            "/portal/forgot",
            get(boxed(portal_auth::forgot_page)).post(boxed(portal_auth::forgot)),
        )
        .route(
            "/portal/reset/{token}",
            get(boxed(portal_auth::reset_page)).post(boxed(portal_auth::reset)),
        )
        .route(
            "/portal/accept/{token}",
            get(boxed(portal_auth::accept_page)).post(boxed(portal_auth::accept)),
        )
        .route(
            "/portal/register",
            get(boxed(portal_auth::register_page)).post(boxed(portal_auth::register)),
        )
        .route(
            "/portal/verify/{token}",
            get(boxed(portal_auth::verify_page)).post(boxed(portal_auth::verify)),
        )
        .route(media::STREAM, get(boxed(media::stream)))
        .route("/portal/sign-out", post(boxed(portal::sign_out)))
        .route("/portal/live", get(boxed(portal::upgrade)))
        .route(health::PATH, get(boxed(health::check)))
        .route("/fonts/{name}", get(boxed(embedded_asset)))
        .route("/assets/{name}", get(boxed(embedded_asset)))
        .route("/favicon.svg", get(boxed(embedded_asset)))
        .route("/favicon.ico", get(boxed(embedded_asset)))
        .fallback(boxed(portal_outcome::unrouted));
    finish_router(router, app, perf)
}

fn finish_router(router: Router<App>, app: App, perf: Arc<bilibi_base::perf::Recorder>) -> Router {
    let perf_mw = perf::Middleware::new(app.clone(), perf);
    // The public listener's budget counts every request before any route, so
    // it runs inside the error layer: over budget, a browser gets the same
    // error card as anywhere else. It stays inside the door, which resolved
    // the site its card is branded with.
    let router = match app.site {
        Site::Staff => router,
        Site::Public => router.layer(middleware::from_fn_with_state(
            app.clone(),
            public::listener,
        )),
    };
    let router = router
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), errors::pages))
        .layer(middleware::from_fn_with_state(
            app.clone(),
            response_headers,
        ))
        .layer(middleware::from_fn(page_compression::protect))
        .layer(
            tower_http::compression::CompressionLayer::new()
                .quality(tower_http::CompressionLevel::Precise(i32::from(
                    protected_deflate::LEVEL,
                )))
                .compress_when(tower_http::compression::predicate::Predicate::and(
                    tower_http::compression::DefaultPredicate::new(),
                    is_textual,
                )),
        )
        .layer(middleware::from_fn_with_state(perf_mw, perf::requests));
    // Outermost last. The staff door checks its one host first. The public
    // one first finds the client behind a trusted proxy, then looks the
    // hostname up, a database lookup spending the sender's lookup budget so
    // a flood of made-up hostnames is bounded before it reaches the
    // database, on every path.
    let router = match app.site {
        Site::Staff => router
            .layer(middleware::from_fn_with_state(app.clone(), host_guard))
            .layer(middleware::from_fn_with_state(
                app.clone(),
                proxies::resolve,
            )),
        Site::Public => router
            .layer(middleware::from_fn_with_state(app.clone(), public::door))
            .layer(middleware::from_fn_with_state(
                app.clone(),
                proxies::resolve,
            )),
    };
    router.with_state(app)
}

async fn host_guard(
    State(app): State<App>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let expected = app.origin.parse::<axum::http::Uri>().ok().and_then(|uri| {
        uri.authority()
            .map(|authority| authority.as_str().to_owned())
    });
    let given = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if expected
        .as_deref()
        .zip(given)
        .is_none_or(|(expected, given)| !expected.eq_ignore_ascii_case(given))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

/// Only text pages and assets compress; any response with a
/// `Content-Disposition` (attachments, inline media, release bundles) and any
/// non-text body keeps its bytes and `Content-Length`.
fn is_textual(
    _status: StatusCode,
    _version: axum::http::Version,
    headers: &HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    if headers.contains_key(header::CONTENT_DISPOSITION) || page_compression::no_transform(headers)
    {
        return false;
    }
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence.starts_with("text/")
        || matches!(
            essence.as_str(),
            "application/json" | "application/javascript" | "application/xml"
        )
        || essence.ends_with("+json")
        || essence.ends_with("+xml")
}

/// The shared component specimen: the screenshot baseline for the primitives
/// in `bilibi_ui`, served like the asset specimen and not a product page.
async fn components_specimen() -> std::result::Result<Html<String>, HttpError> {
    let specimen = bilibi_ui::ComponentsSpecimen::new().map_err(|_| Error::Internal)?;
    Ok(Html(render(specimen)?))
}

/// The feedback, dialog and tab specimen: the screenshot baseline for those
/// components, served beside the primitives specimen.
async fn feedback_specimen() -> std::result::Result<Html<String>, HttpError> {
    Ok(Html(render(bilibi_ui::FeedbackSpecimen::new())?))
}

/// Only an allowlisted embedded asset with its current content hash earns a
/// public immutable policy. Pages (including specimens) keep the host default.
async fn embedded_asset(
    uri: axum::http::Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // A development build reads these from disk, so they must never be cached:
    // an edit has to reach the browser on the next request.
    if let Some(asset) = bilibi_ui::dev_asset(uri.path()) {
        let mut response =
            ([(header::CONTENT_TYPE, asset.content_type)], asset.bytes).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }
    let Some(asset) = bilibi_ui::Assets::get(uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let version = query.get("v");
    if version.is_some_and(|value| value != asset.version()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut response = (
        [(header::CONTENT_TYPE, asset.content_type)],
        asset.bytes.as_ref(),
    )
        .into_response();
    if let Some(policy) = asset.content_security_policy {
        if let Ok(value) = HeaderValue::from_str(policy) {
            response
                .headers_mut()
                .insert(header::CONTENT_SECURITY_POLICY, value);
        }
    }
    if version.is_some() && !asset.content_type.starts_with("text/html") {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    response
}

/// Defaults only: a handler that sets its own policy, as signed media streams
/// do with a sandboxing CSP, keeps it.
async fn response_headers(
    State(app): State<App>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    // A credential link's page never sends its path on: `strict-origin`
    // names only this origin. Not `no-referrer`, which would make the
    // browser post the page's own form with `Origin: null`, which the
    // origin check refuses.
    let credential = credential_path(&app.credential_paths, path);
    let referrer = if credential {
        "strict-origin"
    } else {
        "same-origin"
    };
    let mut response = next.run(request).await;
    let csp = match app.site {
        Site::Staff => public::staff_document_policy(),
        Site::Public => public::document_policy("'none'"),
    };
    for (key, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", referrer),
    ] {
        response
            .headers_mut()
            .entry(axum::http::HeaderName::from_static(key))
            .or_insert(HeaderValue::from_static(value));
    }
    if credential {
        page_compression::prevent_transform(response.headers_mut());
    }
    if !response
        .headers()
        .contains_key(header::CONTENT_SECURITY_POLICY)
    {
        if let Ok(value) = HeaderValue::from_str(&csp) {
            response
                .headers_mut()
                .insert(header::CONTENT_SECURITY_POLICY, value);
        }
    }
    response
}

struct CredentialPaths(Vec<&'static str>);
impl CredentialPaths {
    fn from_catalog(
        catalog: &bilibi_module_registry::Catalog,
    ) -> bilibi_module_registry::Result<Self> {
        use bilibi_module_registry::contributions::{CredentialPath, CREDENTIAL_PATHS};
        Ok(Self(
            catalog
                .entries::<CredentialPath>(CREDENTIAL_PATHS)?
                .iter()
                .map(|entry| entry.get::<CredentialPath>().map(|path| path.path))
                .collect::<bilibi_module_registry::Result<_>>()?,
        ))
    }
}
/// `path` with a credential link's token replaced; any other path as it is.
fn redacted<'a>(paths: &CredentialPaths, path: &'a str) -> std::borrow::Cow<'a, str> {
    let given: Vec<&str> = path.split('/').collect();
    let mut masked = None;
    for pattern in &paths.0 {
        let shape: Vec<&str> = pattern.split('/').collect();
        let matches = shape.len() == given.len()
            && shape.iter().zip(&given).all(|(shape, given)| {
                shape.starts_with('{')
                    || shape == given
                    || (given.contains('%')
                        && routes::decode_segment(given).is_ok_and(|value| value == *shape))
            });
        if matches {
            let segments = masked.get_or_insert_with(|| given.clone());
            for (segment, shape) in segments.iter_mut().zip(shape) {
                if shape == "{token}" {
                    *segment = "[redacted]";
                }
            }
        }
    }
    match masked {
        Some(segments) => segments.join("/").into(),
        None => path.into(),
    }
}
/// Whether `path` is a contributed bearer credential path.
fn credential_path(paths: &CredentialPaths, path: &str) -> bool {
    matches!(redacted(paths, path), std::borrow::Cow::Owned(_))
}

/// A failed request. API clients read the status and text; `errors::pages`
/// turns the same response into an error page for browsers.
struct HttpError(Error, Option<std::sync::Arc<errors::Failure>>);
/// Whether an error is the server's fault (logged), not the request's.
pub(crate) fn server_fault(error: &Error) -> bool {
    !matches!(
        error,
        Error::Unauthorized
            | Error::Forbidden
            | Error::NotFound
            | Error::Invalid
            | Error::Refused(_)
            | Error::Conflict
            | Error::Stale { .. }
            | Error::Busy
            | Error::StepUpRequired { .. }
    )
}
/// Reports a server fault answered with `response`, whether that is the bare
/// failure or an error card drawn over it: a database failure is left on the
/// response for the request layer to log, anything else is logged here.
fn report_fault(error: &Error, response: &mut Response) {
    use bilibi_module_registry::server_log;
    if !server_fault(error) {
        return;
    }
    match error {
        Error::Pool(_) | Error::Database(_) => {
            response
                .extensions_mut()
                .insert(errors::DatabaseFault(error.diagnostic_class().into()));
        }
        Error::Registry(_) => {
            server_log!(Error, "error: HTTP module registry failure: {error:?}")
        }
        Error::MigrationDefinition(_) | Error::MigrationOwner { .. } => {
            server_log!(Error, "error: HTTP migration definition failure: {error:?}")
        }
        Error::SeedDefinition(_) => {
            server_log!(Error, "error: HTTP seed definition failure: {error:?}")
        }
        Error::UnrecoveredTransaction(_) => {
            server_log!(Error, "error: HTTP transaction recovery failed: {error:?}")
        }
        _ => server_log!(Error, "error: HTTP request failed: {error:?}"),
    }
}
fn retry_shortly(headers: &mut axum::http::HeaderMap) {
    headers.insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
    );
}
impl From<Error> for HttpError {
    fn from(error: Error) -> Self {
        let failure = errors::Failure::capture(&error);
        Self(error, failure)
    }
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let mut response = (errors::status_of(&self.0), self.0.to_string()).into_response();
        if matches!(self.0, Error::Busy) {
            retry_shortly(response.headers_mut());
            response.extensions_mut().insert(errors::Busy);
        }
        report_fault(&self.0, &mut response);
        if let Some(failure) = self.1 {
            response.extensions_mut().insert(failure);
        }
        response
    }
}
fn render<T: Template>(template: T) -> Result<String> {
    template.render().map_err(|_| Error::Internal)
}
fn document_titled(title: &str, body: &str, brand: &bilibi_ui::Brand) -> Result<Html<String>> {
    document_themed(title, body, "system", brand)
}
fn document_themed(
    title: &str,
    body: &str,
    theme: &str,
    brand: &bilibi_ui::Brand,
) -> Result<Html<String>> {
    Ok(Html(render(Document {
        brand,
        title,
        body,
        theme,
    })?))
}
fn token(headers: &HeaderMap) -> Result<String> {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| {
            h.split(';').find_map(|cookie| {
                cookie
                    .trim()
                    .strip_prefix(STAFF_COOKIE)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(str::to_owned)
            })
        })
        .filter(|s| s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or(Error::Unauthorized)
}
fn origin(app: &App, headers: &HeaderMap) -> Result<()> {
    let expected = match app.site {
        Site::Staff => Some(app.origin.to_string()),
        Site::Public => app.public_origin(headers),
    };
    let given = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if given.is_some() && given == expected.as_deref() {
        Ok(())
    } else {
        Err(Error::Forbidden)
    }
}
#[derive(Deserialize)]
struct Logout {
    csrf: String,
}
async fn logout(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<Logout>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let bearer = token(&headers)?;
    let scope = {
        let client = db.get().await.map_err(Error::from)?;
        app.user.sessions.check(&**client, &bearer).await?
    };
    if scope.csrf != form.csrf {
        app.user.record_sign_out_refused(db, &scope).await;
        return Err(Error::Forbidden.into());
    }
    let destination = app
        .user
        .external_logout_destination(db, &scope, &bearer)
        .await
        .unwrap_or(None);
    app.user.logout(db, &bearer, &form.csrf).await?;
    let mut response = if let Some(destination) = destination {
        auth::provider_signed_out(db, &app, &destination).await?
    } else {
        Redirect::to("/").into_response()
    };
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-bilibi_session=; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=0",
        ),
    );
    auth::drop_return(&app, &mut response);
    Ok(response)
}

async fn upgrade(
    State(app): State<App>,
    headers: HeaderMap,
    Query(options): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let token = token(&headers)?;
    // Upgrade proves the session only. Each discovered page/panel has its own
    // gate. The socket keeps the identity it was opened under and acts for
    // nobody else (an impersonation switch moves the session underneath it).
    // The company is the one the page was rendered under (`company`, the
    // shell's `data-company-id`, empty for none), not the session's company
    // now: a page whose session switched company while its socket was down
    // then reloads at its first event instead of re-rendering under a top bar
    // that names the old company. A socket opened without the parameter binds
    // the session's company, as before.
    let scope = app.security.guard(db, &token).await?;
    let policy = live::Policy::read(db, &app).await?;
    let Some(slot) = app.live.admit(&token, &scope, &policy) else {
        return Ok((StatusCode::TOO_MANY_REQUESTS, live::TOO_MANY_SOCKETS).into_response());
    };
    let rendered_tenant = options
        .get("tenant")
        .and_then(|tenant| tenant.parse::<i64>().ok())
        .filter(|id| *id > 0);
    let identity = match (rendered_tenant, options.get("company")) {
        (None, None) => live::Identity::of(&scope),
        (tenant, company) => live::Identity::rendered(
            &scope,
            tenant,
            company
                .map(|company| company.parse::<i64>().ok().filter(|id| *id > 0))
                .unwrap_or_else(|| scope.current_company().map(|id| id.get())),
        ),
    };
    Ok(ws
        // Bound allocations above the accepted event budget so an oversized
        // form can receive a nonfatal error (see live::run).
        .max_message_size(live::FRAME_LIMIT)
        .max_frame_size(live::FRAME_LIMIT)
        .on_upgrade(move |socket| {
            live::run::<live::Staff>(
                app,
                token,
                identity,
                socket,
                options.get("framed").is_some_and(|v| v == "true"),
                live_frame::accepted(&options),
                slot,
                policy,
            )
        }))
}

pub mod seed;

pub async fn render_fields<T>(
    db: &mut Db,
    scope: Option<&bilibi_tenancy::Scope>,
    render: impl AsyncFnOnce(&mut Db) -> bilibi_database::Result<T>,
) -> bilibi_database::Result<T> {
    if let Some(scope) = scope {
        page_compression::form_token(&scope.csrf);
    }
    if bilibi_ui::FieldLabels::is_active() {
        return render(db).await;
    }
    let words = match scope {
        Some(scope) => {
            let client = db.get().await?;
            bilibi_base::grid::render_labels(&**client, scope).await?
        }
        None => bilibi_ui::FieldLabels::default(),
    };
    words.during(render(db)).await
}
