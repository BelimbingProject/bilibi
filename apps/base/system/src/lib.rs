//! Operator-only System pages, and the owner-only Database Tables. Locale and Menu remain the policy owners;
//! these adapters compose their public APIs and the shared UI components.
mod database_tables;
pub mod feedback;
mod feedback_web;
mod info;
mod inspector;
mod installation_editor;
mod instance;
mod instance_editor;
pub use installation_editor::{CHANGE as INSTALLATION_CHANGE, VIEW as INSTALLATION_VIEW};
pub use instance_editor::{
    InstanceSettings, Instances, CHANGE_ROLE as INSTANCE_ROLE_CHANGE, SERVICE,
};
mod localization;

use bilibi_authz::{CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::{Db, Error, Result};
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{Route, ROUTES},
    Catalog, Contribution, Module, Provenance, Service,
};
use bilibi_perf::Recorder;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest},
    Html,
};
use std::{future::Future, pin::Pin, sync::Arc};

pub use bilibi_system_instance::{
    valid_instance_name, InstallationMode, Instance, Role, INSTALLATION_MODE_KEY, INSTANCE_MANAGE,
    INSTANCE_ROLE_KEY,
};

pub const INFO_VIEW: &str = "admin.system.info.view";
pub const MENU_VIEW: &str = "admin.system.menu-inspector.view";
pub const LOCALIZATION_MANAGE: &str = "admin.system.localization.manage";

pub const LOCALE_SET: &str = "base.system_agent.locale.set";
pub const INSTANCE_SAVE: &str = "base.system_agent.instance.save";
pub const INSTALLATION_MODE_SET: &str = "base.system_agent.installation_mode.set";

pub type SystemWrite<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Page write seam implemented by `base/system_agent` so `base/system` pages
/// execute through `PageContracts` while staying below `base/agent_api`.
pub trait SystemWriter: Send + Sync {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: serde_json::Value,
    ) -> SystemWrite<'a>;
}

#[derive(Clone)]
pub struct SystemPages {
    locales: Arc<Locales>,
    display: Arc<bilibi_datetime::DisplayPolicy>,
    perf: Arc<Recorder>,
    menu: Arc<bilibi_menu::Menu>,
    routes: Arc<Vec<&'static Route>>,
    modules: Arc<Vec<&'static str>>,
    tables: database_tables::DatabaseTables,
    instances: Arc<Instances>,
    mailer: Arc<bilibi_mail::Mailer>,
    writer: Arc<dyn SystemWriter>,
}
impl SystemPages {
    pub fn new(
        instances: Arc<Instances>,
        mailer: Arc<bilibi_mail::Mailer>,
        locales: Arc<Locales>,
        display: Arc<bilibi_datetime::DisplayPolicy>,
        perf: Arc<Recorder>,
        catalog: &Catalog,
        modules: &[&'static Module],
        writer: Arc<dyn SystemWriter>,
    ) -> bilibi_module_registry::Result<Self> {
        let mut names: Vec<_> = modules.iter().map(|m| m.id).collect();
        names.sort();
        Ok(Self {
            instances,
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
            tables: database_tables::DatabaseTables::new(modules),
            writer,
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
/// The six-box field for `keys`, or empty while every key's window holds.
async fn inline_html(
    step_up: &bilibi_step_up::StepUp,
    scope: &Scope,
    id: &str,
    keys: &[&str],
    back: &str,
    error: &str,
) -> Result<Html> {
    use bilibi_step_up::InlinePrompt;
    use bilibi_ui::{ProofMethod, StepUpSlot};

    let prompt = step_up.inline_prompt(scope, keys, back).await?;
    let slot = match prompt {
        InlinePrompt::Hidden => StepUpSlot::Hidden,
        InlinePrompt::Unavailable => StepUpSlot::Unavailable,
        InlinePrompt::Setup { href } => StepUpSlot::Setup { href },
        InlinePrompt::Code { methods } => StepUpSlot::Code {
            methods: methods
                .iter()
                .map(|method| {
                    ProofMethod::new(method.id, method.label, method.code_length, method.numeric)
                })
                .collect(),
        },
    };
    slot.render(id, error).map_err(|_| Error::Internal)
}

impl Page<Scope, Error> for SystemPages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "instance" => instance_editor::DESCRIPTION,
            "installation" => installation_editor::DESCRIPTION,
            "localization" => localization::DESCRIPTION,
            "inspector" => inspector::DESCRIPTION,
            "feedback" => feedback_web::DESCRIPTION,
            _ => return None,
        })
    }
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "localization" => &["localization", "locale"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "instance" => "Server instance",
            "installation" => "Installation policy",
            "info" => "System info",
            "feedback" => "Feedback",
            "localization" => "Language and region",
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
                "instance" => {
                    instance_editor::Editor::new(request.db, self.clone())
                        .await?
                        .body(request.db, scope)
                        .await?
                }
                "installation" => {
                    installation_editor::Editor::new(request.db, self.clone())
                        .await?
                        .body(request.db, scope)
                        .await?
                }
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
                "localization" => {
                    self.authorize(request.db, scope, LOCALIZATION_MANAGE)
                        .await?;
                    localization::Editor::new(self.clone())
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
                "instance" => {
                    Box::new(instance_editor::Editor::new(request.db, self.clone()).await?)
                }
                "installation" => {
                    Box::new(installation_editor::Editor::new(request.db, self.clone()).await?)
                }
                "localization" => {
                    self.authorize(request.db, scope, LOCALIZATION_MANAGE)
                        .await?;
                    Box::new(localization::Editor::new(self.clone()))
                }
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
    bilibi_menu::MenuItem::page(
        "admin.system.installation",
        "Installation policy",
        "/system/installation"
    )
    .under("admin.system")
    .icon("shield-check")
    .requires(bilibi_menu::Requirement::Owner)
    .order(4)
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
        "admin.system.localization",
        "Language and region",
        "/system/localization"
    )
    .under("admin.system")
    .icon("globe-alt")
    .requires(bilibi_menu::Requirement::Capability(LOCALIZATION_MANAGE))
    .order(10)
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
        dependencies: &["base/module_registry", "base/table_columns", "base/database", "base/authz", "base/datetime", "base/locale", "base/mail", "base/menu", "base/perf", "base/settings", "base/tenancy", "base/ui", "base/audit", "base/step_up", "base/queue", "base/residents"],
        migrations: &[("base-system-001-feedback", include_str!("../migrations/001-feedback.sql")), ("base-system-002-feedback-connection", include_str!("../migrations/002-feedback-connection.sql"))], services: &[
        Service { id: "base/system.install-role", factory: |_| Ok(Arc::new(bilibi_database::seeds::SeedService(Arc::new(instance::InstallRole)))) },
        Service { id: SERVICE, factory: |services| {
            let instances = Arc::new(Instances {
                settings: services.get("base/settings.store")?,
                boundary: services.get("base/database.mutations")?,
                step_up: services.get(bilibi_step_up::SERVICE)?,
                composition: services.get("bootstrap.composition")?,
            });
            instances.step_up.bind_enforcement(Arc::new(instance_editor::EnforcementPolicy { settings: instances.settings.clone() }))?;
            Ok(instances)
        } }],
    }
}
