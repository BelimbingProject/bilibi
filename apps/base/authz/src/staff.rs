//! Reference and Staff-role boot rules (`Vocabulary::validate_references`):
//! every route/menu/setting capability reference exists with the right
//! audience, and Staff opens no page under Administration.
use crate::vocabulary::{invalid, Audience, Vocabulary, VocabularyContribution, STAFF_ROLE};
use bilibi_module_registry::{Consumer, Entry, Result};
use std::collections::BTreeSet;

pub const ORDINARY_JOBS: &str = "base/authz.ordinary_jobs";

/// Mark only the ordinary job definitions and extensions in the vocabulary
/// contribution with the same module and ID. One unmarked source protects the
/// whole job. This affects account maintenance only, never granting the role.
pub struct OrdinaryJobs(pub &'static [&'static str]);

inventory::submit! { Consumer::new::<OrdinaryJobs>(ORDINARY_JOBS, "base/authz", |entries| {
    entries.iter().try_for_each(|entry| entry.get::<OrdinaryJobs>().map(|_| ()))
}) }

impl Vocabulary {
    pub(crate) fn collect_ordinary_jobs(
        &mut self,
        entries: &[Entry],
        marks: &[Entry],
    ) -> Result<()> {
        let mut marked = BTreeSet::new();
        for mark in marks {
            let source = entries
                .iter()
                .find(|entry| {
                    entry.id == mark.id && entry.provenance.module == mark.provenance.module
                })
                .ok_or_else(|| {
                    invalid(format!(
                        "no matching vocabulary for ordinary jobs {}",
                        mark.id
                    ))
                })?;
            let roles = source.get::<VocabularyContribution>()?.roles;
            for &code in mark.get::<OrdinaryJobs>()?.0 {
                if !roles.iter().any(|role| role.code == code) || !marked.insert((mark.id, code)) {
                    return Err(invalid(format!(
                        "invalid or duplicate ordinary job {code} in {}",
                        mark.id
                    )));
                }
            }
        }
        // An extension alone never defines a role. Check every contribution,
        // including a second definition, regardless of catalogue order.
        let mut protected = BTreeSet::new();
        for entry in entries {
            for role in entry.get::<VocabularyContribution>()?.roles {
                if !marked.contains(&(entry.id, role.code)) {
                    protected.insert(role.code);
                }
            }
        }
        for (&code, role) in &self.roles {
            if !protected.contains(code)
                && code != STAFF_ROLE
                && !role.definition.grant_all
                && role
                    .capabilities
                    .iter()
                    .all(|key| self.capabilities[key].definition.audience == Audience::Tenant)
            {
                self.ordinary_jobs.insert(code);
            }
        }
        Ok(())
    }

    /// Validate capability references without importing their owners. A typo in
    /// navigation/route/settings metadata must fail at boot, not hide a page.
    pub fn validate_references(&self, catalog: &bilibi_module_registry::Catalog) -> Result<()> {
        use bilibi_module_registry::contributions::{
            Access, Download, Embed, Route, DOWNLOADS, EMBEDS, ROUTES,
        };
        let check = |key: &str| {
            if self.capabilities.contains_key(key) {
                Ok(())
            } else {
                Err(invalid(format!("undeclared capability reference {key}")))
            }
        };
        // A portal access names a portal capability and a staff access never
        // does (ADR 16), so a typo cannot open a portal page to staff or a
        // staff page to customers.
        let audience = |entry: &Entry, key: &str, portal: bool| {
            check(key)?;
            if (self.capabilities[key].definition.audience == Audience::Portal) == portal {
                Ok(())
            } else {
                Err(invalid(format!(
                    "{} at {}:{} names {key}, which is {} capability",
                    entry.id,
                    entry.provenance.source,
                    entry.provenance.line,
                    if portal { "not a portal" } else { "a portal" }
                )))
            }
        };
        let access = |entry: &Entry, value: Access| match value.base() {
            Access::Capability(key) | Access::OperatorCapability(key) => {
                audience(entry, key, false)
            }
            Access::AnyOf(keys) => keys.iter().try_for_each(|key| audience(entry, key, false)),
            Access::Portal(key) => audience(entry, key, true),
            _ => Ok(()),
        };
        for entry in catalog.entries::<Route>(ROUTES)? {
            access(entry, entry.get::<Route>()?.access)?;
        }
        for entry in catalog.entries::<Embed>(EMBEDS)? {
            access(entry, entry.get::<Embed>()?.access)?;
        }
        for entry in catalog.entries::<Download>(DOWNLOADS)? {
            access(entry, entry.get::<Download>()?.access)?;
        }
        let menu = bilibi_menu::Menu::from_catalog(catalog)?;
        for entry in catalog.entries::<bilibi_menu::MenuItem>(bilibi_menu::ITEMS)? {
            let item = entry.get::<bilibi_menu::MenuItem>()?;
            let portal = menu.in_portal(item.id);
            for key in item.requirement.keys() {
                audience(entry, key, portal)?;
            }
        }
        for entry in catalog.entries::<bilibi_settings::Setting>(bilibi_settings::DEFINITIONS)? {
            let setting = entry.get::<bilibi_settings::Setting>()?;
            if let Some(definition) = setting.definition() {
                if let Some(key) = definition
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.capability)
                {
                    check(key)?;
                }
            }
            if let Some(key) = setting.principal_read_capability() {
                check(key)?;
            }
            if let Some(key) = setting.manage_capability() {
                check(key)?;
                if self.capabilities[key].definition.audience != Audience::Tenant {
                    return Err(invalid(format!(
                        "{} at {}:{} delegates company setting management to {key}, which is not a tenant capability",
                        entry.id, entry.provenance.source, entry.provenance.line
                    )));
                }
            }
        }
        self.validate_staff(catalog, &menu)
    }

    /// Staff never opens a page under Administration: no Staff capability may
    /// be one an Administration menu item, the page it links, a page below
    /// that page's path or a setting's `manage_capability` asks for. Each
    /// module adds its own keys to Staff, so this keeps Staff out of Administration.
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
        let mut pages: Vec<(std::borrow::Cow<'_, str>, &str, Vec<&str>)> = Vec::new();
        for current in menu.items() {
            if !menu.under(current.item.id, bilibi_menu::ADMIN_ROOT) {
                continue;
            }
            pages.push((
                current.item.id.into(),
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
                    pages.push((entry.id.into(), entry.provenance.module, keys(route.access)));
                }
            }
        }
        // Any setting's `manage_capability` opens `/system/settings` under Administration.
        for entry in catalog.entries::<bilibi_settings::Setting>(bilibi_settings::DEFINITIONS)? {
            let setting = entry.get::<bilibi_settings::Setting>()?;
            if let Some(key) = setting.manage_capability() {
                pages.push((
                    format!("/system/settings (setting {})", entry.id).into(),
                    entry.provenance.module,
                    vec![key],
                ));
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
