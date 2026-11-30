//! The Staff role's boot rules (`Vocabulary::validate_references`): Staff
//! opens no page under Administration and stays inside Tenant Owner.
use crate::vocabulary::{invalid, Vocabulary, STAFF_ROLE};
use bilibi_module_registry::Result;

impl Vocabulary {
    /// Staff never opens a page under Administration: no Staff capability may
    /// be one an Administration menu item, the page it links or a page below
    /// that page's path asks for. Each module adds its own keys to Staff, so
    /// this is the one place that keeps the whole role out of Administration.
    pub(crate) fn validate_staff(
        &self,
        catalog: &bilibi_module_registry::Catalog,
        menu: &bilibi_menu::Menu,
    ) -> Result<()> {
        use bilibi_module_registry::contributions::{Access, Method, Route, ROUTES};
        let Some(staff) = self.roles.get(STAFF_ROLE) else {
            return Ok(());
        };
        if staff.definition.grant_all {
            return Err(invalid("the Staff role cannot grant everything"));
        }
        let keys = |access: Access| match access.base() {
            Access::Capability(key) | Access::OperatorCapability(key) => vec![key],
            Access::AnyOf(keys) => keys.to_vec(),
            _ => Vec::new(),
        };
        let mut pages: Vec<(&str, &str, Vec<&str>)> = Vec::new();
        for current in menu.items() {
            if !menu.under(current.item.id, bilibi_menu::ADMIN_ROOT) {
                continue;
            }
            pages.push((
                current.item.id,
                current.provenance.module,
                current.item.requirement.keys(),
            ));
            let Some(path) = current.item.route else {
                continue;
            };
            let path = path.split(['?', '#']).next().unwrap_or_default();
            for entry in catalog.entries::<Route>(ROUTES)? {
                let route = entry.get::<Route>()?;
                let below = route.path == path
                    || route
                        .path
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('/'));
                if below && route.method == Method::Get {
                    pages.push((entry.id, entry.provenance.module, keys(route.access)));
                }
            }
        }
        for (page, module, keys) in pages {
            if let Some(key) = keys.iter().find(|key| staff.capabilities.contains(*key)) {
                let source = staff
                    .sources
                    .iter()
                    .find(|source| {
                        self.capabilities
                            .get(key)
                            .is_some_and(|owned| owned.provenance.module == source.module)
                    })
                    .or(staff.sources.first());
                return Err(invalid(format!(
                    "the Staff role holds {key}, which opens {page} of {module} under Administration; remove it from Staff{}",
                    source
                        .map(|source| format!(" ({}:{})", source.source, source.line))
                        .unwrap_or_default()
                )));
            }
        }
        // Giving a role needs every permission it grants, so a Tenant Owner
        // can give Staff only while Tenant Owner holds all of it.
        if let Some(owner) = self.roles.get("tenant_owner") {
            if let Some(key) = staff
                .capabilities
                .iter()
                .find(|key| !owner.definition.grant_all && !owner.capabilities.contains(*key))
            {
                return Err(invalid(format!(
                    "the Staff role holds {key}, which Tenant Owner does not; add it to tenant_owner in the same contribution so a tenant owner can give Staff"
                )));
            }
        }
        Ok(())
    }
}
