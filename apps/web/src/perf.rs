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
use bilibi_system_instance::Role;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

static SERVER_TIMING: HeaderName = HeaderName::from_static("server-timing");
const ROLE_CACHE_TTL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(crate) struct SignedIn;

/// Marks a response generated after proving a staff or portal session so
/// signed-out responses never emit `Server-Timing`.
pub(crate) fn mark_signed_in(response: &mut Response) {
    response.extensions_mut().insert(SignedIn);
}

pub struct Middleware {
    recorder: Arc<Recorder>,
    app: crate::App,
    role: RwLock<Option<(Role, Instant)>>,
}

impl Middleware {
    pub fn new(app: crate::App, recorder: Arc<Recorder>) -> Arc<Self> {
        Arc::new(Self {
            recorder,
            app,
            role: RwLock::new(None),
        })
    }

    async fn send_server_timing(&self) -> bool {
        if self.recorder.server_timing() {
            return true;
        }
        if let Some((role, cached_at)) = *self.role.read().await {
            if cached_at.elapsed() < ROLE_CACHE_TTL {
                return role == Role::Dev;
            }
        }
        // The downstream handler has returned and released its unit.
        let Ok(instance) = self.app.instance(&self.app.pool.open()).await else {
            return false;
        };
        *self.role.write().await = Some((instance.role, Instant::now()));
        instance.role == Role::Dev
    }
}

/// Static assets and an outside check's minute-by-minute call are not business
/// work.
fn observable(route: &str) -> bool {
    !["/assets/", "/fonts/", "/favicon", crate::health::PATH]
        .iter()
        .any(|prefix| route.starts_with(prefix))
}

/// Records every matched route under its template (`/companies/{id}`), never
/// the concrete path or query. Unmatched requests have no template, so none is
/// recorded.
pub async fn requests(
    State(state): State<Arc<Middleware>>,
    request: Request,
    next: Next,
) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
        .filter(|route| observable(route));
    let (mut response, measured) = state
        .recorder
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
        if response.extensions().get::<SignedIn>().is_some() && state.send_server_timing().await {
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
    }
    response
}
