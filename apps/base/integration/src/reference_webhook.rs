//! Non-business specimen of a signed webhook, registered as
//! `/webhooks/integration-reference`. It shows what a module owes the host
//! boundary: a signature over the exact bytes, a freshness window and a
//! single-use nonce, all decided here, never in the host.
//!
//! Signature: `X-Bilibi-Signature` is lowercase hex HMAC-SHA256 with the shared
//! secret over `"{tenant}.{X-Bilibi-Timestamp}.{X-Bilibi-Nonce}." + body`.
//! The timestamp is Unix seconds within ±300 s of the host clock. The nonce is claimed
//! atomically in `handle`, so a replay of a valid delivery is refused and a
//! delivery the host rate-limited after verification may be retried unchanged.
//!
//! The secret comes from `BILIBI_REFERENCE_WEBHOOK_SECRET` at boot: a webhook
//! has no actor, and Settings deliberately releases an encrypted value only to
//! an authorized scope. Without it every delivery is refused. Production
//! owners resolve their credentials through their own definitions.
use crate::webhooks::{
    Delivery, DeliveryError, Verified, Webhook, WebhookHandler, WebhookService, WEBHOOKS,
};
use bilibi_authz::authorize_key;
use bilibi_database::{Change, Db, Error, MutationBoundary, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const IDENTIFIER: &str = "integration-reference";
pub const SERVICE: &str = "base/integration.reference-webhook";
pub const INGEST: &str = "integration.webhook.ingest";
pub const SECRET_ENV: &str = "BILIBI_REFERENCE_WEBHOOK_SECRET";
pub const SIGNATURE_HEADER: &str = "x-bilibi-signature";
pub const TIMESTAMP_HEADER: &str = "x-bilibi-timestamp";
pub const NONCE_HEADER: &str = "x-bilibi-nonce";
pub const TOLERANCE_SECONDS: u64 = 300;
const NONCE_RETENTION: &str = "1 day";

pub struct Reference {
    secret: Option<Vec<u8>>,
    boundary: Arc<MutationBoundary>,
}
impl Reference {
    pub fn from_env(boundary: Arc<MutationBoundary>) -> Self {
        let secret = secret().map(String::into_bytes);
        if secret.is_none() {
            bilibi_module_registry::server_log!(
                Warning,
                "warning: {SECRET_ENV} is unset; /webhooks/{IDENTIFIER} refuses every delivery"
            );
        }
        Self { secret, boundary }
    }
}
fn secret() -> Option<String> {
    std::env::var(SECRET_ENV).ok().filter(|s| !s.is_empty())
}
/// Whether this installation can accept a delivery at all.
pub(crate) fn configured() -> bool {
    secret().is_some()
}
/// What `verify` proved; `handle` claims the nonce.
struct Claim {
    tenant: i64,
    nonce: String,
}
pub fn valid_nonce(nonce: &str) -> bool {
    (1..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
/// The signature the sender must present for these inputs.
pub fn sign(secret: &[u8], tenant: i64, timestamp: i64, nonce: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(format!("{tenant}.{timestamp}.{nonce}.").as_bytes());
    mac.update(body);
    data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
}
impl WebhookHandler for Reference {
    fn verify<'a>(
        &'a self,
        _db: &'a bilibi_database::Db,
        delivery: &'a Delivery<'a>,
        tenant: i64,
    ) -> crate::webhooks::WebhookFuture<'a, Verified> {
        Box::pin(async move {
            let secret = self.secret.as_deref().ok_or(DeliveryError::Refused)?;
            let timestamp: i64 = delivery
                .header_str(TIMESTAMP_HEADER)
                .and_then(|t| t.parse().ok())
                .ok_or(DeliveryError::Refused)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .unwrap_or(0);
            if now.abs_diff(timestamp) > TOLERANCE_SECONDS {
                return Err(DeliveryError::Refused);
            }
            let nonce = delivery
                .header_str(NONCE_HEADER)
                .ok_or(DeliveryError::Refused)?;
            if !valid_nonce(nonce) {
                return Err(DeliveryError::Refused);
            }
            let supplied = data_encoding::HEXLOWER
                .decode(
                    delivery
                        .header(SIGNATURE_HEADER)
                        .ok_or(DeliveryError::Refused)?,
                )
                .map_err(|_| DeliveryError::Refused)?;
            let mut mac =
                Hmac::<Sha256>::new_from_slice(secret).map_err(|_| DeliveryError::Refused)?;
            mac.update(format!("{tenant}.{timestamp}.{nonce}.").as_bytes());
            mac.update(delivery.body);
            // Constant-time comparison of the full tag.
            mac.verify_slice(&supplied)
                .map_err(|_| DeliveryError::Refused)?;
            Ok(Box::new(Claim {
                tenant,
                nonce: nonce.to_owned(),
            }) as Verified)
        })
    }
    fn handle<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        _delivery: &'a Delivery<'a>,
        verified: Verified,
    ) -> crate::webhooks::WebhookFuture<'a, ()> {
        Box::pin(async move {
            let claim = verified
                .downcast::<Claim>()
                .map_err(|_| DeliveryError::Refused)?;
            if claim.tenant != scope.tenant() {
                return Err(DeliveryError::Refused);
            }
            let client = db.get_mut().await.map_err(|_| DeliveryError::Retryable)?;
            let mut tx = self
                .boundary
                .begin(client, scope.mutation_context("integration.webhook.ingest"))
                .await
                .map_err(delivery_error)?;
            match receive(&mut tx, scope, &claim).await {
                Ok(()) => tx.commit().await.map_err(delivery_error),
                Err(error) => {
                    tx.rollback().await.map_err(delivery_error)?;
                    Err(error)
                }
            }
        })
    }
}
async fn receive(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    claim: &Claim,
) -> Result<(), DeliveryError> {
    authorize_key(tx.sql(), scope, INGEST)
        .await
        .map_err(delivery_error)?;
    let removed = tx
        .sql()
        .query(
            &format!("WITH expired AS (SELECT ctid FROM base_integration_reference_webhook WHERE (tenant_id=$1 OR tenant_id IS NULL) AND received_at < now() - interval '{NONCE_RETENTION}' LIMIT 1000) DELETE FROM base_integration_reference_webhook WHERE ctid IN (SELECT ctid FROM expired) RETURNING audit_id"),
            &[&scope.tenant()],
        )
        .await
        .map_err(|_| DeliveryError::Retryable)?;
    for row in removed {
        tx.record(Change {
            kind: "base/integration.reference-webhook".into(),
            id: row.get(0),
            old: json!({"received": true}),
            new: json!(null),
        })
        .await
        .map_err(|_| DeliveryError::Retryable)?;
    }
    // A nonce is spent once: the second delivery with it changes nothing and is refused.
    let claimed = tx
        .sql()
        .query_opt(
            "INSERT INTO base_integration_reference_webhook(tenant_id,nonce) VALUES($1,$2) ON CONFLICT (nonce) DO NOTHING RETURNING audit_id",
            &[&scope.tenant(), &claim.nonce],
        )
        .await
        .map_err(|_| DeliveryError::Retryable)?
        .ok_or(DeliveryError::Refused)?;
    tx.record(Change {
        kind: "base/integration.reference-webhook".into(),
        id: claimed.get(0),
        old: json!(null),
        new: json!({"received": true}),
    })
    .await
    .map_err(|_| DeliveryError::Retryable)
}
fn delivery_error(error: Error) -> DeliveryError {
    match error {
        Error::Database(_)
        | Error::Pool(_)
        | Error::Busy
        | Error::Internal
        | Error::UnrecoveredTransaction(_) => DeliveryError::Retryable,
        _ => DeliveryError::Refused,
    }
}
inventory::submit! { Contribution::new(WEBHOOKS, "base/integration.reference", Provenance { module: "base/integration", source: file!(), line: line!() }, &Webhook {
    identifier: IDENTIFIER, name: "Reference receiver", service: SERVICE, receives_deliveries: true,
    default_verified_delivery_limit: Some(500),
}) }
pub(crate) fn service(boundary: Arc<MutationBoundary>) -> Arc<WebhookService> {
    Arc::new(WebhookService(Arc::new(Reference::from_env(boundary))))
}
