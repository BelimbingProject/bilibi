//! A callback address's history: each attempt whose sender proved itself is
//! an incoming row of the public site tenant's API exchanges. A stranger can
//! add none; their refusals stay the audit counts and the latest refusal on
//! the Callback addresses list.
use super::{Boundary, Outcome};
use axum::http::StatusCode;
use bilibi_authz::SystemScope;
use bilibi_base::integration::Incoming;
use bilibi_database::{Db, Result};
use std::time::Instant;

/// One answered attempt. It carries no body, header, query or signature.
pub(super) struct Attempt {
    pub tenant: i64,
    /// The registered identifier, never the path as requested.
    pub identifier: &'static str,
    pub principal: Option<&'static str>,
    pub check: bool,
    pub outcome: Outcome,
    pub status: StatusCode,
    pub started: Instant,
}

/// The answer is already decided: a row that cannot be written is logged and
/// changes nothing the provider sees.
pub(super) async fn record(db: &mut Db, boundary: &Boundary, attempt: Attempt) {
    let identifier = attempt.identifier;
    // The row is written on its own connection.
    db.release();
    if let Err(error) = write(db, boundary, attempt).await {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: the attempt at /webhooks/{identifier} is not in the API exchanges: {error}"
        );
    }
}

async fn write(db: &Db, boundary: &Boundary, attempt: Attempt) -> Result<()> {
    let scope = {
        let client = db.get().await?;
        SystemScope::rehydrate(&**client, attempt.tenant, attempt.principal).await?
    };
    let incoming = Incoming {
        method: Some(if attempt.check { "GET" } else { "POST" }.into()),
        endpoint: Some(format!("/webhooks/{}", attempt.identifier)),
        operation: Some(
            if attempt.check {
                "webhook.check"
            } else {
                "webhook.delivery"
            }
            .into(),
        ),
        response_status: i16::try_from(attempt.status.as_u16()).ok(),
        duration_ms: Some(i32::try_from(attempt.started.elapsed().as_millis()).unwrap_or(i32::MAX)),
        error_class: (attempt.outcome != Outcome::Accepted)
            .then(|| attempt.outcome.reason().into()),
        ..Incoming::default()
    };
    boundary
        .integration
        .record_incoming_principal(&scope, &incoming)
        .await?;
    Ok(())
}
