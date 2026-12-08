//! The vendor-neutral bot check a public form can ask for. The host owns the
//! port. One Extension provides it. A form opts in with `Checks::challenge`
//! and the tenant setting turns it on: while either is off, or no Extension is
//! installed, a form renders and accepts exactly as it does without this port.
//! A Domain calls [`Public::challenge`] and never names a vendor. The host
//! calls [`Public::verify_challenge`] with the posted token.
use crate::{Public, PublicScope};
use bilibi_database::{Db, Result};
use bilibi_module_registry::{
    Consumer, Contribution, Entry, Layer, Module, Provenance, RegistryError,
    Result as RegistryResult, Services,
};
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, TenantAdmin, ValueType, DEFINITIONS, TENANT_ADMIN,
};
use bilibi_ui::Html;
use serde_json::json;
use std::{future::Future, pin::Pin, sync::Arc};

/// What an Extension contributes to [`PUBLIC_CHALLENGES`]: one service and the
/// HTTPS origins its page embed loads. At most one contribution in a
/// composition. The service resolves to [`ChallengeService`].
pub const PUBLIC_CHALLENGES: &str = "base/public.challenges";
/// Tenant setting. Off by default, so a public form is unchanged until the
/// tenant turns it on.
pub const CHALLENGE: &str = "public.challenge";
/// The posted name of the token. The embed writes it; the host reads it and
/// removes it before the owner sees the fields.
pub const CHALLENGE_FIELD: &str = "public[challenge]";
/// Origins one directive may name. A real provider names a handful.
const ORIGINS_MAX: usize = 8;
/// A posted token longer than this fails closed, without calling the provider.
const TOKEN_MAX: usize = 4_096;

pub type ChallengeFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// What the provider says about a posted token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Pass,
    Fail,
}

/// The Extension behind the port. `render` is the markup a page embeds.
/// `verify` is called with the posted token and returns pass or fail. Neither
/// call receives a sender address.
pub trait Challenge: Send + Sync {
    fn render<'a>(&'a self, db: &'a mut Db, scope: &'a PublicScope) -> ChallengeFuture<'a, Html>;
    fn verify<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a PublicScope,
        token: &'a str,
    ) -> ChallengeFuture<'a, Verdict>;
}

/// Registry service a [`ChallengeOffer`] names.
pub struct ChallengeService(pub Arc<dyn Challenge>);

/// One Extension's challenge: the service, and the origins the public page's
/// content-security policy must allow while the tenant asks for a check.
/// Each origin is a bare `https` address: no wildcard, path, user or other
/// scheme. At most [`ORIGINS_MAX`] per directive.
#[derive(Clone, Copy, Debug)]
pub struct ChallengeOffer {
    pub service: &'static str,
    pub script: &'static [&'static str],
    pub frame: &'static [&'static str],
    pub connect: &'static [&'static str],
    pub style: &'static [&'static str],
    pub img: &'static [&'static str],
}

#[derive(Clone)]
pub(crate) struct Bound {
    offer: &'static ChallengeOffer,
    service: Arc<ChallengeService>,
}

fn invalid(message: String) -> RegistryError {
    RegistryError::Contribution(message)
}
fn at(entry: &Entry) -> String {
    format!(
        "{} at {}:{}",
        entry.id, entry.provenance.source, entry.provenance.line
    )
}
fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}
/// A bare `https://host` or `https://host:port`. No wildcard, path or other scheme.
fn origin_ok(value: &str) -> bool {
    if value.len() > 300 || !value.is_ascii() {
        return false;
    }
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '\\', '@', '*', ' ', '\t']) {
        return false;
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    if let Some(port) = port {
        if port.parse::<u16>().ok().filter(|port| *port > 0).is_none() {
            return false;
        }
    }
    host_ok(host)
}
fn origins(entry: &Entry, values: &[&str]) -> RegistryResult<()> {
    if values.len() > ORIGINS_MAX || values.iter().any(|origin| !origin_ok(origin)) {
        return Err(invalid(format!(
            "challenge provider {} names an origin that is not a bare https address",
            at(entry)
        )));
    }
    Ok(())
}
fn validate_one(entry: &Entry) -> RegistryResult<()> {
    let offer = entry.get::<ChallengeOffer>()?;
    origins(entry, offer.script)?;
    origins(entry, offer.frame)?;
    origins(entry, offer.connect)?;
    origins(entry, offer.style)?;
    origins(entry, offer.img)?;
    if offer.service.is_empty() {
        return Err(invalid(format!(
            "challenge provider {} names no service",
            at(entry)
        )));
    }
    let modules: Vec<&'static Module> = inventory::iter::<Module>.into_iter().collect();
    let module = modules
        .iter()
        .find(|module| module.id == entry.provenance.module)
        .copied();
    let Some(module) = module else {
        return Err(invalid(format!(
            "challenge provider {} has no module",
            at(entry)
        )));
    };
    if module.layer != Layer::Extensions {
        return Err(invalid(format!(
            "challenge provider {} must be an Extension",
            at(entry)
        )));
    }
    let owner = modules
        .iter()
        .find(|module| {
            module
                .services
                .iter()
                .any(|service| service.id == offer.service)
        })
        .copied();
    let Some(owner) = owner else {
        return Err(invalid(format!(
            "challenge provider {} references unknown service {}",
            at(entry),
            offer.service
        )));
    };
    if owner.id != module.id && !module.dependencies.contains(&owner.id) {
        return Err(invalid(format!(
            "challenge provider {} references undeclared service dependency {}",
            at(entry),
            offer.service
        )));
    }
    Ok(())
}
fn validate(entries: &[Entry]) -> RegistryResult<()> {
    for entry in entries {
        validate_one(entry)?;
    }
    if entries.len() > 1 {
        return Err(invalid(
            "the public site accepts one challenge provider".into(),
        ));
    }
    Ok(())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/public",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! { Consumer::new::<ChallengeOffer>(PUBLIC_CHALLENGES, "base/public", validate) }
inventory::submit! { Contribution::new(DEFINITIONS, CHALLENGE, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Boolean, scopes: &[ScopeKind::Tenant], default: || json!(false), nullable: false, encrypted: false,
    minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Public site", label: "\"I\'m not a bot\" on public forms",
        help: "When on, public forms built to offer a bot check ask the visitor to complete the check provided by the installed extension, and a submission without a passing check is sent back to the form. Other forms, and every form while no such extension is installed, are unchanged.",
        capability: None, reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(TENANT_ADMIN, CHALLENGE, provenance!(), &TenantAdmin) }

fn directive(name: &str, base: &[&str], extra: &[&str]) -> String {
    let mut parts = Vec::with_capacity(1 + base.len() + extra.len());
    parts.push(name);
    parts.extend_from_slice(base);
    parts.extend_from_slice(extra);
    parts.join(" ")
}
/// The public page's policy while the tenant asks for a check: the host's
/// usual sources, plus the provider's origins. Frames are named only when the
/// provider loads one, so a provider that loads none leaves frames on
/// `default-src`.
pub(crate) fn policy(offer: &ChallengeOffer) -> String {
    let mut directives = vec![
        directive("default-src", &["'self'"], &[]),
        directive("script-src", &["'self'"], offer.script),
        directive("style-src", &["'self'"], offer.style),
        directive("img-src", &["'self'", "data:"], offer.img),
        directive("font-src", &["'self'"], &[]),
        directive("connect-src", &["'self'"], offer.connect),
    ];
    if !offer.frame.is_empty() {
        directives.push(directive("frame-src", &["'self'"], offer.frame));
    }
    directives.push(directive("frame-ancestors", &["'none'"], &[]));
    directives.push(directive("form-action", &["'self'"], &[]));
    directives.push(directive("base-uri", &["'none'"], &[]));
    directives.join("; ")
}

impl Public {
    /// Bind the contributed provider, if there is one. Boot has already
    /// refused a second one, a provider that is not an Extension, and an
    /// origin that is not a bare https address.
    pub fn adopt_challenge(&self, services: &Services) -> Result<()> {
        let entries = services
            .catalog()?
            .entries::<ChallengeOffer>(PUBLIC_CHALLENGES)?;
        let bound = match entries {
            [] => None,
            [entry] => {
                let offer = entry.get::<ChallengeOffer>()?;
                Some(Bound {
                    offer,
                    service: services.get(offer.service)?,
                })
            }
            _ => {
                return Err(invalid("the public site accepts one challenge provider".into()).into())
            }
        };
        *self
            .challenge
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = bound;
        Ok(())
    }

    async fn challenge_on(&self, db: &Db, scope: &PublicScope) -> Result<bool> {
        let client = db.get().await?;
        Ok(self
            .settings
            .get_tenant(&**client, scope.tenant(), CHALLENGE)
            .await?
            .as_bool()
            == Some(true))
    }

    /// Whether this tenant's tokens go to a provider.
    pub(crate) async fn challenge_active(&self, db: &Db, scope: &PublicScope) -> Result<bool> {
        Ok(self.provider().is_some() && self.challenge_on(db, scope).await?)
    }

    fn provider(&self) -> Option<Arc<ChallengeService>> {
        self.challenge
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|bound| bound.service.clone())
    }

    /// What the page embeds when this tenant asks for a challenge. `None`
    /// while the setting is off or no Extension is installed, so the form is
    /// unchanged.
    pub async fn challenge(&self, db: &mut Db, scope: &PublicScope) -> Result<Option<Html>> {
        let Some(provider) = self.provider() else {
            return Ok(None);
        };
        if !self.challenge_on(db, scope).await? {
            return Ok(None);
        }
        Ok(Some(provider.0.render(db, scope).await?))
    }

    /// Pass or fail for the posted token. While the setting is off or no
    /// Extension is installed this is [`Verdict::Pass`] and no provider is
    /// called. Otherwise an empty or oversized token fails closed. The owner
    /// of an action does not call this: [`Public::submit`] does, for an
    /// action with `Checks::challenge`, before the owner runs.
    pub async fn verify_challenge(
        &self,
        db: &mut Db,
        scope: &PublicScope,
        token: &str,
    ) -> Result<Verdict> {
        let Some(provider) = self.provider() else {
            return Ok(Verdict::Pass);
        };
        if !self.challenge_on(db, scope).await? {
            return Ok(Verdict::Pass);
        }
        if token.is_empty() || token.len() > TOKEN_MAX {
            return Ok(Verdict::Fail);
        }
        provider.0.verify(db, scope, token).await
    }

    /// The content-security policy a page that embeds the challenge needs
    /// while this tenant asks for one and a provider is bound. `None` leaves
    /// the host's usual policy in place. The host asks only for the page at
    /// the path of an action with `Checks::challenge`.
    pub async fn content_policy(&self, db: &Db, scope: &PublicScope) -> Result<Option<String>> {
        let offer = self
            .challenge
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|bound| bound.offer);
        let Some(offer) = offer else {
            return Ok(None);
        };
        if !self.challenge_on(db, scope).await? {
            return Ok(None);
        }
        Ok(Some(policy(offer)))
    }
}
