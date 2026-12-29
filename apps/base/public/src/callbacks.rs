//! The callback address of each installed receiver on a tenant's public site:
//! Integration owns the receivers and what happened there, this module owns
//! the address.
use crate::{sites::VIEW, Public};
use bilibi_database::Result;
use bilibi_integration::Callback;
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::GenericClient;

pub(crate) struct CallbackAddress {
    /// What to give the provider; `None` while the site has no address.
    pub address: Option<String>,
    pub seen: Callback,
}
impl CallbackAddress {
    pub fn to_json(&self) -> Value {
        let at = |at: Option<SystemTime>| {
            at.and_then(|at| jiff::Timestamp::try_from(at).ok())
                .map(|at| at.to_string())
        };
        json!({
            "service": self.seen.name,
            "address": self.address,
            "address_checked_at": at(self.seen.checked_at),
            "last_received_at": at(self.seen.received_at),
            "latest_refusal": self.seen.refusal.map(|(when, refusal)| json!({
                "at": at(Some(when)),
                "reason": refusal.text(),
            })),
        })
    }
}

impl Public {
    pub(crate) async fn callbacks<C: GenericClient + ReadClient + Sync>(
        &self,
        client: &C,
        scope: &Scope,
    ) -> Result<Vec<CallbackAddress>> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        let seen = self.integration.callbacks(client, scope).await?;
        if seen.is_empty() {
            return Ok(Vec::new());
        }
        let origin = self.origin(client, scope.tenant()).await?;
        Ok(seen
            .into_iter()
            .map(|seen| CallbackAddress {
                address: origin
                    .as_ref()
                    .map(|origin| format!("{origin}/webhooks/{}", seen.identifier)),
                seen,
            })
            .collect())
    }
}
