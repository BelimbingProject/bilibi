//! Opt-in embedding and an external thank-you for one public page.
//!
//! A page with no [`PublicAllowance`] is never framed and its form stays on
//! this site. A page that contributes one names a service the host asks while
//! rendering and after an accepted submission. The service returns only https
//! origins; the host still ignores a redirect whose origin was not named.
use crate::{actions::Used, challenge::host_ok, link::Target, Public, PublicScope};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{Entry, RegistryError, Result as RegistryResult};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

/// `Contribution::new(PUBLIC_ALLOWANCES, id, provenance, &PublicAllowance { .. })`.
pub const PUBLIC_ALLOWANCES: &str = "base/public.allowances";
/// Origins one list may name: a page's allowance or a challenge directive.
pub(crate) const ORIGINS_MAX: usize = 8;
/// The longest origin accepted: the longest hostname, a scheme and a port.
const ORIGIN_MAX: usize = 300;

/// A public page that may be framed by origins it names, or whose accepted
/// submission may navigate to an https address it names. `path` is that
/// page's path. `service` resolves to [`AllowanceService`].
#[derive(Clone, Copy, Debug)]
pub struct PublicAllowance {
    pub path: &'static str,
    pub service: &'static str,
}

/// An https origin: `https://host` or `https://host:port`, a host of
/// letters, digits, `-` and `.`. No user, path, query, fragment, wildcard,
/// trailing slash or surrounding whitespace, and no port 0.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin(String);
impl Origin {
    /// `None` unless `raw` is exactly one https origin. This is the one rule
    /// for a bare origin, shared by a page's allowance and a challenge
    /// provider's directives.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > ORIGIN_MAX || !raw.is_ascii() {
            return None;
        }
        let rest = raw.strip_prefix("https://")?;
        if rest.is_empty() || rest.contains(['/', '?', '#', '\\', '@', '*', ' ', '\t']) {
            return None;
        }
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        };
        let port = match port {
            Some(port) => Some(port.parse::<u16>().ok().filter(|port| *port > 0)?),
            None => None,
        };
        let host = host.to_ascii_lowercase();
        if !host_ok(&host) {
            return None;
        }
        Some(Self(match port {
            Some(port) if port != 443 => format!("https://{host}:{port}"),
            _ => format!("https://{host}"),
        }))
    }
    /// The origin of a redirect the owner already parsed, or `None` when it
    /// is not https.
    pub fn of_target(target: &Target) -> Option<Self> {
        from_url(&url::Url::parse(target.as_str()).ok()?)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn from_url(url: &url::Url) -> Option<Origin> {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.port() == Some(0) {
        return None;
    }
    let host = url.host_str().filter(|host| host_ok(host))?;
    let origin = match url.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    };
    Some(Origin(origin))
}

/// What the host may put on this response. Empty lists are the safe default:
/// not framed, and the form stays on this site.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Framing {
    pub frame_ancestors: Vec<Origin>,
    pub form_actions: Vec<Origin>,
}
impl Framing {
    pub fn allows_embed(&self) -> bool {
        !self.frame_ancestors.is_empty()
    }
    pub fn allows_redirect(&self, target: &Target) -> bool {
        Origin::of_target(target).is_some_and(|origin| self.form_actions.contains(&origin))
    }
}

/// The request the host has already admitted. The service reads its own
/// record from `path` and returns only what that record stored.
pub struct AllowanceRequest<'a> {
    pub db: &'a mut bilibi_database::Db,
    pub scope: &'a PublicScope,
    pub path: &'a HashMap<String, String>,
}

pub type AllowanceFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// The owner of one page's allowance. `framing` is asked for the page and
/// again for a submission. `redirect` is asked only after a submission the
/// visitor may be thanked for (accepted, or caught as spam so it reads the
/// same). `None` keeps the visitor on this site.
pub trait Allow: Send + Sync {
    fn framing<'a>(&'a self, request: AllowanceRequest<'a>) -> AllowanceFuture<'a, Framing>;
    fn redirect<'a>(&'a self, request: AllowanceRequest<'a>)
        -> AllowanceFuture<'a, Option<Target>>;
}
/// Registry service type. Contribute its id in [`PublicAllowance::service`].
pub struct AllowanceService(pub Arc<dyn Allow>);

fn invalid(message: String) -> RegistryError {
    RegistryError::Contribution(message)
}
fn at(entry: &Entry) -> String {
    format!(
        "{} at {}:{}",
        entry.id, entry.provenance.source, entry.provenance.line
    )
}

fn validate(entries: &[Entry]) -> RegistryResult<()> {
    let mut paths = BTreeSet::new();
    for entry in entries {
        let allowance = entry.get::<PublicAllowance>()?;
        if !allowance.path.starts_with('/')
            || allowance.path.contains(['?', '#'])
            || allowance.service.is_empty()
        {
            return Err(invalid(format!(
                "public allowance {} needs its own page path and a service",
                at(entry)
            )));
        }
        if !paths.insert(allowance.path) {
            return Err(invalid(format!(
                "public allowance {} is a second allowance for {}",
                at(entry),
                allowance.path
            )));
        }
    }
    Ok(())
}

inventory::submit! { bilibi_module_registry::Consumer::new::<PublicAllowance>(PUBLIC_ALLOWANCES, "base/public", validate) }

/// Where the visitor goes after an action. `Stay` is a path on this site.
/// `Leave` is an https address the page's allowance named.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Destination {
    Stay(crate::Local),
    Leave(Target),
}
impl Destination {
    pub fn location(&self) -> &str {
        match self {
            Self::Stay(local) => local.as_str(),
            Self::Leave(target) => target.as_str(),
        }
    }
    /// The address off this site, which a receipt keeps for later copies.
    pub(crate) fn external(&self) -> Option<&str> {
        match self {
            Self::Stay(_) => None,
            Self::Leave(target) => Some(target.as_str()),
        }
    }
}

/// An error that is not an answer about the request, so the host logs it.
pub(crate) fn server_fault(error: &Error) -> bool {
    !matches!(
        error,
        Error::Invalid | Error::NotFound | Error::Forbidden | Error::Refused(_)
    )
}
fn log_failed(error: &Error) {
    if server_fault(error) {
        bilibi_module_registry::server_log!(Error, "public allowance failed: {error}");
    }
}

/// Replaces `frame-ancestors` and `form-action` on a policy the host already
/// built. Ancestors are the named origins, or `'none'` when none were named.
/// Form actions stay `'self'` plus each named origin.
pub fn policy_with_allowance(policy: &str, framing: &Framing) -> String {
    let ancestors = if framing.frame_ancestors.is_empty() {
        "'none'".to_owned()
    } else {
        framing
            .frame_ancestors
            .iter()
            .map(Origin::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut actions = vec!["'self'"];
    for origin in &framing.form_actions {
        actions.push(origin.as_str());
    }
    let mut parts: Vec<String> = policy
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter(|part| {
            let name = part.split_whitespace().next();
            name != Some("frame-ancestors") && name != Some("form-action")
        })
        .map(str::to_owned)
        .collect();
    parts.push(format!("frame-ancestors {ancestors}"));
    parts.push(format!("form-action {}", actions.join(" ")));
    parts.join("; ")
}

/// How long a repeat waits for the first copy's pending receipt to settle.
const PENDING_WAIT: Duration = Duration::from_secs(10);

impl Public {
    pub fn adopt_allowances(&self, services: &bilibi_module_registry::Services) -> Result<()> {
        let catalog = services.catalog()?;
        let pages = catalog.entries::<crate::PublicPage>(crate::PUBLIC_PAGES)?;
        let entries = catalog.entries::<PublicAllowance>(PUBLIC_ALLOWANCES)?;
        let mut bound = HashMap::new();
        for entry in entries {
            let allowance = entry.get::<PublicAllowance>()?;
            let page = pages.iter().any(|page| {
                page.get::<crate::PublicPage>()
                    .is_ok_and(|page| page.path == allowance.path)
            });
            if !page {
                return Err(RegistryError::Contribution(format!(
                    "public allowance {} is not a public page",
                    allowance.path
                ))
                .into());
            }
            let service: Arc<AllowanceService> = services.get(allowance.service)?;
            bound.insert(allowance.path.to_owned(), service);
        }
        *self
            .allowances
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = bound;
        Ok(())
    }

    fn allowance(&self, path: &str) -> Option<Arc<AllowanceService>> {
        self.allowances
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .cloned()
    }

    /// The framing for this page, or `None` when the page did not opt in. An
    /// owner that cannot answer names no origin, and at most [`ORIGINS_MAX`]
    /// of each list count.
    pub async fn page_framing(
        &self,
        db: &mut Db,
        scope: &PublicScope,
        path: &str,
        params: &HashMap<String, String>,
    ) -> Option<Framing> {
        let service = self.allowance(path)?;
        let request = AllowanceRequest {
            db,
            scope,
            path: params,
        };
        let mut framing = service.0.framing(request).await.unwrap_or_else(|error| {
            log_failed(&error);
            Framing::default()
        });
        framing.frame_ancestors.truncate(ORIGINS_MAX);
        framing.form_actions.truncate(ORIGINS_MAX);
        Some(framing)
    }

    /// The external thank-you when this page opted in, the address parses as
    /// https and its origin is one the page named. Anything else stays, and
    /// so does a failure: the submission is already taken.
    pub(crate) async fn leave_or(
        &self,
        db: &mut Db,
        scope: &PublicScope,
        path: &str,
        params: &HashMap<String, String>,
        stay: crate::Local,
    ) -> Destination {
        let (Some(framing), Some(service)) = (
            self.page_framing(db, scope, path, params).await,
            self.allowance(path),
        ) else {
            return Destination::Stay(stay);
        };
        let request = AllowanceRequest {
            db,
            scope,
            path: params,
        };
        match service.0.redirect(request).await {
            Ok(Some(target)) if framing.allows_redirect(&target) => Destination::Leave(target),
            Ok(_) => Destination::Stay(stay),
            Err(error) => {
                log_failed(&error);
                Destination::Stay(stay)
            }
        }
    }

    /// Where the first copy of a used ticket was sent, which its receipt
    /// keeps once it is no longer pending. A copy on a page with an allowance
    /// waits for that, holding no connection; one still pending after
    /// `PENDING_WAIT` stays.
    pub(crate) async fn first_answer(
        &self,
        db: &mut Db,
        ticket: &Used<'_>,
        path: &str,
        stay: crate::Local,
    ) -> Result<Destination> {
        let waits = self.allowance(path).is_some();
        let until = tokio::time::Instant::now() + PENDING_WAIT;
        loop {
            let row = db
                .get()
                .await?
                .query_one(
                    "SELECT outcome,redirect_to FROM public_receipts WHERE tenant_id=$1 AND action=$2 AND ticket_hash=$3",
                    &[&ticket.tenant, &ticket.action, &ticket.ticket_hash],
                )
                .await?;
            let pending = row.get::<_, &str>(0) == "pending";
            if !(waits && pending && tokio::time::Instant::now() < until) {
                let target = row.get::<_, Option<&str>>(1).and_then(Target::parse);
                return Ok(target.map_or(Destination::Stay(stay), Destination::Leave));
            }
            db.release();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
