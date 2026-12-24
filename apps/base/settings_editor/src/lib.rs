//! The generic settings editor at `/system/settings`. A separate module because the page needs Authz, which
//! itself depends on Settings: storage stays below Authz, the screen above it.
//! See `README.md` for the contract and the running proof.
mod access;
mod agent;
mod choices;
mod company_agent;
mod controls;
mod form;
mod image_panel;
mod operator_agent;
mod operator_schemas;
mod reveal;
mod system_settings;
mod web;

pub use access::{admit_page, has_delegated_company, may_open_company};
pub use choices::{
    ChoiceControl, ChoiceFuture, ChoiceRead, ChoiceSetting, ChoiceSource, CHOICE_SETTINGS,
};
pub use company_agent::{COMPANY_LIST, COMPANY_RESTORE, COMPANY_SET};
pub use image_panel::EMBED as IMAGE_EMBED;
pub use operator_agent::{
    IMAGE_REMOVE, IMAGE_SET, SETTINGS_RESTORE, SETTING_CLEAR, SETTING_LIST, SETTING_SET,
};

use bilibi_authz::{CapabilityDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::Error;
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES},
    Consumer, Contribution, Entry, Module, Provenance, RegistryError, Service,
};
use std::sync::Arc;

/// Route and platform-global writes; installation-global, so the persistent
/// operator identity is required as well as the grant.
pub const GLOBAL_MANAGE: &str = "base.settings.global.manage";
/// Offers the company picker; a company target is still proved per action.
pub const COMPANY_MANAGE: &str = "base.settings.company.manage";
pub const USER_MANAGE: &str = "base.settings.user.manage";
pub const SUPPORT_OVERRIDE_MANAGE: &str = "base.settings.support-override.manage";
/// Opens the delegated-setting list operation, which also feeds the Company
/// settings rows of the Company customisations page.
pub const TENANT_VIEW: &str = "base.settings.tenant.view";
/// Set or restore settings their owning modules explicitly delegated to tenant
/// administrators. Individual setting capabilities are rechecked on writes.
pub const TENANT_MANAGE: &str = "base.settings.tenant.manage";
/// Shows one stored encrypted value after Base Step-up. Granted by name
/// only: a `grant_all` role does not confer it.
pub const SECRET_VIEW: &str = "base.settings.secret.view";
pub const TENANT_SECRET_CHANGE: &str = "base.settings_editor.tenant.secret.change";
pub const COMPANY_SECRET_CHANGE: &str = "base.settings_editor.company.secret.change";

bilibi_step_up::declare!(
    "base/settings_editor",
    bilibi_step_up::Operation::new(TENANT_SECRET_CHANGE, "Change a tenant's secret setting")
        .always()
);
bilibi_step_up::declare!(
    "base/settings_editor",
    bilibi_step_up::Operation::new(COMPANY_SECRET_CHANGE, "Change a company's secret setting")
        .always()
);

/// A setting rendered as a PNG/JPEG/WebP upload instead of a text value. The
/// contribution id is the setting key.
pub const IMAGE_SETTINGS: &str = "base/settings_editor.image-settings";
pub struct ImageSetting {
    pub directory: &'static str,
    pub max_bytes: u64,
}
/// A Global image setting changed on its owner's own page through the
/// `IMAGE_EMBED` panel, with no settings row. The contribution id is the
/// setting key.
pub const IMAGE_PANELS: &str = "base/settings_editor.image-panels";
pub struct ImagePanel {
    /// What the control calls the image ("Logo").
    pub label: &'static str,
    /// Opens the control and its writes, with operator standing.
    pub capability: &'static str,
    pub image: ImageSetting,
}
fn validate_images(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        if !valid_image(entry.get::<ImageSetting>()?) {
            return Err(invalid_image(entry));
        }
    }
    Ok(())
}

fn validate_panels(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let panel = entry.get::<ImagePanel>()?;
        if panel.label.trim().is_empty()
            || panel.capability.trim().is_empty()
            || !valid_image(&panel.image)
        {
            return Err(invalid_image(entry));
        }
    }
    Ok(())
}

fn valid_image(image: &ImageSetting) -> bool {
    !image.directory.is_empty() && (1..=10 * 1024 * 1024).contains(&image.max_bytes)
}

fn invalid_image(entry: &Entry) -> RegistryError {
    RegistryError::Contribution(format!(
        "invalid image setting {} at {}:{}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

/// Rejects `.manage_capability(...)` on any key registered in `IMAGE_SETTINGS`
/// while image settings remain operator-only.
pub fn validate_image_delegation(
    catalog: &bilibi_module_registry::Catalog,
) -> bilibi_module_registry::Result<()> {
    let mut delegated = std::collections::HashSet::new();
    for entry in catalog.entries::<bilibi_settings::Setting>(bilibi_settings::DEFINITIONS)? {
        if entry
            .get::<bilibi_settings::Setting>()?
            .manage_capability()
            .is_some()
        {
            delegated.insert(entry.id);
        }
    }
    for entry in catalog.entries::<ImageSetting>(IMAGE_SETTINGS)? {
        if delegated.contains(entry.id) {
            return Err(RegistryError::Contribution(format!(
                "image setting {} at {}:{} cannot declare manage_capability while image settings are operator-only",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}

inventory::submit! { Consumer::new::<ImageSetting>(IMAGE_SETTINGS, "base/settings_editor", validate_images) }
inventory::submit! { Consumer::new::<ImagePanel>(IMAGE_PANELS, "base/settings_editor", validate_panels) }

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/settings_editor",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(VOCABULARY, "base/settings_editor", provenance!(), &VocabularyContribution {
    domains: &["base"],
    verbs: &[],
    capabilities: &[
        CapabilityDefinition::platform(GLOBAL_MANAGE),
        CapabilityDefinition::tenant(COMPANY_MANAGE),
        CapabilityDefinition::tenant(USER_MANAGE),
        CapabilityDefinition::tenant(SUPPORT_OVERRIDE_MANAGE),
        // The tenant's own settings are tenant setup (ADR 36).
        CapabilityDefinition::tenant(TENANT_VIEW).setup(),
        CapabilityDefinition::tenant(TENANT_MANAGE).setup(),
        CapabilityDefinition::tenant(SECRET_VIEW),
    ],
    roles: &[],
    system_principals: &[],
}) }
inventory::submit! { Contribution::new(ROUTES, "settings.global", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/system/settings", service: "base/settings_editor.pages",
    operation: "global", access: Access::OperatorCapability(GLOBAL_MANAGE), framed: true,
}) }
// One Global image setting as a control on its owner's page (see
// `image_panel`), served by the page's service. Global, so the operator's;
// the panel asks the setting's own `ImagePanel` capability.
inventory::submit! { Contribution::new(EMBEDS, IMAGE_EMBED, provenance!(), &Embed {
    slot: "settings.image", context: EmbedContext::Record { kind: "setting" },
    service: "base/settings_editor.pages", operation: "image", access: Access::Operator,
}) }
// Same id, so pins and the menu inspector keep naming it.
bilibi_menu::contribute!(
    "base/settings_editor",
    bilibi_menu::MenuItem::page("admin.system.settings", "Settings", "/system/settings")
        .under("admin.system")
        .icon("settings-cog")
        .requires(bilibi_menu::Requirement::Capability(GLOBAL_MANAGE))
        .order(10)
);

inventory::submit! {
    Module { id: "base/settings_editor", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/tenancy", "base/party_ids", "base/authz", "base/audit", "base/agent_api", "base/locale", "base/settings", "base/step_up", "base/ui", "base/menu", "base/media", "base/labels"],
        migrations: &[
            ("base-settings-editor-001-image-slots-backfill", include_str!("../migrations/001-image-slots-backfill.sql")),
            ("base-settings-editor-002-company-identity-image-slots-backfill", include_str!("../migrations/002-company-identity-image-slots-backfill.sql")),
        ],
        services: &[Service { id: "base/settings_editor.agent", factory: |services| {
            let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
            let settings: Arc<bilibi_settings::Settings> = services.get("base/settings.store")?;
            let parties: Arc<bilibi_tenancy::PartyProofs> = services.get("base/tenancy.parties")?;
            let step_up: Arc<bilibi_step_up::StepUp> = services.get(bilibi_step_up::SERVICE)?;
            let image_entries = catalog.entries::<ImageSetting>(IMAGE_SETTINGS)?;
            validate_image_delegation(&catalog)?;
            choices::validate(&catalog)?;
            let images: std::collections::HashMap<_, _> = image_entries.iter().map(|entry| Ok((entry.id, entry.get::<ImageSetting>()?))).collect::<bilibi_module_registry::Result<_>>()?;
            let panels = catalog.entries::<ImagePanel>(IMAGE_PANELS)?.iter().map(|entry| Ok((entry.id, entry.get::<ImagePanel>()?))).collect::<bilibi_module_registry::Result<_>>()?;
            let instances = Arc::new(bilibi_system_instance::Instances::new(
                settings.clone(),
                services.get("base/database.mutations")?,
                step_up.clone(),
                services.get("bootstrap.composition")?,
            ));
            if !agent::bind(settings.clone(), parties.clone(), step_up.clone(), images.clone())
                || !operator_agent::bind(
                    settings,
                    parties,
                    step_up,
                    services.get(bilibi_media::SERVICE)?,
                    services.get("base/locale.locales")?,
                    instances,
                    images,
                    panels,
                )
            {
                return Err(RegistryError::Service("base/settings_editor agent operations were bound twice".into()));
            }
            Ok(Arc::new(()))
        }}, Service { id: "base/settings_editor.pages", factory: |services| {
            let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
            let settings: Arc<bilibi_settings::Settings> = services.get("base/settings.store")?;
            let image_entries = catalog.entries::<ImageSetting>(IMAGE_SETTINGS)?;
            validate_image_delegation(&catalog)?;
            choices::validate(&catalog)?;
            Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, Error>(Arc::new(web::Pages::new(web::Core {
                settings,
                boundary: services.get("base/database.mutations")?,
                parties: services.get("base/tenancy.parties")?,
                step_up: services.get(bilibi_step_up::SERVICE)?,
                media: services.get(bilibi_media::SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                images: image_entries.iter().map(|entry| Ok((entry.id, entry.get::<ImageSetting>()?))).collect::<bilibi_module_registry::Result<_>>()?,
                choices: catalog.entries::<ChoiceSetting>(CHOICE_SETTINGS)?.iter().map(|entry| Ok((entry.id, entry.get::<ChoiceSetting>()?))).collect::<bilibi_module_registry::Result<_>>()?,
                panels: catalog.entries::<ImagePanel>(IMAGE_PANELS)?.iter().map(|entry| Ok((entry.id, entry.get::<ImagePanel>()?))).collect::<bilibi_module_registry::Result<_>>()?,
            })))))
        } }],
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "base/settings_editor.pages", bilibi_module_registry::Provenance { module: "base/settings_editor", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "base/settings_editor.pages",
    contracts: &[
        ("save_settings", operator_agent::SETTING_SET),
        ("save_settings", operator_agent::SETTING_CLEAR),
        ("restore_defaults", operator_agent::SETTINGS_RESTORE),
        ("save_settings", company_agent::COMPANY_SET),
        ("save_settings", company_agent::COMPANY_RESTORE),
        ("restore_defaults", company_agent::COMPANY_RESTORE),
        ("save_image_setting", operator_agent::IMAGE_SET),
        ("remove_image_setting", operator_agent::IMAGE_REMOVE),
    ],
    pending: bilibi_module_registry::contributions::Pending::Multiple(&[
        bilibi_module_registry::contributions::Pending::Temporary {
            events: &["save_image_setting"],
            reason: "Storing an uploaded image puts its bytes into Media outside a contract before image.set persists the setting.",
            issue: "https://github.com/BelimbingProject/bilibi/issues/1011",
        },
        bilibi_module_registry::contributions::Pending::HumanOnly {
            events: &["save_secret_setting"],
            reason: "Secret setting values are entered directly by a human operator so plaintext secrets never enter agent context.",
        },
    ]),
}) }
