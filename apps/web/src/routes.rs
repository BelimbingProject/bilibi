//! Discovered HTTP pages and downloads: validate/bind once, authorize before
//! owner dispatch, on every request.
#[path = "routes/moved.rs"]
mod moved;
pub use moved::{bind_moved, install_moved, MovedRoutes};

use crate::handler::boxed;
use crate::{origin, token, App, HttpError};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, on, MethodFilter},
    Router,
};
use bilibi_database::Db;
use bilibi_database::{page_load, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, Download, Method, PageSection, Route, DOWNLOADS, PAGE_SECTIONS, ROUTES,
    },
    RegistryError, Services,
};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{download::DownloadRequest, page::PageChrome, page::PageRequest, StatusKind};
use std::{collections::HashMap, sync::Arc};

type PageService = bilibi_ui::page::PageService<bilibi_security::Scope, Error>;
type DownloadService = bilibi_ui::download::DownloadService<bilibi_security::Scope, Error>;
type PortalPageService = bilibi_ui::page::PageService<PortalScope, Error>;
type PortalDownloadService<T> = bilibi_ui::download::DownloadService<PortalScope, Error, T>;

#[derive(Clone)]
pub enum PortalFile {
    Generated(Arc<PortalDownloadService<bilibi_ui::download::FileBody>>),
    Stored(Arc<PortalDownloadService<bilibi_base::media::FileStream>>),
}

#[derive(Clone)]
pub struct BoundRoute {
    pub route: &'static Route,
    pub page: Arc<PageService>,
    pub sections: Vec<&'static PageSection>,
}
/// A `Download` contribution with its owner service. Downloads share the page
/// routes' path rules and may not intersect a page or a host path.
#[derive(Clone)]
pub struct BoundDownload {
    pub download: &'static Download,
    pub service: Arc<DownloadService>,
}

/// A portal page (ADR 16): served from the portal cookie to a customer, whose
/// owner takes a `PortalScope`. Kept apart from the staff routes, so staff
/// page search, the shell and the live socket never see one.
#[derive(Clone)]
pub struct BoundPortalRoute {
    pub route: &'static Route,
    pub page: Arc<PortalPageService>,
}
#[derive(Clone)]
pub struct BoundPortalDownload {
    pub download: &'static Download,
    pub service: PortalFile,
}
/// Every discovered page, staff and portal, which share one pattern space.
/// Anonymous pages are `base/public`'s (`crate::public`), never a route.
pub struct Pages {
    pub staff: Vec<BoundRoute>,
    pub portal: Vec<BoundPortalRoute>,
}
pub struct Downloads {
    pub staff: Vec<BoundDownload>,
    pub portal: Vec<BoundPortalDownload>,
}
impl Pages {
    pub(crate) fn patterns(&self) -> impl Iterator<Item = (Method, &'static str)> + '_ {
        self.staff
            .iter()
            .map(|bound| (bound.route.method, bound.route.path))
            .chain(
                self.portal
                    .iter()
                    .map(|bound| (bound.route.method, bound.route.path)),
            )
    }
}
impl Downloads {
    pub(crate) fn patterns(&self) -> impl Iterator<Item = (Method, &'static str)> + '_ {
        self.staff
            .iter()
            .map(|bound| bound.download.path)
            .chain(self.portal.iter().map(|bound| bound.download.path))
            .map(|path| (Method::Get, path))
    }
}

/// Where a portal visitor with no customer session is sent to sign in.
pub const PORTAL_SIGN_IN: &str = "/portal/sign-in";

/// The host paths no discovered route, download or moved path may overlap.
const HOST_PATHS: [&str; 26] = [
    "/",
    "/login",
    "/login/challenge",
    "/logout",
    "/login/sso/{provider}/start",
    "/login/sso/callback",
    "/login/sso/backchannel/{provider}",
    "/preferences",
    crate::shell::COMPANY_PATH,
    crate::shell::TENANT_PATH,
    "/forgot-password",
    "/reset-password/{token}",
    "/verify-email/{token}",
    "/accept/{token}",
    "/live",
    crate::health::PATH,
    "/fonts/{name}",
    "/favicon.svg",
    "/favicon.ico",
    "/assets/{name}",
    crate::media::STREAM,
    crate::media::ATTACHMENT,
    crate::pdf::RENDER,
    crate::webhooks::PATH,
    crate::impersonation::ENTER,
    crate::impersonation::LEAVE,
];

/// Router-owned paths cannot be shadowed, even by another method. Literal
/// siblings beat parameters; crossed patterns and parameter renames fail boot.
pub fn bind(services: &Services) -> Result<Pages> {
    let mut bound = Pages {
        staff: Vec::new(),
        portal: Vec::new(),
    };
    for entry in services.catalog()?.entries::<Route>(ROUTES)? {
        let route = entry.get::<Route>()?;
        validate_host_free(entry, route.path)?;
        validate_access(services, entry, route.access)?;
        for previous in bound.patterns() {
            validate_pair(previous, (route.method, route.path))?;
        }
        if route.access.portal() {
            bound.portal.push(BoundPortalRoute {
                route,
                page: services.get(route.service)?,
            });
        } else {
            bound.staff.push(BoundRoute {
                route,
                page: services.get(route.service)?,
                sections: Vec::new(),
            });
        }
    }
    for entry in services
        .catalog()?
        .entries::<bilibi_base::menu::MenuItem>(bilibi_base::menu::ITEMS)?
    {
        let item = entry.get::<bilibi_base::menu::MenuItem>()?;
        if let Some(path) = item.route {
            let path = path.split('?').next().unwrap_or(path);
            if let Some(route) = bound
                .staff
                .iter()
                .map(|b| b.route)
                .chain(bound.portal.iter().map(|b| b.route))
                .find(|route| route.method == Method::Get && route.path == path)
            {
                if item.company_scope != route.company_scope {
                    return Err(invalid(format!(
                        "menu {} at {}:{} disagrees with route {path} about company scope",
                        entry.id, entry.provenance.source, entry.provenance.line
                    )));
                }
            }
        }
    }
    bind_page_sections(services, &mut bound.staff)?;
    Ok(bound)
}

fn bind_page_sections(services: &Services, staff: &mut [BoundRoute]) -> Result<()> {
    let catalog = services.catalog()?;
    let routes = catalog.entries::<Route>(ROUTES)?;
    for entry in catalog.entries::<PageSection>(PAGE_SECTIONS)? {
        let section = entry.get::<PageSection>()?;
        let route = routes
            .iter()
            .find(|route| {
                route.id == section.route && route.provenance.module == entry.provenance.module
            })
            .map(|route| route.get::<Route>())
            .transpose()?;
        let page = staff.iter_mut().find(|page| {
            page.route.method == Method::Get
                && route.is_some_and(|route| std::ptr::eq(route, page.route))
        });
        let Some(page) = page.filter(|page| {
            page.route.framed
                && !page.route.path.contains('{')
                && page.page.0.redirect(page.route.operation).is_none()
        }) else {
            return Err(invalid(format!(
                "page section {} at {}:{} must name an owned, framed staff GET page with a fixed path",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        };
        if let Some(query) = section.query {
            if query.is_empty()
                || query.starts_with('?')
                || query.contains('#')
                || format!("{}?{query}", page.route.path)
                    .parse::<axum::http::uri::PathAndQuery>()
                    .is_err()
            {
                return Err(invalid(format!(
                    "page section {} at {}:{} has an invalid tab query",
                    entry.id, entry.provenance.source, entry.provenance.line
                )));
            }
        }
        page.sections.push(section);
    }
    Ok(())
}

/// Downloads are bound after the pages and checked against them: a download
/// is a GET like a page, so the two share one pattern space.
pub fn bind_downloads(services: &Services, pages: &Pages) -> Result<Downloads> {
    let mut bound = Downloads {
        staff: Vec::new(),
        portal: Vec::new(),
    };
    for entry in services.catalog()?.entries::<Download>(DOWNLOADS)? {
        let download = entry.get::<Download>()?;
        validate_host_free(entry, download.path)?;
        validate_access(services, entry, download.access)?;
        for previous in pages.patterns().chain(bound.patterns()) {
            validate_pair(previous, (Method::Get, download.path))?;
        }
        if download.access.portal() {
            let service = match services.get(download.service) {
                Ok(stream) => PortalFile::Stored(stream),
                Err(_) => PortalFile::Generated(services.get(download.service)?),
            };
            bound.portal.push(BoundPortalDownload { download, service });
        } else {
            bound.staff.push(BoundDownload {
                download,
                service: services.get(download.service)?,
            });
        }
    }
    Ok(bound)
}

pub(crate) fn validate_host_free(entry: &bilibi_module_registry::Entry, path: &str) -> Result<()> {
    validate_pattern(path)?;
    if crate::api::reserved(path) {
        return Err(invalid(format!(
            "{} at {}:{} claims the host agent path {path}",
            entry.id, entry.provenance.source, entry.provenance.line
        )));
    }
    for reserved in HOST_PATHS {
        if intersects(path, reserved) {
            return Err(invalid(format!(
                "{} at {}:{} overlaps host path {reserved}",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
/// Step-up wraps a signed-in access once, for an operation some module
/// declared: a nested wrapper would mean nothing more, and an undeclared key
/// could never be configured.
fn validate_access(
    services: &Services,
    entry: &bilibi_module_registry::Entry,
    access: Access,
) -> Result<()> {
    let Access::StepUp { operation, inner } = access else {
        return Ok(());
    };
    let at = format!(
        "{} at {}:{}",
        entry.id, entry.provenance.source, entry.provenance.line
    );
    if matches!(inner, Access::StepUp { .. }) {
        return Err(invalid(format!(
            "{at} steps up an already stepped-up access"
        )));
    }
    let step_up: Arc<bilibi_base::step_up::StepUp> = services.get(bilibi_base::step_up::SERVICE)?;
    if step_up.declared(operation).is_none() {
        return Err(invalid(format!(
            "{at} steps up {operation}, which no module declares"
        )));
    }
    Ok(())
}
pub(crate) fn invalid(message: String) -> Error {
    RegistryError::Contribution(message).into()
}
pub(crate) fn parameter(segment: &str) -> bool {
    segment.starts_with('{')
}
pub(crate) fn validate_pattern(path: &str) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    if !path.starts_with('/')
        || path.contains(['?', '#', '%', '\\'])
        || path.contains("//")
        || (path.len() > 1 && path.ends_with('/'))
    {
        return Err(invalid(format!("invalid page path {path}")));
    }
    for segment in path.split('/').skip(1) {
        if parameter(segment) {
            let name = segment
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or("");
            if name.is_empty()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !names.insert(name)
            {
                return Err(invalid(format!("invalid page parameter in {path}")));
            }
        } else if segment.contains(['{', '}', '*', ':']) || [".", ".."].contains(&segment) {
            return Err(invalid(format!("invalid page segment in {path}")));
        }
    }
    Ok(())
}
fn intersects(a: &str, b: &str) -> bool {
    let a: Vec<_> = a.split('/').collect();
    let b: Vec<_> = b.split('/').collect();
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a == &b || parameter(a) || parameter(b))
}
pub(crate) fn validate_pair(other: (Method, &str), route: (Method, &str)) -> Result<()> {
    let (other_method, other_path) = other;
    let (method, path) = route;
    // Axum shares parameter nodes even for disjoint methods and suffixes.
    for (a, b) in other_path.split('/').zip(path.split('/')) {
        if parameter(a) && parameter(b) && a != b {
            return Err(invalid(format!(
                "conflicting parameter names: {other_path} and {path}"
            )));
        }
        if a != b && !(parameter(a) && parameter(b)) {
            break;
        }
    }
    if other_method != method || !intersects(other_path, path) {
        return Ok(());
    }
    let mut left = false;
    let mut right = false;
    for (a, b) in other_path.split('/').zip(path.split('/')) {
        left |= !parameter(a) && parameter(b);
        right |= parameter(a) && !parameter(b);
    }
    if left == right {
        return Err(invalid(format!(
            "ambiguous routes: {other_path} and {path}"
        )));
    }
    Ok(())
}

pub fn install_public(
    mut router: Router<App>,
    routes: &Pages,
    downloads: &Downloads,
) -> Router<App> {
    for bound in &downloads.portal {
        let bound = bound.clone();
        router = router.route(
            bound.download.path,
            get(boxed(
                move |State(app): State<App>,
                      uri: Uri,
                      headers: HeaderMap,
                      Path(path): Path<HashMap<String, String>>,
                      Query(query): Query<HashMap<String, String>>| {
                    crate::portal::download(app, bound, uri, headers, path, query)
                },
            )),
        );
    }
    for bound in &routes.portal {
        let methods = portal_page_methods(bound.route, &routes.portal);
        let bound = bound.clone();
        router = router.route(
            bound.route.path,
            on(
                methods,
                boxed(
                    move |State(app): State<App>,
                          method: axum::http::Method,
                          uri: Uri,
                          headers: HeaderMap,
                          Path(path): Path<HashMap<String, String>>,
                          Query(query): Query<HashMap<String, String>>,
                          body: Bytes| {
                        let posted = method == axum::http::Method::POST;
                        page_load::during(
                            opens_page(bound.route, posted),
                            crate::portal::dispatch(
                                app, bound, uri, headers, path, query, body, posted,
                            ),
                        )
                    },
                ),
            ),
        );
    }
    router
}

pub fn install_staff(
    mut router: Router<App>,
    routes: &Pages,
    downloads: &Downloads,
) -> Router<App> {
    for bound in &downloads.staff {
        let bound = bound.clone();
        router = router.route(
            bound.download.path,
            get(boxed(
                move |State(app): State<App>,
                      uri: Uri,
                      headers: HeaderMap,
                      Path(path): Path<HashMap<String, String>>,
                      Query(query): Query<HashMap<String, String>>| {
                    download(app, bound, uri, headers, path, query)
                },
            )),
        );
    }
    for bound in &routes.staff {
        let bound = bound.clone();
        router = router.route(
            bound.route.path,
            on(
                browser_methods(bound.route.method),
                boxed(
                    move |State(app): State<App>,
                          method: axum::http::Method,
                          uri: Uri,
                          headers: HeaderMap,
                          Path(path): Path<HashMap<String, String>>,
                          Query(query): Query<HashMap<String, String>>,
                          body: Bytes| {
                        let posted = method == axum::http::Method::POST;
                        page_load::during(
                            opens_page(bound.route, posted),
                            dispatch(
                                app,
                                bound,
                                uri,
                                headers,
                                path,
                                query,
                                body,
                                method == axum::http::Method::HEAD,
                                posted,
                            ),
                        )
                    },
                ),
            ),
        );
    }
    router
}
/// Whether a request only opens a page, which then asks each access question
/// once (`bilibi_database::page_load`). A form it posts back is a save.
fn opens_page(route: &Route, posted: bool) -> bool {
    route.method == Method::Get && !posted
}
pub(crate) fn method_filter(method: Method) -> MethodFilter {
    match method {
        Method::Get => MethodFilter::GET,
        Method::Post => MethodFilter::POST,
        Method::Put => MethodFilter::PUT,
        Method::Patch => MethodFilter::PATCH,
        Method::Delete => MethodFilter::DELETE,
    }
}

/// A browser page also accepts the form post its own markup sends.
fn browser_methods(method: Method) -> MethodFilter {
    match method {
        Method::Get => MethodFilter::GET.or(MethodFilter::POST),
        other => method_filter(other),
    }
}

/// Portal pages use [`browser_methods`], except a GET page whose path already
/// has its own POST route: that page stays GET, so the two handlers do not overlap.
fn portal_page_methods(route: &Route, portal: &[BoundPortalRoute]) -> MethodFilter {
    if route.method == Method::Get
        && portal
            .iter()
            .any(|bound| bound.route.method == Method::Post && bound.route.path == route.path)
    {
        MethodFilter::GET
    } else {
        browser_methods(route.method)
    }
}

/// What a request's access check concluded.
pub enum Admission {
    /// Through, with the proven scope.
    Admitted(Option<bilibi_security::Scope>),
    /// A step-up route outside development, and this session has not
    /// confirmed access within the window: a GET goes to the prompt first.
    StepUp(bilibi_security::Scope),
}

/// `target` names the HTTP navigation being admitted: its step-up check is
/// the audited one that also extends the window. Without it (a live socket's
/// recheck) the window is only read.
pub async fn admit(
    db: &Db,
    app: &App,
    access: Access,
    credential: Option<&str>,
    target: Option<&str>,
) -> Result<Admission> {
    let scope = app
        .security
        .guard(db, credential.ok_or(Error::Unauthorized)?)
        .await?;
    match admit_scope(db, app, access, &scope, target).await? {
        true => Ok(Admission::Admitted(Some(scope))),
        false => Ok(Admission::StepUp(scope)),
    }
}

/// Checks `access` (and any step-up window) against an already-proven `scope`.
pub async fn admit_scope(
    db: &Db,
    app: &App,
    access: Access,
    scope: &bilibi_security::Scope,
    target: Option<&str>,
) -> Result<bool> {
    check_access(db, app, access.base(), scope).await?;
    let Some(operation) = access.step_up() else {
        return Ok(true);
    };
    let holds = match target {
        Some(target) => match app.step_up.require(scope, operation, target).await {
            Ok(()) => true,
            Err(Error::StepUpRequired { .. }) => false,
            Err(error) => return Err(error),
        },
        None => app.step_up.holds(scope, operation).await?,
    };
    Ok(holds)
}

async fn check_access(
    db: &Db,
    app: &App,
    access: Access,
    scope: &bilibi_security::Scope,
) -> Result<()> {
    if matches!(access, Access::SignedIn) {
        return Ok(());
    }
    let client = db.get().await.map_err(Error::from)?;
    match access {
        Access::Capability(key) => admit_capability(&**client, scope, &[key]).await?,
        Access::Operator => {
            bilibi_tenancy::prove_operator(&**client, scope).await?;
        }
        Access::OperatorCapability(bilibi_base::settings_editor::GLOBAL_MANAGE) => {
            let settings = app
                .services
                .get::<bilibi_base::settings::Settings>("base/settings.store")?;
            let parties = app
                .services
                .get::<bilibi_tenancy::PartyProofs>("base/tenancy.parties")?;
            bilibi_base::settings_editor::admit_page(&**client, &settings, &parties, scope).await?;
        }
        Access::OperatorCapability(key) => {
            bilibi_authz::authorize_operator(&**client, scope, key).await?;
        }
        Access::AnyOf(keys) => admit_capability(&**client, scope, keys).await?,
        Access::Owner => {
            bilibi_tenancy::prove_owner(&**client, scope).await?;
        }
        Access::SignedIn => {}
        // `base()` unwrapped the one wrapper boot allows.
        Access::StepUp { .. } => return Err(Error::Internal),
        // Portal pages are bound apart; a staff session never opens one.
        Access::Portal(_) => return Err(Error::Forbidden),
    }
    Ok(())
}

/// A route opens when the actor holds its capability in at least one operating
/// company they have a desk (or all-desks) in, or tenant-wide.
pub(crate) async fn admit_capability(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &bilibi_security::Scope,
    keys: &[&str],
) -> Result<()> {
    if bilibi_company::reaches_work(client, scope, keys).await? {
        return Ok(());
    }
    if keys.len() == 1 {
        bilibi_authz::authorize_key(client, scope, keys[0]).await
    } else {
        bilibi_authz::authorize_any(client, scope, keys).await
    }
}

/// Sends a browser that owes a step-up to the prompt (or to enrollment),
/// carrying the address it asked for so it comes back there.
async fn step_up_redirect(
    app: &App,
    scope: &bilibi_security::Scope,
    uri: &Uri,
) -> Result<Response> {
    let back = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    let destination = app.step_up.prompt(scope, back).await?;
    Ok(axum::response::Redirect::to(&destination).into_response())
}

/// A local prompt address split into its discovered path and decoded query.
/// Providers already validate and return a local address; the host still
/// refuses fragments and non-root paths before resolving it.
pub(crate) fn local_address(address: &str) -> Result<(&str, HashMap<String, String>)> {
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    if !path.starts_with('/') || path.starts_with("//") || address.contains('#') {
        return Err(Error::Forbidden);
    }
    Ok((
        path,
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect(),
    ))
}

pub(crate) const STEP_UP_HEADER: &str = "x-bilibi-step-up";

/// Draws the factor provider's prompt over placeholders inside the requested
/// page's shell. The protected page service is deliberately not called.
async fn step_up_page(
    db: &mut Db,
    app: &App,
    requested: &BoundRoute,
    requested_path: &HashMap<String, String>,
    scope: &bilibi_security::Scope,
    uri: &Uri,
    framed: bool,
) -> Result<Response> {
    let return_to = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    let destination = app.step_up.prompt(scope, return_to).await?;
    let (prompt_path, prompt_query) = local_address(&destination)?;
    let (prompt, prompt_params) = resolve(app, prompt_path)?;
    if !admit_scope(db, app, prompt.route.access, scope, Some(prompt_path)).await? {
        return Err(Error::Forbidden);
    }
    let title = requested
        .page
        .0
        .step_up_title(requested.route.operation, requested_path)
        .unwrap_or_else(|| "Protected page".to_owned());
    let shell = crate::render_fields(db, Some(scope), async |db| {
        let page = prompt
            .page
            .0
            .render(PageRequest {
                db,
                operation: prompt.route.operation,
                scope: Some(scope),
                path: &prompt_params,
                query: &prompt_query,
                body: &[],
                framed,
            })
            .await?;
        let gate = bilibi_ui::Html::render(&bilibi_ui::StepUpGate::rendered_page(
            destination,
            return_to,
            title.clone(),
            page.html,
        ))
        .map_err(|_| Error::Internal)?;
        crate::shell::render(
            db,
            app,
            Some(scope),
            uri.path(),
            if framed {
                PageChrome::Framed
            } else {
                requested.page.0.chrome(requested.route.operation)
            },
            crate::shell::LiveMode::Live { body_digest: None },
            gate.as_str(),
            bilibi_ui::Html::EMPTY,
        )
        .await
    })
    .await?;
    let mut response =
        crate::document_themed(&title, &shell.html, shell.theme, &shell.brand)?.into_response();
    response
        .headers_mut()
        .insert(STEP_UP_HEADER, HeaderValue::from_static("required"));
    *response.status_mut() = StatusCode::OK;
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}

async fn dispatch(
    app: App,
    bound: BoundRoute,
    uri: Uri,
    headers: HeaderMap,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
    body: Bytes,
    head: bool,
    posted: bool,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let credential = token(&headers).ok();
    let framed = crate::page_outcome::is_framed(&headers);
    if framed && !bound.route.framed {
        return Err(Error::Forbidden.into());
    }
    let scope = match admit(
        db,
        &app,
        bound.route.access,
        credential.as_deref(),
        Some(uri.path()),
    )
    .await
    {
        Err(Error::Unauthorized) if bound.route.method == Method::Get => {
            return Ok(crate::auth::sign_in_redirect_to(
                &app,
                &headers,
                credential.is_some(),
                uri.path_and_query().map(|value| value.as_str()),
            ))
        }
        Ok(Admission::StepUp(scope)) if bound.route.method == Method::Get => {
            return Ok(step_up_page(db, &app, &bound, &path, &scope, &uri, framed).await?);
        }
        Ok(Admission::StepUp(scope)) => {
            return crate::page_outcome::recover(
                db,
                &app,
                Some(&scope),
                credential.as_deref(),
                &headers,
                &uri,
                false,
                None,
                Error::Forbidden,
            )
            .await
            .map_err(Into::into);
        }
        Ok(Admission::Admitted(scope)) => scope,
        Err(error) => {
            return crate::page_outcome::admission_error(
                db,
                &app,
                credential.as_deref(),
                &headers,
                &uri,
                bound.route.method == Method::Get,
                bound.route.access,
                "open this page",
                error,
            )
            .await
            .map_err(Into::into);
        }
    };
    if bound.route.method != Method::Get {
        if let Err(error) = origin(&app, &headers) {
            return crate::page_outcome::recover(
                db,
                &app,
                scope.as_ref(),
                credential.as_deref(),
                &headers,
                &uri,
                false,
                None,
                error,
            )
            .await
            .map_err(Into::into);
        }
        if let Some(scope) = &scope {
            if headers.get("x-csrf-token").and_then(|h| h.to_str().ok())
                != Some(scope.csrf.as_str())
            {
                return crate::page_outcome::recover(
                    db,
                    &app,
                    Some(scope),
                    credential.as_deref(),
                    &headers,
                    &uri,
                    false,
                    None,
                    Error::Forbidden,
                )
                .await
                .map_err(Into::into);
            }
        }
    } else if posted {
        origin(&app, &headers)?;
        let Some(scope) = scope.as_ref() else {
            return Err(Error::Forbidden.into());
        };
        let Some(credential) = credential.as_deref() else {
            return Err(Error::Forbidden.into());
        };
        if let crate::form_post::Posted::Acted(response) = crate::form_post::accept(
            db,
            &app,
            crate::form_post::Post {
                bound: &bound,
                uri: &uri,
                path: &path,
                query: &query,
                headers: &headers,
                body: &body,
                framed,
                scope,
                credential,
            },
        )
        .await?
        {
            return Ok(response);
        }
    }
    // The host does not block the page when the session has no desk (ADR 19);
    // the page's own owner enforces workplace access for company-scoped records.
    let signed_in = scope.is_some();
    let (rendered, early) = if bound.route.method == Method::Get {
        let history = signed_in && crate::live::page_history::shown(&app, bound.route)?;
        crate::render_fields(db, scope.as_ref(), async |db| {
            let page = match bilibi_ui::with_page_history(
                history,
                bound.page.0.render(PageRequest {
                    db,
                    operation: bound.route.operation,
                    scope: scope.as_ref(),
                    path: &path,
                    query: &query,
                    body: &body,
                    framed,
                }),
            )
            .await
            {
                // The page's own facade asked for step-up while rendering.
                Err(Error::StepUpRequired { reason, .. }) if reason != "impersonating" => {
                    let scope = scope.as_ref().ok_or(Error::Forbidden)?;
                    return Ok((
                        None,
                        Some(
                            Box::pin(step_up_page(db, &app, &bound, &path, scope, &uri, framed))
                                .await?,
                        ),
                    ));
                }
                Err(Error::NotFound) => {
                    return match crate::auth::missing_record_redirect(&app, bound.route.path, &path)
                    {
                        Some(response) => Ok((None, Some(response))),
                        None => crate::page_outcome::recover(
                            db,
                            &app,
                            scope.as_ref(),
                            credential.as_deref(),
                            &headers,
                            &uri,
                            true,
                            None,
                            Error::NotFound,
                        )
                        .await
                        .map(|response| (None, Some(response))),
                    }
                }
                Ok(page) => page,
                Err(error) => {
                    return crate::page_outcome::recover(
                        db,
                        &app,
                        scope.as_ref(),
                        credential.as_deref(),
                        &headers,
                        &uri,
                        true,
                        None,
                        error,
                    )
                    .await
                    .map(|response| (None, Some(response)));
                }
            };
            if let Some(destination) = bound.page.0.redirect(bound.route.operation) {
                let mut response = axum::response::Redirect::to(destination).into_response();
                if signed_in {
                    crate::perf::mark_signed_in(&mut response);
                }
                return Ok((None, Some(response)));
            }
            let body_digest = page.live.then(|| bilibi_ui::body_digest(&page.html));
            let shell = crate::shell::render(
                db,
                &app,
                scope.as_ref(),
                uri.path(),
                if framed {
                    PageChrome::Framed
                } else {
                    bound.page.0.chrome(bound.route.operation)
                },
                if page.live {
                    crate::shell::LiveMode::Live {
                        body_digest: body_digest.as_deref(),
                    }
                } else {
                    crate::shell::LiveMode::Static
                },
                &page.html,
                topbar_actions(&bound, framed),
            )
            .await?;
            Ok((Some((page, shell)), None))
        })
        .await?
    } else {
        let page = match crate::render_fields(db, scope.as_ref(), async |db| {
            bound
                .page
                .0
                .render(PageRequest {
                    db,
                    operation: bound.route.operation,
                    scope: scope.as_ref(),
                    path: &path,
                    query: &query,
                    body: &body,
                    framed,
                })
                .await
        })
        .await
        {
            Ok(page) => page,
            Err(error) => {
                return crate::page_outcome::recover(
                    db,
                    &app,
                    scope.as_ref(),
                    credential.as_deref(),
                    &headers,
                    &uri,
                    false,
                    None,
                    error,
                )
                .await
                .map_err(Into::into);
            }
        };
        if let Some(destination) = bound.page.0.redirect(bound.route.operation) {
            let mut response = axum::response::Redirect::to(destination).into_response();
            if signed_in {
                crate::perf::mark_signed_in(&mut response);
            }
            return Ok(response);
        }
        let body_digest = page.live.then(|| bilibi_ui::body_digest(&page.html));
        let shell = crate::shell::render(
            db,
            &app,
            scope.as_ref(),
            uri.path(),
            if framed {
                PageChrome::Framed
            } else {
                bound.page.0.chrome(bound.route.operation)
            },
            if page.live {
                crate::shell::LiveMode::Live {
                    body_digest: body_digest.as_deref(),
                }
            } else {
                crate::shell::LiveMode::Static
            },
            &page.html,
            topbar_actions(&bound, framed),
        )
        .await?;
        (Some((page, shell)), None)
    };
    if let Some(response) = early {
        return Ok(response);
    }
    let (page, shell) = rendered.ok_or(Error::Internal)?;
    if let (Some(credential), Some(scope)) = (&credential, &scope) {
        let client = db.get().await.map_err(Error::from)?;
        app.security
            .sessions
            .touch(&**client, credential, scope)
            .await?;
    }
    if !head && !posted {
        if let Some(scope) = &scope {
            crate::recents::remember(&app, db, scope, uri.path()).await;
            if !framed {
                crate::recents::note_page(scope, uri.path(), uri.query());
            }
        }
    }
    let title = page
        .title
        .as_deref()
        .or_else(|| bound.page.0.title(bound.route.operation))
        .unwrap_or(shell.brand.product());
    // A missing record or a refused action elsewhere sent the visitor here with
    // its message (a one-shot cookie), or a live action redirected here with a
    // success of its own (held by `landing`).
    let waiting = crate::auth::waiting_flash(&headers).filter(|_| !framed && !head);
    let landed = match (&waiting, credential.as_deref()) {
        (None, Some(credential)) if !framed && !head && crate::auth::navigating(&headers) => {
            app.landing.take(credential, uri.path())
        }
        _ => None,
    };
    let html = match (waiting, &landed) {
        (Some(message), _) => flash_group(&shell.html, StatusKind::Error, message)?,
        (None, Some((kind, message))) => flash_group(&shell.html, *kind, message)?,
        // The outlet is permanent: the connection banners live in it, so a
        // dropped socket is announced on every page, not only after a redirect.
        (None, None) => flash_group(&shell.html, StatusKind::Info, "")?,
    };
    let mut response =
        crate::document_themed(title, &html, shell.theme, &shell.brand)?.into_response();
    if waiting.is_some() {
        crate::auth::clear_flash(&mut response);
    }
    if framed {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-bilibi-framed"),
            header::HeaderValue::from_static("true"),
        );
    }
    *response.status_mut() = StatusCode::OK;
    if signed_in {
        crate::perf::mark_signed_in(&mut response);
    }
    Ok(response)
}

/// A download: access is proven for this request, then the owner reads the
/// bytes through its facade, then the file's own headers go out. No
/// missing-record redirect applies. A capability refusal at admission shows the
/// permission card in the shell for a signed-in browser (`page_outcome::admission_error`);
/// any other forbidden or missing file is a bare 403 or 404. An owner's refusal
/// with a reason (`Error::Refused`) shows its sentence on the error card in the shell.
async fn download(
    app: App,
    bound: BoundDownload,
    uri: Uri,
    headers: HeaderMap,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let credential = token(&headers).ok();
    let scope = match admit(
        db,
        &app,
        bound.download.access,
        credential.as_deref(),
        Some(uri.path()),
    )
    .await
    {
        Err(Error::Unauthorized) => {
            return Ok(crate::auth::sign_in_redirect_to(
                &app,
                &headers,
                credential.is_some(),
                uri.path_and_query().map(|value| value.as_str()),
            ))
        }
        Ok(Admission::StepUp(scope)) => return Ok(step_up_redirect(&app, &scope, &uri).await?),
        Ok(Admission::Admitted(scope)) => scope,
        Err(Error::Forbidden) if matches!(bound.download.access.base(), Access::Capability(_)) => {
            return crate::page_outcome::admission_error(
                db,
                &app,
                credential.as_deref(),
                &headers,
                &uri,
                true,
                bound.download.access,
                "download this file",
                Error::Forbidden,
            )
            .await
            .map_err(Into::into);
        }
        Err(error) => return Err(error.into()),
    };
    // Registration refuses a public download; a scope is always proven here.
    let (Some(scope), Some(credential)) = (scope, credential) else {
        return Err(Error::Forbidden.into());
    };
    let file = match bound
        .service
        .0
        .serve(DownloadRequest {
            db,
            operation: bound.download.operation,
            scope: &scope,
            path: &path,
            query: &query,
        })
        .await
    {
        Ok(file) => file,
        Err(Error::Unauthorized) => {
            if app.security.guard(db, &credential).await.is_ok() {
                return Err(Error::Forbidden.into());
            }
            return Ok(crate::auth::sign_in_redirect_to(
                &app,
                &headers,
                true,
                uri.path_and_query().map(|value| value.as_str()),
            ));
        }
        Err(Error::Refused(message)) => {
            return Ok(crate::page_outcome::refused_download(
                db,
                &app,
                &scope,
                &credential,
                &headers,
                &uri,
                message,
                bound.service.0.refusal_way_back(bound.download.operation),
            )
            .await?)
        }
        Err(error) => return Err(error.into()),
    };
    // A download is user activity; the guard above never renewed the session.
    let client = db.get().await.map_err(Error::from)?;
    app.security
        .sessions
        .touch(&**client, &credential, &scope)
        .await?;
    let delivery = file.headers();
    let mut response = (StatusCode::OK, file.bytes).into_response();
    *response.status_mut() = StatusCode::OK;
    for (name, value) in delivery {
        // `FileBody::headers` cleans every value; an unrepresentable one is a
        // host fault, not a reason to send the file under default headers.
        let value = HeaderValue::from_str(&value).map_err(|_| Error::Internal)?;
        response
            .headers_mut()
            .insert(HeaderName::from_static(name), value);
    }
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}

/// The page with one flash group after it, the outlet for a message that
/// arrived with the visitor.
fn flash_group(page: &str, kind: StatusKind, message: &str) -> Result<String> {
    Ok(format!("{page}{}", redirect_flash(kind, message)?))
}

pub(crate) fn redirect_flash(kind: StatusKind, message: &str) -> Result<bilibi_ui::Html> {
    let mut flash = bilibi_ui::FlashMap::default();
    match kind {
        StatusKind::Error => flash.error = message,
        StatusKind::Warning => flash.warning = message,
        StatusKind::Success => flash.success = message,
        StatusKind::Info => flash.info = message,
    }
    bilibi_ui::Html::render(&bilibi_ui::FloatingFlashGroup {
        id: "flash-redirect",
        flash,
    })
    .map_err(|_| Error::Internal)
}

/// Whether `address` matches a discovered staff GET page or download route.
pub(crate) fn has_get_or_download(app: &App, address: &str) -> bool {
    let path = address.split(['?', '#']).next().unwrap_or(address);
    let pages = app
        .routes
        .staff
        .iter()
        .filter(|bound| bound.route.method == Method::Get)
        .map(|bound| bound.route.path);
    let downloads = app.downloads.staff.iter().map(|bound| bound.download.path);
    resolve_in(pages.chain(downloads), |pattern| *pattern, path).is_ok()
}

/// Whether `address` can be the first page after sign-in. A discovered staff
/// page or download is followed only when this session [`may_open`] it. A
/// path that names neither (the invitation link, a host path) is followed.
pub(crate) async fn may_resume(
    db: &Db,
    app: &App,
    scope: &bilibi_security::Scope,
    address: &str,
) -> bool {
    let path = address.split(['?', '#']).next().unwrap_or(address);
    let pages = app
        .routes
        .staff
        .iter()
        .filter(|bound| bound.route.method == Method::Get)
        .map(|bound| (bound.route.path, bound.route.access));
    let downloads = app
        .downloads
        .staff
        .iter()
        .map(|bound| (bound.download.path, bound.download.access));
    match resolve_in(pages.chain(downloads), |entry| entry.0, path) {
        Ok(((_, access), _)) => may_open(db, app, access, scope).await,
        Err(Error::NotFound) => true,
        Err(_) => false,
    }
}

/// Whether sending `scope` to a page or download of this access would not be
/// refused. A pending step-up counts as open: the page asks for it.
pub(crate) async fn may_open(
    db: &Db,
    app: &App,
    access: Access,
    scope: &bilibi_security::Scope,
) -> bool {
    admit_scope(db, app, access, scope, None).await.is_ok()
}

/// Resolve the same discovered GET routes as HTTP, with literal siblings first.
pub fn resolve(app: &App, path: &str) -> Result<(BoundRoute, HashMap<String, String>)> {
    resolve_page(&app.routes.staff, |bound| bound.route, path)
}
/// [`resolve`] among the portal's routes (ADR 16), for the portal socket.
pub fn resolve_portal(
    app: &App,
    path: &str,
) -> Result<(BoundPortalRoute, HashMap<String, String>)> {
    resolve_page(&app.routes.portal, |bound| bound.route, path)
}
fn resolve_page<T: Clone>(
    routes: &[T],
    route_of: fn(&T) -> &'static Route,
    path: &str,
) -> Result<(T, HashMap<String, String>)> {
    let pages = routes
        .iter()
        .filter(|bound| route_of(bound).method == Method::Get);
    resolve_in(pages, |bound| route_of(bound).path, path)
        .map(|(bound, params)| (bound.clone(), params))
}
fn resolve_in<T>(
    entries: impl Iterator<Item = T>,
    path_of: impl Fn(&T) -> &'static str,
    path: &str,
) -> Result<(T, HashMap<String, String>)> {
    if !path.starts_with('/')
        || path.len() > 2048
        || path.contains(['?', '#', '\\'])
        || path.contains("//")
    {
        return Err(Error::Invalid);
    }
    let segments: Vec<_> = path.split('/').map(decode_segment).collect::<Result<_>>()?;
    let mut matches = Vec::new();
    for entry in entries {
        let pattern: Vec<_> = path_of(&entry).split('/').collect();
        if pattern.len() != segments.len() {
            continue;
        }
        let mut params = HashMap::new();
        let mut specificity = 0;
        let mut valid = true;
        for (pattern, value) in pattern.into_iter().zip(&segments) {
            if parameter(pattern) {
                if value.is_empty() || [".", ".."].contains(&value.as_str()) {
                    valid = false;
                    break;
                }
                params.insert(pattern[1..pattern.len() - 1].into(), value.clone());
            } else if pattern == value {
                specificity += 1;
            } else {
                valid = false;
                break;
            }
        }
        if valid {
            matches.push((specificity, entry, params));
        }
    }
    matches
        .into_iter()
        .max_by_key(|(score, _, _)| *score)
        .map(|(_, entry, params)| (entry, params))
        .ok_or(Error::NotFound)
}

pub(crate) fn decode_segment(segment: &str) -> Result<String> {
    let mut bytes = Vec::with_capacity(segment.len());
    let mut input = segment.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = input
                .next()
                .and_then(|v| (v as char).to_digit(16))
                .ok_or(Error::Invalid)?;
            let low = input
                .next()
                .and_then(|v| (v as char).to_digit(16))
                .ok_or(Error::Invalid)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    let value = String::from_utf8(bytes).map_err(|_| Error::Invalid)?;
    if value.contains(['/', '\\']) || value.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    Ok(value)
}

/// The page's top-bar controls for the shell; a framed render has no top bar.
pub fn topbar_actions(bound: &BoundRoute, framed: bool) -> bilibi_ui::Html {
    if framed {
        return bilibi_ui::Html::default();
    }
    bound
        .page
        .0
        .topbar_actions(bound.route.operation)
        .unwrap_or_default()
}
