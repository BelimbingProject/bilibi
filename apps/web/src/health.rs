//! The address an outside check watches (docs/server-install.md, "Watching
//! that it is up"). It says only whether Bilibi answers and reaches its
//! database: no version, name or reason, because anyone may ask.
use crate::App;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde_json::json;
use std::time::Duration;

/// Served on both listeners, without sign-in.
pub(crate) const PATH: &str = "/health";
/// A database that cannot answer this soon is down to the people using it.
const LIMIT: Duration = Duration::from_secs(3);

pub(crate) async fn check(State(app): State<App>) -> impl IntoResponse {
    let reached = tokio::time::timeout(LIMIT, async {
        let db = app.pool.open();
        db.get().await?.query_one("SELECT 1", &[]).await?;
        Ok::<_, bilibi_database::Error>(())
    })
    .await
    .is_ok_and(|answer| answer.is_ok());
    let (status, word) = if reached {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    };
    (status, Json(json!({ "status": word })))
}
