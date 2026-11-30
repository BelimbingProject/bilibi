//! Operator-only System pages, and the owner-only Database Tables. Locale and Menu remain the policy owners;
//! these adapters compose their public APIs and the shared UI components.
mod database_tables;
mod info;
mod inspector;
mod installation_editor;
mod instance;
mod instance_editor;
pub use instance_editor::{InstanceSettings, Instances, SERVICE};
mod localization;

use bilibi_authz::{CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{Access, Method, Route, ROUTES},
    Catalog, Contribution, Module, Provenance, Service,
};
use bilibi_perf::Recorder;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest},
    Html,
};
use std::sync::Arc;

pub use instance::{
    valid_instance_name, Colour, InstallationMode, Instance, Role, INSTALLATION_MODE_KEY,
    INSTANCE_COLOUR_KEY, INSTANCE_LABEL_KEY, INSTANCE_MANAGE, INSTANCE_ROLE_KEY,
};

pub const INFO_VIEW: &str = "admin.system.info.view";
pub const MENU_VIEW: &str = "admin.system.menu-inspector.view";
pub const LOCALIZATION_MANAGE: &str = "admin.system.localization.manage";

#[derive(Clone)]
struct Pages {
    boundary: Arc<MutationBoundary>,
    locales: Arc<Locales>,
    perf: Arc<Recorder>,
    menu: Arc<bilibi_menu::Menu>,
    routes: Arc<Vec<&'static Route>>,
    modules: Arc<Vec<&'static str>>,
    tables: database_tables::DatabaseTables,
    instances: Arc<Instances>,
    mailer: Arc<bilibi_mail::Mailer>,
}
impl Pages {
    async fn authorize(&self, db: &Db, scope: &Scope, capability: &str) -> Result<()> {
        let client = db.get().await?;
        bilibi_authz::authorize_operator(&**client, scope, capability).await?;
        Ok(())
    }
}
fn render(template: impl askama::Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}
async fn action_gate(
    step_up: &bilibi_step_up::StepUp,
    scope: &Scope,
    title: &str,
    event: &str,
    notice: Option<&str>,
) -> Result<String> {
    use bilibi_ui::{
        Alert, Button, ButtonVariant, Form, ProofInput, ProofMethod, StatusKind, StepUpGate,
    };

    let methods = step_up
        .enrolled_methods(scope)
        .await?
        .into_iter()
        .map(|method| ProofMethod::new(method.id, method.label, method.code_length, method.numeric))
        .collect::<Vec<_>>();
    let mut body = Html::EMPTY;
    if let Some(notice) = notice {
        body.push(&render(Alert {
            kind: StatusKind::Warning,
            body: Html::text(notice),
            ..Default::default()
        })?);
    }
    if methods.is_empty() {
        body.push(&Html::text("No 2FA method is available."));
    } else {
        body.push(&render(Form {
            id: "step-up-action-form",
            event,
            body: render(ProofInput::new("step-up-action-code", "proof", methods))?,
            actions: render(Button {
                button_type: "submit",
                variant: ButtonVariant::Primary,
                body: Html::text("Verify and save"),
                ..Default::default()
            })?,
            ..Default::default()
        })?);
    }
    let gate = StepUpGate::action(title, "Security check", body).map_err(|_| Error::Internal)?;
    Ok(render(gate)?.to_string())
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "instance" => instance_editor::DESCRIPTION,
            "installation" => installation_editor::DESCRIPTION,
            "localization" => localization::DESCRIPTION,
            "inspector" => inspector::DESCRIPTION,
            "tables" => database_tables::DESCRIPTION,
            _ => return None,
        })
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "instance" => "Server Instance",
            "installation" => "Installation policy",
            "info" => "System Info",
            "localization" => "Language & Region",
            "inspector" => "Menu Inspector",
            "tables" | "table" => "Database Tables",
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
macro_rules! page {
    ($operation:literal, $path:literal, $capability:expr) => {
        inventory::submit! { Contribution::new(ROUTES, concat!("base/system.", $operation), provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
            method: Method::Get, path: $path, service: "base/system.pages", operation: $operation,
            access: Access::OperatorCapability($capability), framed: true,
        }) }
    };
}
inventory::submit! { Contribution::new(ROUTES, "base/system.instance", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method: Method::Get, path: "/system/instance", service: "base/system.pages", operation: "instance", access: Access::OperatorCapability(INSTANCE_MANAGE), framed: true }) }
inventory::submit! { Contribution::new(ROUTES, "base/system.installation", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method: Method::Get, path: "/system/installation", service: "base/system.pages", operation: "installation", access: Access::StepUp { operation: installation_editor::VIEW, inner: &Access::Owner }, framed: true }) }
page!("info", "/system/info", INFO_VIEW);
page!("localization", "/system/localization", LOCALIZATION_MANAGE);
page!("inspector", "/system/menu-inspector", MENU_VIEW);
// The installation owner only: no capability or grant opens these pages.
// Opening them is a Base Step-up operation on the installation floor: outside
// development the host asks for a holding check before the page renders.
pub const DATABASE_TABLES_STEP_UP: &str = "base.system.database_tables.view";
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(DATABASE_TABLES_STEP_UP, "Open the database tables pages")
        .floor()
);
macro_rules! owner_page {
    ($operation:literal, $path:literal) => {
        inventory::submit! { Contribution::new(ROUTES, concat!("base/system.", $operation), provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
            method: Method::Get, path: $path, service: "base/system.pages", operation: $operation,
            access: Access::StepUp { operation: DATABASE_TABLES_STEP_UP, inner: &Access::Owner }, framed: true,
        }) }
    };
}
owner_page!("tables", "/system/database-tables");
owner_page!("table", "/system/database-tables/{table}");
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page(
        "admin.system.database-table",
        "Database Tables",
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
    bilibi_menu::MenuItem::page("admin.system.info", "System Info", "/system/info")
        .under("admin.system")
        .icon("information-circle")
        .requires(bilibi_menu::Requirement::Capability(INFO_VIEW))
        .order(5)
);
bilibi_menu::contribute!(
    "base/system",
    bilibi_menu::MenuItem::page(
        "admin.system.localization",
        "Localization",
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
        "Menu Inspector",
        "/system/menu-inspector"
    )
    .under("admin.system.diagnostics")
    .icon("magnifying-glass")
    .requires(bilibi_menu::Requirement::Capability(MENU_VIEW))
    .order(10)
);
inventory::submit! {
    Module { id: "base/system", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/authz", "base/locale", "base/mail", "base/menu", "base/perf", "base/settings", "base/tenancy", "base/ui", "base/audit", "base/step_up", "base/queue", "base/residents"],
        migrations: &[], services: &[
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
        } },
        Service { id: "base/system.pages", factory: |services| {
            let modules = bilibi_module_registry::discover()?;
            let catalog = Catalog::discover(&modules)?;
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(Pages {
                instances: services.get(SERVICE)?,
                mailer: services.get(bilibi_mail::SERVICE)?,
                boundary: services.get("base/database.mutations")?,
                locales: services.get("base/locale.locales")?,
                perf: services.get("base/perf.recorder")?,
                menu: Arc::new(bilibi_menu::Menu::from_catalog(&catalog)?),
                routes: Arc::new(catalog.entries::<Route>(ROUTES)?.iter().map(|e| e.get::<Route>()).collect::<bilibi_module_registry::Result<_>>()?),
                modules: Arc::new({ let mut names: Vec<_> = modules.iter().map(|m| m.id).collect(); names.sort(); names }),
                tables: database_tables::DatabaseTables::new(
                    &modules,
                ),
            }))))
        }}],
    }
}

// ADR 01 gap, listed so it stays visible: these pages still write through
// the facade rather than an operation contract (`base/agent_api` page).
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "base/system.pages", bilibi_module_registry::Provenance { module: "base/system", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "base/system.pages",
    contracts: &[],
    pending: bilibi_module_registry::contributions::Pending::Temporary {
        events: &["save_locale", "save_instance", "save_installation_mode"],
        reason: "ADR 01 follow-up: Installation settings.", issue: "https://github.com/BelimbingProject/bilibi/issues/1011" },
}) }
