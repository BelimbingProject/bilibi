//! Signed-in customer errors drawn inside the portal layout (issue #1709),
//! as `page_outcome.rs` does for staff inside the shell: a portal page that
//! answers `Error::NotFound` and a `/portal` address no route matches show the
//! 404 card with the portal menu and a way back to the portal home. A visitor
//! without a customer session, a portal that is off and a request that is not
//! a page (or a framed request) and a customer without the portal account
//! capability keep the bare 404 that `errors.rs` draws; a customer who still
//! owes an onboarding step is sent to its gate page instead. No menu item is
//! marked current on the 404 page, since the page is none of them.
use crate::{portal, App};
use axum::{
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{Html, PortalDocument};

/// The 404 card inside the portal layout, with the portal menu and a way back
/// to the portal home, for a signed-in customer's page request.
pub(crate) async fn not_found_page(
    db: &mut Db,
    app: &App,
    portal: &PortalScope,
    credential: &str,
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
    let (site, logo) = portal::site_brand(db, app, portal).await?;
    let html = portal::layout(
        db,
        app,
        portal,
        &site,
        logo.as_deref(),
        // No address, so no menu item is marked current.
        "",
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
/// address no route matches sees the 404 card inside the portal layout, or
/// goes to the gate page of an onboarding step still owed; anything else
/// answers a bare 404 for `errors::pages` to draw.
pub(crate) async fn unrouted(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let not_found = StatusCode::NOT_FOUND.into_response();
    if !bilibi_module_registry::contributions::in_portal(uri.path())
        || (method != Method::GET && method != Method::HEAD)
        || !crate::errors::accepts_html(&headers)
        // A portal page is never framed (`portal::dispatch` refuses one).
        || matches!(
            headers.get("sec-fetch-dest").and_then(|h| h.to_str().ok()),
            Some("iframe" | "frame")
        )
    {
        return not_found;
    }
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Ok(credential) = portal::token(&headers) else {
        return not_found;
    };
    let Ok(portal) = portal::session(db, &app, &credential).await else {
        return not_found;
    };
    // A portal that is off stays a bare 404 for its customers too.
    if !portal::portal_on(db, &app, &portal).await.unwrap_or(false) {
        return not_found;
    }
    // Only a customer who holds the portal account sees the portal layout, as
    // `portal::admit` requires; checked without a decision log row, since
    // every mistyped address would otherwise write one.
    let holds_account = match db.get().await {
        Ok(client) => {
            bilibi_authz::holds(&**client, portal.scope(), bilibi_portal::PORTAL_ACCOUNT).await
        }
        Err(_) => return not_found,
    };
    if !holds_account.unwrap_or(false) {
        return not_found;
    }
    let address = uri
        .path_and_query()
        .map_or(uri.path(), |address| address.as_str());
    match portal::onboarding_destination(
        db,
        &app,
        &portal,
        uri.path(),
        address,
        bilibi_portal::PORTAL_ACCOUNT,
    )
    .await
    {
        Ok(None) => {}
        Ok(Some(destination)) => return portal::onboarding_redirect(&destination),
        Err(_) => return not_found,
    }
    not_found_page(db, &app, &portal, &credential)
        .await
        .unwrap_or(not_found)
}
