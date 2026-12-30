//! The installation's own brand in place of Bilibi's: a display name, a logo
//! and an accent, kept as three installation settings. See README.md for the
//! contract.
mod email;
mod operations;
mod web;

use bilibi_authz::{CapabilityDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::Db;
use bilibi_media::Media;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageSection, PageWrites, Pending, Route, PAGE_SECTIONS,
        PAGE_WRITES, ROUTES,
    },
    Contribution, Module, Provenance, Service,
};
use bilibi_settings::{
    Definition, ScopeKind, Setting, Settings, Validator, ValueType, DEFINITIONS,
};
use bilibi_ui::{Accent, Brand};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::GenericClient;

pub const SERVICE: &str = "base/branding.brand";
/// Changing the installation's name, logo and accent: the platform operator's.
pub const MANAGE: &str = "admin.system.branding.manage";
pub const NAME_KEY: &str = "branding.name";
pub const LOGO_KEY: &str = "branding.logo";
pub const ACCENT_KEY: &str = "branding.accent";
/// The largest logo. Media's own limit still applies.
pub const LOGO_MAX_BYTES: u64 = 1_048_576;
/// The longest display name, in characters.
pub const NAME_MAX_CHARS: usize = 40;

/// A display name: short, one line, and never able to pose as an address,
/// because mail carries it as the sender name (`base/mail`).
pub fn valid_name(name: &str) -> bool {
    name.trim() == name
        && name.chars().count() <= NAME_MAX_CHARS
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '@' | '<' | '>' | '"'))
}
fn name_accepts(value: &Value) -> bool {
    value.as_str().is_some_and(valid_name)
}
fn logo_accepts(value: &Value) -> bool {
    value.is_null() || value.as_i64().is_some_and(i64::is_positive)
}
fn accent_accepts(value: &Value) -> bool {
    value.as_str().and_then(Accent::parse).is_some()
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/branding",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, NAME_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Global],
    default: || json!(""), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: name_accepts, message: "Enter a name of up to 40 characters without @, quotes or angle brackets." }),
    editor: None,
})) }
inventory::submit! { Contribution::new(DEFINITIONS, LOGO_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global],
    default: || Value::Null, nullable: true, encrypted: false,
    minimum: Some(1.0), maximum: None,
    validator: Some(Validator { accepts: logo_accepts, message: "must name a stored logo image" }),
    editor: None,
})) }
// The logo control of the Brand page (`web.rs`): no System Settings row.
inventory::submit! { Contribution::new(bilibi_settings_editor::IMAGE_PANELS, LOGO_KEY, provenance!(), &bilibi_settings_editor::ImagePanel {
    label: "Logo", capability: MANAGE,
    image: bilibi_settings_editor::ImageSetting { directory: "branding", max_bytes: LOGO_MAX_BYTES },
}) }
inventory::submit! { Contribution::new(DEFINITIONS, ACCENT_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Global],
    default: || json!(Accent::Lime.as_str()), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: accent_accepts, message: "Enter one of: lime, teal, cyan, indigo, violet, fuchsia." }),
    editor: None,
})) }

inventory::submit! { Contribution::new(VOCABULARY, "base/branding", provenance!(), &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[CapabilityDefinition::platform(MANAGE)], roles: &[], system_principals: &[],
}) }

/// What the installation set, before any link is signed.
pub(crate) struct Stored {
    pub name: String,
    pub logo: Option<i64>,
    pub accent: Accent,
}

/// The brand facade: one read for every page, with or without a session.
pub struct Branding {
    pub(crate) settings: Arc<Settings>,
    pub(crate) media: Arc<Media>,
}

impl Branding {
    pub(crate) async fn stored(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> bilibi_database::Result<Stored> {
        let values = self
            .settings
            .get_globals(client, &[NAME_KEY, LOGO_KEY, ACCENT_KEY])
            .await?;
        let name = values
            .get(NAME_KEY)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let logo = values.get(LOGO_KEY).and_then(Value::as_i64);
        let accent = values
            .get(ACCENT_KEY)
            .and_then(Value::as_str)
            .and_then(Accent::parse)
            .unwrap_or_default();
        Ok(Stored { name, logo, accent })
    }

    pub async fn accent(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> bilibi_database::Result<Accent> {
        let accent = self.settings.get_global(client, ACCENT_KEY).await?;
        Ok(accent.as_str().and_then(Accent::parse).unwrap_or_default())
    }

    /// The brand to draw on `client`'s connection. A logo that cannot be
    /// served (removed, quarantined, or no operator tenant yet) is left out:
    /// a page without its logo is still a page.
    pub async fn resolve(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> bilibi_database::Result<Brand> {
        let stored = self.stored(client).await?;
        let logo = self.logo_url(client, stored.logo).await?;
        Ok(Brand {
            name: stored.name,
            logo,
            accent: stored.accent,
        })
    }

    /// [`Branding::resolve`] on the unit's connection, never failing a page: a
    /// read that fails is logged and the page carries Bilibi's own brand.
    pub async fn current(&self, db: &Db) -> Brand {
        let resolved = async {
            let client = db.get().await?;
            self.resolve(&**client).await
        };
        match resolved.await {
            Ok(brand) => brand,
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: brand lookup failed: {error:?}"
                );
                Brand::default()
            }
        }
    }

    /// A signed Media link to the logo. The image belongs to the platform
    /// operator's tenant, which is the only one that may set it.
    async fn logo_url(
        &self,
        client: &(impl GenericClient + Sync),
        asset: Option<i64>,
    ) -> bilibi_database::Result<Option<String>> {
        let Some(asset) = asset else {
            return Ok(None);
        };
        let Some(operator) = bilibi_tenancy::platform_operator(client).await? else {
            return Ok(None);
        };
        match self
            .media
            .tenant_stream_url(client, operator.id, asset)
            .await
        {
            Ok(url) => Ok(Some(url)),
            Err(bilibi_media::Error::Database(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }
}

inventory::submit! { Module {
    id: "base/branding", layer: bilibi_module_registry::Layer::Base,
    dependencies: &["base/module_registry", "base/database", "base/tenancy", "base/authz", "base/agent_api", "base/settings", "base/settings_editor", "base/media", "base/mail", "base/labels", "base/menu", "base/ui"],
    migrations: &[],
    services: &[Service { id: SERVICE, factory: |services| {
        let branding = Arc::new(Branding {
            settings: services.get("base/settings.store")?,
            media: services.get(bilibi_media::SERVICE)?,
        });
        services.get::<bilibi_mail::Mailer>(bilibi_mail::SERVICE)?.bind_brand(branding.clone())?;
        operations::bind(branding.clone())?;
        Ok(branding)
    }}, Service { id: web::PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, bilibi_database::Error>(Arc::new(web::Pages {
        branding: services.get(SERVICE)?,
        contracts: services.get(bilibi_agent_api::page::SERVICE)?,
    })))) }],
} }

// The Brand page: the platform operator's, like every change to the brand.
inventory::submit! { Contribution::new(ROUTES, "base/branding.index", provenance!(), &Route {
    company_scope: CompanyScope::Tenant, method: Method::Get, path: web::INDEX, service: web::PAGES,
    operation: "index", access: Access::OperatorCapability(MANAGE), framed: true,
}) }
// A name or accent change is a contract agents call; the logo control is the
// settings editor's image panel, with that module's page writes.
inventory::submit! { Contribution::new(PAGE_WRITES, web::PAGES, provenance!(), &PageWrites {
    service: web::PAGES,
    contracts: &[
        ("save_field", "base.branding.set"),
        ("save_field", "base.branding.restore"),
        ("set_accent", "base.branding.set"),
        ("set_accent", "base.branding.restore"),
    ],
    pending: Pending::None,
}) }
// Page search finds the page by its parts, not only by its name.
inventory::submit! { Contribution::new(PAGE_SECTIONS, "base/branding.identity", provenance!(), &PageSection {
    route: "base/branding.index", title: "Name and logo", anchor: "brand-identity-card",
    keywords: &["logo", "display name", "wordmark", "white label", "branding"], query: None,
}) }
inventory::submit! { Contribution::new(PAGE_SECTIONS, "base/branding.accent", provenance!(), &PageSection {
    route: "base/branding.index", title: "Accent colour", anchor: "brand-accent-card",
    keywords: &["accent", "colour", "color", "theme colour", "branding"], query: None,
}) }
bilibi_menu::contribute!(
    "base/branding",
    bilibi_menu::MenuItem::page("admin.brand", "Brand", web::INDEX)
        .icon("swatch")
        .under("admin.customisations")
        .requires(bilibi_menu::Requirement::Capability(MANAGE))
        .order(61)
);

use bilibi_authz::history::{HistorySet, Shows};
bilibi_authz::page_history!(
    "base/branding",
    web::PAGES,
    ["index"],
    Shows::Sets(&[
        brand("Name", &[("scope", "global"), ("key", NAME_KEY)]),
        brand("Logo", &[("scope", "global"), ("key", LOGO_KEY)]),
        brand("Accent colour", &[("scope", "global"), ("key", ACCENT_KEY)]),
    ])
);
const fn brand(
    title: &'static str,
    setting: &'static [(&'static str, &'static str)],
) -> HistorySet {
    HistorySet::new("base/settings", title, &[], &[MANAGE]).holding(setting)
}
