//! Machine telemetry over MQTT: the brokers a tenant connects, the machines
//! that report through them (Sparkplug B edge nodes and devices), their
//! latest values and their history. A resident reader per broker listens as
//! a Sparkplug Host Application. Contract: `README.md`.
mod brokers;
mod limits;
mod mqtt;
mod operations;
mod reader;
mod records;
mod session;
mod sparkplug;
mod store;
mod web;

pub use brokers::{Broker, BrokerDraft, BrokerStatus, Checked, FieldError};
pub use records::{Machine, MachineList, MachineStatus, Metric, Point, Reading};

use bilibi_authz::{
    CapabilityDefinition, RoleDefinition, SystemPrincipalDefinition, VocabularyContribution,
    VOCABULARY,
};
use bilibi_database::{Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES,
    },
    Contribution, Layer, Module, Provenance, Service,
};
use bilibi_residents::{Reader, ReaderService, Residents, READERS};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Settings, ValueType, DEFINITIONS};
use bilibi_tenancy::ReadClient;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

pub const SERVICE: &str = "base/telemetry.machines";
const PAGES: &str = "base/telemetry.pages";
const LISTENER: &str = "base/telemetry.listener";
/// The resident reader; its key is a broker id.
pub(crate) const READER: &str = "telemetry/broker";
const PRINCIPAL: &str = "telemetry-listener";
/// See brokers, machines and their values.
pub const VIEW: &str = "base.telemetry.view";
/// Add, change and remove brokers.
pub const MANAGE: &str = "base.telemetry.manage";
const LISTEN: &str = "base.telemetry.listen";
/// The global setting: how long a missing message is waited for.
const REORDER_TIMEOUT: &str = "telemetry.reorder_timeout_ms";
const REORDER_DEFAULT: i64 = 2_000;
const REORDER_MAX: i64 = 60_000;
/// The owner name in the sealed password's associated data.
const SECRET_OWNER: &str = "base/telemetry.broker";

/// The module's facade. Every call takes the caller's sealed scope and checks
/// its capability.
pub struct Telemetry {
    pub(crate) settings: Arc<Settings>,
    pub(crate) residents: Arc<Residents>,
    changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
}

impl Telemetry {
    pub(crate) fn subscribe(&self) -> bilibi_ui::page::Subscription {
        bilibi_ui::page::Subscription {
            receiver: self.changes.subscribe(),
        }
    }

    pub(crate) fn notify(&self, tenant: i64) {
        let _ = self
            .changes
            .send(bilibi_ui::page::Change { tenant, user: None });
    }

    pub(crate) fn notify_after_commit(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        tenant: i64,
    ) {
        let sender = self.changes.clone();
        tx.after_commit(move || {
            let _ = sender.send(bilibi_ui::page::Change { tenant, user: None });
        });
    }
    pub(crate) fn open_password(&self, tenant: i64, broker: i64, sealed: &Value) -> Option<String> {
        self.settings
            .open_owned(SECRET_OWNER, tenant, broker, sealed)
            .ok()?
            .as_str()
            .map(str::to_owned)
    }

    async fn reorder_timeout(&self, client: &dyn ReadClient) -> Result<Duration> {
        self.settings
            .get_global(client, REORDER_TIMEOUT)
            .await?
            .as_u64()
            .map(Duration::from_millis)
            .ok_or(Error::Invalid)
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/telemetry",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(VOCABULARY, "base/telemetry", provenance!(), &VocabularyContribution {
    domains: &["base"],
    verbs: &["listen"],
    capabilities: &[
        CapabilityDefinition::tenant(VIEW),
        CapabilityDefinition::tenant(MANAGE),
        CapabilityDefinition::tenant(LISTEN),
    ],
    roles: &[
        RoleDefinition {
            code: "tenant_owner",
            name: "Tenant Owner",
            description: "Contributed system role; reconciled explicitly",
            grant_all: false,
            capabilities: &[VIEW, MANAGE],
        },
        RoleDefinition {
            code: "system_viewer",
            name: "System Viewer",
            description: "Contributed system role; reconciled explicitly",
            grant_all: false,
            capabilities: &[VIEW],
        },
    ],
    system_principals: &[SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &[LISTEN] }],
}) }

inventory::submit! { Contribution::new(READERS, READER, provenance!(), &Reader {
    service: LISTENER, principal: PRINCIPAL, capability: LISTEN,
}) }

inventory::submit! { Contribution::new(DEFINITIONS, REORDER_TIMEOUT, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!(REORDER_DEFAULT), nullable: false, encrypted: false,
    minimum: Some(0.0), maximum: Some(REORDER_MAX as f64), validator: None,
    editor: Some(Editor { group: "Machines", label: "Wait for a late message (milliseconds)",
        help: "After this wait, a machine is asked to send everything again.", capability: None, reveal_duration_ms: 5_000 }),
})) }

inventory::submit! { Contribution::new(ROUTES, "base/telemetry.index", provenance!(), &Route { company_scope: CompanyScope::Tenant,
    method: Method::Get, path: web::INDEX, service: PAGES, operation: "index", access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/telemetry.machine", provenance!(), &Route { company_scope: CompanyScope::Tenant,
    method: Method::Get, path: web::MACHINE, service: PAGES, operation: "machine", access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/telemetry.metric", provenance!(), &Route { company_scope: CompanyScope::Tenant,
    method: Method::Get, path: web::METRIC, service: PAGES, operation: "metric", access: Access::Capability(VIEW), framed: true,
}) }
// Every write goes through the contracts agents call.
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("create", "base.telemetry.broker.create"),
        ("update", "base.telemetry.broker.update"),
        ("switch", "base.telemetry.broker.update"),
        ("remove", "base.telemetry.broker.delete"),
    ],
    pending: Pending::None,
}) }
bilibi_menu::contribute!(
    "base/telemetry",
    bilibi_menu::MenuItem::page("admin.system.machines", "Machines", web::INDEX)
        .icon("cpu-chip")
        .under("admin.system")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(23)
);

inventory::submit! {
    Module {
        id: "base/telemetry", layer: Layer::Base,
        dependencies: &["base/agent_api", "base/authz", "base/database", "base/datetime", "base/integration", "base/locale", "base/menu", "base/module_registry", "base/residents", "base/settings", "base/table_columns", "base/tenancy", "base/grid", "base/ui"],
        migrations: &[
            ("base-telemetry-001-telemetry", include_str!("../migrations/001-telemetry.sql")),
            ("base-telemetry-002-reading-counts", include_str!("../migrations/002-reading-counts.sql")),
        ],
        services: &[
            Service { id: SERVICE, factory: |services| {
                let (changes, _) = tokio::sync::broadcast::channel(64);
                let telemetry = Arc::new(Telemetry {
                    settings: services.get("base/settings.store")?,
                    residents: services.get(bilibi_residents::SERVICE)?,
                    changes,
                });
                operations::bind(telemetry.clone())?;
                Ok(telemetry)
            } },
            Service { id: LISTENER, factory: |services| {
                Ok(Arc::new(ReaderService(Arc::new(reader::Listener(services.get(SERVICE)?)))))
            } },
            Service { id: PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, Error>(Arc::new(web::Pages { views: services.get(bilibi_grid::PAGE_VIEWS)?,
                telemetry: services.get(SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            })))) },
        ],
    }
}

bilibi_authz::page_history!(
    "base/telemetry",
    PAGES,
    ["index"],
    bilibi_authz::history::Shows::Sets(&[bilibi_authz::history::HistorySet::new(
        "base/telemetry.broker",
        "Broker",
        &["name"],
        &[MANAGE]
    )])
);
bilibi_authz::page_history!(
    "base/telemetry",
    PAGES,
    ["machine", "metric"],
    bilibi_authz::history::Shows::None("Shows measured values, which nobody edits.")
);
