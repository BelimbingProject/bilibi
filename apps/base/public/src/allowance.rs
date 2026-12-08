//! Opt-in embedding and an external thank-you for one public page.
//!
//! A page with no [`PublicAllowance`] is never framed and its form stays on
//! this site. A page that contributes one names a service the host asks while
//! rendering and after an accepted submission. The service returns only https
//! origins; the host still ignores a redirect whose origin was not named.
use crate::{Public, PublicScope, link::Target};
use bilibi_database::Result;
use bilibi_module_registry::{Entry, RegistryError, Result as RegistryResult};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
};

/// `Contribution::new(PUBLIC_ALLOWANCES, id, provenance, &PublicAllowance { .. })`.
pub const PUBLIC_ALLOWANCES: &str = "base/public.allowances";
/// Origins one page may name. The same bound as a challenge provider's list.
pub const ORIGINS_MAX: usize = 8;

/// A public page that may be framed by origins it names, or whose accepted
/// submission may navigate to an https address it names. `path` is that
/// page's path. `service` resolves to [`AllowanceService`].
#[derive(Clone, Copy, Debug)]
pub struct PublicAllowance {
    pub path: &'static str,
    pub service: &'static str,
}

/// An https origin: `https://host` or `https://host:port`. No user, path,
/// query, fragment or wildcard.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin(String);
impl Origin {
    /// `None` unless `raw` is exactly one https origin.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.len() > 200
            || raw.contains('*')
            || raw.contains('\\')
            || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return None;
        }
        let url = url::Url::parse(raw).ok()?;
        if url.path() != "/" && !url.path().is_empty() {
            return None;
        }
        if url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        from_url(&url)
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
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url
            .host_str()
            .is_none_or(|host| host.is_empty() || host.contains('*'))
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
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
            if bound.insert(allowance.path.to_owned(), service).is_some() {
                return Err(RegistryError::Contribution(format!(
                    "duplicate public allowance {}",
                    allowance.path
                ))
                .into());
            }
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

    /// The framing for this page, or `None` when the page did not opt in.
    pub async fn page_framing(
        &self,
        db: &mut bilibi_database::Db,
        scope: &PublicScope,
        path: &str,
        params: &HashMap<String, String>,
    ) -> Result<Option<Framing>> {
        let Some(service) = self.allowance(path) else {
            return Ok(None);
        };
        Ok(Some(
            service
                .0
                .framing(AllowanceRequest {
                    db,
                    scope,
                    path: params,
                })
                .await?,
        ))
    }

    /// The external thank-you when this page opted in, the address parses as
    /// https and its origin is one the page named. Anything else stays.
    pub(crate) async fn leave_or(
        &self,
        db: &mut bilibi_database::Db,
        scope: &PublicScope,
        path: &str,
        params: &HashMap<String, String>,
        stay: crate::Local,
    ) -> Result<Destination> {
        let Some(service) = self.allowance(path) else {
            return Ok(Destination::Stay(stay));
        };
        let framing = service
            .0
            .framing(AllowanceRequest {
                db,
                scope,
                path: params,
            })
            .await?;
        let target = service
            .0
            .redirect(AllowanceRequest {
                db,
                scope,
                path: params,
            })
            .await?;
        Ok(match target {
            Some(target) if framing.allows_redirect(&target) => Destination::Leave(target),
            _ => Destination::Stay(stay),
        })
    }
}
