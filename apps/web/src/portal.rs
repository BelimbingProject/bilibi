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
use bilibi_module_registry::contributions::{Access, Method};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    download::DownloadRequest, page::PageRequest, Html, PortalDocument, PortalLayout, PortalLink,
};
use std::collections::HashMap;

/// The portal home, where a customer lands after signing in.
pub const HOME: &str = "/portal";

/// Discovers and validates all contributed `core/portal.gates` entries and
/// confirms every gate's declared path resolves to a registered portal GET
/// route.
pub(crate) fn bind_gates(
    catalog: &bilibi_module_registry::Catalog,
) -> bilibi_module_registry::Result<Vec<bilibi_portal::RegisteredPortalGate>> {
    use bilibi_module_registry::contributions::{Route, ROUTES};
    let gates = bilibi_portal::portal_gates(catalog)?;
    let routes = catalog.entries::<Route>(ROUTES)?;
    for gate in &gates {
        let mut found = false;
        for entry in routes {
            let route = entry.get::<Route>()?;
            if route.method == Method::Get && route.access.portal() && route.path == gate.path {
                found = true;
                break;
            }
        }
        if !found {
            return Err(bilibi_module_registry::RegistryError::Contribution(
                format!(
                    "portal gate {} targets {}, which is not a registered portal GET route",
                    gate.id, gate.path
                ),
            ));
        }
    }
    Ok(gates)
}

async fn check_gates(
    db: &Db,
    app: &App,
    portal: &PortalScope,
    request_path: &str,
    return_to: Option<&str>,
) -> Result<Option<String>> {
    bilibi_portal::evaluate_portal_gates(
        &app.portal_gates,
        db,
        &app.services,
        portal,
        request_path,
        return_to,
    )
    .await
}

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

/// What the portal concluded about a request, as `routes::Admission` does
/// for staff.
enum Admission {
    /// Through, with the customer's proof.
    Admitted(PortalScope),
    /// The route asks a step-up this session has not confirmed within the
    /// window: a page GET goes to the portal's prompt first.
    StepUp(PortalScope),
}

pub(crate) async fn session(db: &Db, app: &App, credential: &str) -> Result<PortalScope> {
    let portal = app.security.guard_portal(db, credential).await?;
    // A customer of one tenant is nobody on another tenant's site.
    if app.public_scope()?.tenant() != portal.scope().tenant() {
        return Err(Error::Unauthorized);
    }
    Ok(portal)
}

/// The portal session, then the route's portal capability, then its
/// step-up, as `routes::admit` does for staff. A staff session, a missing
/// one and a customer of a closed account are all `Unauthorized`; a
/// non-portal access (a staff embed named from a portal page) is refused.
/// `target` names the HTTP navigation being admitted, whose check extends
/// the window; the live socket's recheck only reads it.
async fn admit(
    db: &Db,
    app: &App,
    access: Access,
    credential: Option<&str>,
    target: Option<&str>,
) -> Result<Admission> {
    let portal = session(db, app, credential.ok_or(Error::Unauthorized)?).await?;
    match admit_scope(db, app, access, &portal, target).await? {
        true => Ok(Admission::Admitted(portal)),
        false => Ok(Admission::StepUp(portal)),
    }
}

async fn admit_scope(
    db: &Db,
    app: &App,
    access: Access,
    portal: &PortalScope,
    target: Option<&str>,
) -> Result<bool> {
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
    if !admit_scope(db, app, prompt.route.access, portal, Some(prompt_path)).await? {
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
        access: Access,
        token: &str,
    ) -> Result<live::Gate<PortalScope>> {
        Ok(match admit(db, app, access, Some(token), None).await? {
            Admission::Admitted(portal) => live::Gate::Open(Some(portal)),
            Admission::StepUp(_) => live::Gate::StepUp,
        })
    }
    async fn check_scope(db: &Db, app: &App, access: Access, context: &PortalScope) -> Result<()> {
        match admit_scope(db, app, access, context, None).await? {
            true => Ok(()),
            false => Err(Error::Forbidden),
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
    async fn gate_redirect(
        db: &Db,
        app: &App,
        context: &PortalScope,
        path: &str,
        address: &str,
    ) -> Result<Option<String>> {
        check_gates(db, app, context, path, Some(address)).await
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
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let credential = token(&headers).ok();
    let get = bound.route.method == Method::Get;
    // A write from another site is refused before any authorization
    // decision is made or logged.
    if !get {
        origin(&app, &headers)?;
    }
    let (portal, needs_step_up) = match admit(
        db,
        &app,
        bound.route.access,
        credential.as_deref(),
        Some(uri.path()),
    )
    .await
    {
        Err(Error::Unauthorized) if get => return Ok(sign_in()),
        Ok(Admission::Admitted(portal)) => (portal, false),
        Ok(Admission::StepUp(portal)) => (portal, true),
        Err(error) => return Err(error.into()),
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
    if let Some(destination) = check_gates(db, &app, &portal, uri.path(), Some(return_to)).await? {
        if get {
            let mut response = Redirect::to(&destination).into_response();
            crate::perf::mark_signed_in(&mut response);
            return Ok(response);
        }
        return Err(Error::Forbidden.into());
    }
    if needs_step_up {
        if get {
            return Ok(step_up_page(db, &app, &bound, &path, &portal, &uri).await?);
        }
        return Err(Error::Forbidden.into());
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
    if let Some(credential) = &credential {
        let client = db.get().await.map_err(Error::from)?;
        app.security
            .sessions
            .touch(&**client, credential, portal.scope())
            .await?;
    }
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
async fn site_brand(db: &Db, app: &App, portal: &PortalScope) -> Result<(String, Option<String>)> {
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
async fn layout(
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
    let mut links = Vec::new();
    flatten(&tree, &mut links);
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

/// Depth-first, the pages of the portal menu as one row of links. A portal
/// menu is a short list its owners arrange, so siblings follow their
/// `order` (then label), not the staff menu's alphabetical rule.
fn flatten(nodes: &[menu::Node], links: &mut Vec<PortalLink>) {
    let mut nodes: Vec<&menu::Node> = nodes.iter().collect();
    nodes.sort_by_key(|node| (node.item.item.order, node.item.item.label.to_lowercase()));
    for node in nodes {
        let item = node.item.item;
        if let Some(route) = node.route {
            links.push(PortalLink {
                id: item.id.replace('.', "-"),
                label: item.label.to_owned(),
                icon: item.icon.unwrap_or("document").to_owned(),
                route: route.to_owned(),
                active: false,
            });
        }
        flatten(&node.children, links);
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
    let credential = token(&headers).ok();
    let portal = match admit(
        db,
        &app,
        bound.download.access,
        credential.as_deref(),
        Some(uri.path()),
    )
    .await
    {
        Err(Error::Unauthorized) => return Ok(sign_in()),
        Ok(Admission::Admitted(portal)) => portal,
        // A file has no page to come back to: the customer confirms on the
        // page that links to it.
        Ok(Admission::StepUp(_)) => return Err(Error::Forbidden.into()),
        Err(error) => return Err(error.into()),
    };
    if let Some(destination) = check_gates(db, &app, &portal, uri.path(), None).await? {
        let mut response = Redirect::to(&destination).into_response();
        crate::perf::mark_signed_in(&mut response);
        return Ok(response);
    }
    let credential = credential.ok_or(Error::Forbidden)?;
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
