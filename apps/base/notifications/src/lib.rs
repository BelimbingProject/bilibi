//! Notification boundary only: Core User owns persistence and delivery. A
//! business owner records in its own transaction; the boundary publishes to
//! each recipient only after that transaction commits.
mod channels;

mod todos;
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_security::{ProofClient, Scope};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock, RwLock},
};
pub use todos::{
    TodoAmount, TodoBatch, TodoFuture, TodoItem, TodoList, TodoQuery, TodoRead, TodoRole,
    TodoSource, TodoStep,
};

pub use channels::{
    channel_key, Alert, Channel, Delivery, DeliveryFuture, EmailWriter, Letter, LetterFuture,
    OwnEmail, Reach, ReachFuture, Recipient, EMAIL,
};

/// Recipients one write may notify; a wider audience belongs in a queued job.
pub const MAX_RECIPIENTS: usize = 500;

/// What a recipient sees: the notification `type` and its
/// title/body/url/icon payload. `url` is a local path the bell and
/// `/notifications` open; `icon` is an icon name the renderer may refuse.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notice {
    pub kind: String,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub icon: Option<String>,
    /// The owner's own email about this (see [`Notice::email`]).
    pub email: Option<OwnEmail>,
}
impl Notice {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            kind: "generic".into(),
            title: title.into(),
            body: String::new(),
            url: None,
            icon: None,
            email: None,
        }
    }
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }
    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }
    /// Also email each recipient what the owner registered under `kind`
    /// ([`NotificationBoundary::register_email`]) writes about `record`, in
    /// place of the email channel's message. It is queued and retried like a
    /// channel's, whether or not the person turned email on: the writer
    /// decides.
    pub fn email(mut self, kind: &'static str, record: i64) -> Self {
        self.email = Some(OwnEmail { kind, record });
        self
    }
    /// The bounds the `notifications` table also enforces. A link must stay
    /// on this origin: `//host` and `/\host` are other origins to a browser.
    pub fn validate(&self) -> Result<()> {
        let title = self.title.trim();
        let valid = !self.kind.is_empty()
            && self.kind.len() <= 64
            && !title.is_empty()
            && self.title.chars().count() <= 255
            && self.body.chars().count() <= 2000
            && self.url.as_deref().is_none_or(local_path)
            && self
                .icon
                .as_deref()
                .is_none_or(|icon| !icon.is_empty() && icon.len() <= 64)
            && self
                .email
                .is_none_or(|email| channel_key(email.kind) && email.record > 0);
        if valid {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }
}

/// A same-origin absolute path, the only link a notification may carry.
pub fn local_path(url: &str) -> bool {
    url.starts_with('/')
        && !url.starts_with("//")
        && !url.contains('\\')
        && url.len() <= 2048
        && !url.chars().any(char::is_control)
}

pub type RecordFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
pub trait NotificationSink: Send + Sync {
    /// Persist one notice per recipient inside `tx`, refusing any recipient
    /// that is not an active account of the transaction's tenant.
    fn record<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        recipients: &'a [i64],
        notice: &'a Notice,
    ) -> RecordFuture<'a>;
    /// Resolve the active installation owner inside this transaction.
    fn installation_owner<'a>(&'a self, tx: &'a MutationTransaction<'_>) -> OwnerFuture<'a>;
    /// The active installation owner's email address, inside this transaction.
    fn installation_owner_address<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
    ) -> AddressFuture<'a>;
    /// Called once after commit; delivery wakes only these recipients.
    fn committed(&self, tenant: i64, recipients: &[i64]);
    /// Which of `recipients` `record` would accept now in the transaction's
    /// tenant, so a system worker can tell the people still here without
    /// acting as them. The default offers them all; `record` still refuses.
    fn eligible<'a>(
        &'a self,
        _tx: &'a MutationTransaction<'_>,
        recipients: &'a [i64],
    ) -> EligibleFuture<'a> {
        Box::pin(async move { Ok(recipients.to_vec()) })
    }
    /// Read-side eligibility for previews. A sink that cannot check it
    /// returns an error so previews do not promise an ineligible notice.
    fn eligible_on<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _recipients: &'a [i64],
    ) -> EligibleFuture<'a> {
        Box::pin(async { Err(Error::Internal) })
    }
    /// Whether `user` chose to have notifications sent through `channel` too.
    /// The default knows no choices.
    fn chose<'a>(
        &'a self,
        _client: &'a tokio_postgres::Client,
        _tenant: i64,
        _user: i64,
        _channel: &'a str,
    ) -> ChoseFuture<'a> {
        Box::pin(async { Ok(false) })
    }
}
pub type ChoseFuture<'a> = Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>>;
pub type OwnerFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<i64>>> + Send + 'a>>;
pub type AddressFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>>;
pub type EligibleFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<i64>>> + Send + 'a>>;

/// Bind exactly once during service installation. An unbound sink fails boot;
/// callers never silently lose a notification or commit without its audit.
#[derive(Default)]
pub struct NotificationBoundary {
    sink: OnceLock<Arc<dyn NotificationSink>>,
    todo_sources: RwLock<Vec<Arc<dyn TodoSource>>>,
    channels: RwLock<Vec<Arc<dyn Channel>>>,
    emails: RwLock<BTreeMap<&'static str, Arc<dyn EmailWriter>>>,
}
impl NotificationBoundary {
    /// Re-read the acting person's bell after this transaction commits, without
    /// creating a notification or changing read state.
    pub fn todos_changed(&self, tx: &mut MutationTransaction<'_>, scope: &Scope) -> Result<()> {
        let sink = self.sink.get().cloned().ok_or(Error::Internal)?;
        let tenant = scope.tenant();
        let user = scope.user();
        tx.after_commit(move || sink.committed(tenant, &[user]));
        Ok(())
    }
    /// Wake the bell for a review change already committed by its owner.
    pub fn todos_changed_now(&self, tenant: i64, recipients: &[i64]) {
        if let Some(sink) = self.sink.get() {
            sink.committed(tenant, recipients);
        }
    }
    /// Re-read these accounts' bells, in the transaction's tenant, after it
    /// commits, without creating a notification: an owner's work (a reminder sweep, or
    /// closing or reassigning an open activity) changed their to-dos. Nothing wakes on rollback.
    pub fn todos_changed_for(
        &self,
        tx: &mut MutationTransaction<'_>,
        recipients: &[i64],
    ) -> Result<()> {
        let mut recipients: Vec<i64> = recipients.iter().copied().filter(|u| *u > 0).collect();
        recipients.sort_unstable();
        recipients.dedup();
        if recipients.is_empty() {
            return Ok(());
        }
        let sink = self.sink.get().cloned().ok_or(Error::Internal)?;
        let tenant = tx.context().tenant;
        tx.after_commit(move || sink.committed(tenant, &recipients));
        Ok(())
    }
    /// Offer a delivery channel, from the service factory of the module that
    /// provides it. Boot refuses a malformed key and a second channel under one.
    pub fn register_channel(
        &self,
        channel: Arc<dyn Channel>,
    ) -> bilibi_module_registry::Result<()> {
        let refuse = |why: &str| {
            Err(bilibi_module_registry::RegistryError::Service(format!(
                "{why} notification channel {}",
                channel.key()
            )))
        };
        if !channel_key(channel.key()) || channel.label().trim().is_empty() {
            return refuse("invalid");
        }
        let Ok(mut channels) = self.channels.write() else {
            return refuse("poisoned registry for");
        };
        if channels.iter().any(|known| known.key() == channel.key()) {
            return refuse("duplicate");
        }
        channels.push(channel);
        Ok(())
    }
    /// Every channel this installation offers, in the order modules start.
    pub fn channels(&self) -> Result<Vec<Arc<dyn Channel>>> {
        Ok(self.channels.read().map_err(|_| Error::Internal)?.clone())
    }
    pub fn channel(&self, key: &str) -> Result<Option<Arc<dyn Channel>>> {
        Ok(self
            .channels()?
            .into_iter()
            .find(|channel| channel.key() == key))
    }
    /// Offer the writer of one kind of owner email ([`Notice::email`]), from
    /// the owner's service factory. Boot refuses a malformed or second kind.
    pub fn register_email(
        &self,
        kind: &'static str,
        writer: Arc<dyn EmailWriter>,
    ) -> bilibi_module_registry::Result<()> {
        let refuse = |why: &str| {
            Err(bilibi_module_registry::RegistryError::Service(format!(
                "{why} notification email {kind}"
            )))
        };
        if !channel_key(kind) {
            return refuse("invalid");
        }
        let Ok(mut emails) = self.emails.write() else {
            return refuse("poisoned registry for");
        };
        if emails.insert(kind, writer).is_some() {
            return refuse("duplicate");
        }
        Ok(())
    }
    pub fn email_writer(&self, kind: &str) -> Result<Option<Arc<dyn EmailWriter>>> {
        Ok(self
            .emails
            .read()
            .map_err(|_| Error::Internal)?
            .get(kind)
            .cloned())
    }
    /// Whether `user` chose to have notifications sent through `channel` too:
    /// for an [`EmailWriter`] whose email is optional.
    pub async fn chose(
        &self,
        client: &tokio_postgres::Client,
        tenant: i64,
        user: i64,
        channel: &str,
    ) -> Result<bool> {
        self.sink()?.chose(client, tenant, user, channel).await
    }
    pub fn bind(&self, sink: Arc<dyn NotificationSink>) -> bilibi_module_registry::Result<()> {
        self.sink.set(sink).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate notification sink binding".into(),
            )
        })
    }
    fn sink(&self) -> bilibi_module_registry::Result<&dyn NotificationSink> {
        self.sink.get().map(|sink| sink.as_ref()).ok_or_else(|| {
            bilibi_module_registry::RegistryError::Service("unbound notification sink".into())
        })
    }
    /// Sole recipient of installation-wide notices, when active in this tenant.
    pub async fn installation_owner(&self, tx: &MutationTransaction<'_>) -> Result<Option<i64>> {
        self.sink()?.installation_owner(tx).await
    }
    /// The owner's address, only for an email that cannot go through a
    /// notification because it reports that the queue or mail itself failed
    /// (`base/monitor`). Everything else calls [`Self::notify`], which sends
    /// where the person chose.
    pub async fn installation_owner_address(
        &self,
        tx: &MutationTransaction<'_>,
    ) -> Result<Option<String>> {
        self.sink()?.installation_owner_address(tx).await
    }
    /// The recipients among `recipients` that can be notified now, sorted
    /// and without repeats.
    pub async fn eligible(
        &self,
        tx: &MutationTransaction<'_>,
        recipients: &[i64],
    ) -> Result<Vec<i64>> {
        let mut wanted: Vec<i64> = recipients
            .iter()
            .copied()
            .filter(|user| *user > 0)
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        if wanted.is_empty() {
            return Ok(wanted);
        }
        self.sink()?.eligible(tx, &wanted).await
    }
    /// The eligible recipients in the scope's tenant, sorted and without repeats.
    pub async fn eligible_on(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        recipients: &[i64],
    ) -> Result<Vec<i64>> {
        if recipients.is_empty() {
            return Ok(Vec::new());
        }
        self.sink()?.eligible_on(client, scope, recipients).await
    }
    /// Tells the acting account about its own write. A named principal has no
    /// account to notify; owners can still notify explicit people with notify.
    pub async fn record(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        title: &str,
    ) -> Result<()> {
        if scope.principal().is_some() {
            Notice::new(title).validate()?;
            return Ok(());
        }
        self.notify(tx, scope, &[scope.user()], &Notice::new(title))
            .await
    }
    /// Notifies each recipient once, in the caller's transaction. Nothing is
    /// delivered unless and until that transaction commits.
    pub async fn notify(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        recipients: &[i64],
        notice: &Notice,
    ) -> Result<()> {
        notice.validate()?;
        let mut recipients = recipients.to_vec();
        recipients.sort_unstable();
        recipients.dedup();
        if recipients.is_empty()
            || recipients.len() > MAX_RECIPIENTS
            || recipients.iter().any(|user| *user <= 0)
        {
            return Err(Error::Invalid);
        }
        let sink = self.sink.get().cloned().ok_or_else(|| {
            bilibi_module_registry::RegistryError::Service("unbound notification sink".into())
        })?;
        sink.record(tx, scope, &recipients, notice).await?;
        let tenant = scope.tenant();
        tx.after_commit(move || sink.committed(tenant, &recipients));
        Ok(())
    }
}
inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/notifications", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/security"],
        migrations: &[],
        services: &[bilibi_module_registry::Service { id: "base/notifications.sink", factory: |_| Ok(Arc::new(NotificationBoundary::default())) }],
    }
}
inventory::submit! {
    bilibi_module_registry::Ready {
        module: "base/notifications",
        check: |services| services.get::<NotificationBoundary>("base/notifications.sink")?.sink().map(|_| ()),
    }
}
