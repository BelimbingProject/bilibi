//! Portal pages and downloads (ADR 16): a tenant's customers on `/portal/...`.
//! The host reads only the portal cookie here, refuses a staff session, seals
//! a `PortalScope` and asks Authz for the route's portal capability before
//! the owner renders. This mirrors the staff
//! dispatch in `routes.rs`.
use crate::{
    live, origin, routes,
    routes::{BoundPortalDownload, BoundPortalRoute, PORTAL_SIGN_IN},
    App, HttpError,
};
use axum::{
    body::Bytes,
    extract::{ws::WebSocketUpgrade, Form, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
};
use bilibi_base::menu;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_module_registry::contributions::{Access, Download, Method, Route};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    download::DownloadRequest, page::PageRequest, Html, PortalDocument, PortalLayout, PortalLink,
};
use std::collections::{BTreeSet, HashMap};

/// The portal home, where a customer lands after signing in.
pub const HOME: &str = "/portal";

/// The customer's session cookie. The public listener alone reads it; its
/// `__Host-` prefix binds it to the public hostname.
pub const COOKIE: &str = "__Host-bilibi_customer";

/// The portal cookie's token. The staff cookie is never read here.
pub fn token(headers: &HeaderMap) -> Result<String> {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| {
            h.split(';').find_map(|cookie| {
                cookie
                    .trim()
                    .strip_prefix(COOKIE)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(str::to_owned)
            })
        })
        .filter(|s| s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or(Error::Unauthorized)
}

enum Admission {
    Admitted,
    StepUp,
    Onboarding(String),
}

pub(crate) async fn session(db: &Db, app: &App, credential: &str) -> Result<PortalScope> {
    let portal = app.security.guard_portal(db, credential).await?;
    // A customer of one tenant is nobody on another tenant's site.
    if app.public_scope()?.tenant() != portal.scope().tenant() {
        return Err(Error::Unauthorized);
    }
    Ok(portal)
}

enum Handler<'a> {
    Page(&'a Route),
    Download(&'a Download),
}

async fn admit(
    db: &Db,
    app: &App,
    handler: Handler<'_>,
    portal: &PortalScope,
    path: &str,
    address: &str,
    http: bool,
) -> Result<Admission> {
    let (access, factor) = match handler {
        Handler::Page(route) => (
            route.access,
            route.method == Method::Get
                && (matches!(
                    route.path,
                    bilibi_portal::TWO_FACTOR_PATH
                        | bilibi_portal::SETUP_PATH
                        | bilibi_portal::CONFIRM_PATH
                ) || app.portal_factor_routes.contains(&route.path)),
        ),
        Handler::Download(download) => (download.access, false),
    };
    let key = check_access(db, app, access, portal).await?;
    let destination = if app.portal_gates.is_empty() || factor {
        None
    } else {
        let return_path = address.split_once('?').map_or(address, |(path, _)| path);
        let return_to = (!crate::credential_path(&app.credential_paths, path)
            && (return_path == path
                || !crate::credential_path(&app.credential_paths, return_path)))
        .then_some(address);
        bilibi_portal::evaluate_portal_gates(
            &app.portal_gates,
            db,
            &app.services,
            portal,
            path,
            return_to,
        )
        .await?
    };
    if let Some(destination) = destination {
        if key != bilibi_portal::PORTAL_ACCOUNT {
            let client = db.get().await?;
            bilibi_authz::authorize_key(&**client, portal.scope(), bilibi_portal::PORTAL_ACCOUNT)
                .await?;
        }
        return Ok(Admission::Onboarding(destination));
    }
    if holds_step_up(app, access, portal, http.then_some(path)).await? {
        Ok(Admission::Admitted)
    } else {
        Ok(Admission::StepUp)
    }
}

async fn check_access(
    db: &Db,
    app: &App,
    access: Access,
    portal: &PortalScope,
) -> Result<&'static str> {
    let Access::Portal(key) = access.base() else {
        return Err(Error::Forbidden);
    };
    // A portal that is off answers 404 to its own customers too (issue 137,
    // behaviour 1), before any capability is decided.
    if !portal_on(db, app, portal).await? {
        return Err(Error::NotFound);
    }
    let client = db.get().await.map_err(Error::from)?;
    bilibi_authz::authorize_key(&**client, portal.scope(), key).await?;
    Ok(key)
}

async fn holds_step_up(
    app: &App,
    access: Access,
    portal: &PortalScope,
    target: Option<&str>,
) -> Result<bool> {
    if let Some(operation) = access.step_up() {
        let holds = match target {
            Some(target) => match app.step_up.require(portal.scope(), operation, target).await {
                Ok(()) => true,
                Err(Error::StepUpRequired { .. }) => false,
                Err(error) => return Err(error),
            },
            None => app.step_up.holds(portal.scope(), operation).await?,
        };
        if !holds {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Draws the portal factor prompt over placeholders in the requested portal
/// layout without rendering the protected page owner.
async fn step_up_page(
    db: &mut Db,
    app: &App,
    requested: &BoundPortalRoute,
    requested_path: &HashMap<String, String>,
    portal: &PortalScope,
    uri: &Uri,
) -> Result<Response> {
    let return_to = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    let destination = app.step_up.prompt(portal.scope(), return_to).await?;
    if !destination.starts_with("/portal/") {
        return Err(Error::Forbidden);
    }
    let (prompt_path, prompt_query) = routes::local_address(&destination)?;
    let (prompt, prompt_params) = routes::resolve_portal(app, prompt_path)?;
    if !matches!(
        admit(
            db,
            app,
            Handler::Page(prompt.route),
            portal,
            prompt_path,
            &destination,
            true
        )
        .await?,
        Admission::Admitted
    ) {
        return Err(Error::Forbidden);
    }
    let title = requested
        .page
        .0
        .step_up_title(requested.route.operation, requested_path)
        .unwrap_or_else(|| "Protected page".to_owned());
    let (site, logo, body) = crate::render_fields(db, Some(portal.scope()), async |db| {
        let page = prompt
            .page
            .0
            .render(PageRequest {
                db,
                operation: prompt.route.operation,
                scope: Some(portal),
                path: &prompt_params,
                query: &prompt_query,
                body: &[],
                framed: false,
            })
            .await?;
        let gate = Html::render(&bilibi_ui::StepUpGate::rendered_page(
            destination,
            return_to,
            title.clone(),
            page.html,
        ))
        .map_err(|_| Error::Internal)?;
        let (site, logo) = site_brand(db, app, portal).await?;
        let body = layout(
            db,
            app,
            portal,
            &site,
            logo.as_deref(),
            uri.path(),
            crate::shell::LiveMode::Live { body_digest: None },
            gate.as_str(),
        )
        .await?;
        Ok((site, logo, body))
    })
    .await?;
    let html = Html::render(&PortalDocument {
        title: &title,
        site: &site,
        logo: logo.as_deref(),
        body: &body,
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(html.as_str().to_owned()).into_response();
    response.headers_mut().insert(
        routes::STEP_UP_HEADER,
        axum::http::HeaderValue::from_static("required"),
    );
    *response.status_mut() = StatusCode::OK;
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}

/// The portal's live side (ADR 16): `/portal/live` with the customer's
/// session, portal routes and panels only, and the portal layout around each
/// reply. No shell panels; a step-up a page's facade asks for is confirmed on
/// the portal's own prompt.
pub struct Portal;
impl live::Side for Portal {
    type Context = PortalScope;
    const SHELL: bool = false;
    fn resolve(app: &App, path: &str) -> Result<live::Resolved<PortalScope>> {
        let (bound, params) = routes::resolve_portal(app, path)?;
        Ok(live::Resolved {
            route: bound.route,
            page: bound.page,
            params,
        })
    }
    async fn admit(
        db: &Db,
        app: &App,
        route: &Route,
        token: &str,
        path: &str,
        address: &str,
    ) -> Result<live::Gate<PortalScope>> {
        let portal = session(db, app, token).await?;
        Ok(
            match admit(db, app, Handler::Page(route), &portal, path, address, false).await? {
                Admission::Admitted => live::Gate::Open(Some(portal)),
                Admission::StepUp => live::Gate::StepUp,
                Admission::Onboarding(destination) => live::Gate::Reload(destination),
            },
        )
    }
    async fn check_scope(db: &Db, app: &App, access: Access, context: &PortalScope) -> Result<()> {
        check_access(db, app, access, context).await?;
        if holds_step_up(app, access, context, None).await? {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    async fn touch(db: &Db, app: &App, token: &str, context: &PortalScope) -> Result<()> {
        let client = db.get().await.map_err(Error::from)?;
        app.security
            .sessions
            .touch(&**client, token, context.scope())
            .await
    }
    fn scope(context: &PortalScope) -> &bilibi_security::Scope {
        context.scope()
    }
    fn supports_body_only(_app: &App, _path: &str, _framed: bool) -> bool {
        true
    }
    async fn chrome(
        db: &mut Db,
        app: &App,
        context: &PortalScope,
        path: &str,
        _framed: bool,
        html: &str,
    ) -> Result<String> {
        let (site, logo) = site_brand(db, app, context).await?;
        layout(
            db,
            app,
            context,
            &site,
            logo.as_deref(),
            path,
            crate::shell::LiveMode::Live { body_digest: None },
            html,
        )
        .await
    }
    async fn prompt(app: &App, context: &PortalScope, back: &str) -> Option<String> {
        app.step_up
            .prompt(context.scope(), back)
            .await
            .ok()
            .filter(|destination| destination.starts_with("/portal/"))
    }
}

/// `GET /portal/live`: the portal's live socket. It proves the customer's
/// portal session only; each page and panel it mounts has its own gate, and
/// it acts for nobody else. A portal page is never framed.
pub async fn upgrade(
    State(app): State<App>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let token = token(&headers)?;
    let portal = session(db, &app, &token).await?;
    if !portal_on(db, &app, &portal).await? {
        return Err(Error::NotFound.into());
    }
    let site = app.public_scope()?;
    let policy = live::Policy::read(db, &app).await?;
    let Some(slot) = app.live.admit(&token, portal.scope(), &policy) else {
        return Ok((StatusCode::TOO_MANY_REQUESTS, live::TOO_MANY_SOCKETS).into_response());
    };
    let identity = live::Identity::of(portal.scope());
    Ok(ws
        .max_message_size(live::FRAME_LIMIT)
        .max_frame_size(live::FRAME_LIMIT)
        .on_upgrade(move |socket| {
            // The socket runs in its own task: it keeps the site it opened on.
            crate::public::PUBLIC_SITE.scope(site, async move {
                live::run::<Portal>(app, token, identity, socket, false, slot, policy).await
            })
        }))
}

/// A visitor with no customer session goes to the portal sign-in, which
/// knows the site the customer last signed in to.
fn sign_in() -> Response {
    Redirect::to(PORTAL_SIGN_IN).into_response()
}

pub async fn dispatch(
    app: App,
    bound: BoundPortalRoute,
    uri: Uri,
    headers: HeaderMap,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
    body: Bytes,
    posted: bool,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let get = bound.route.method == Method::Get;
    // A write from another site is refused before any authorization
    // decision is made or logged.
    if !get {
        origin(&app, &headers)?;
    }
    let credential = match token(&headers) {
        Err(Error::Unauthorized) if get => return Ok(sign_in()),
        result => result?,
    };
    let portal = match session(db, &app, &credential).await {
        Err(Error::Unauthorized) if get => return Ok(sign_in()),
        result => result?,
    };
    if !get
        && headers.get("x-csrf-token").and_then(|h| h.to_str().ok())
            != Some(portal.scope().csrf.as_str())
    {
        return Err(Error::Forbidden.into());
    }
    // Boot refuses a framed portal route; a framed request is refused too.
    if matches!(
        headers.get("sec-fetch-dest").and_then(|h| h.to_str().ok()),
        Some("iframe" | "frame")
    ) {
        return Err(Error::Forbidden.into());
    }
    let return_to = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    match admit(
        db,
        &app,
        Handler::Page(bound.route),
        &portal,
        uri.path(),
        return_to,
        true,
    )
    .await?
    {
        Admission::Admitted => {}
        Admission::Onboarding(destination) if get => return Ok(onboarding_redirect(&destination)),
        Admission::StepUp if get => {
            return Ok(step_up_page(db, &app, &bound, &path, &portal, &uri).await?);
        }
        Admission::Onboarding(_) | Admission::StepUp => return Err(Error::Forbidden.into()),
    }
    if posted && get {
        origin(&app, &headers)?;
        #[rustfmt::skip]
        let acted = crate::form_post::accept_portal(db, &app, &bound, &uri, &path, &query, &headers, &body, &portal, &credential).await?;
        if let crate::form_post::Posted::Acted(response) = acted {
            return Ok(response);
        }
    }
    let (rendered, early) = if get {
        crate::render_fields(db, Some(portal.scope()), async |db| {
            let page = match bound
                .page
                .0
                .render(PageRequest {
                    db,
                    operation: bound.route.operation,
                    scope: Some(&portal),
                    path: &path,
                    query: &query,
                    body: &body,
                    framed: false,
                })
                .await
            {
                // The page's own facade asked for step-up while rendering.
                Err(Error::StepUpRequired { .. }) => {
                    return Ok((
                        None,
                        Some(Box::pin(step_up_page(db, &app, &bound, &path, &portal, &uri)).await?),
                    ));
                }
                // A record or part that is not there (or a part its tenant
                // turned off) is drawn inside the portal layout.
                Err(Error::NotFound) if crate::errors::accepts_html(&headers) => {
                    let response = not_found_page(db, &app, &portal, &credential, uri.path())
                        .await
                        .map_err(|_| Error::NotFound)?;
                    return Ok((None, Some(response)));
                }
                page => page?,
            };
            if let Some(destination) = bound.page.0.redirect(bound.route.operation) {
                let mut response = Redirect::to(destination).into_response();
                crate::perf::mark_signed_in(&mut response);
                return Ok((None, Some(response)));
            }
            let (site, logo) = site_brand(db, &app, &portal).await?;
            let body_digest = page.live.then(|| bilibi_ui::body_digest(&page.html));
            let html = layout(
                db,
                &app,
                &portal,
                &site,
                logo.as_deref(),
                uri.path(),
                if page.live {
                    crate::shell::LiveMode::Live {
                        body_digest: body_digest.as_deref(),
                    }
                } else {
                    crate::shell::LiveMode::Static
                },
                &page.html,
            )
            .await?;
            Ok((Some((page, html, site, logo)), None))
        })
        .await?
    } else {
        let page = crate::render_fields(db, Some(portal.scope()), async |db| {
            bound
                .page
                .0
                .render(PageRequest {
                    db,
                    operation: bound.route.operation,
                    scope: Some(&portal),
                    path: &path,
                    query: &query,
                    body: &body,
                    framed: false,
                })
                .await
        })
        .await?;
        if let Some(destination) = bound.page.0.redirect(bound.route.operation) {
            let mut response = Redirect::to(destination).into_response();
            crate::perf::mark_signed_in(&mut response);
            return Ok(response);
        }
        let (site, logo) = site_brand(db, &app, &portal).await?;
        let body_digest = page.live.then(|| bilibi_ui::body_digest(&page.html));
        let html = layout(
            db,
            &app,
            &portal,
            &site,
            logo.as_deref(),
            uri.path(),
            if page.live {
                crate::shell::LiveMode::Live {
                    body_digest: body_digest.as_deref(),
                }
            } else {
                crate::shell::LiveMode::Static
            },
            &page.html,
        )
        .await?;
        (Some((page, html, site, logo)), None)
    };
    if let Some(response) = early {
        return Ok(response);
    }
    let (page, html, site, logo) = rendered.ok_or(Error::Internal)?;
    let client = db.get().await.map_err(Error::from)?;
    app.security
        .sessions
        .touch(&**client, &credential, portal.scope())
        .await?;
    let title = page
        .title
        .as_deref()
        .or_else(|| bound.page.0.title(bound.route.operation))
        .unwrap_or("Bilibi");
    let html = Html::render(&PortalDocument {
        title,
        site: &site,
        logo: logo.as_deref(),
        body: &html,
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(html.as_str().to_owned()).into_response();
    *response.status_mut() = StatusCode::OK;
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}

/// The 404 card inside the portal layout, with the portal menu and a way back
/// to the portal home, for a signed-in customer's page request.
async fn not_found_page(
    db: &mut Db,
    app: &App,
    portal: &PortalScope,
    credential: &str,
    path: &str,
) -> Result<Response> {
    let status = StatusCode::NOT_FOUND;
    let copy = bilibi_ui::portal_copy_for(status.as_u16(), true);
    let title = format!("{} {}", status.as_u16(), copy.heading);
    let card = bilibi_ui::error_card(copy, status.as_u16()).map_err(|_| Error::Internal)?;
    let body = Html::render(&bilibi_ui::Page {
        id: "portal-error",
        variant: bilibi_ui::PageVariant::Detail,
        class: "",
        body: card,
    })
    .map_err(|_| Error::Internal)?;
    let (site, logo) = site_brand(db, app, portal).await?;
    let html = layout(
        db,
        app,
        portal,
        &site,
        logo.as_deref(),
        path,
        crate::shell::LiveMode::Static,
        body.as_str(),
    )
    .await?;
    let client = db.get().await.map_err(Error::from)?;
    app.security
        .sessions
        .touch(&**client, credential, portal.scope())
        .await?;
    let html = Html::render(&PortalDocument {
        title: &title,
        site: &site,
        logo: logo.as_deref(),
        body: &html,
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(html.as_str().to_owned()).into_response();
    *response.status_mut() = status;
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}

/// The public router's fallback. A signed-in customer who opens a `/portal`
/// address no route matches sees the 404 card inside the portal layout;
/// anything else answers a bare 404 for `errors::pages` to draw.
pub(crate) async fn unrouted(
    State(app): State<App>,
    method: axum::http::Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let not_found = StatusCode::NOT_FOUND.into_response();
    if !bilibi_module_registry::contributions::in_portal(uri.path())
        || (method != axum::http::Method::GET && method != axum::http::Method::HEAD)
        || !crate::errors::accepts_html(&headers)
    {
        return not_found;
    }
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Ok(credential) = token(&headers) else {
        return not_found;
    };
    let Ok(portal) = session(db, &app, &credential).await else {
        return not_found;
    };
    // A portal that is off stays a bare 404 for its customers too.
    if !portal_on(db, &app, &portal).await.unwrap_or(false) {
        return not_found;
    }
    not_found_page(db, &app, &portal, &credential, uri.path())
        .await
        .unwrap_or(not_found)
}

/// The title of the customer's portal: its site's (Core Portal),
/// or the tenant's name while the tenant has none.
/// Whether the customer's portal site is on.
async fn portal_on(db: &Db, app: &App, portal: &PortalScope) -> Result<bool> {
    let access: std::sync::Arc<bilibi_portal::PortalService> =
        app.services.get(bilibi_portal::SERVICE)?;
    Ok(access
        .site_of(db, portal)
        .await?
        .is_some_and(|site| site.enabled))
}

/// The portal's title (the tenant's name until its site names another) and
/// its logo link, if it has one.
pub(crate) async fn site_brand(
    db: &Db,
    app: &App,
    portal: &PortalScope,
) -> Result<(String, Option<String>)> {
    let access: std::sync::Arc<bilibi_portal::PortalService> =
        app.services.get(bilibi_portal::SERVICE)?;
    Ok(match access.site_of(db, portal).await? {
        Some(site) => (site.title, site.logo_url),
        None => (portal.scope().tenant_name.clone(), None),
    })
}

/// The portal layout around an owner's page: the portal's title, the portal
/// menu the customer may see (decided like the staff menu, against the
/// customer's effective capabilities, which hold portal keys only) and the
/// account's links, with the portal's logo when it has one.
pub(crate) async fn layout(
    db: &Db,
    app: &App,
    portal: &PortalScope,
    title: &str,
    logo: Option<&str>,
    path: &str,
    live: crate::shell::LiveMode<'_>,
    body: &str,
) -> Result<String> {
    let (live, body_digest) = match live {
        crate::shell::LiveMode::Static => (false, ""),
        crate::shell::LiveMode::Live { body_digest } => (true, body_digest.unwrap_or("")),
    };
    let scope = portal.scope();
    let capabilities = {
        let client = db.get().await.map_err(Error::from)?;
        bilibi_authz::effective_capabilities(&**client, scope).await?
    };
    let tree = app
        .menu
        .visible_portal_tree(&|key| capabilities.contains(key));
    // The owners' own visibility checks (a part the tenant turned off) are
    // asked only for the items the customer's capabilities already show.
    let hidden = if app.portal_menu_checks.is_empty() {
        BTreeSet::new()
    } else {
        let mut shown = BTreeSet::new();
        ids(&tree, &mut shown);
        bilibi_portal::hidden_portal_items(
            &app.portal_menu_checks,
            db,
            &app.services,
            portal,
            &shown,
        )
        .await?
    };
    let mut links = Vec::new();
    flatten(&tree, &hidden, &mut links);
    // The longest route that is the page or an ancestor of it is current, so
    // a record under a menu page keeps that page marked.
    let current = links
        .iter()
        .enumerate()
        .filter(|(_, link)| {
            path == link.route
                || path
                    .strip_prefix(link.route.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|(_, link)| link.route.len())
        .map(|(index, _)| index);
    if let Some(index) = current {
        links[index].active = true;
    }
    Html::render(&PortalLayout {
        title,
        logo,
        links: &links,
        user: &scope.user_name,
        email: &scope.email,
        csrf: &scope.csrf,
        live,
        body_digest,
        body,
    })
    .map(|html| html.as_str().to_owned())
    .map_err(|_| Error::Internal)
}

/// Every item ID in `nodes` and under them.
fn ids(nodes: &[menu::Node], into: &mut BTreeSet<&'static str>) {
    for node in nodes {
        into.insert(node.item.item.id);
        ids(&node.children, into);
    }
}

/// Depth-first, the pages of the portal menu as one list of links. A portal
/// menu is a short list its owners arrange, so siblings follow their
/// `order` (then label), not the staff menu's alphabetical rule. A `hidden`
/// item is left out with the items under it.
fn flatten(nodes: &[menu::Node], hidden: &BTreeSet<&str>, links: &mut Vec<PortalLink>) {
    let mut nodes: Vec<&menu::Node> = nodes.iter().collect();
    nodes.sort_by_key(|node| (node.item.item.order, node.item.item.label.to_lowercase()));
    for node in nodes {
        let item = node.item.item;
        if hidden.contains(item.id) {
            continue;
        }
        if let Some(route) = node.route {
            links.push(PortalLink {
                id: item.id.replace('.', "-"),
                label: item.label.to_owned(),
                icon: item.icon.unwrap_or("document").to_owned(),
                route: route.to_owned(),
                active: false,
            });
        }
        flatten(&node.children, hidden, links);
    }
}

#[derive(serde::Deserialize)]
pub struct SignOut {
    csrf: String,
}
/// `POST /portal/sign-out`: the customer ends its own portal session and the
/// portal cookie is cleared. The staff `/logout` never ends a portal session.
/// A session that already ended (another tab, expiry) counts as signed out:
/// the cookie is cleared and the customer goes to the portal sign-in.
pub async fn sign_out(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<SignOut>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    if let Ok(credential) = token(&headers) {
        match session(db, &app, &credential).await {
            Ok(_) => match app.user.portal_logout(db, &credential, &form.csrf).await {
                Ok(()) | Err(Error::Unauthorized) => {}
                Err(error) => return Err(error.into()),
            },
            Err(Error::Unauthorized) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut response = sign_in();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-bilibi_customer=; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=0",
        ),
    );
    Ok(response)
}

fn onboarding_redirect(destination: &str) -> Response {
    let mut response = Redirect::to(destination).into_response();
    crate::perf::mark_signed_in(&mut response);
    response
}

/// A portal download: the customer's session and portal capability are
/// proven for this request, then the owner serves the file through its
/// facade, which checks the proof's ids again.
pub async fn download(
    app: App,
    bound: BoundPortalDownload,
    uri: Uri,
    headers: HeaderMap,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Ok(credential) = token(&headers) else {
        return Ok(sign_in());
    };
    let portal = match session(db, &app, &credential).await {
        Err(Error::Unauthorized) => return Ok(sign_in()),
        result => result?,
    };
    let return_to = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    match admit(
        db,
        &app,
        Handler::Download(bound.download),
        &portal,
        uri.path(),
        return_to,
        true,
    )
    .await?
    {
        Admission::Admitted => {}
        Admission::Onboarding(destination) => return Ok(onboarding_redirect(&destination)),
        // A file has no page to come back to: the customer confirms on the
        // page that links to it.
        Admission::StepUp => return Err(Error::Forbidden.into()),
    }
    let file = bound
        .service
        .0
        .serve(DownloadRequest {
            db,
            operation: bound.download.operation,
            scope: &portal,
            path: &path,
            query: &query,
        })
        .await?;
    let client = db.get().await.map_err(Error::from)?;
    app.security
        .sessions
        .touch(&**client, &credential, portal.scope())
        .await?;
    let delivery = file.headers();
    let mut response = (StatusCode::OK, file.bytes).into_response();
    for (name, value) in delivery {
        let value = HeaderValue::from_str(&value).map_err(|_| Error::Internal)?;
        response
            .headers_mut()
            .insert(HeaderName::from_static(name), value);
    }
    crate::perf::mark_signed_in(&mut response);
    Ok(response)
}
