//! Response compression for HTML with credentials.
use std::{
    future::Future,
    ops::Range,
    sync::{Arc, Mutex, PoisonError},
};

use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tower_http::compression::{DefaultPredicate, Predicate};

use crate::protected_deflate;

tokio::task_local! {
    static FORM_TOKENS: Arc<Mutex<Vec<String>>>;
}

/// Remember a form token used by this HTTP response.
pub(crate) fn form_token(token: &str) {
    if !token.is_empty() {
        let _ = FORM_TOKENS.try_with(|tokens| {
            let mut tokens = tokens.lock().unwrap_or_else(PoisonError::into_inner);
            if !tokens.iter().any(|value| value == token) {
                tokens.push(token.to_owned());
            }
        });
    }
}

/// Keep the response's token collection with the handler task.
pub(crate) fn render_task(
    render: impl Future<Output = Response>,
) -> impl Future<Output = Response> {
    let tokens = FORM_TOKENS.get();
    FORM_TOKENS.scope(tokens, render)
}

pub(crate) async fn protect(request: Request, next: Next) -> Response {
    let gzip = accepts_gzip(request.headers());
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let mut response = FORM_TOKENS.scope(tokens.clone(), next.run(request)).await;
    let headers = response.headers();
    if no_transform(headers)
        || headers.contains_key(header::CONTENT_ENCODING)
        || headers.contains_key(header::CONTENT_RANGE)
        || headers.contains_key(header::CONTENT_DISPOSITION)
        || !headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                let mime = value.split(';').next().unwrap_or_default().trim();
                mime.eq_ignore_ascii_case("text/html")
                    || mime.eq_ignore_ascii_case("application/xhtml+xml")
            })
    {
        return response;
    }

    // Pages are already rendered into memory by the host.
    let large_enough = DefaultPredicate::new().should_compress(&response);
    let body = std::mem::replace(response.body_mut(), Body::empty());
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(html) = std::str::from_utf8(&bytes) else {
        prevent_transform(response.headers_mut());
        *response.body_mut() = Body::from(bytes);
        return response;
    };
    let encoded = if html.contains(bilibi_ui::SECRET_SHOWN) {
        prevent_transform(response.headers_mut());
        None
    } else {
        let ranges = {
            let tokens = tokens.lock().unwrap_or_else(PoisonError::into_inner);
            protected_deflate::ranges(html, tokens.iter().map(String::as_str))
        };
        if ranges.is_empty() {
            None
        } else {
            prevent_transform(response.headers_mut());
            response
                .headers_mut()
                .append(header::VARY, header::ACCEPT_ENCODING.into());
            (gzip && large_enough)
                .then(|| gzip_page(html, ranges))
                .flatten()
        }
    };
    if let Some(encoded) = encoded {
        let headers = response.headers_mut();
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::ACCEPT_RANGES);
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        *response.body_mut() = Body::from(encoded);
    } else {
        *response.body_mut() = Body::from(bytes);
    }
    response
}

fn gzip_page(html: &str, ranges: Vec<Range<usize>>) -> Option<Vec<u8>> {
    // Gzip header (deflate, no optional fields) and trailer, RFC 1952.
    let mut out = Vec::with_capacity(html.len() / 6);
    out.extend([0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
    let mut out = protected_deflate::pack(html, ranges, out)?;
    let mut crc = flate2::Crc::new();
    crc.update(html.as_bytes());
    out.extend(crc.sum().to_le_bytes());
    out.extend(crc.amount().to_le_bytes());
    Some(out)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut wildcard = false;
    for coding in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let (name, parameter) = coding.trim().split_once(';').unwrap_or((coding.trim(), ""));
        let allowed = parameter.is_empty()
            || parameter
                .trim()
                .split_once('=')
                .filter(|(key, _)| key.eq_ignore_ascii_case("q"))
                .and_then(|(_, weight)| weight.parse::<f32>().ok())
                .is_some_and(|weight| weight > 0.0 && weight <= 1.0);
        if name.trim().eq_ignore_ascii_case("gzip") {
            return allowed;
        }
        if name.trim() == "*" {
            wildcard = allowed;
        }
    }
    wildcard
}

pub(crate) fn no_transform(headers: &HeaderMap) -> bool {
    headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
        })
    })
}

pub(crate) fn prevent_transform(headers: &mut HeaderMap) {
    let mut cache = headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>();
    cache.push("no-transform");
    let value = HeaderValue::from_str(&cache.join(", "))
        .unwrap_or_else(|_| HeaderValue::from_static("no-store, no-transform"));
    headers.insert(header::CACHE_CONTROL, value);
}
