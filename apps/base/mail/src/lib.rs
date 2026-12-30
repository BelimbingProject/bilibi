//! Outgoing mail: one validated message type and two transports. Send through the
//! `base/mail.mailer` service; never open your own SMTP connection or write
//! message files, which would skip the header validation in `render`. SMTP is used
//! when `MAIL_HOST` is configured; otherwise the dev mailbox keeps every message
//! as an `.eml` file so a reset link can be read without a mail server. The
//! registered mailer sends to files only while the stored instance role is
//! development: elsewhere `deliver` refuses with `Error::Config` naming
//! `MAIL_HOST`, so no caller records as sent a message that only reached a file.
//!
//! Received mail: `parse` reads one message's bytes into its parts (bounces and
//! complaints included) and `sanitise_html` makes its HTML safe to store and show.
mod bounds;
mod branded;
mod delivery;
mod limits;
mod mailbox;
mod message;
mod parse;
mod report;
mod sanitise;
mod smtp;

pub use branded::{BrandFuture, BrandSource, LogoFuture, MailBrand, PreparedBrand};
pub use delivery::{
    reference, DeliveryReport, DeliveryReports, ObserveFuture, Observer, Outcome, OBSERVERS,
    REFERENCE_HEADER, REPORTS,
};
pub use limits::{Limits, MAX_MESSAGE_BYTES, MAX_RECIPIENTS, SENDER_NAME};
pub use mailbox::{Mailbox, MailboxEntry};
pub use message::{
    render, Address, Attachment, Envelope, ListUnsubscribe, Message, Rendered, Sent,
};
pub use parse::{header_block, parse, Disposition, ParseLimits, Parsed, Part};
pub use report::{Action, DeliveryRecipient, Report};
pub use sanitise::{inline_images, sanitise_html, InlineImage};
pub use smtp::{Smtp, SmtpConfig, Tls};

use bilibi_database::Db;
use bilibi_module_registry::{Module, Service};
use bilibi_settings::Settings;

pub const SERVICE: &str = "base/mail.mailer";
/// `base/system`'s stored instance role, read by key: System Info shows this
/// mailer, so mail cannot depend on that module.
const INSTANCE_ROLE: &str = "instance.role";
/// `base/branding`'s display name, read by key for the same reason: Branding
/// stands above this module. Blank keeps the configured sender name.
const INSTALLATION_NAME: &str = "branding.name";
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

pub type Result<T> = std::result::Result<T, Error>;
pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid email message")]
    Invalid,
    #[error("Mail is not configured: {0}")]
    Config(String),
    /// Transport detail for operators' logs; callers show a generic failure.
    #[error("Mail delivery failed: {0}")]
    Delivery(String),
    /// An owner could not record a delivery report.
    #[error("The delivery report could not be recorded: {0}")]
    Report(String),
}

/// A transport receives a message already validated and rendered to RFC 5322.
pub trait Transport: Send + Sync {
    fn send_raw<'a>(&'a self, envelope: &'a Envelope, bytes: &'a [u8]) -> SendFuture<'a>;
    /// Whether the transport would take a message now, without sending one.
    /// The default has nothing to ask.
    fn probe(&self) -> SendFuture<'_> {
        Box::pin(async { Ok(()) })
    }
    /// A concrete development mailbox, never inferred from a log description.
    fn dev_mailbox(&self) -> Option<&Mailbox> {
        None
    }
    /// Secret-free description for the boot log.
    fn describe(&self) -> String;
}

/// Installation branding artwork loaded outside any database checkout, paired
/// with the logo identity it came from so a later transaction can verify
/// whether that logo is still active without reading disk.
#[derive(Default)]
pub struct LoadedBrand {
    logo_key: Option<String>,
    logo: Option<Attachment>,
}

/// Outcome of [`Mailer::render_with_brand_on`].
pub enum BrandedRender {
    /// Rendered on the caller's connection using live settings and matching
    /// (or absent) branding artwork without disk I/O.
    Ready(Rendered),
    /// A different readable logo became active since [`Mailer::load_brand`];
    /// release the transaction/connection and reload off-connection to include it.
    ReloadLogo,
}

pub struct Mailer {
    sender: Address,
    transport: Arc<dyn Transport>,
    limits: Limits,
    settings: Option<Arc<Settings>>,
    brand: OnceLock<Arc<dyn BrandSource>>,
}
impl Mailer {
    pub fn new(sender: Address, transport: Arc<dyn Transport>, limits: Limits) -> Self {
        Self {
            sender,
            transport,
            limits,
            settings: None,
            brand: OnceLock::new(),
        }
    }
    /// Bind the installation's branding owner once at registry construction.
    pub fn bind_brand(&self, brand: Arc<dyn BrandSource>) -> bilibi_module_registry::Result<()> {
        self.brand.set(brand).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("mail brand is already bound".into())
        })
    }
    pub fn describe(&self) -> String {
        format!("{} from {}", self.transport.describe(), self.sender.email)
    }
    pub fn dev_mailbox(&self) -> Option<&Mailbox> {
        self.transport.dev_mailbox()
    }
    /// Connects and signs in to the mail server without sending, so an outage
    /// is found before a message is lost to it. [`Mailer::ready`] answers
    /// whether one is set up at all.
    pub async fn probe(&self) -> Result<()> {
        self.transport.probe().await
    }
    /// Whether `deliver` may send now. SMTP always may. The dev mailbox may
    /// only on an installation whose stored role is development; elsewhere
    /// this is `Error::Config` naming `MAIL_HOST`. A standalone mailer (built
    /// with `new` or `from_env`, not the registered service) reads no role.
    pub async fn ready(&self, db: &Db) -> Result<()> {
        if self.transport.dev_mailbox().is_none() || self.settings.is_none() {
            return Ok(());
        }
        let unavailable = || Error::Config("the instance role is unavailable".into());
        let client = db.get().await.map_err(|_| unavailable())?;
        self.ready_on(client).await
    }
    /// [`Mailer::ready`] on the caller's connection or transaction.
    pub async fn ready_on(&self, client: &tokio_postgres::Client) -> Result<()> {
        if self.transport.dev_mailbox().is_none() {
            return Ok(());
        }
        let Some(settings) = &self.settings else {
            return Ok(());
        };
        let unavailable = || Error::Config("the instance role is unavailable".into());
        let role = settings
            .get_global(client, INSTANCE_ROLE)
            .await
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(unavailable)?;
        if role == "development" {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "set MAIL_HOST to send mail; a {role} installation does not keep mail in files"
            )))
        }
    }
    /// Registered mailers read current installation settings on every render/send.
    /// Standalone mailers use the snapshot passed to `new`.
    pub async fn limits(&self, db: &Db) -> Result<Limits> {
        if self.settings.is_none() {
            return Ok(self.limits);
        }
        let client = db
            .get()
            .await
            .map_err(|_| Error::Config("mail limits unavailable".into()))?;
        self.limits_on(client).await
    }
    /// [`Mailer::limits`] on the caller's connection or transaction.
    pub async fn limits_on(&self, client: &tokio_postgres::Client) -> Result<Limits> {
        let Some(settings) = &self.settings else {
            return Ok(self.limits);
        };
        let read = async |key| {
            settings
                .get_global(client, key)
                .await
                .ok()
                .and_then(|value| value.as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| Error::Config("mail limits unavailable".into()))
        };
        Ok(Limits {
            max_message_bytes: read(MAX_MESSAGE_BYTES).await?,
            max_recipients: read(MAX_RECIPIENTS).await?,
        })
    }
    /// Limits for `parse` from the current `mail.max_message_bytes`.
    pub async fn parse_limits(&self, db: &Db) -> Result<ParseLimits> {
        Ok(self.limits(db).await?.into())
    }
    pub async fn render(&self, db: &mut Db, message: &Message) -> Result<Rendered> {
        if self.settings.is_none() {
            return render(message, &self.sender, self.limits);
        }
        let (from, limits, brand) = {
            let client = db
                .get()
                .await
                .map_err(|_| Error::Config("mail settings unavailable".into()))?;
            let from = self.sender(client).await;
            let (limits, brand) = self.prepare_message(client, message).await?;
            (from, limits, brand)
        };
        db.release();
        Self::render_message(message, &from, limits, brand, None).await
    }
    /// Reads the installation's active branding logo off the pooled connection
    /// so a later transaction can render branded mail with
    /// [`Mailer::render_with_brand_on`] without holding a connection or locks
    /// across disk I/O.
    pub async fn load_brand(&self, db: &mut Db) -> LoadedBrand {
        if self.settings.is_none() {
            return LoadedBrand::default();
        }
        let Some(source) = self.brand.get() else {
            return LoadedBrand::default();
        };
        let prepared = match db.get().await {
            Ok(client) => source.current(client).await,
            Err(_) => return LoadedBrand::default(),
        };
        db.release();
        let logo_key = prepared.logo_key.clone();
        let logo = prepared.finish().await.logo;
        LoadedBrand { logo_key, logo }
    }

    /// Renders `message` on the caller's connection or transaction using
    /// branding artwork previously loaded off-connection by [`Mailer::load_brand`].
    /// Re-reads live installation sender, limits, display name, accent and logo
    /// standing on `client` without disk I/O. When `reload_on_logo_change` is
    /// `true` and a different readable logo is now active, returns
    /// [`BrandedRender::ReloadLogo`] so the caller can release its transaction
    /// and reload off-connection; otherwise omits stale logo bytes.
    pub async fn render_with_brand_on(
        &self,
        client: &tokio_postgres::Client,
        message: &Message,
        loaded: &LoadedBrand,
        reload_on_logo_change: bool,
    ) -> Result<BrandedRender> {
        self.render_with_brand_action_on(client, message, loaded, reload_on_logo_change, None)
            .await
    }

    /// Like [`Self::render_with_brand_on`], turning one caller-built URL on
    /// its own line in the plain body into an HTML action button.
    pub async fn render_linked_with_brand_on(
        &self,
        client: &tokio_postgres::Client,
        message: &Message,
        loaded: &LoadedBrand,
        reload_on_logo_change: bool,
        action: Option<&str>,
    ) -> Result<BrandedRender> {
        self.render_with_brand_action_on(client, message, loaded, reload_on_logo_change, action)
            .await
    }

    async fn render_with_brand_action_on(
        &self,
        client: &tokio_postgres::Client,
        message: &Message,
        loaded: &LoadedBrand,
        reload_on_logo_change: bool,
        action: Option<&str>,
    ) -> Result<BrandedRender> {
        let from = self.sender(client).await;
        let limits = self.limits_on(client).await?;
        if self.settings.is_none() || message.html.is_some() {
            return Ok(BrandedRender::Ready(render(message, &from, limits)?));
        }
        let current = match self.brand.get() {
            Some(source) => source.current(client).await,
            None => PreparedBrand::default(),
        };
        let logo = match current.logo_key {
            None => None,
            Some(ref key) if loaded.logo_key.as_deref() == Some(key.as_str()) => {
                loaded.logo.clone()
            }
            Some(_) if reload_on_logo_change => return Ok(BrandedRender::ReloadLogo),
            Some(_) => None,
        };
        let brand = MailBrand {
            name: current.name,
            accent: current.accent,
            logo,
        };
        Ok(BrandedRender::Ready(branded::render(
            message, &from, limits, &brand, action,
        )?))
    }

    async fn prepare_message(
        &self,
        client: &tokio_postgres::Client,
        message: &Message,
    ) -> Result<(Limits, Option<PreparedBrand>)> {
        let limits = self.limits_on(client).await?;
        if self.settings.is_none() || message.html.is_some() {
            return Ok((limits, None));
        }
        let brand = match self.brand.get() {
            Some(source) => source.current(client).await,
            None => PreparedBrand::default(),
        };
        Ok((limits, Some(brand)))
    }

    async fn render_message(
        message: &Message,
        from: &Address,
        limits: Limits,
        brand: Option<PreparedBrand>,
        action: Option<&str>,
    ) -> Result<Rendered> {
        match brand {
            Some(brand) => branded::render(message, from, limits, &brand.finish().await, action),
            None => render(message, from, limits),
        }
    }

    /// The installation sender: the configured address under the adopter's
    /// display name when one is set, else under the configured name. A name
    /// that cannot be read or does not fit a header keeps the configured one,
    /// so branding never stops mail.
    async fn sender(&self, client: &tokio_postgres::Client) -> Address {
        let Some(settings) = &self.settings else {
            return self.sender.clone();
        };
        let name = async {
            let value = settings.get_global(client, INSTALLATION_NAME).await.ok()?;
            value.as_str().map(str::to_owned)
        };
        name.await
            .filter(|name| !name.trim().is_empty())
            .and_then(|name| Address::new(Some(&name), &self.sender.email).ok())
            .unwrap_or_else(|| self.sender.clone())
    }
    /// The display name used for installation mail, without resolving or exposing its address.
    pub async fn installation_sender_name(
        &self,
        client: &tokio_postgres::Client,
    ) -> Option<String> {
        self.sender(client).await.name
    }

    /// Renders and sends `message`. The settings reads share the caller's
    /// unit of work; its connection goes back to the pool before the relay
    /// is called, which can take seconds (ADR 38).
    pub async fn deliver(&self, db: &mut Db, message: &Message) -> Result<Sent> {
        let rendered = self.render(db, message).await?;
        self.deliver_rendered(db, rendered).await
    }

    pub async fn deliver_unbranded(&self, db: &mut Db, message: &Message) -> Result<Sent> {
        let from = Address::new(None, &self.sender.email)?;
        let rendered = render(message, &from, self.limits(db).await?)?;
        self.deliver_rendered(db, rendered).await
    }
    /// Sends a workspace's own mail: when the message names no sender, From
    /// carries that workspace's `mail.sender_name` at the installation
    /// address. `tenant` is one the caller proved from its own record or
    /// session. A blank name, and a standalone mailer, use the installation
    /// sender (the adopter's display name when one is set); a settings read
    /// failure refuses delivery, as for limits.
    pub async fn deliver_for(&self, db: &mut Db, tenant: i64, message: &Message) -> Result<Sent> {
        self.deliver_workspace(db, tenant, message, None).await
    }

    /// Like [Self::deliver_for], also allowing the HTML layout to turn one
    /// caller-built URL on its own line into an action. Supply only a link
    /// constructed by the owner. Prose and facts never become markup.
    pub async fn deliver_linked_for(
        &self,
        db: &mut Db,
        tenant: i64,
        message: &Message,
        action: Option<&str>,
    ) -> Result<Sent> {
        self.deliver_workspace(db, tenant, message, action).await
    }

    async fn deliver_workspace(
        &self,
        db: &mut Db,
        tenant: i64,
        message: &Message,
        action: Option<&str>,
    ) -> Result<Sent> {
        let Some(settings) = &self.settings else {
            return self.deliver(db, message).await;
        };
        let (from, limits, brand) = {
            let client = db
                .get()
                .await
                .map_err(|_| Error::Config("mail settings unavailable".into()))?;
            let from = if let Some(from) = &message.from {
                from.clone()
            } else if let Some(from) = self.tenant_sender(client, settings, tenant).await? {
                from
            } else {
                self.sender(client).await
            };
            let (limits, brand) = self.prepare_message(client, message).await?;
            (from, limits, brand)
        };
        db.release();
        let rendered = Self::render_message(message, &from, limits, brand, action).await?;
        self.deliver_rendered(db, rendered).await
    }

    async fn tenant_sender(
        &self,
        client: &tokio_postgres::Client,
        settings: &Settings,
        tenant: i64,
    ) -> Result<Option<Address>> {
        let unavailable = || Error::Config("the mail sender name is unavailable".into());
        let name = {
            settings
                .get_tenant(client, tenant, SENDER_NAME)
                .await
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or_else(unavailable)?
        };
        (!name.trim().is_empty())
            .then(|| Address::new(Some(&name), &self.sender.email))
            .transpose()
    }
    /// Send a trusted renderer's output without rebuilding headers or MIME.
    /// Taking ownership returns the exact wire allocation in `Sent`.
    pub async fn deliver_rendered(&self, db: &mut Db, rendered: Rendered) -> Result<Sent> {
        let limits = self.limits(db).await?;
        if rendered.bytes.len() > limits.max_message_bytes
            || rendered.envelope.recipients.len() > limits.max_recipients
        {
            return Err(Error::Invalid);
        }
        rendered.envelope.smtp()?;
        self.ready(db).await?;
        // The relay can take seconds: no connection waits on it.
        db.release();
        self.transport
            .send_raw(&rendered.envelope, &rendered.bytes)
            .await?;
        Ok(Sent {
            message_id: rendered.message_id,
            bytes: rendered.bytes,
        })
    }
    /// SMTP when `MAIL_HOST` is set, with every other `MAIL_*` variable then
    /// required; the dev mailbox otherwise. A half-configured relay fails boot
    /// rather than silently falling back to files; an unset one boots, and
    /// [`Mailer::ready`] refuses to send unless the instance is development.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let value = |name: &str| get(name).filter(|value| !value.trim().is_empty());
        let required =
            |name: &str| value(name).ok_or_else(|| Error::Config(format!("{name} must be set")));
        if value("MAIL_HOST").is_none() {
            let sender = Address::new(
                Some(&value("MAIL_FROM_NAME").unwrap_or_else(|| "Bilibi".into())),
                &value("MAIL_FROM_ADDRESS").unwrap_or_else(|| "noreply@bilibi.localhost".into()),
            )?;
            let dir = value("BILIBI_MAIL_DIR").unwrap_or_else(|| ".local/mailbox".into());
            return Ok(Self::new(
                sender,
                Arc::new(Mailbox::new(dir.into(), 100)),
                Limits::default(),
            ));
        }
        let sender = Address::new(
            Some(&required("MAIL_FROM_NAME")?),
            &required("MAIL_FROM_ADDRESS")?,
        )?;
        let port = required("MAIL_PORT")?
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                Error::Config("MAIL_PORT must be an integer between 1 and 65535".into())
            })?;
        let tls = match required("MAIL_TLS_MODE")?.as_str() {
            "starttls" => Tls::StartTls,
            "implicit_tls" => Tls::Implicit,
            _ => {
                return Err(Error::Config(
                    "MAIL_TLS_MODE must be either starttls or implicit_tls".into(),
                ))
            }
        };
        let smtp = Smtp::new(SmtpConfig {
            host: required("MAIL_HOST")?,
            port,
            username: required("MAIL_USERNAME")?,
            password: required("MAIL_PASSWORD")?,
            tls,
        })?;
        Ok(Self::new(sender, Arc::new(smtp), Limits::default()))
    }
}

inventory::submit! {
    Module {
        id: "base/mail", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/settings", "base/ui"], migrations: &[],
        services: &[Service { id: REPORTS, factory: |_| Ok(Arc::new(DeliveryReports::from_inventory())) }, Service { id: SERVICE, factory: |services| {
            let mut mailer = Mailer::from_env().map_err(|error| bilibi_module_registry::RegistryError::Service(error.to_string()))?;
            mailer.settings = Some(services.get("base/settings.store")?);
            eprintln!("mail: {}", mailer.describe());
            Ok(Arc::new(mailer))
        }}],
    }
}

inventory::submit! { bilibi_module_registry::Consumer::new::<Observer>(OBSERVERS, "base/mail", delivery::validate) }
