//! Axum adapter for Perf. Perf owns what is recorded; this only says which
//! route a request matched and how it ended. The recorder never awaits, so a
//! slow or failing history store cannot slow a response.
use axum::{
    body::HttpBody,
    extract::{MatchedPath, Request, State},
    http::{header::HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use bilibi_base::perf::{Finish, Kind, Outcome, Recorder};
use std::sync::Arc;

static SERVER_TIMING: HeaderName = HeaderName::from_static("server-timing");

/// Static assets are served by fixed handlers and are not business work.
fn observable(route: &str) -> bool {
    !["/assets/", "/fonts/", "/favicon"]
        .iter()
        .any(|prefix| route.starts_with(prefix))
}

/// Records every matched route under its template (`/companies/{id}`), never
/// the concrete path or query. Unmatched requests have no template, so none is
/// recorded.
pub async fn requests(
    State(recorder): State<Arc<Recorder>>,
    request: Request,
    next: Next,
) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
        .filter(|route| observable(route));
    let (mut response, measured) = recorder
        .observe_measured(
            Kind::Request,
            route.as_deref(),
            next.run(request),
            |response| Finish {
                outcome: if response.status().as_u16() < 400 {
                    Outcome::Ok
                } else {
                    Outcome::Error
                },
                response_bytes: response.body().size_hint().exact(),
            },
        )
        .await;
    if let Some(measured) = measured {
        let header = if measured.db_count > 0 {
            format!(
                "app;dur={:.1}, db;dur={};desc=\"{}\"",
                measured.duration_ms, measured.db_ms, measured.db_count
            )
        } else {
            format!("app;dur={:.1}", measured.duration_ms)
        };
        if let Ok(value) = HeaderValue::from_str(&header) {
            response.headers_mut().append(SERVER_TIMING.clone(), value);
        }
    }
    response
}
