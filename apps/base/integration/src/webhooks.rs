//! Inbound webhook contract.
//!
//! A module registers `Webhook { identifier, service, principal,
//! verified_limit }` with the `WEBHOOKS` consumer; the service resolves to a
//! `WebhookService` wrapping its `WebhookHandler`. The host
//! (`apps/web/src/webhooks.rs`) reads bounded raw bytes for every content type,
//! admits the sender, calls `verify`, then seals the registered receiving
//! principal for the resolved tenant and calls `handle` on the request's unit
//! of work. It answers one fixed response per outcome. It never decodes, logs
//! or audits bodies, headers, signatures, errors or the verified context, and
//! no callback sees or controls the HTTP response.
//!
//! Modules own signatures, credential lookup, replay prevention, tenant
//! resolution and idempotency. `verify` returns `Ok` only after authenticating
//! the delivery; `handle` receives that proof and the sealed system scope.
//! `Refused` and `DeliveryError` carry no reason on purpose: the host exposes
//! fixed answers and records only its own codes. `reference_webhook.rs` is the
//! complete specimen.
use crate::Arc;
use bilibi_module_registry::{Consumer, Entry, RegistryError};
use std::{any::Any, collections::BTreeSet, future::Future, net::IpAddr, pin::Pin};

pub const WEBHOOKS: &str = "base/integration.webhooks";
/// The identifier is the public path segment `/webhooks/{identifier}`:
/// 1–64 lowercase letters, digits and hyphens. `unknown` is the host's bucket
/// for unregistered identifiers and cannot be claimed.
pub struct Webhook {
    pub identifier: &'static str,
    pub service: &'static str,
    /// The receiving system principal declared by this contribution's module.
    /// It must equal `identifier` and have only a non-empty standing grant.
    /// `None` is for a challenge-only handler whose verified POST deliveries
    /// are refused.
    pub principal: Option<&'static str>,
    /// Optional verified deliveries per tenant in one host rate window. `None`
    /// uses the operator's `webhooks.rate_limit`; a declared override is
    /// bounded to 1..=1,000,000 at boot.
    pub verified_limit: Option<u64>,
}
/// Registry service type: contribute its service ID in `Webhook.service`.
pub struct WebhookService(pub Arc<dyn WebhookHandler>);

/// One delivery, immutable: exact body bytes, every header pair in order, the
/// sender the host attributes the attempt to and the HTTP method.
pub struct Delivery<'a> {
    pub method: &'a str,
    pub headers: &'a [(String, Vec<u8>)],
    pub body: &'a [u8],
    pub remote_ip: Option<IpAddr>,
}
/// A provider's subscription verification request (`GET /webhooks/{identifier}`):
/// parsed query pairs, every header pair in order, the sender the host
/// attributes the attempt to and the public site's tenant when resolved.
pub struct Challenge<'a> {
    pub query: &'a [(String, String)],
    pub headers: &'a [(String, Vec<u8>)],
    pub remote_ip: Option<IpAddr>,
    pub tenant: Option<i64>,
}
fn unique_header<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    let mut found = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let value = found.next()?;
    found.next().is_none().then_some(value.1.as_slice())
}
impl Delivery<'_> {
    /// The one value of a header, by case-insensitive name. A repeated header
    /// is treated as absent so a verifier never checks the wrong copy.
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        unique_header(self.headers, name)
    }
    pub fn header_str(&self, name: &str) -> Option<&str> {
        std::str::from_utf8(self.header(name)?).ok()
    }
}
impl Challenge<'_> {
    /// The one value of a query parameter, by exact name. A repeated parameter
    /// is treated as absent so a verifier never reads the wrong copy.
    pub fn query_param(&self, name: &str) -> Option<&str> {
        let mut found = self.query.iter().filter(|(key, _)| key == name);
        let value = found.next()?;
        found.next().is_none().then_some(value.1.as_str())
    }
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        unique_header(self.headers, name)
    }
    pub fn header_str(&self, name: &str) -> Option<&str> {
        std::str::from_utf8(self.header(name)?).ok()
    }
}

/// Proof `verify` hands to `handle`; opaque to the host.
pub type Verified = Box<dyn Any + Send>;
/// The delivery is not accepted. The host never learns why.
#[derive(Debug)]
pub struct Refused;
/// A verified delivery either cannot be accepted, or could not be completed
/// and must be retried by the sender. Neither variant carries owner data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryError {
    Refused,
    Retryable,
}
pub type WebhookFuture<'a, T, E = Refused> =
    Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;
pub trait WebhookHandler: Send + Sync {
    /// Answer a provider's subscription verification `GET` (such as
    /// `hub.challenge`). The returned ASCII text is sent back as `200 OK`;
    /// the default refuses, so handlers that only take signed `POST`s need
    /// not implement it.
    fn challenge<'a>(
        &'a self,
        _db: &'a bilibi_database::Db,
        _challenge: &'a Challenge<'a>,
    ) -> WebhookFuture<'a, String> {
        Box::pin(async { Err(Refused) })
    }
    /// Authenticate the delivery (signature, credential, freshness) without
    /// business effects. Only `Ok` reaches `handle`. Both callbacks use the
    /// same unit of work.
    fn verify<'a>(
        &'a self,
        db: &'a bilibi_database::Db,
        delivery: &'a Delivery<'a>,
    ) -> WebhookFuture<'a, Verified>;
    /// Same as [`Self::verify`], also told which public site `tenant`
    /// received the request when resolved from the hostname. Defaults to
    /// [`Self::verify`].
    fn verify_tenant<'a>(
        &'a self,
        db: &'a bilibi_database::Db,
        delivery: &'a Delivery<'a>,
        _tenant: Option<i64>,
    ) -> WebhookFuture<'a, Verified> {
        self.verify(db, delivery)
    }
    /// Act on an authenticated delivery, idempotently, on the delivery's unit
    /// of work (ADR 38). The scope is the contribution's declared receiving
    /// principal in the resolved tenant. The handler opens and finishes an
    /// audited transaction for each independent item; a simple delivery opens
    /// one. `Refused` is permanent; `Retryable` asks the sender to try again.
    fn handle<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a bilibi_tenancy::Scope,
        delivery: &'a Delivery<'a>,
        verified: Verified,
    ) -> WebhookFuture<'a, (), DeliveryError>;
}

pub fn valid_identifier(identifier: &str) -> bool {
    (1..=64).contains(&identifier.len())
        && identifier != "unknown"
        && identifier
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    let mut seen = BTreeSet::new();
    for entry in entries {
        let webhook = entry.get::<Webhook>()?;
        if !valid_identifier(webhook.identifier)
            || webhook.service.is_empty()
            || webhook
                .verified_limit
                .is_some_and(|limit| !(1..=1_000_000).contains(&limit))
            || !seen.insert(webhook.identifier)
        {
            return Err(RegistryError::Contribution(format!(
                "invalid or duplicate webhook {} ({}) at {}:{}",
                entry.id, webhook.identifier, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<Webhook>(WEBHOOKS, "base/integration", validate) }
