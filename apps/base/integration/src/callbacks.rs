//! What a tenant sees about each provider callback address
//! (`/webhooks/{identifier}`): when the provider last checked it, when the
//! last verified delivery was accepted and why the latest attempt was refused.
//!
//! The host notes each attempt's outcome after it answered the owner. A note
//! is a machine measurement like an exchange, so it takes no mutation, and it
//! never fails a delivery. A repeat of the last noted outcome within
//! [`REPEAT`] is not written, so a burst or a stranger's refused attempts
//! write a few rows' updates a minute, never one per attempt.
use crate::{
    webhooks::{Webhook, WEBHOOKS},
    Integration,
};
use bilibi_database::{Db, Result};
use bilibi_module_registry::Catalog;
use bilibi_tenancy::Scope;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::broadcast;
use tokio_postgres::GenericClient;

const REPEAT: Duration = Duration::from_secs(10);

/// Why the host or the owner refused an attempt at a callback address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The provider's check of the address (`hub.challenge`) was refused.
    Check,
    Signature,
    Message,
    Unfinished,
    TooMany,
    TooLarge,
    Unreadable,
}
impl Refusal {
    const ALL: [Self; 7] = [
        Self::Check,
        Self::Signature,
        Self::Message,
        Self::Unfinished,
        Self::TooMany,
        Self::TooLarge,
        Self::Unreadable,
    ];
    fn code(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Signature => "signature",
            Self::Message => "message",
            Self::Unfinished => "unfinished",
            Self::TooMany => "too_many",
            Self::TooLarge => "too_large",
            Self::Unreadable => "unreadable",
        }
    }
    fn parse(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|refusal| refusal.code() == code)
    }
    /// The reason in words, with what to do about it.
    pub fn text(self) -> &'static str {
        match self {
            Self::Check => "The address check was refused. Compare the verify token.",
            Self::Signature => "The signature was refused. Compare the signing secret.",
            Self::Message => "The message was refused.",
            Self::Unfinished => "The message could not be saved. The sender will try again.",
            Self::TooMany => "Too many messages at once. The sender will try again.",
            Self::TooLarge => "The message was too large.",
            Self::Unreadable => "The message did not arrive whole. The sender will try again.",
        }
    }
}

/// The outcome of one attempt at a callback address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Seen {
    Checked,
    Received,
    Refused(Refusal),
}

/// One registered receiver as its tenant sees it.
#[derive(Clone, Debug)]
pub struct Callback {
    pub name: &'static str,
    /// The path segment of the address, `/webhooks/{identifier}`.
    pub identifier: &'static str,
    pub receives_deliveries: bool,
    pub checked_at: Option<SystemTime>,
    pub received_at: Option<SystemTime>,
    /// The latest refusal, while nothing of the same kind succeeded since.
    pub refusal: Option<(SystemTime, Refusal)>,
}
impl Callback {
    /// The API exchanges list narrowed to this address's incoming calls, over
    /// its longest preset period.
    pub fn history_path(&self) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("direction", "incoming")
            .append_pair("search", &format!("/webhooks/{}", self.identifier))
            .append_pair("period", "last_90_days")
            .finish();
        format!("{}?{query}", crate::web::INDEX_PATH)
    }
}

/// The last outcome noted per tenant and receiver, a provider's checks apart
/// from its deliveries.
type Noted = HashMap<(i64, &'static str, bool), (Seen, Instant)>;

pub(crate) struct Callbacks {
    receivers: Vec<&'static Webhook>,
    noted: Mutex<Noted>,
    changed: broadcast::Sender<bilibi_ui::page::Change>,
}
impl Callbacks {
    pub(crate) fn from_catalog(catalog: &Catalog) -> bilibi_module_registry::Result<Self> {
        let mut receivers = Vec::new();
        for entry in catalog.entries::<Webhook>(WEBHOOKS)? {
            let webhook = entry.get::<Webhook>()?;
            // The specimen refuses everything until its secret is set.
            if webhook.identifier != crate::reference_webhook::IDENTIFIER
                || crate::reference_webhook::configured()
            {
                receivers.push(webhook);
            }
        }
        receivers.sort_by_key(|webhook| webhook.name);
        Ok(Self {
            receivers,
            noted: Mutex::default(),
            changed: broadcast::channel(64).0,
        })
    }
    /// Whether this outcome says something the last note does not.
    fn news(&self, tenant: i64, identifier: &'static str, check: bool, seen: Seen) -> bool {
        let mut noted = self.noted.lock().unwrap_or_else(|p| p.into_inner());
        let key = (tenant, identifier, check);
        // One refusal is like another, so alternating reasons are no news.
        let same = noted.get(&key).is_some_and(|(last, at)| {
            at.elapsed() < REPEAT && std::mem::discriminant(last) == std::mem::discriminant(&seen)
        });
        if !same {
            noted.insert(key, (seen, Instant::now()));
        }
        !same
    }
}

impl Integration {
    /// Note the outcome of one attempt at `identifier`'s callback address on
    /// `tenant`'s public site. `check` is a provider's check of the address,
    /// otherwise it was a delivery. A failed note is logged, never returned.
    pub async fn note_callback(
        &self,
        db: &Db,
        tenant: i64,
        identifier: &'static str,
        check: bool,
        seen: Seen,
    ) {
        if !self.callbacks.news(tenant, identifier, check, seen) {
            return;
        }
        let refusal = match seen {
            Seen::Refused(refusal) => Some(refusal.code()),
            _ => None,
        };
        let written = async {
            db.get()
                .await?
                .execute(
                    "INSERT INTO base_integration_callback_status AS s (tenant_id,identifier,checked_at,received_at,refused_at,refusal) \
                     VALUES ($1,$2,CASE WHEN $3 THEN now() END,CASE WHEN $4 THEN now() END,CASE WHEN $5::text IS NOT NULL THEN now() END,$5) \
                     ON CONFLICT (tenant_id,identifier) DO UPDATE SET \
                     checked_at=COALESCE(EXCLUDED.checked_at,s.checked_at),received_at=COALESCE(EXCLUDED.received_at,s.received_at),\
                     refused_at=COALESCE(EXCLUDED.refused_at,s.refused_at),refusal=COALESCE(EXCLUDED.refusal,s.refusal)",
                    &[
                        &tenant,
                        &identifier,
                        &(seen == Seen::Checked),
                        &(seen == Seen::Received),
                        &refusal,
                    ],
                )
                .await?;
            Ok::<_, bilibi_database::Error>(())
        };
        match written.await {
            Ok(()) => {
                let _ = self
                    .callbacks
                    .changed
                    .send(bilibi_ui::page::Change { tenant, user: None });
            }
            Err(error) => bilibi_module_registry::server_log!(
                Warning,
                "warning: the outcome at /webhooks/{identifier} was not noted: {error}"
            ),
        }
    }

    /// Every receiver registered on this installation, by name, with what
    /// happened at its address on the scope's tenant. The caller owns the page
    /// or operation and authorizes it.
    pub async fn callbacks(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Callback>> {
        if self.callbacks.receivers.is_empty() {
            return Ok(Vec::new());
        }
        let rows = client
            .query(
                "SELECT identifier,checked_at,received_at,refused_at,refusal FROM base_integration_callback_status WHERE tenant_id=$1",
                &[&scope.tenant()],
            )
            .await?;
        Ok(self
            .callbacks
            .receivers
            .iter()
            .map(|webhook| {
                let row = rows
                    .iter()
                    .find(|row| row.get::<_, &str>("identifier") == webhook.identifier);
                let at =
                    |column: &str| -> Option<SystemTime> { row.and_then(|row| row.get(column)) };
                let (checked_at, received_at) = (at("checked_at"), at("received_at"));
                let refusal = row
                    .and_then(|row| row.get::<_, Option<&str>>("refusal"))
                    .and_then(Refusal::parse);
                let since = match refusal {
                    Some(Refusal::Check) => checked_at,
                    _ => received_at,
                };
                Callback {
                    name: webhook.name,
                    identifier: webhook.identifier,
                    receives_deliveries: webhook.receives_deliveries,
                    checked_at,
                    received_at,
                    refusal: at("refused_at")
                        .filter(|at| since.is_none_or(|since| *at > since))
                        .zip(refusal),
                }
            })
            .collect())
    }

    /// Wakes a live page that shows a tenant's callbacks when one changes.
    pub fn subscribe_callbacks(&self) -> bilibi_ui::page::Subscription {
        bilibi_ui::page::Subscription {
            receiver: self.callbacks.changed.subscribe(),
        }
    }
}
