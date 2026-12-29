//! One-shot model calls through configured providers (ADR 34). A module
//! sends instructions plus text to a named provider, or the default one,
//! through one facade, [`Ai`], and gets text back or a plain
//! [`Answer::Unavailable`]. Providers are settings, not code: any
//! OpenAI-compatible server, called through `base/integration`. AI is off by
//! default at installation and company level, every call keeps a deadline,
//! and each call leaves one metadata row, never any text. There are no agent
//! loops, tools or streaming here.
//!
//! `web` is the operator's AI Interactions list and record pages
//! (`/system/ai-interactions`).
mod agent;
mod callers;
mod contributions;
mod gateway;
mod providers;
mod retention;
mod store;
mod web;

pub use callers::{SystemCaller, SYSTEM_CALLERS};
pub use contributions::{
    AUTOMATION_ENABLED, COMPANY_ENABLED, DOMAIN_ENABLED, ENABLED, LIST, PROVIDERS, PROVIDER_KEYS,
    RETENTION_DAYS, SYSTEM_CALLS_PER_DAY, TIMEOUT_SECONDS,
};
pub use gateway::{
    Destination, ANSWER_CHARACTERS_MAX, CUT_OFF_GRACE, INSTRUCTIONS_CHARACTERS_MAX,
    TEXT_CHARACTERS_MAX,
};
pub use retention::WORKER as RETENTION_WORKER;
pub use store::{Filter, Interaction, Outcome, Page, LIST_CAP, PAGE_SIZES};

use bilibi_database::{Error, Result};
use bilibi_integration::Integration;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES,
    },
    Catalog, Contribution, Module, Provenance, Service,
};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Settings;
use bilibi_tenancy::{Authentication, Scope};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio_postgres::GenericClient;

pub const MODULE: &str = "base/ai";
pub const SERVICE: &str = "base/ai.gateway";
const PAGES: &str = "base/ai.pages";

/// One call. `module` is the calling module's registered id, kept on the
/// row; `provider` names a configured provider, or `None` for the default
/// (the first listed); `company` identifies the company whose record a
/// system principal is handling (so that company's `ai.company_enabled`
/// opt-out stops the call and the log records the company), or `None` for
/// tenant-wide calls and person requests (which use `scope.current_company()`).
/// The text travels as the user message and the instructions as the system
/// message; neither is stored.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub module: &'a str,
    pub provider: Option<&'a str>,
    pub company: Option<OrganisationId>,
    pub instructions: &'a str,
    pub text: &'a str,
    pub deadline: Duration,
}

/// Why no text came back. `Disabled`, `NotConfigured` and `BudgetExhausted`
/// are known before any call; `Timeout` and `ProviderError` only after one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    /// AI is off for the installation or the relevant company, a person's
    /// scope has no company, or (for a system principal) the principal is not
    /// approved for the calling module or its tenant switch is off.
    Disabled,
    /// No provider is configured, none by the requested name, or (for
    /// `generate_at`) the default destination changed since the revision was
    /// read.
    NotConfigured,
    /// The tenant's daily (UTC) system-principal call budget
    /// (`ai.system_calls_per_day`) is `0` or used up for today.
    BudgetExhausted,
    Timeout,
    /// The provider answered with an HTTP error, a malformed or empty reply,
    /// or could not be reached.
    ProviderError,
}
impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotConfigured => "not_configured",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Timeout => "timeout",
            Self::ProviderError => "provider_error",
        }
    }
}

/// Untrusted text from a model. Render it escaped, and never act on it
/// without a person's reviewed write through the owner's contract.
#[derive(Clone, Debug)]
pub struct Generated {
    pub text: String,
    pub provider: String,
    pub model: String,
    pub interaction_id: String,
}

#[derive(Clone, Debug)]
pub enum Answer {
    Generated(Generated),
    Unavailable { reason: Reason },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Availability {
    Available { provider: String, model: String },
    Unavailable(Reason),
}

/// The service (`base/ai.gateway`).
pub struct Ai {
    settings: Arc<Settings>,
    integration: Arc<Integration>,
    authentication: Arc<Authentication>,
    system_callers: BTreeMap<&'static str, &'static str>,
}
impl Ai {
    /// The newest interactions this scope may see, behind [`LIST`]: its own
    /// tenant's, or every tenant's for the platform operator.
    pub async fn interactions(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        filter: &Filter,
        page: i64,
        page_size: i64,
    ) -> Result<Page> {
        store::list(client, scope, filter, page, page_size).await
    }

    /// One interaction this scope may see, behind [`LIST`]. Another tenant's
    /// row is `NotFound`.
    pub async fn interaction(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: &str,
    ) -> Result<Interaction> {
        store::get(client, scope, id).await
    }
}

inventory::submit! {
    Module { id: MODULE, layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/tenancy", "base/party_ids", "base/authz", "base/settings", "base/integration", "base/queue", "base/schedule", "base/ui", "base/datetime", "base/locale", "base/menu", "base/grid", "base/agent_api"],
        migrations: &[
            ("base-ai-001-interactions", include_str!("../migrations/001-interactions.sql")),
            ("base-ai-002-system-budget", include_str!("../migrations/002-system-budget.sql")),
        ],
        services: &[Service { id: SERVICE, factory: |services| {
            let catalog = Catalog::discover(&bilibi_module_registry::discover()?)?;
            Ok(Arc::new(Ai {
                settings: services.get::<Settings>("base/settings.store")?,
                integration: services.get::<Integration>(bilibi_integration::SERVICE)?,
                authentication: services.get::<Authentication>("base/tenancy.authentication")?,
                system_callers: callers::from_catalog(&catalog)?,
            }))
        } }, Service { id: PAGES, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
                ai: services.get(SERVICE)?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
                views: services.get::<bilibi_grid::PageViews>(bilibi_grid::PAGE_VIEWS)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
            }))))
        } }, Service { id: retention::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(retention::Retention {
                schedule: services.get("base/schedule.store")?,
                settings: services.get("base/settings.store")?,
                }))))
        } }],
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
// The list and record pages, both behind the list capability; the record
// page reads the row through the facade, which scopes it to the actor's
// tenant.
inventory::submit! { Contribution::new(ROUTES, "base/ai.interactions", provenance!(), &Route {
    company_scope: CompanyScope::Tenant, method: Method::Get, path: web::INDEX_PATH,
    service: PAGES, operation: "interactions", access: Access::Capability(LIST), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/ai.interaction", provenance!(), &Route {
    company_scope: CompanyScope::Tenant, method: Method::Get, path: "/system/ai-interactions/{id}",
    service: PAGES, operation: "interaction", access: Access::Capability(LIST), framed: true,
}) }
// Menu item under Security > Audit log.
bilibi_menu::contribute!(
    "base/ai",
    bilibi_menu::MenuItem::page("admin.system.ai", "AI Interactions", web::INDEX_PATH)
        .under("admin.audit")
        .requires(bilibi_menu::Requirement::Capability(LIST))
        .order(40)
);
// The pages only read; their one write is a person's own list arrangement.
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[("grid", "base.grid.view.save"), ("grid", "base.grid.view.delete")],
    pending: Pending::None,
}) }
