//! The Audit screens: `/audit/actions` and the dashboard's Recent activity
//! panel. The evidence itself, its capture and its reads
//! stay in `base/audit`.
//!
//! These screens live beside that crate rather than in it because of a cycle
//! Cargo refuses: Authz records its grants through
//! Audit (`base/authz` depends on `base/audit`), and a screen needs Authz to
//! ask "may this person see this" and the Dashboard, which also asks Authz.
//! The screens are a module of their own that depends downward on both. The audit capability vocabulary belongs
//! with them for the same reason: contributing a capability needs Authz's types.
//!
//! `/audit/mutations` and the `record.history` embed (P13) live here too; the
//! diff a mutation renders is shared between them (`diff`).
mod actions;
mod activity;
mod diff;
mod exact;
mod extensions;
mod history;
mod integrity;
mod mutations;
mod names;
mod operations;
mod partitions;
mod period;
pub use partitions::{Partitions, REMOVE, RETENTION_DAYS, SERVICE as PARTITIONS_SERVICE};
mod present;
mod present_doors;
mod subjects;
mod withhold;

use bilibi_authz::{CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::Error;
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES},
    Contribution, Module, Provenance, Service,
};
use bilibi_queue::{HandlerBinding, HandlerService, Worker, HANDLERS, WORKERS};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use std::sync::Arc;

/// Opens the Audit screens and the dashboard feed.
pub use extensions::{HistoryKind, HISTORY_KINDS, HISTORY_KINDS_PER_RECORD};
pub use integrity::VERIFY_WORKER;

pub const LIST: &str = "admin.audit.log.list";
/// Retains and releases an action. The control is shown only to holders, and
/// the write asks again.
pub const MANAGE: &str = "admin.audit.log.manage";
pub const VIEW: &str = "admin.audit.log.view";

const MODULE: &str = "base/audit_views";
fn permission_label(code: Option<&str>) -> Option<&'static str> {
    match code {
        Some("review") => Some(bilibi_tenancy::AgentPermission::Review.saved_label()),
        Some("skip_review") => Some(bilibi_tenancy::AgentPermission::SkipReview.saved_label()),
        Some("full") => Some(bilibi_tenancy::AgentPermission::Full.saved_label()),
        _ => None,
    }
}
macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

// The `auditor` role holds all three and
// `system_viewer` may list and view. The roles exist in the Authz seed and
// extend by code; their names must match theirs.
inventory::submit! { Contribution::new(VOCABULARY, MODULE, provenance!(), &VocabularyContribution {
    domains: &[],
    verbs: &[],
    capabilities: &[CapabilityDefinition::tenant(LIST), CapabilityDefinition::tenant(MANAGE), CapabilityDefinition::tenant(VIEW), CapabilityDefinition::platform(REMOVE), CapabilityDefinition::platform(partitions::READ)],
    roles: &[
        RoleDefinition { code: "auditor", name: "Auditor", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[LIST, MANAGE, VIEW] },
        RoleDefinition { code: "system_viewer", name: "System Viewer", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[LIST, VIEW] },
    ],
    system_principals: &[],
}) }

bilibi_menu::contribute!(
    "base/audit_views",
    bilibi_menu::MenuItem::container("admin.audit", "Audit log")
        .icon("clipboard-document-list")
        .under("admin.security")
        .order(20)
);
bilibi_menu::contribute!(
    "base/audit_views",
    bilibi_menu::MenuItem::page("admin.audit.action", "Actions", "/audit/actions")
        .under("admin.audit")
        .requires(bilibi_menu::Requirement::Capability(LIST))
        .order(10)
);
bilibi_menu::contribute!(
    "base/audit_views",
    bilibi_menu::MenuItem::page("admin.audit.mutation", "Data Mutations", "/audit/mutations")
        .under("admin.audit")
        .requires(bilibi_menu::Requirement::Capability(LIST))
        .order(20)
);

inventory::submit! {
    Contribution::new(ROUTES, "base/audit_views.actions", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/audit/actions", service: "base/audit_views.pages",
        operation: "actions", access: Access::Capability(LIST), framed: true,
    })
}
bilibi_menu::contribute!(
    "base/audit_views",
    bilibi_menu::MenuItem::page("admin.audit.integrity", "Verify audit log", integrity::PATH)
        .under("admin.audit")
        .requires(bilibi_menu::Requirement::Capability(LIST))
        .order(30)
);
inventory::submit! {
    Contribution::new(ROUTES, "base/audit_views.integrity", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: integrity::PATH, service: "base/audit_views.integrity",
        operation: "integrity", access: Access::OperatorCapability(LIST), framed: true,
    })
}
// The verification the page starts is walked by a queued job, as the operator
// who asked; each attempt asks the capability again and the job proves the
// operator itself.
inventory::submit! { Contribution::new(WORKERS, VERIFY_WORKER, provenance!(), &Worker { max_attempts: 5, validate: integrity::job_arguments }) }
inventory::submit! { Contribution::new(HANDLERS, VERIFY_WORKER, provenance!(), &HandlerBinding { service: "base/audit_views.verify_job", capability: LIST }) }
inventory::submit! {
    Contribution::new(ROUTES, "base/audit_views.mutations", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/audit/mutations", service: "base/audit_views.mutations",
        operation: "mutations", access: Access::Capability(LIST), framed: true,
    })
}

// A record page's History disclosure (see `history`). The kind is every
// record's: the host names the record's own audit kinds in the panel path, so
// only the audit permission opens it.
inventory::submit! {
    Contribution::new(EMBEDS, "audit.record-history", provenance!(), &Embed {
        slot: "record.history", context: EmbedContext::Record { kind: "*" },
        service: "base/audit_views.history", operation: "record", access: Access::Capability(LIST),
    })
}
// The History of a page whose owner declared it (`bilibi_authz::history`). The
// panel decides from the declaration on every read, for editors too.
inventory::submit! {
    Contribution::new(EMBEDS, "audit.page-history", provenance!(), &Embed {
        slot: "page.history", context: EmbedContext::Record { kind: "*" },
        service: "base/audit_views.history", operation: "page", access: Access::SignedIn,
    })
}

// The widget offers the card to holders of `LIST`; the embed is only
// `SignedIn`, so a card already on the page stays mounted when the grant goes
// and the panel itself skips the read.
inventory::submit! {
    Contribution::new(EMBEDS, "audit.dashboard-activity", provenance!(), &Embed {
        slot: "dashboard.activity", context: EmbedContext::Dashboard,
        service: "base/audit_views.activity", operation: "recent", access: Access::SignedIn,
    })
}
bilibi_dashboard::contribute!(
    "base/audit_views",
    bilibi_dashboard::Widget::new(
        "base-dashboard-recent-audit",
        "Recent activity",
        "audit.dashboard-activity"
    )
    .size(bilibi_dashboard::Size::Medium)
    .order(30)
    .on_default_home()
    .requires(LIST)
    .refresh(120_000)
);

inventory::submit! {
    Module { id: MODULE, layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/tenancy", "base/audit", "base/authz", "base/grid", "base/ui", "base/dashboard", "base/menu", "base/datetime", "base/locale", "base/queue", "base/settings", "base/agent_api", "base/principal_directory", "base/records"],
        migrations: &[],
        services: &[
            Service { id: operations::SERVICE, factory: |services| {
                Ok(operations::Operations::install(services.get(bilibi_queue::SERVICE)?)?)
            } },
            Service { id: partitions::SERVICE, factory: |services| {
                Ok(partitions::Partitions::install(services.get("base/settings.store")?)?)
            } },
            Service { id: "base/audit_views.pages", factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(actions::Pages { views: services.get(bilibi_grid::PAGE_VIEWS)?,
                    contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                    directory: services.get("base/principal_directory.directory")?,
                }))))
            } },
            Service { id: "base/audit_views.integrity", factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(integrity::Pages {
                    contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                }))))
            } },
            Service { id: "base/audit_views.verify_job", factory: |services| {
                Ok(Arc::new(HandlerService(Arc::new(integrity::VerifyJob {
                    queue: services.get(bilibi_queue::SERVICE)?,
                }))))
            } },
            Service { id: "base/audit_views.mutations", factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(mutations::Pages { views: services.get(bilibi_grid::PAGE_VIEWS)?,
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                    directory: services.get("base/principal_directory.directory")?,
                    records: services.get(bilibi_records::SERVICE)?,
                    settings: services.get("base/settings.store")?,
                }))))
            } },
            Service { id: "base/audit_views.history", factory: |services| {
                let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
                let panels = history::Panels {
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                    directory: services.get("base/principal_directory.directory")?,
                    records: services.get(bilibi_records::SERVICE)?,
                    settings: services.get("base/settings.store")?,
                    extensions: Arc::new(extensions::Extensions::read(&catalog)?),
                    declared: Arc::new(bilibi_authz::history::pages(&catalog)?),
                };
                history::bind(&catalog, panels.clone(), services.get("base/tenancy.parties")?)?;
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(panels))))
            } },
            Service { id: "base/audit_views.activity", factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(activity::Panels {
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                    records: services.get(bilibi_records::SERVICE)?,
                }))))
            } },
        ],
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "base/audit_views.pages", provenance!(), &bilibi_module_registry::contributions::PageWrites {
    service: "base/audit_views.pages", contracts: &[("toggle_retain", operations::RETAIN)], pending: bilibi_module_registry::contributions::Pending::None,
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "base/audit_views.integrity", provenance!(), &bilibi_module_registry::contributions::PageWrites {
    service: "base/audit_views.integrity", contracts: &[("verify", operations::VERIFY)], pending: bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_authz::page_history!(
    "base/audit_views",
    "base/audit_views.pages",
    ["actions"],
    bilibi_authz::history::Shows::None(
        "The audit log itself; what a person does here is recorded in it."
    )
);
bilibi_authz::page_history!(
    "base/audit_views",
    "base/audit_views.integrity",
    ["integrity"],
    bilibi_authz::history::Shows::None("Checks the audit log and changes no record.")
);
