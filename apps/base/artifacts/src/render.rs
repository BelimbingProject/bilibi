//! HTML printing: an owner supplies trusted HTML and Base prints it to a private
//! PDF through an isolated Chromium (`engine`). Two entry points:
//!
//! * `render_inline` prints the HTML in an offline browser.
//! * `render_view` has the browser fetch it from this app's single-use signed
//!   `/pdf/render/{token}` route, so the template renders under the same
//!   process, scope and live authority checks as everything else. Claims never
//!   leave this process: the token only names a waiting `render_view` call, and
//!   the route hands the browser whatever that call produces.
use crate::{
    engine, Artifacts, Error, Metadata, Operation, Owned, Owner, PdfArtifact, PdfOptions,
    Reference, Result,
};
use base64::Engine as _;
use bilibi_database::Db;
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_postgres::Client;

/// Mounted by the Web host; the token is the only credential it takes.
pub const RENDER_ROUTE: &str = "/pdf/render/{token}";
const PREFIX: &str = "/pdf/render/";
/// Headers the host must send with every response from the render route. The
/// policy lets a template carry only embedded styles, images and fonts.
pub const RENDER_HEADERS: [(&str, &str); 6] = [
    ("cache-control", "private, no-store"),
    ("x-content-type-options", "nosniff"),
    ("x-robots-tag", "noindex, nofollow"),
    ("referrer-policy", "no-referrer"),
    ("content-type", "text/html; charset=utf-8"),
    (
        "content-security-policy",
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    ),
];

/// Physical sizes available to a business print layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PdfPaper {
    #[default]
    A4,
    Letter,
    /// Custom page dimensions in millimetres (for labels or tickets).
    Custom {
        width_mm: u16,
        height_mm: u16,
    },
}

impl PdfPaper {
    pub const MIN_CUSTOM_MM: u16 = 20;
    pub const MAX_CUSTOM_MM: u16 = 1000;

    /// Checks whether custom dimensions fall within the supported millimetre bounds.
    pub fn is_valid(self) -> bool {
        match self {
            Self::A4 | Self::Letter => true,
            Self::Custom {
                width_mm,
                height_mm,
            } => {
                (Self::MIN_CUSTOM_MM..=Self::MAX_CUSTOM_MM).contains(&width_mm)
                    && (Self::MIN_CUSTOM_MM..=Self::MAX_CUSTOM_MM).contains(&height_mm)
            }
        }
    }

    /// Validates this paper choice before handing it to Chromium.
    pub fn validate(self) -> Result<()> {
        if self.is_valid() {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }

    fn paper_size(self) -> Result<engine::PaperSize> {
        self.validate()?;
        Ok(match self {
            Self::A4 => engine::PaperSize::Named("A4".to_owned()),
            Self::Letter => engine::PaperSize::Named("Letter".to_owned()),
            Self::Custom {
                width_mm,
                height_mm,
            } => engine::PaperSize::Custom {
                width_mm,
                height_mm,
            },
        })
    }
}

/// Complete HTML and its physical paper size, prepared by a trusted server-side renderer.
pub struct InlineDocument {
    html: String,
    paper: PdfPaper,
}
pub struct PreparedInlineDocument {
    config: engine::Config,
    html: String,
}

impl InlineDocument {
    pub fn new(html: String, paper: PdfPaper) -> Self {
        Self { html, paper }
    }

    pub fn paper(&self) -> PdfPaper {
        self.paper
    }

    pub fn html(&self) -> &str {
        &self.html
    }
}

pub type HtmlFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;
/// Implement on an owner that prints HTML. Base authorizes `Create` before
/// every call to `render_html`, which selects only the data this scope's actor
/// may see and returns a complete document: styles, images and fonts must be
/// embedded (`data:` URLs), because scripts and every other resource are
/// blocked. Never print arbitrary user-supplied HTML or URLs, and never log it.
pub trait HtmlOwner: Owner {
    /// `client` is the caller's connection or transaction (ADR 38), for the
    /// owner's own records.
    fn render_html<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        company: OrganisationId,
        reference: &'a Reference,
        data: &'a Value,
    ) -> HtmlFuture<'a>;
}

/// What the waiting `render_view` call tells the route to answer.
pub(crate) enum Reply {
    Html(String),
    Refused,
    Failed,
}
/// The route's answer: `Page` is 200 with `RENDER_HEADERS`, `NotFound` is an
/// empty 404 (unknown, forged, expired, replayed or refused alike), `Failed` an
/// empty 500. Neither failure says why, and none echoes document contents.
pub enum Served {
    Page(String),
    NotFound,
    Failed,
}

struct Pending {
    expiry: Instant,
    wait: Duration,
    request: oneshot::Sender<oneshot::Sender<Reply>>,
}
/// Signed, random, single-use capabilities held only in this process. A fresh
/// HMAC key per boot means a token is checked before any claim is touched, and
/// removing the entry under the lock is what makes replay impossible.
pub(crate) struct Tokens {
    key: [u8; 32],
    pending: Mutex<HashMap<String, Pending>>,
}
type Mac256 = Hmac<Sha256>;
const URL_SAFE: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
impl Tokens {
    pub(crate) fn new() -> Result<Self> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| Error::PdfFailed)?;
        Ok(Self {
            key,
            pending: Mutex::new(HashMap::new()),
        })
    }
    fn mac(&self, id: &str) -> Mac256 {
        let mut mac = Mac256::new_from_slice(&self.key).expect("HMAC accepts any key length");
        mac.update(id.as_bytes());
        mac
    }
    fn locked(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn issue(&self, ttl: Duration, wait: Duration, limit: usize) -> Result<Issued<'_>> {
        let mut raw = [0u8; 24];
        getrandom::fill(&mut raw).map_err(|_| Error::PdfFailed)?;
        let id = URL_SAFE.encode(raw);
        let token = format!(
            "{id}.{}",
            URL_SAFE.encode(self.mac(&id).finalize().into_bytes())
        );
        let (request, receiver) = oneshot::channel();
        let now = Instant::now();
        let mut pending = self.locked();
        pending.retain(|_, claim| claim.expiry > now && !claim.request.is_closed());
        if pending.len() >= limit {
            return Err(Error::RenderTokensFull);
        }
        pending.insert(
            token.clone(),
            Pending {
                expiry: now + ttl,
                wait,
                request,
            },
        );
        Ok(Issued {
            tokens: self,
            token,
            receiver,
        })
    }
    /// Verify the signature first, so a forged or altered token touches nothing.
    fn consume(&self, token: &str) -> Option<Pending> {
        let (id, signature) = token.split_once('.')?;
        if token.len() > 128 {
            return None;
        }
        let signature = URL_SAFE.decode(signature).ok()?;
        self.mac(id).verify_slice(&signature).ok()?;
        let claim = self.locked().remove(token)?;
        (claim.expiry > Instant::now()).then_some(claim)
    }
}
/// Removes its claim when the `render_view` call ends, however it ends.
struct Issued<'a> {
    tokens: &'a Tokens,
    token: String,
    receiver: oneshot::Receiver<oneshot::Sender<Reply>>,
}
impl Drop for Issued<'_> {
    fn drop(&mut self) {
        self.tokens.locked().remove(&self.token);
    }
}
struct Abort<T>(JoinHandle<T>);
impl<T> Drop for Abort<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Artifacts {
    /// Answer `GET /pdf/render/{token}`. Consumes the token before doing
    /// anything else; the waiting `render_view` call reauthorizes the live
    /// actor and runs the owner's template, so this takes no session, actor,
    /// template or data from the request.
    pub async fn serve_render(&self, token: &str) -> Served {
        let Some(claim) = self.tokens.consume(token) else {
            return Served::NotFound;
        };
        let (reply, answer) = oneshot::channel();
        if claim.request.send(reply).is_err() {
            return Served::NotFound;
        }
        match tokio::time::timeout(claim.wait, answer).await {
            Ok(Ok(Reply::Html(html))) => Served::Page(html),
            Ok(Ok(Reply::Failed)) => Served::Failed,
            _ => Served::NotFound,
        }
    }
    async fn pdf_config(&self, client: &Client, paper: Option<PdfPaper>) -> Result<engine::Config> {
        let get = |key: &'static str| async move {
            self.settings
                .get_global(client, key)
                .await
                .map_err(Error::from)
        };
        let paper = match paper {
            Some(paper) => paper.paper_size()?,
            None => engine::PaperSize::Named(
                get("pdf.paper.format")
                    .await?
                    .as_str()
                    .ok_or(Error::Policy)?
                    .to_owned(),
            ),
        };
        let seconds = get("pdf.render_timeout_seconds").await?.as_u64();
        let launch = get("pdf.launch_timeout_seconds").await?.as_u64();
        let max = get("artifacts.max_bytes").await?.as_u64();
        Ok(engine::Config {
            binary: get("pdf.chromium.binary")
                .await?
                .as_str()
                .ok_or(Error::PdfEngineUnavailable)?
                .to_owned(),
            paper,
            background: get("pdf.paper.print_background")
                .await?
                .as_bool()
                .unwrap_or(true),
            timeout: Duration::from_secs(
                seconds
                    .filter(|s| (1..=600).contains(s))
                    .ok_or(Error::Policy)?,
            ),
            launch_timeout: Duration::from_secs(
                launch
                    .filter(|s| (1..=600).contains(s))
                    .ok_or(Error::Policy)?,
            ),
            max_bytes: max.filter(|max| *max > 0).ok_or(Error::Policy)? as usize,
        })
    }
    /// Render an authorized inline document to PDF bytes without storing it.
    pub async fn print_document(&self, db: &mut Db, document: InlineDocument) -> Result<Vec<u8>> {
        let prepared = self
            .prepare_document(
                db.get().await.map_err(bilibi_database::Error::from)?,
                document,
            )
            .await?;
        db.release();
        Self::print_prepared(prepared).await
    }
    pub async fn prepare_document(
        &self,
        client: &Client,
        document: InlineDocument,
    ) -> Result<PreparedInlineDocument> {
        Ok(PreparedInlineDocument {
            config: self.pdf_config(client, Some(document.paper)).await?,
            html: document.html,
        })
    }
    pub async fn print_prepared(document: PreparedInlineDocument) -> Result<Vec<u8>> {
        print_html(&document.config, document.html).await
    }
}

impl<O: Owner> Owned<'_, O> {
    pub async fn prepare_inline_document(
        &self,
        client: &Client,
        reference: &Reference,
        document: InlineDocument,
        options: &PdfOptions,
    ) -> Result<PreparedInlineDocument> {
        options.validate()?;
        self.authorize(client, Operation::Create, Some(reference))
            .await?;
        self.store.prepare_document(client, document).await
    }
    /// Print a complete business layout through the same offline renderer as
    /// `render_inline`. The owner authorizes its source before building the
    /// document. Artifacts rechecks create authority before Chromium and publication.
    pub async fn render_inline_document(
        &self,
        db: &mut Db,
        reference: Reference,
        document: InlineDocument,
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        let prepared = self
            .prepare_inline_document(
                db.get().await.map_err(bilibi_database::Error::from)?,
                &reference,
                document,
                options,
            )
            .await?;
        db.release();
        let bytes = Artifacts::print_prepared(prepared).await?;
        self.persist_pdf(db, reference, &bytes, options).await
    }
}

async fn print_html(config: &engine::Config, html: String) -> Result<Vec<u8>> {
    if html.is_empty() || html.len() > config.max_bytes {
        return Err(Error::Invalid);
    }
    engine::print(config, engine::Source::Html(html)).await
}

impl<O: HtmlOwner> Owned<'_, O> {
    async fn html(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        reference: &Reference,
        data: &Value,
        max: usize,
    ) -> Result<String> {
        let html = self
            .owner
            .render_html(client, self.scope, self.company, reference, data)
            .await?;
        if html.is_empty() || html.len() > max {
            return Err(Error::Invalid);
        }
        Ok(html)
    }
    /// Authorize, print the owner's HTML in an offline browser and store the
    /// result as a private `application/pdf`. Needs no origin or HTTP endpoint.
    /// Same call rules as `put`; publication reauthorizes.
    pub async fn render_inline(
        &self,
        db: &mut Db,
        reference: Reference,
        data: &Value,
    ) -> Result<Metadata> {
        Ok(self
            .render_inline_with(db, reference, data, &PdfOptions::default())
            .await?
            .document)
    }
    /// `render_inline` with provenance versions and optional AES-256 protection.
    pub async fn render_inline_with(
        &self,
        db: &mut Db,
        reference: Reference,
        data: &Value,
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        let prepared = self
            .prepare_html(
                db.get().await.map_err(bilibi_database::Error::from)?,
                &reference,
                data,
                options,
            )
            .await?;
        db.release();
        let bytes = Artifacts::print_prepared(prepared).await?;
        self.persist_pdf(db, reference, &bytes, options).await
    }

    pub async fn prepare_html(
        &self,
        client: &Client,
        reference: &Reference,
        data: &Value,
        options: &PdfOptions,
    ) -> Result<PreparedInlineDocument> {
        options.validate()?;
        if !data.is_object() {
            return Err(Error::Invalid);
        }
        self.authorize(client, Operation::Create, Some(reference))
            .await?;
        let config = self.store.pdf_config(client, None).await?;
        let html = self
            .owner
            .render_html(client, self.scope, self.company, reference, data)
            .await?;
        Ok(PreparedInlineDocument { config, html })
    }
    /// Like `render_inline`, but the browser fetches the page from this app's
    /// single-use signed `/pdf/render/{token}` URL, which needs
    /// `pdf.render_origin` to reach this process (the issuing node). The route
    /// answers only once, only for this call, and the template runs after a
    /// fresh authorization of the live actor.
    pub async fn render_view(
        &self,
        db: &mut Db,
        reference: Reference,
        data: &Value,
    ) -> Result<Metadata> {
        Ok(self
            .render_view_with(db, reference, data, &PdfOptions::default())
            .await?
            .document)
    }
    /// `render_view` with provenance versions and optional AES-256 protection.
    pub async fn render_view_with(
        &self,
        db: &mut Db,
        reference: Reference,
        data: &Value,
        options: &PdfOptions,
    ) -> Result<PdfArtifact> {
        options.validate()?;
        if !data.is_object() {
            return Err(Error::Invalid);
        }
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.authorize(&**client, Operation::Create, Some(&reference))
            .await?;
        let config = self.store.pdf_config(client, None).await?;
        let setting = |key: &'static str| {
            let settings = &self.store.settings;
            let client = &**client;
            async move { settings.get_global(client, key).await.map_err(Error::from) }
        };
        let origin = setting("pdf.render_origin").await?;
        let origin = origin
            .as_str()
            .map(|o| o.trim_end_matches('/'))
            .unwrap_or_default();
        if origin.is_empty() {
            return Err(Error::RenderOrigin);
        }
        let ttl = setting("pdf.signed_url_ttl_seconds")
            .await?
            .as_u64()
            .ok_or(Error::Policy)?;
        let limit = setting("pdf.max_render_tokens")
            .await?
            .as_u64()
            .ok_or(Error::Policy)?;
        let mut issued =
            self.store
                .tokens
                .issue(Duration::from_secs(ttl), config.timeout, limit as usize)?;
        let url = format!("{origin}{PREFIX}{}", issued.token);
        let max = config.max_bytes;
        db.release();
        let mut printing = Abort(tokio::spawn(async move {
            engine::print(&config, engine::Source::Url(url)).await
        }));
        let mut served = false;
        let bytes = loop {
            tokio::select! {
                printed = &mut printing.0 => break printed.map_err(|_| Error::PdfFailed)??,
                request = &mut issued.receiver, if !served => {
                    served = true;
                    let Ok(reply) = request else { continue };
                    let client = db.get().await.map_err(bilibi_database::Error::from)?;
                    let answer = match self.authorize(&**client, Operation::Create, Some(&reference)).await {
                        Err(_) => Reply::Refused,
                        Ok(()) => match self.html(&**client, &reference, data, max).await {
                            Ok(html) => Reply::Html(html),
                            Err(_) => Reply::Failed,
                        },
                    };
                    db.release();
                    let _ = reply.send(answer);
                }
            }
        };
        drop(issued);
        self.persist_pdf(db, reference, &bytes, options).await
    }
}
