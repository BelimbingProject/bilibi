//! A live form without JavaScript posts to its own page.
//!
//! The shared form includes `csrf` and `_event` when it is given the session
//! token. This checks that token the way other writes check `x-csrf-token`,
//! then runs `_event` as the page's live event. A post with the token and no
//! `_event` renders the page again.
use crate::{routes, App};
use axum::{
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
};
use bilibi_base::agent_api::page::{self, PageContracts};
use bilibi_database::{page_write, Db, Error, Result};
use bilibi_security::Scope;
use bilibi_tenancy::PortalScope;
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageChrome, PageRequest};
use bilibi_ui::{Html, PortalDocument};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, future::Future, sync::Arc};

const MAX_FIELDS: usize = 64;

pub(crate) enum Posted {
    /// The token matched and the body named no event. Render the page.
    Show,
    Acted(Response),
}

pub(crate) struct Post<'a> {
    pub bound: &'a routes::BoundRoute,
    pub uri: &'a Uri,
    pub path: &'a HashMap<String, String>,
    pub query: &'a HashMap<String, String>,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    pub framed: bool,
    pub scope: &'a Scope,
    pub credential: &'a str,
}

pub(crate) async fn accept(db: &mut Db, app: &App, post: Post<'_>) -> Result<Posted> {
    let Post {
        bound,
        uri,
        path,
        query,
        headers,
        body,
        framed,
        scope,
        credential,
    } = post;
    let Some((event, payload)) = prepare(headers, body, &scope.csrf)? else {
        return Ok(Posted::Show);
    };
    let acted = crate::render_fields(db, Some(scope), async |db| {
        let mut state = bound
            .page
            .0
            .mount(PageRequest {
                db,
                operation: bound.route.operation,
                scope: Some(scope),
                path,
                query,
                body: &[],
                framed,
            })
            .await?
            .ok_or(Error::Invalid)?;
        let pages: Arc<PageContracts> = app.services.get(bilibi_base::agent_api::page::SERVICE)?;
        let permit = pages.permit(bound.route.service, &event);
        run(
            page_write::Event {
                service: bound.route.service,
                name: event,
                permit,
            },
            db,
            &mut state,
            scope,
            credential,
            &payload,
        )
        .await
    })
    .await?;
    let client = db.get().await?;
    app.security
        .sessions
        .touch(&**client, credential, scope)
        .await?;
    if let Some(to) = acted.redirect.as_deref().filter(|to| !to.is_empty()) {
        if !local_target(to) {
            return Err(Error::Invalid);
        }
        if let Some((kind, message)) = acted.flash {
            app.landing.hold(credential, to, kind, message);
        }
        return Ok(Posted::Acted(Redirect::to(to).into_response()));
    }
    let digest = bilibi_ui::body_digest(&acted.html);
    let shell = crate::shell::render(
        db,
        app,
        Some(scope),
        uri.path(),
        if framed {
            PageChrome::Framed
        } else {
            bound.page.0.chrome(bound.route.operation)
        },
        crate::shell::LiveMode::Live {
            body_digest: Some(&digest),
        },
        &acted.html,
        routes::topbar_actions(bound, framed),
    )
    .await?;
    let title = bound
        .page
        .0
        .title(bound.route.operation)
        .unwrap_or(shell.brand.product());
    let mut response =
        crate::document_themed(title, &shell.html, shell.theme, &shell.brand)?.into_response();
    if framed {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-bilibi-framed"),
            header::HeaderValue::from_static("true"),
        );
    }
    *response.status_mut() = StatusCode::OK;
    crate::perf::mark_signed_in(&mut response);
    Ok(Posted::Acted(response))
}

/// The portal twin of [`accept`]: a GET portal page posted by its own form.
pub(crate) async fn accept_portal(
    db: &mut Db,
    app: &App,
    bound: &routes::BoundPortalRoute,
    uri: &Uri,
    path: &HashMap<String, String>,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
    portal: &PortalScope,
    credential: &str,
) -> Result<Posted> {
    let Some((event, payload)) = prepare(headers, body, &portal.scope().csrf)? else {
        return Ok(Posted::Show);
    };
    let acted = crate::render_fields(db, Some(portal.scope()), async |db| {
        let mut state = bound
            .page
            .0
            .mount(PageRequest {
                db,
                operation: bound.route.operation,
                scope: Some(portal),
                path,
                query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or(Error::Invalid)?;
        let pages: Arc<PageContracts> = app.services.get(bilibi_base::agent_api::page::SERVICE)?;
        let permit = pages.permit(bound.route.service, &event);
        run_portal(
            page_write::Event {
                service: bound.route.service,
                name: event,
                permit,
            },
            db,
            &mut state,
            portal,
            credential,
            &payload,
        )
        .await
    })
    .await?;
    let client = db.get().await?;
    app.security
        .sessions
        .touch(&**client, credential, portal.scope())
        .await?;
    if let Some(to) = acted.redirect.as_deref().filter(|to| !to.is_empty()) {
        if !local_target(to) {
            return Err(Error::Invalid);
        }
        if let Some((kind, message)) = acted.flash {
            app.landing.hold(credential, to, kind, message);
        }
        return Ok(Posted::Acted(Redirect::to(to).into_response()));
    }
    let (site, logo) = crate::portal::site_brand(db, app, portal).await?;
    let digest = bilibi_ui::body_digest(&acted.html);
    let html = crate::portal::layout(
        db,
        app,
        portal,
        &site,
        logo.as_deref(),
        uri.path(),
        crate::shell::LiveMode::Live {
            body_digest: Some(&digest),
        },
        &acted.html,
    )
    .await?;
    let title = bound
        .page
        .0
        .title(bound.route.operation)
        .unwrap_or("Bilibi");
    let document = Html::render(&PortalDocument {
        title,
        site: &site,
        logo: logo.as_deref(),
        body: &html,
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(document.as_str().to_owned()).into_response();
    *response.status_mut() = StatusCode::OK;
    crate::perf::mark_signed_in(&mut response);
    Ok(Posted::Acted(response))
}

fn prepare(headers: &HeaderMap, body: &[u8], csrf: &str) -> Result<Option<(String, Value)>> {
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !kind
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
    {
        return Err(Error::Forbidden);
    }
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(body).into_owned().collect();
    let posted = pairs
        .iter()
        .rev()
        .find(|(key, _)| key == "csrf")
        .map(|(_, value)| value.as_str());
    if posted != Some(csrf) {
        return Err(Error::Forbidden);
    }
    let event = pairs
        .iter()
        .rev()
        .find(|(key, _)| key == "_event")
        .map(|(_, value)| value.as_str())
        .unwrap_or("");
    if event.is_empty() {
        return Ok(None);
    }
    if !event_name(event) {
        return Err(Error::Invalid);
    }
    Ok(Some((event.to_owned(), payload(&pairs, event)?)))
}

fn event_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn payload(pairs: &[(String, String)], event: &str) -> Result<Value> {
    let mut fields = Map::new();
    for (key, value) in pairs {
        if key == "csrf" || key == "_event" {
            continue;
        }
        if !fields.contains_key(key) && fields.len() >= MAX_FIELDS {
            continue;
        }
        if key.ends_with("[]") {
            match fields.get_mut(key) {
                Some(Value::Array(values)) => values.push(Value::String(value.clone())),
                _ => {
                    fields.insert(key.clone(), json!([value]));
                }
            }
        } else {
            fields.insert(key.clone(), Value::String(value.clone()));
        }
    }
    fields.insert("type".to_owned(), Value::String(event.to_owned()));
    Ok(Value::Object(fields))
}

fn local_target(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && !path.contains('\n')
        && !path.contains('\r')
}

fn run<'a>(
    event: page_write::Event,
    db: &'a mut Db,
    state: &'a mut Box<dyn LiveState<Scope, Error>>,
    scope: &'a Scope,
    credential: &'a str,
    payload: &'a Value,
) -> impl Future<Output = Result<LiveBody>> + 'a {
    let (service, name) = (event.service, event.name.clone());
    async move {
        let (answer, refusal) = page::watching(page_write::during(event, async {
            state
                .update(LiveRequest {
                    db: &mut *db,
                    scope,
                    credential,
                    input: LiveInput::Event(payload),
                })
                .await
        }))
        .await;
        page::record(db, scope, service, &name, &answer, refusal).await;
        answer
    }
}

fn run_portal<'a>(
    event: page_write::Event,
    db: &'a mut Db,
    state: &'a mut Box<dyn LiveState<PortalScope, Error>>,
    portal: &'a PortalScope,
    credential: &'a str,
    payload: &'a Value,
) -> impl Future<Output = Result<LiveBody>> + 'a {
    let (service, name) = (event.service, event.name.clone());
    async move {
        let (answer, refusal) = page::watching(page_write::during(event, async {
            state
                .update(LiveRequest {
                    db: &mut *db,
                    scope: portal,
                    credential,
                    input: LiveInput::Event(payload),
                })
                .await
        }))
        .await;
        page::record(db, portal.scope(), service, &name, &answer, refusal).await;
        answer
    }
}
