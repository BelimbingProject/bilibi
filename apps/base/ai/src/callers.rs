//! Approved Domain system principals that may call [`crate::Ai::generate`] and
//! [`crate::Ai::availability`] behind the tenant switch [`crate::DOMAIN_ENABLED`].
//!
//! Each caller is registered explicitly by its owning Domain module through
//! [`SYSTEM_CALLERS`]. No wildcard is accepted. At runtime, `base/ai` binds the
//! principal strictly to its declaring module and logs every call (allowed or
//! refused) in `base_ai_interactions` with the principal name.
use crate::{contributions::GATEWAY_PRINCIPAL, MODULE};
use bilibi_authz::{VocabularyContribution, VOCABULARY};
use bilibi_module_registry::{
    Catalog, Consumer, Contribution, Entry, Layer, Module, RegistryError, Result,
};
use std::collections::BTreeMap;

/// Consumer registry for approved Domain system principals calling `base/ai`.
///
/// Contribute `Contribution::new(SYSTEM_CALLERS, "<id>", provenance,
/// &SystemCaller { principal: "<name>" })` from the Domain module that owns the
/// principal.
pub const SYSTEM_CALLERS: &str = "base/ai.system_callers";

const WATCHERS_PRINCIPAL: &str = "watchers";

/// Declares one Domain system principal allowed to call [`crate::Ai::generate`]
/// on behalf of the contributing module while [`crate::ENABLED`] and the
/// tenant's [`crate::DOMAIN_ENABLED`] switch are both on.
///
/// Boot refuses wildcards, empty or malformed names, reserved Base principals,
/// non-Domain modules, principals not declared in `base/authz`'s vocabulary by
/// the same module, and duplicate registrations for the same principal.
#[derive(Clone, Copy, Debug)]
pub struct SystemCaller {
    pub principal: &'static str,
}

fn invalid(entry: &Entry, reason: &str) -> RegistryError {
    RegistryError::Contribution(format!(
        "AI system caller {} from {} at {}:{}: {reason}",
        entry.id, entry.provenance.module, entry.provenance.source, entry.provenance.line
    ))
}

/// An exact principal name: 1 to 64 ASCII lower-case letters, digits, `-` or
/// `_`, starting with a letter or digit. Wildcards (`*`, `?`) and spaces are
/// refused.
pub(crate) fn valid_principal(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn owns_principal(module: &str, principal: &str) -> bool {
    inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == VOCABULARY && entry.provenance.module == module)
        .any(|entry| {
            entry.get::<VocabularyContribution>().is_ok_and(|vocab| {
                vocab
                    .system_principals
                    .iter()
                    .any(|declared| declared.name == principal)
            })
        })
}

/// Validates a set of [`SystemCaller`] entries and returns the explicit
/// `principal -> owning_module` allow-list.
pub(crate) fn resolve_entries(entries: &[Entry]) -> Result<BTreeMap<&'static str, &'static str>> {
    let modules: Vec<&'static Module> = inventory::iter::<Module>.into_iter().collect();
    let mut allowed = BTreeMap::new();
    for entry in entries {
        let caller = entry.get::<SystemCaller>()?;
        if !valid_principal(caller.principal) {
            return Err(invalid(
                entry,
                "principal must be an exact lower-case name (letters, digits, - or _; no wildcards)",
            ));
        }
        if matches!(caller.principal, WATCHERS_PRINCIPAL | GATEWAY_PRINCIPAL) {
            return Err(invalid(entry, "principal is reserved by Base"));
        }
        let Some(module) = modules
            .iter()
            .find(|module| module.id == entry.provenance.module)
            .copied()
        else {
            return Err(invalid(entry, "contributing module is not registered"));
        };
        if module.layer != Layer::Domains {
            return Err(invalid(
                entry,
                "only Domain modules may register AI system callers",
            ));
        }
        if !owns_principal(entry.provenance.module, caller.principal) {
            return Err(invalid(
                entry,
                "principal must be declared in base/authz vocabulary by the contributing module",
            ));
        }
        if allowed
            .insert(caller.principal, entry.provenance.module)
            .is_some()
        {
            return Err(invalid(
                entry,
                "duplicate registration for this system principal",
            ));
        }
    }
    Ok(allowed)
}

fn validate(entries: &[Entry]) -> Result<()> {
    resolve_entries(entries).map(|_| ())
}

inventory::submit! { Consumer::new::<SystemCaller>(SYSTEM_CALLERS, MODULE, validate) }

pub(crate) fn from_catalog(catalog: &Catalog) -> Result<BTreeMap<&'static str, &'static str>> {
    resolve_entries(catalog.entries::<SystemCaller>(SYSTEM_CALLERS)?)
}
