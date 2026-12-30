//! Operator-only System pages, and the owner-only Database Tables. Locale and Menu remain the policy owners;
//! these adapters compose their public APIs and the shared UI components.
mod database_tables;
pub mod feedback;
mod feedback_web;
mod info;
mod inspector;
mod instance;

use bilibi_authz::{CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_locale::{Locales, LOCALIZATION_MANAGE};
use bilibi_module_registry::{
    contributions::{Route, ROUTES},
    Catalog, Contribution, Module, Provenance, Service,
};
use bilibi_perf::Recorder;
use bilibi_system_instance::{Instances, INSTANCE_MANAGE};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest},
    Html,
};
use std::sync::Arc;

pub const SERVICE: &str = "base/system.instances";
pub const INFO_VIEW: &str = "admin.system.info.view";
pub const MENU_VIEW: &str = "admin.system.menu-inspector.view";

pub const LOCALE_SET: &str = "base.system_agent.locale.set";
pub const INSTANCE_SAVE: &str = "base.system_agent.instance.save";
pub const INSTALLATION_MODE_SET: &str = "base.system_agent.installation_mode.set";

#[derive(Clone)]
pub struct SystemPages {
    locales: Arc<Locales>,
    display: Arc<bilibi_datetime::DisplayPolicy>,
    perf: Arc<Recorder>,
    menu: Arc<bilibi_menu::Menu>,
    routes: Arc<Vec<&'static Route>>,
    modules: Arc<Vec<&'static str>>,
    tables: database_tables::DatabaseTables,
    boundary: Arc<MutationBoundary>,
    mailer: Arc<bilibi_mail::Mailer>,
    /// Where each account's arrangement of a list is kept.
    views: Arc<bilibi_grid::PageViews>,
}
impl SystemPages {
    pub fn new(
        boundary: Arc<MutationBoundary>,
        mailer: Arc<bilibi_mail::Mailer>,
        locales: Arc<Locales>,
        display: Arc<bilibi_datetime::DisplayPolicy>,
        perf: Arc<Recorder>,
        views: Arc<bilibi_grid::PageViews>,
        catalog: &Catalog,
        modules: &[&'static Module],
    ) -> bilibi_module_registry::Result<Self> {
        let mut names: Vec<_> = modules.iter().map(|m| m.id).collect();
        names.sort();
        Ok(Self {
            boundary,
            mailer,
            locales,
            display,
            perf,
            menu: Arc::new(bilibi_menu::Menu::from_catalog(catalog)?),
            routes: Arc::new(
                catalog
                    .entries::<Route>(ROUTES)?
                    .iter()
                    .map(|e| e.get::<Route>())
                    .collect::<bilibi_module_registry::Result<_>>()?,
            ),
            modules: Arc::new(names),
            tables: database_tables::DatabaseTables::new(modules, views.clone()),
            views,
        })
    }
    async fn authorize(&self, db: &Db, scope: &Scope, capability: &str) -> Result<()> {
        let client = db.get().await?;
        bilibi_authz::authorize_operator(&**client, scope, capability).await?;
        Ok(())
    }
}
fn render(template: impl askama::Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}

impl Page<Scope, Error> for SystemPages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "inspector" => inspector::DESCRIPTION,
            "feedback" => feedback_web::DESCRIPTION,
            _ => return None,
        })
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "info" => "System info",
            "feedback" => "Feedback",
            "inspector" => "Menu inspector",
            "tables" | "table" => "Database tables",
            _ => return None,
        })
    }
    fn step_up_title(
        &self,
        operation: &str,
        path: &std::collections::HashMap<String, String>,
    ) -> Option<String> {
        if operation == "table" {
            return path.get("table").cloned();
        }
        self.title(operation).map(str::to_owned)
    }
    fn render<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if matches!(request.operation, "tables" | "table") {
                let html = self.tables.render(&mut request).await?;
                let title = request.path.get("table").cloned();
                return Ok(PageBody {
                    html: html.to_string(),
                    live: true,
                    title,
                });
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let html = match request.operation {
                "info" => {
                    self.authorize(request.db, scope, INFO_VIEW).await?;
                    info::page(request.db, self, scope).await?
                }
                "feedback" => {
                    self.authorize(request.db, scope, INFO_VIEW).await?;
                    feedback_web::Inbox::new(self.clone(), request.query)?
                        .body(request.db, scope)
                        .await?
                }
                "inspector" => {
                    self.authorize(request.db, scope, MENU_VIEW).await?;
                    inspector::Inspector::new(self.clone(), request.query)?
                        .body(request.db, scope)
                        .await?
                }
                _ => return Err(Error::NotFound),
            };
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if matches!(request.operation, "tables" | "table") {
                return Ok(Some(self.tables.mount(request.db, &request).await?));
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "inspector" => {
                    self.authorize(request.db, scope, MENU_VIEW).await?;
                    Box::new(inspector::Inspector::new(self.clone(), request.query)?)
                }
                "info" => {
                    self.authorize(request.db, scope, INFO_VIEW).await?;
                    Box::new(info::Snapshot::new(self.clone()))
                }
                "feedback" => {
                    self.authorize(request.db, scope, INFO_VIEW).await?;
                    Box::new(feedback_web::Inbox::new(self.clone(), request.query)?)
                }
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}
macro_rules! provenance {
    () => {
        Provenance {
            module: "base/system",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! { Contribution::new(VOCABULARY, "base/system", provenance!(), &VocabularyContribution {
    domains: &[], verbs: &[],
    capabilities: &[CapabilityDefinition::platform(INFO_VIEW), CapabilityDefinition::platform(MENU_VIEW), CapabilityDefinition::platform(LOCALIZATION_MANAGE), CapabilityDefinition::platform(INSTANCE_MANAGE)],
    roles: &[RoleDefinition { code: "system_viewer", name: "System Viewer", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[INFO_VIEW, MENU_VIEW] }],
    system_principals: &[],
}) }
// The installation owner only: no capability or grant opens these pages.
// Opening them is a Base Step-up operation on the installation floor: outside
// development the host asks for a holding check before the page renders.
pub const DATABASE_TABLES_STEP_UP: &str = "base.system.database_tables.view";
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(DATABASE_TABLES_STEP_UP, "Open the database tables pages")
        .floor()
);
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page(
        "admin.system.database-table",
        "Database tables",
        "/system/database-tables"
    )
    .under("admin.system.database")
    .icon("database")
    .requires(bilibi_menu::Requirement::Owner)
    .order(10)
);
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page("admin.system.info", "System info", "/system/info")
        .under("admin.system")
        .icon("information-circle")
        .requires(bilibi_menu::Requirement::Capability(INFO_VIEW))
        .order(5)
);
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page("admin.system.feedback", "Feedback", "/system/feedback")
        .under("admin.system")
        .icon("chat-bubble-left-right")
        .requires(bilibi_menu::Requirement::Capability(INFO_VIEW))
        .order(6)
);
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page(
        "admin.system.menu-inspector",
        "Menu inspector",
        "/system/menu-inspector"
    )
    .under("admin.system.diagnostics")
    .icon("magnifying-glass")
    .requires(bilibi_menu::Requirement::Capability(MENU_VIEW))
    .order(10)
);
inventory::submit! {
    Module { id: "base/system", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/table_columns", "base/database", "base/authz", "base/datetime", "base/locale", "base/mail", "base/menu", "base/perf", "base/settings", "base/tenancy", "base/grid", "base/ui", "base/audit", "base/step_up", "base/queue", "base/residents", "base/monitor"],
        migrations: &[("base-system-001-feedback", include_str!("../migrations/001-feedback.sql")), ("base-system-002-feedback-connection", include_str!("../migrations/002-feedback-connection.sql"))], services: &[
        Service { id: "base/system.install-role", factory: |_| Ok(Arc::new(bilibi_database::seeds::SeedService(Arc::new(instance::InstallRole)))) },
        Service { id: SERVICE, factory: |services| {
            let settings: Arc<bilibi_settings::Settings> = services.get("base/settings.store")?;
            let step_up: Arc<bilibi_step_up::StepUp> = services.get(bilibi_step_up::SERVICE)?;
            step_up.bind_enforcement(Arc::new(instance::EnforcementPolicy { settings: settings.clone() }))?;
            Ok(Arc::new(Instances::new(
                settings,
                services.get("base/database.mutations")?,
                step_up,
                services.get("bootstrap.composition")?,
            )))
        } }],
    }
}
