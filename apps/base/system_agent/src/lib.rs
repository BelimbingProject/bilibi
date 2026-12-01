//! Operation contracts and `/system/*` page wiring for `base/system`.
//! `base/system` sits below `base/agent_api`, so this module sits above both
//! and connects `/system/localization`, `/system/instance`, and
//! `/system/installation` to `PageContracts`.
mod reads;
mod schemas;
mod writes;

use bilibi_agent_api::{
    page::{Call, PageContracts},
    Channels, Definitions, Guide, Handler, Operation, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error};
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES,
    },
    Catalog, Contribution, Layer, Module, Provenance, RegistryError, Service,
};
use bilibi_system::{
    Instances, SystemPages, SystemWrite, SystemWriter, DATABASE_TABLES_STEP_UP, INFO_VIEW,
    INSTALLATION_CHANGE, INSTALLATION_MODE_SET, INSTALLATION_VIEW, INSTANCE_MANAGE,
    INSTANCE_ROLE_CHANGE, INSTANCE_SAVE, LOCALE_SET, LOCALIZATION_MANAGE, MENU_VIEW,
    SERVICE as INSTANCES_SERVICE,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use serde_json::Value;
use std::sync::{Arc, OnceLock};

pub(crate) const ID: &str = "base/system_agent";
const PAGES: &str = "base/system_agent.pages";

pub const LOCALE_READ: &str = "base.system_agent.locale.read";
pub const INSTANCE_READ: &str = "base.system_agent.instance.read";
pub const INSTALLATION_MODE_READ: &str = "base.system_agent.installation_mode.read";

pub(crate) struct Bound {
    pub locales: Arc<Locales>,
    pub instances: Arc<Instances>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: ID,
            source: file!(),
            line: line!(),
        }
    };
}

struct PageWriter(Arc<PageContracts>);
impl SystemWriter for PageWriter {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> SystemWrite<'a> {
        Box::pin(async move {
            let call = Call {
                scope,
                credential,
                service: PAGES,
                event,
                contract,
            };
            self.0
                .submit(db, &call, input)
                .await
                .map(|_| ())
                .map_err(reads::map_page_error)
        })
    }
}

inventory::submit! { Contribution::new(DEFINITIONS, ID, provenance!(), &Definitions {
    operations: &[
        Operation {
            key: LOCALE_READ,
            title: "Read installation locale",
            summary: "Inspect the effective installation locale, provenance, and supported locale codes.",
            keywords: &["locale", "language", "region", "localization", "system"],
            capability: SIGNED_IN,
            input: schemas::empty_schema,
            output: schemas::locale_read_output,
            handler: Handler::Read(&reads::Read::Locale),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: LOCALE_SET,
            title: "Save installation locale",
            summary: "Set the installation-wide locale for formatting and default language.",
            keywords: &["locale", "language", "region", "localization", "save"],
            capability: LOCALIZATION_MANAGE,
            input: schemas::locale_set_schema,
            output: schemas::locale_set_output,
            handler: Handler::SafeWrite(&writes::Write::Locale),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: INSTANCE_READ,
            title: "Read server instance settings",
            summary: "Inspect server role, display label, banner colour, and step-up enforcement (Core Administrator only).",
            keywords: &["instance", "role", "label", "colour", "banner", "environment"],
            capability: SIGNED_IN,
            input: schemas::empty_schema,
            output: schemas::instance_output,
            handler: Handler::Read(&reads::Read::Instance),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: INSTANCE_SAVE,
            title: "Save server instance settings",
            summary: "Update server role, label, or Dev/Staging banner colour, fenced by expected_role. Changing role requires a fresh base.system.instance.role.change 2FA code.",
            keywords: &["instance", "role", "label", "colour", "banner", "save"],
            capability: INSTANCE_MANAGE,
            input: schemas::instance_save_schema,
            output: schemas::instance_output,
            handler: Handler::SafeWrite(&writes::Write::Instance),
            channels: Channels::Every,
            step_up: &[INSTANCE_ROLE_CHANGE],
        },
        Operation {
            key: INSTALLATION_MODE_READ,
            title: "Read installation extension policy",
            summary: "Inspect whether the installation admits customer extensions ('shared' or 'isolated'), installation owner only.",
            keywords: &["installation", "policy", "mode", "shared", "isolated", "extensions"],
            capability: SIGNED_IN,
            input: schemas::empty_schema,
            output: schemas::installation_mode_output,
            handler: Handler::Read(&reads::Read::InstallationMode),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: INSTALLATION_MODE_SET,
            title: "Save installation extension policy",
            summary: "Switch installation policy between 'shared' and 'isolated' (installation owner only; requires a fresh base.system.installation.mode.change 2FA code).",
            keywords: &["installation", "policy", "mode", "shared", "isolated", "extensions"],
            capability: SIGNED_IN,
            input: schemas::installation_mode_set_schema,
            output: schemas::installation_mode_output,
            handler: Handler::SafeWrite(&writes::Write::InstallationMode),
            channels: Channels::Every,
            step_up: &[INSTALLATION_CHANGE],
        },
    ],
    guides: &[
        Guide {
            key: "base.system_agent.locale",
            title: "Installation language and region",
            summary: "Inspect supported locales and set the installation-wide locale.",
            keywords: &["locale", "language", "region", "localization"],
            capability: LOCALIZATION_MANAGE,
            body: "Call base.system_agent.locale.read to read the current effective installation locale and supported locale codes, then call base.system_agent.locale.set with a supported code to update the installation default.",
        },
        Guide {
            key: "base.system_agent.instance",
            title: "Server instance and installation policy",
            summary: "Read or update server instance role/label/colour and installation extension policy.",
            keywords: &["instance", "role", "label", "colour", "installation", "mode"],
            capability: INSTANCE_MANAGE,
            body: "Call base.system_agent.instance.read before base.system_agent.instance.save so expected_role matches the live server role. Changing the server role requires Core Administrator standing and a fresh base.system.instance.role.change 2FA confirmation via confirm_url. The installation owner can also read and change installation.mode ('shared' vs 'isolated') with base.system_agent.installation_mode.read and .set (always 2FA-protected via base.system.installation.mode.change).",
        },
    ],
}) }

macro_rules! page {
    ($operation:literal, $path:literal, $capability:expr) => {
        inventory::submit! { Contribution::new(ROUTES, concat!("base/system.", $operation), provenance!(), &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: $path,
            service: PAGES,
            operation: $operation,
            access: Access::OperatorCapability($capability),
            framed: true,
        }) }
    };
}
inventory::submit! { Contribution::new(ROUTES, "base/system.instance", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: "/system/instance",
    service: PAGES,
    operation: "instance",
    access: Access::OperatorCapability(INSTANCE_MANAGE),
    framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/system.installation", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: "/system/installation",
    service: PAGES,
    operation: "installation",
    access: Access::StepUp { operation: INSTALLATION_VIEW, inner: &Access::Owner },
    framed: true,
}) }
page!("info", "/system/info", INFO_VIEW);
page!("localization", "/system/localization", LOCALIZATION_MANAGE);
page!("inspector", "/system/menu-inspector", MENU_VIEW);

macro_rules! owner_page {
    ($operation:literal, $path:literal) => {
        inventory::submit! { Contribution::new(ROUTES, concat!("base/system.", $operation), provenance!(), &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: $path,
            service: PAGES,
            operation: $operation,
            access: Access::StepUp { operation: DATABASE_TABLES_STEP_UP, inner: &Access::Owner },
            framed: true,
        }) }
    };
}
owner_page!("tables", "/system/database-tables");
owner_page!("table", "/system/database-tables/{table}");

inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("save_locale", LOCALE_SET),
        ("save_instance", INSTANCE_SAVE),
        ("save_installation_mode", INSTALLATION_MODE_SET),
    ],
    pending: Pending::None,
}) }

inventory::submit! {
    Module {
        id: ID,
        layer: Layer::Base,
        dependencies: &[
            "base/agent_api",
            "base/authz",
            "base/database",
            "base/locale",
            "base/mail",
            "base/module_registry",
            "base/perf",
            "base/system",
            "base/tenancy",
            "base/ui",
        ],
        migrations: &[],
        services: &[Service {
            id: PAGES,
            factory: |services| {
                let modules = bilibi_module_registry::discover()?;
                let catalog = Catalog::discover(&modules)?;
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(
                    SystemPages::new(
                        services.get(INSTANCES_SERVICE)?,
                        services.get(bilibi_mail::SERVICE)?,
                        services.get("base/locale.locales")?,
                        services.get("base/perf.recorder")?,
                        &catalog,
                        &modules,
                        Arc::new(PageWriter(services.get(bilibi_agent_api::page::SERVICE)?)),
                    )?,
                ))))
            },
        }],
    }
}

inventory::submit! { bilibi_module_registry::Ready {
    module: ID,
    check: |services| BOUND
        .set(Bound {
            locales: services.get("base/locale.locales")?,
            instances: services.get(INSTANCES_SERVICE)?,
        })
        .map_err(|_| RegistryError::Service("duplicate system agent binding".into())),
} }
