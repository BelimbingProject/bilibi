//! Portal menu visibility checks (issue #1709).
//!
//! A portal menu item can require a capability, but a part a tenant turned off
//! in its owner's own setting is not a capability. The owner contributes a
//! [`PortalMenuVisibility`] under [`PORTAL_MENU_VISIBILITY`] naming the menu
//! item and a [`PortalMenuCheck`] that answers, for the signed-in customer's
//! tenant, whether the item is shown. The host asks it while drawing the portal
//! menu and leaves out an item (with the items under it) whose check answers
//! `Ok(false)`.
//!
//! Hiding a menu item is presentation only: the owner's route still refuses a
//! part that is off (`Error::NotFound`), and the host draws that 404 inside the
//! portal layout.
use crate::GateFuture;
use bilibi_database::{Db, Result as DbResult};
use bilibi_menu::{Menu, PORTAL_ROOT};
use bilibi_module_registry::{
    Catalog, Consumer, Entry, RegistryError, Result as RegistryResult, Services,
};
use bilibi_tenancy::PortalScope;
use std::collections::BTreeSet;

/// Contribution consumer ID for portal menu visibility checks.
pub const PORTAL_MENU_VISIBILITY: &str = "core/portal.menu_visibility";

/// Answers whether one portal menu item is shown to the signed-in customer,
/// usually from its owner's own tenant setting read with `portal.scope()`.
///
/// Return `Ok(true)` to show the item and `Ok(false)` to leave it (and the
/// items under it) out of the portal menu. An error fails the page, as a
/// failed read anywhere else on it would.
pub trait PortalMenuCheck: Send + Sync {
    fn visible<'a>(
        &'a self,
        db: &'a Db,
        services: &'a Services,
        portal: &'a PortalScope,
    ) -> GateFuture<'a>;
}

/// One contributed visibility check for a portal menu item.
pub struct PortalMenuVisibility {
    /// The ID of a menu item under the portal menu root (`portal`), contributed
    /// by any module. One check per item.
    pub item: &'static str,
    /// Answers whether the item is shown.
    pub check: &'static dyn PortalMenuCheck,
}

/// A validated visibility check discovered from the module catalog.
#[derive(Clone, Copy)]
pub struct RegisteredPortalMenuCheck {
    pub id: &'static str,
    pub item: &'static str,
    pub check: &'static dyn PortalMenuCheck,
}

fn invalid(message: impl Into<String>) -> RegistryError {
    RegistryError::Contribution(message.into())
}

fn validate(entries: &[Entry]) -> RegistryResult<()> {
    let mut items = BTreeSet::new();
    for entry in entries {
        let visibility = entry.get::<PortalMenuVisibility>()?;
        let at = format!(
            "{} at {}:{}",
            entry.id, entry.provenance.source, entry.provenance.line
        );
        if visibility.item.trim().is_empty() || visibility.item == PORTAL_ROOT {
            return Err(invalid(format!(
                "portal menu visibility {at} must name a menu item under {PORTAL_ROOT}"
            )));
        }
        if !items.insert(visibility.item) {
            return Err(invalid(format!(
                "duplicate portal menu visibility for item {} at {at}",
                visibility.item
            )));
        }
    }
    Ok(())
}

inventory::submit! {
    Consumer::new::<PortalMenuVisibility>(PORTAL_MENU_VISIBILITY, "core/portal", validate)
}

/// Discovers every visibility check in `catalog`, ordered by contribution ID,
/// and refuses one whose item is not in the portal menu.
pub fn portal_menu_checks(catalog: &Catalog) -> RegistryResult<Vec<RegisteredPortalMenuCheck>> {
    let menu = Menu::from_catalog(catalog)?;
    let mut checks = Vec::new();
    for entry in catalog.entries::<PortalMenuVisibility>(PORTAL_MENU_VISIBILITY)? {
        let visibility = entry.get::<PortalMenuVisibility>()?;
        if menu.fetch(visibility.item).is_none() || !menu.in_portal(visibility.item) {
            return Err(invalid(format!(
                "portal menu visibility {} names {}, which is not a menu item under {PORTAL_ROOT}",
                entry.id, visibility.item
            )));
        }
        checks.push(RegisteredPortalMenuCheck {
            id: entry.id,
            item: visibility.item,
            check: visibility.check,
        });
    }
    checks.sort_by_key(|check| check.id);
    Ok(checks)
}

/// The items of `shown` whose check answers that they are hidden for
/// `portal`. Only items in `shown` (the menu the customer's capabilities
/// already allow) are asked.
pub async fn hidden_portal_items(
    checks: &[RegisteredPortalMenuCheck],
    db: &Db,
    services: &Services,
    portal: &PortalScope,
    shown: &BTreeSet<&str>,
) -> DbResult<BTreeSet<&'static str>> {
    let mut hidden = BTreeSet::new();
    for check in checks.iter().filter(|check| shown.contains(check.item)) {
        if !check.check.visible(db, services, portal).await? {
            hidden.insert(check.item);
        }
    }
    Ok(hidden)
}
