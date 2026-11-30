//! Running proof of the contributed Staff role (`bilibi_authz::STAFF_ROLE`):
//! the composed catalog's Staff opens no page under Administration and
//! stays inside Tenant Owner, and boot refuses a contribution that breaks
//! either rule. Needs no database; exits non-zero on any unexpected outcome.
//!
//!     cargo run -p bilibi-web --example staff-role
//!
//! Run it with Domains mounted to check their Staff keys too.
use bilibi_authz::{RoleDefinition, Vocabulary, VocabularyContribution, STAFF_ROLE, VOCABULARY};
use bilibi_base::menu::{Menu, ADMIN_ROOT};
use bilibi_module_registry::{
    contributions::{Access, Catalog, Method, Route, ROUTES},
    Consumer, Contribution, Provenance,
};
use std::{collections::BTreeMap, process::ExitCode};

/// A module that puts a Roles key in Staff: Roles is under Administration.
static ADMIN_KEY: Contribution = Contribution::new(
    VOCABULARY,
    "staff-role.admin-key",
    Provenance {
        module: "base/authz",
        source: file!(),
        line: line!(),
    },
    &VocabularyContribution {
        domains: &[],
        verbs: &[],
        capabilities: &[],
        roles: &[RoleDefinition::staff(&["admin.authz.role.list"])],
        system_principals: &[],
    },
);
/// A module that puts in Staff a key Tenant Owner lacks: no tenant owner
/// could then give Staff.
static BEYOND_OWNER: Contribution = Contribution::new(
    VOCABULARY,
    "staff-role.beyond-owner",
    Provenance {
        module: "base/authz",
        source: file!(),
        line: line!(),
    },
    &VocabularyContribution {
        domains: &[],
        verbs: &[],
        capabilities: &[],
        roles: &[RoleDefinition::staff(&["grid.views.share"])],
        system_principals: &[],
    },
);

/// The catalog the host boots with, plus `extra`, then the vocabulary's
/// reference checks, as `Vocabulary::from_inventory` runs them at boot.
fn boot(
    extra: Option<&'static Contribution>,
) -> bilibi_module_registry::Result<(Vocabulary, Catalog)> {
    let modules = bilibi_web::modules()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.extend(extra);
    let catalog = Catalog::build(&modules, consumers, contributions)?;
    let vocabulary = Vocabulary::from_catalog(&catalog)?;
    vocabulary.validate_references(&catalog)?;
    Ok((vocabulary, catalog))
}

fn keys(access: Access) -> Vec<&'static str> {
    match access.base() {
        Access::Capability(key) | Access::OperatorCapability(key) => vec![key],
        Access::AnyOf(keys) => keys.to_vec(),
        _ => Vec::new(),
    }
}

/// What the composed Staff holds, by contributing module, and a recount of
/// the Administration pages its keys open, made here from the menu and the
/// routes rather than by the boot check.
fn report(vocabulary: &Vocabulary, catalog: &Catalog) -> bilibi_module_registry::Result<bool> {
    let staff = &vocabulary.roles[STAFF_ROLE];
    let mut by_module: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for key in &staff.capabilities {
        by_module
            .entry(vocabulary.capabilities[key].provenance.module)
            .or_default()
            .push(key);
    }
    println!("Staff holds {} capabilities:", staff.capabilities.len());
    for (module, keys) in &by_module {
        println!("  {module}: {}", keys.join(", "));
    }
    let menu = Menu::from_catalog(catalog)?;
    let routes: Vec<&Route> = catalog
        .entries::<Route>(ROUTES)?
        .iter()
        .map(|entry| entry.get::<Route>())
        .collect::<bilibi_module_registry::Result<_>>()?;
    let (mut pages, mut opened) = (0, Vec::new());
    for item in menu
        .items()
        .iter()
        .filter(|item| menu.under(item.item.id, ADMIN_ROOT))
    {
        let mut asks = item.item.requirement.keys();
        if let Some(path) = item
            .item
            .route
            .map(|path| path.split(['?', '#']).next().unwrap_or_default())
        {
            pages += 1;
            for route in routes.iter().filter(|route| {
                route.method == Method::Get
                    && (route.path == path
                        || route
                            .path
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('/')))
            }) {
                asks.extend(keys(route.access));
            }
        }
        opened.extend(
            asks.into_iter()
                .filter(|key| staff.capabilities.contains(key))
                .map(|key| format!("{} ({key})", item.item.id)),
        );
    }
    let owner = &vocabulary.roles["tenant_owner"];
    let beyond: Vec<_> = staff
        .capabilities
        .iter()
        .filter(|key| !owner.capabilities.contains(*key))
        .collect();
    println!("Administration pages checked: {pages}; opened by a Staff key: {opened:?}; Staff keys Tenant Owner lacks: {beyond:?}");
    Ok(opened.is_empty() && beyond.is_empty() && !staff.definition.grant_all)
}

fn main() -> ExitCode {
    let mut ok = match boot(None) {
        Ok((vocabulary, catalog)) => match report(&vocabulary, &catalog) {
            Ok(clean) => clean,
            Err(error) => {
                println!("UNEXPECTED catalog error: {error}");
                false
            }
        },
        Err(error) => {
            println!("UNEXPECTED refusal of the composed catalog: {error}");
            false
        }
    };
    for (label, extra, expected) in [
        (
            "a Staff key that opens Roles",
            &ADMIN_KEY,
            "under Administration",
        ),
        (
            "a Staff key Tenant Owner lacks",
            &BEYOND_OWNER,
            "Tenant Owner does not",
        ),
    ] {
        match boot(Some(extra)) {
            Err(error) if error.to_string().contains(expected) => {
                println!("{label}: refused ({error})")
            }
            Err(error) => {
                println!("UNEXPECTED refusal of {label}: {error}");
                ok = false;
            }
            Ok(_) => {
                println!("UNEXPECTEDLY accepted {label}");
                ok = false;
            }
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
