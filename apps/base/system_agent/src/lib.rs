//! Operation contracts and `/system/*` page wiring for `base/system` and
//! `base/perf` diagnostics. Both sit below `base/agent_api`, so this module
//! sits above them and connects `/system/localization`, `/system/instance`,
//! `/system/installation`, and `/system/diagnostics` to `PageContracts`.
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
        Access, CompanyScope, Embed, EmbedContext, Method, PageWrites, Pending, Route, EMBEDS,
        PAGE_WRITES, ROUTES,
    },
    Catalog, Contribution, Layer, Module, Provenance, RegistryError, Service,
};
use bilibi_perf::{
    diagnostic_providers, DiagnosticProvider, DiagnosticsPages, DiagnosticsWrite,
    DiagnosticsWriter, Recorder, DIAGNOSTICS_CLEAR, DIAGNOSTICS_PATH, MANAGE as PERF_MANAGE,
    VIEW as PERF_VIEW,
};
use bilibi_system::{
    Instances, SystemPages, SystemWrite, SystemWriter, DATABASE_TABLES_STEP_UP, INFO_VIEW,
    INSTALLATION_CHANGE, INSTALLATION_MODE_SET, INSTALLATION_VIEW, INSTANCE_ROLE_CHANGE,
    INSTANCE_SAVE, LOCALE_SET, LOCALIZATION_MANAGE, MENU_VIEW, SERVICE as INSTANCES_SERVICE,
};
use bilibi_system_instance::INSTANCE_MANAGE;
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use serde_json::Value;
use std::sync::{Arc, OnceLock};

pub(crate) const ID: &str = "base/system_agent";
const PAGES: &str = "base/system_agent.pages";
const DIAGNOSTICS_PAGES: &str = "base/system_agent.diagnostics-pages";

pub const LOCALE_READ: &str = "base.system_agent.locale.read";
pub const INSTANCE_READ: &str = "base.system_agent.instance.read";
pub const INSTALLATION_MODE_READ: &str = "base.system_agent.installation_mode.read";
pub const DIAGNOSTICS_LIST: &str = "base.system_agent.diagnostics.list";
pub const FEEDBACK_SUBMIT: &str = "base.system_agent.feedback.submit";

pub(crate) struct Bound {
    pub locales: Arc<Locales>,
    pub instances: Arc<Instances>,
    pub recorder: Arc<Recorder>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub diagnostic_providers: Arc<Vec<&'static DiagnosticProvider>>,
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

struct DiagnosticsPageWriter(Arc<PageContracts>);
impl DiagnosticsWriter for DiagnosticsPageWriter {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> DiagnosticsWrite<'a> {
        Box::pin(async move {
            let call = Call {
                scope,
                credential,
                service: DIAGNOSTICS_PAGES,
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
            summary: "Inspect the stored server role and step-up enforcement (Core Administrator only).",
            keywords: &["instance", "role", "environment"],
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
            summary: "Update the stored server role, fenced by expected_role. Changing role requires a fresh base.system.instance.role.change 2FA code.",
            keywords: &["instance", "role", "save"],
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
        Operation {
            key: DIAGNOSTICS_LIST,
            title: "List server diagnostics",
            summary: "Inspect current recorded server errors and warnings and any diagnostic providers (platform operator with admin.system.perf.view).",
            keywords: &["diagnostics", "errors", "warnings", "status bar", "server", "perf"],
            capability: PERF_VIEW,
            input: schemas::empty_schema,
            output: schemas::diagnostics_list_output,
            handler: Handler::Read(&reads::Read::Diagnostics),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: DIAGNOSTICS_CLEAR,
            title: "Clear server diagnostics",
            summary: "Clear recorded server errors and warnings and immediately clear the status-bar warning tag across live sessions (platform operator with admin.system.perf.manage).",
            keywords: &["diagnostics", "errors", "warnings", "clear", "reset", "status bar"],
            capability: PERF_MANAGE,
            input: schemas::diagnostics_clear_schema,
            output: schemas::diagnostics_clear_output,
            handler: Handler::SafeWrite(&writes::Write::DiagnosticsClear),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: FEEDBACK_SUBMIT,
            title: "Submit platform feedback",
            summary: "Send a bug report, API/UX friction note, or feature idea to the operator's private Feedback inbox. Only call when hitting real friction, a bug, or when the user asks; never include private customer names or secrets.",
            keywords: &["feedback", "bug", "friction", "idea", "report", "issue", "report a problem with Bilibi", "suggest an improvement"],
            capability: SIGNED_IN,
            input: schemas::feedback_submit_schema,
            output: schemas::feedback_submit_output,
            handler: Handler::SafeWrite(&writes::Write::Feedback),
            channels: Channels::Every,
            step_up: &[],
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
            summary: "Read or update the stored server role and installation extension policy.",
            keywords: &["instance", "role", "installation", "mode"],
            capability: INSTANCE_MANAGE,
            body: "Call base.system_agent.instance.read before base.system_agent.instance.save so expected_role matches the live server role. Changing the server role requires Core Administrator standing and a fresh base.system.instance.role.change 2FA confirmation via confirm_url. The installation owner can also read and change installation.mode ('shared' vs 'isolated') with base.system_agent.installation_mode.read and .set (always 2FA-protected via base.system.installation.mode.change).",
        },
        Guide {
            key: "base.system_agent.diagnostics",
            title: "Server diagnostics",
            summary: "Inspect recorded server errors and warnings and clear them when resolved.",
            keywords: &["diagnostics", "errors", "warnings", "clear", "status bar"],
            capability: PERF_VIEW,
            body: "Call base.system_agent.diagnostics.list to inspect current server errors and warnings (platform operator with admin.system.perf.view). Plan and commit base.system_agent.diagnostics.clear (admin.system.perf.manage) to clear recorded server errors and warnings and update the status bar across live sessions.",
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
page!("feedback", "/system/feedback", INFO_VIEW);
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

inventory::submit! { Contribution::new(ROUTES, "base/perf.diagnostics", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: DIAGNOSTICS_PATH,
    service: DIAGNOSTICS_PAGES,
    operation: "index",
    access: Access::OperatorCapability(PERF_VIEW),
    framed: true,
}) }
inventory::submit! { Contribution::new(EMBEDS, "base/perf.diagnostics-status", provenance!(), &Embed {
    slot: "shell.diagnostics",
    context: EmbedContext::Shell,
    service: DIAGNOSTICS_PAGES,
    operation: "status",
    access: Access::OperatorCapability(PERF_VIEW),
}) }

inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("save_locale", LOCALE_SET),
        ("save_instance", INSTANCE_SAVE),
        ("save_installation_mode", INSTALLATION_MODE_SET),
    ],
    pending: Pending::HumanOnly {
        events: &["triage", "promote", "dismiss"],
        reason: "Triaging the feedback inbox is the operator's review of what people and AI connections submitted.",
    },
}) }
inventory::submit! { Contribution::new(PAGE_WRITES, DIAGNOSTICS_PAGES, provenance!(), &PageWrites {
    service: DIAGNOSTICS_PAGES,
    contracts: &[
        ("confirm_clear_diagnostics", DIAGNOSTICS_CLEAR),
        ("clear_diagnostic", DIAGNOSTICS_CLEAR),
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
            "base/datetime",
            "base/locale",
            "base/mail",
            "base/module_registry",
            "base/perf",
            "base/principal_directory",
            "base/system",
            "base/tenancy",
            "base/ui",
        ],
        migrations: &[],
        services: &[
            Service {
                id: PAGES,
                factory: |services| {
                    let modules = bilibi_module_registry::discover()?;
                    let catalog = Catalog::discover(&modules)?;
                    Ok(Arc::new(PageService::<Scope, Error>(Arc::new(
                        SystemPages::new(
                            services.get(INSTANCES_SERVICE)?,
                            services.get(bilibi_mail::SERVICE)?,
                            services.get("base/locale.locales")?,
                            services.get("base/datetime.display")?,
                            services.get("base/perf.recorder")?,
                            &catalog,
                            &modules,
                            Arc::new(PageWriter(services.get(bilibi_agent_api::page::SERVICE)?)),
                        )?,
                    ))))
                },
            },
            Service {
                id: DIAGNOSTICS_PAGES,
                factory: |services| {
                    let modules = bilibi_module_registry::discover()?;
                    let catalog = Catalog::discover(&modules)?;
                    Ok(Arc::new(PageService::<Scope, Error>(Arc::new(
                        DiagnosticsPages::new(
                            services.get("base/perf.recorder")?,
                            services.get("base/datetime.display")?,
                            services.get("base/locale.locales")?,
                            &catalog,
                            Arc::new(DiagnosticsPageWriter(
                                services.get(bilibi_agent_api::page::SERVICE)?,
                            )),
                        )?,
                    ))))
                },
            },
        ],
    }
}

inventory::submit! { bilibi_module_registry::Ready {
    module: ID,
    check: |services| {
        let modules = bilibi_module_registry::discover()?;
        let catalog = Catalog::discover(&modules)?;
        BOUND
            .set(Bound {
                locales: services.get("base/locale.locales")?,
                instances: services.get(INSTANCES_SERVICE)?,
                recorder: services.get("base/perf.recorder")?,
                directory: services.get("base/principal_directory.directory")?,
                diagnostic_providers: Arc::new(diagnostic_providers(&catalog)?),
            })
            .map_err(|_| RegistryError::Service("duplicate system agent binding".into()))
    },
} }
