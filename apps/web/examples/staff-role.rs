//! Running proof of the contributed Staff role (`bilibi_authz::STAFF_ROLE`):
//! the composed catalog boots, its Staff holds the named everyday keys and
//! none of the named withheld keys, Tenant Owner holds the role keys that
//! giving Staff needs, and boot refuses a Staff key that opens an
//! Administration page or that Tenant Owner lacks. Needs no
//! database; exits non-zero on any unexpected outcome.
//!
//!     cargo run -p bilibi-web --example staff-role
//!
//! Run it with Domains mounted to check their Staff keys too.
use bilibi_authz::{RoleDefinition, Vocabulary, VocabularyContribution, STAFF_ROLE, VOCABULARY};
use bilibi_module_registry::{contributions::Catalog, Consumer, Contribution, Provenance};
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
        roles: &[RoleDefinition::staff(&["admin.audit.log.view"])],
        system_principals: &[],
    },
);

/// The catalog the host boots with, plus `extra`, then the vocabulary's
/// reference checks, as `Vocabulary::from_inventory` runs them at boot.
fn boot(extra: Option<&'static Contribution>) -> bilibi_module_registry::Result<Vocabulary> {
    let modules = bilibi_web::modules()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.extend(extra);
    let catalog = Catalog::build(&modules, consumers, contributions)?;
    let vocabulary = Vocabulary::from_catalog(&catalog)?;
    vocabulary.validate_references(&catalog)?;
    Ok(vocabulary)
}

/// Keys Staff must not hold. Administration pages the documented menu
/// names, by the key each asks for: Users (`/users`), Roles
/// (`/authz/roles`), Suppressions. `admin.user.update` edits an account and
/// `admin.user.desk.manage` gives or takes a desk. `reports.manage` edits the
/// Reports settings. `core.activity.all.view` reads other people's private
/// activities (Core Activity's README: no contributed role holds it).
/// `admin.company.tenant-wide.manage` administers the organisation's other
/// companies, and the customer and vendor rights open those; somebody assigns
/// each (ADR 19). `admin.company.create` comes with the latter two, so nobody
/// adds a company they cannot finish, and `admin.company.delete` with neither.
const WITHHELD: &[&str] = &[
    "admin.user.list",
    "admin.user.update",
    "admin.user.desk.manage",
    "admin.authz.role.list",
    "core.consent.suppressions.view",
    "reports.manage",
    "core.activity.all.view",
    "admin.company.tenant-wide.manage",
    "admin.company.customer.manage",
    "admin.company.vendor.manage",
    "admin.company.create",
    "admin.company.delete",
];
/// Work outside Administration that Staff is for: reading and keeping the
/// shared business records, deleting included.
const EVERYDAY: &[&str] = &[
    "admin.company.list",
    "admin.person.retire",
    "core.consent.view",
    "products.view",
    "products.prices.manage",
    "teams.manage",
    "reports.share",
];
/// What a customer tenant's owner needs to give Staff: open Roles, read and
/// copy a role, and assign one (Authz's README, Tenant Owner).
const OWNER_GIVES: &[&str] = &[
    "admin.authz.role.list",
    "admin.authz.role.view",
    "admin.authz.role.create",
    "admin.authz.role.update",
];

/// Prints what the composed Staff holds, by contributing module, and checks
/// it and Tenant Owner against the lists above, which name keys from the
/// menu and the module READMEs rather than asking the boot check again.
fn report(vocabulary: &Vocabulary) -> bool {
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
    let held: Vec<_> = WITHHELD
        .iter()
        .filter(|key| staff.capabilities.contains(*key))
        .collect();
    let missing: Vec<_> = EVERYDAY
        .iter()
        .filter(|key| !staff.capabilities.contains(*key))
        .collect();
    println!("Withheld keys Staff holds: {held:?}; everyday keys Staff lacks: {missing:?}");
    let owner = &vocabulary.roles["tenant_owner"];
    let cannot: Vec<_> = OWNER_GIVES
        .iter()
        .filter(|key| !owner.capabilities.contains(*key))
        .collect();
    println!("Role keys Tenant Owner lacks: {cannot:?}");
    let desk_setup = vocabulary
        .capabilities
        .get("admin.user.desk.manage")
        .is_some_and(|cap| cap.definition.setup);
    let update_not_setup = vocabulary
        .capabilities
        .get("admin.user.update")
        .is_some_and(|cap| !cap.definition.setup);
    let desk_roles = owner.capabilities.contains("admin.user.desk.manage")
        && vocabulary.roles["user_editor"]
            .capabilities
            .contains("admin.user.desk.manage");
    println!(
        "Desk setup={desk_setup}, user.update non-setup={update_not_setup}, owner+editor hold desk={desk_roles}"
    );
    held.is_empty()
        && missing.is_empty()
        && cannot.is_empty()
        && desk_setup
        && update_not_setup
        && desk_roles
}

fn main() -> ExitCode {
    let mut ok = match boot(None) {
        Ok(vocabulary) => report(&vocabulary),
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
