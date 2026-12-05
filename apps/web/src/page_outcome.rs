//! Staff errors `dispatch` draws inside the workspace shell.
//!
//! A missing desk does not stop a page: company is a field on the record, and
//! the host does not create a Person or a desk (proposed revision of ADR 19).
//! A signed-in staff error renders the shared error card in the shell. A
//! signed-out visitor, a request that is not a page, and a debug server error
//! stay with the standalone document in `errors.rs`.
use crate::{errors, perf, App};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use bilibi_ui::page::PageChrome;
use bilibi_ui::{Html, Page, PageVariant};

/// The error card inside the shell when `scope` is signed in and the request
/// asked for HTML. Anything else, including a server error in a debug build,
/// returns `error` so the standalone document still explains it.
pub(crate) async fn recover(
    db: &mut Db,
    app: &App,
    scope: Option<&Scope>,
    credential: Option<&str>,
    headers: &HeaderMap,
    path: &str,
    framed: bool,
    error: Error,
) -> Result<Response> {
    let Some(scope) = scope else {
        return Err(error);
    };
    let status = errors::status_of(&error);
    if !errors::accepts_html(headers) || (cfg!(debug_assertions) && status.is_server_error()) {
        return Err(error);
    }
    let copy = bilibi_ui::copy_for(status.as_u16());
    let card = bilibi_ui::error_card(status.as_u16()).map_err(|_| Error::Internal)?;
    let body = Html::render(&Page {
        id: "staff-error",
        variant: PageVariant::Detail,
        class: "",
        body: card,
    })
    .map_err(|_| Error::Internal)?;
    match document(
        db,
        app,
        scope,
        credential,
        path,
        framed,
        copy.heading,
        body.as_str(),
        status,
    )
    .await
    {
        Ok(response) => Ok(response),
        Err(_) => Err(error),
    }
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
