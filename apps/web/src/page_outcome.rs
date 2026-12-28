//! Staff errors `dispatch` draws inside the workspace shell.
//!
//! The host does not replace a page when the session has no desk and does not
//! create a Person or a desk (ADR 19).
//! A signed-in staff error renders the shared error card in the shell, and so
//! does an address no route matches ([`unrouted`]). A signed-out visitor, a
//! request that is not a page, and a debug server error stay with the
//! standalone document in `errors.rs`. A portal address on the staff site is
//! drawn the same way, with words that name the customer portal
//! ([`portal_address`]).
use crate::{errors, perf, App};
use axum::{
    extract::State,
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::contributions::Access;
use bilibi_security::Scope;
use bilibi_ui::page::PageChrome;
use bilibi_ui::{ErrorCopy, Html, Page, PageVariant};

pub(crate) fn is_framed(headers: &HeaderMap) -> bool {
    matches!(
        headers.get("sec-fetch-dest").and_then(|h| h.to_str().ok()),
        Some("iframe" | "frame")
    )
}

/// Admission dropped the scope. A still-valid session draws the same
/// card for a page or a download. A signed-out visitor stays bare.
pub(crate) async fn admission_error(
    db: &mut Db,
    app: &App,
    credential: Option<&str>,
    headers: &HeaderMap,
    uri: &Uri,
    is_get: bool,
    access: Access,
    denied_action: &str,
    error: Error,
) -> Result<Response> {
    let signed_in = match credential {
        Some(credential) => app.security.guard(db, credential).await.ok(),
        None => None,
    };
    let denied = match access.base() {
        Access::Capability(key) => Some((denied_action, key)),
        _ => None,
    };
    recover(
        db,
        app,
        signed_in.as_ref(),
        credential,
        headers,
        uri,
        is_get,
        denied,
        error,
    )
    .await
}

/// The error card inside the shell when `scope` is signed in and the request
/// asked for HTML. Anything else, including a server error in a debug build,
/// returns `error` so the standalone document still explains it.
///
/// A page that answers `Error::Unauthorized` while the session is still active
/// is never shown as "Your session has ended": a deskless account gets the
/// desk-required notice, and any other active session gets 403 Access denied.
pub(crate) async fn recover(
    db: &mut Db,
    app: &App,
    scope: Option<&Scope>,
    credential: Option<&str>,
    headers: &HeaderMap,
    uri: &Uri,
    is_get: bool,
    denied_route: Option<(&str, &str)>,
    error: Error,
) -> Result<Response> {
    let Some(scope) = scope else {
        return Err(error);
    };
    let framed = is_framed(headers);
    if matches!(error, Error::Unauthorized) {
        let active = match credential {
            Some(token) => app.security.guard(db, token).await.ok(),
            None => None,
        };
        let Some(active) = active else {
            if is_get && errors::accepts_html(headers) {
                return Ok(crate::auth::sign_in_redirect_to(
                    app,
                    headers,
                    credential.is_some(),
                    uri.path_and_query().map(|value| value.as_str()),
                ));
            }
            return Err(Error::Unauthorized);
        };
        if !errors::accepts_html(headers) {
            return Err(Error::Forbidden);
        }
        let copy = active_unauthorized_copy(db, app, &active).await;
        return match card(
            db,
            app,
            &active,
            credential,
            uri.path(),
            framed,
            copy,
            StatusCode::FORBIDDEN,
        )
        .await
        {
            Ok(response) => Ok(response),
            Err(_) => Err(Error::Forbidden),
        };
    }
    let status = errors::status_of(&error);
    let busy = matches!(error, Error::Busy);
    if !errors::accepts_html(headers)
        || (cfg!(debug_assertions) && status.is_server_error() && !busy)
    {
        return Err(error);
    }
    let mut copy = bilibi_ui::copy_for(status.as_u16());
    // Name only the permission that refused admission. Once inside the page,
    // an owner's refusal can be about a particular record or workplace.
    if let (Error::Forbidden, Some((action, key))) = (&error, denied_route) {
        let tenant_permission = bilibi_authz::vocabulary().ok().and_then(|vocabulary| {
            vocabulary
                .capabilities
                .get(key)
                .filter(|c| c.definition.audience == bilibi_authz::Audience::Tenant)
                .map(|_| vocabulary.capability_name(key))
        });
        copy.message = match tenant_permission {
            Some(permission) => bilibi_ui::forbidden_without_permission(action, &permission).into(),
            None => bilibi_ui::forbidden(action).into(),
        };
    }
    if busy {
        copy = errors::busy_copy(copy);
    }
    match card(db, app, scope, credential, uri.path(), framed, copy, status).await {
        Ok(mut response) => {
            if busy {
                crate::retry_shortly(response.headers_mut());
            }
            crate::report_fault(&error, &mut response);
            Ok(response)
        }
        Err(_) => Err(error),
    }
}

/// Truthful copy for a still-active staff session that hit `Error::Unauthorized`:
/// a deskless session gets the desk-required card (linking to `/users` when
/// the account may manage desks), and any other active session gets 403 Access denied.
pub(crate) async fn active_unauthorized_copy(db: &Db, app: &App, scope: &Scope) -> ErrorCopy {
    if scope.current_company().is_none() {
        let can_manage_desks = crate::routes::may_open(
            db,
            app,
            bilibi_module_registry::contributions::Access::Capability(bilibi_user::LIST),
            scope,
        )
        .await
            && crate::routes::may_open(
                db,
                app,
                bilibi_module_registry::contributions::Access::Capability(bilibi_user::DESK_MANAGE),
                scope,
            )
            .await;
        bilibi_ui::desk_required_copy(can_manage_desks)
    } else {
        bilibi_ui::copy_for(StatusCode::FORBIDDEN.as_u16())
    }
}

/// A download its owner refused with a sentence for the person
/// (`Error::Refused`): a browser gets that sentence on the error card inside
/// the shell, with the owner's way back when it names one; anything else, or a card that cannot be drawn, the bare refusal.
pub(crate) async fn refused_download(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    credential: &str,
    headers: &HeaderMap,
    uri: &Uri,
    message: String,
    way_back: Option<(&'static str, &'static str)>,
) -> Result<Response> {
    if !errors::accepts_html(headers) {
        return Err(Error::Refused(message));
    }
    let framed = is_framed(headers);
    let copy = match way_back {
        Some((action, href)) => bilibi_ui::download_refused_copy_to(message.clone(), action, href),
        None => bilibi_ui::download_refused_copy(message.clone()),
    };
    card(
        db,
        app,
        scope,
        Some(credential),
        uri.path(),
        framed,
        copy,
        StatusCode::BAD_REQUEST,
    )
    .await
    .map_err(|_| Error::Refused(message))
}

/// Every `/portal` address on the staff site. The portal is served on the
/// public site only (ADR 34), so a staff router would otherwise answer a
/// plain 404 whose way back is `/portal`, which fails again. A signed-in staff
/// person gets, inside the shell, a card that names the customer portal and
/// leads back to the workspace. Anyone else, and a request that is not a page,
/// gets the bare 404 that `errors.rs` words the same way.
pub(crate) async fn portal_address(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    not_found_in_shell(
        &app,
        &method,
        &uri,
        &headers,
        bilibi_ui::staff_portal_copy(true),
    )
    .await
}

/// The staff router's fallback. A signed-in person who opens an address no
/// route matches sees the same not-found card inside the shell as a missing
/// record; anything else answers a bare 404 for `errors::pages` to draw.
pub(crate) async fn unrouted(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    not_found_in_shell(&app, &method, &uri, &headers, bilibi_ui::copy_for(404)).await
}

/// `copy` as a 404 card inside the shell for a signed-in staff page request;
/// the bare 404 for anything else.
async fn not_found_in_shell(
    app: &App,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    copy: ErrorCopy,
) -> Response {
    let not_found = StatusCode::NOT_FOUND.into_response();
    if method != Method::GET && method != Method::HEAD {
        return not_found;
    }
    if !errors::accepts_html(headers) {
        return not_found;
    }
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Ok(credential) = crate::token(headers) else {
        return not_found;
    };
    let Ok(scope) = app.security.guard(db, &credential).await else {
        return not_found;
    };
    let framed = is_framed(headers);
    card(
        db,
        app,
        &scope,
        Some(&credential),
        uri.path(),
        framed,
        copy,
        StatusCode::NOT_FOUND,
    )
    .await
    .unwrap_or(not_found)
}

/// `copy` as the shared error card inside the shell, answered with `status`.
async fn card(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    credential: Option<&str>,
    path: &str,
    framed: bool,
    copy: ErrorCopy,
    status: StatusCode,
) -> Result<Response> {
    // The number in the card and the tab title is the status this response
    // sends, never a number carried by the copy.
    let title = format!("{} {}", status.as_u16(), copy.heading);
    let card = bilibi_ui::error_card(copy, status.as_u16()).map_err(|_| Error::Internal)?;
    let body = Html::render(&Page {
        id: "staff-error",
        variant: PageVariant::Detail,
        class: "",
        body: card,
    })
    .map_err(|_| Error::Internal)?;
    document(
        db,
        app,
        scope,
        credential,
        path,
        framed,
        &title,
        body.as_str(),
        status,
    )
    .await
}

/// `body` in the workspace shell (or the framed root), with the session
/// touched the way a rendered page is.
async fn document(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    credential: Option<&str>,
    path: &str,
    framed: bool,
    title: &str,
    body: &str,
    status: StatusCode,
) -> Result<Response> {
    let shell = crate::shell::render(
        db,
        app,
        Some(scope),
        path,
        if framed {
            PageChrome::Framed
        } else {
            PageChrome::Workspace
        },
        crate::shell::LiveMode::Static,
        body,
        Html::default(),
    )
    .await?;
    if let Some(credential) = credential {
        let client = db.get().await?;
        app.security
            .sessions
            .touch(&**client, credential, scope)
            .await?;
    }
    let mut response =
        crate::document_themed(title, &shell.html, shell.theme, &shell.brand)?.into_response();
    if framed {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-bilibi-framed"),
            header::HeaderValue::from_static("true"),
        );
    }
    *response.status_mut() = status;
    perf::mark_signed_in(&mut response);
    Ok(response)
}
