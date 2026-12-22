//! Currencies and exchange rates as Core master data: the ISO 4217 list, the
//! currencies each tenant has used, a base currency, dated rates and the one
//! conversion every module shares. A Domain may depend on Core but never on
//! another Domain, so a list kept in one Domain could not be shared.
//! Contract: `README.md`; decision: ADR 08.
mod display;
mod facade;
mod operations;
mod places;
mod web;

pub use facade::{
    normalize, Checked, Conversion, Currencies, Currency, Path, Quote, Rate, RateInput, RateQuery,
    Refusal, Request, Unusable, NOTE_MAX, RATE_PLACES,
};
/// Civil dates in this API are `jiff::civil::Date`; this saves a caller the
/// extra dependency edge.
pub use jiff::civil::Date;
pub use operations::{DISPLAY_READ, DISPLAY_SET};
pub use places::{Places, Share, TooManyDecimals};
pub use rust_decimal::Decimal;

use bilibi_authz::{CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_module_registry::{
    contributions::{
        Access, Embed, EmbedContext, Method, PageWrites, Pending, Route, Seed, SeedAction,
        SeedMode, EMBEDS, PAGE_WRITES, ROUTES, SEEDS,
    },
    Contribution, Layer, Module, Provenance, Service,
};
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, Settings, Validator, ValueType, DEFINITIONS,
};
use serde_json::{json, Value};
use std::sync::Arc;

/// The registry service of the facade.
pub const SERVICE: &str = "core/currency.currencies";
/// The Currencies page (two tabs: base currency, exchange rates) and the
/// Appearance display-currency embed.
pub(crate) const PAGES: &str = "core/currency.pages";

/// See the currency list, the rates and the conversion.
pub const VIEW: &str = "admin.currency.view";
/// Choose the base currency.
pub const MANAGE: &str = "admin.currency.manage";
/// Add, change and delete exchange rates.
pub const RATES_MANAGE: &str = "admin.currency.rates.manage";

/// The base currency's setting: a code, for the tenant or one company; null
/// until set.
pub const BASE_KEY: &str = "currency.base";
/// The signed-in account's preferred display currency: a code, or null to
/// follow the record or reporting currency.
pub const DISPLAY_KEY: &str = "currency.display";
/// How old a rate may be and still be used, in days; 0 means no limit.
pub const MAX_AGE_KEY: &str = "currency.rates.max_age_days";

pub const CURRENCIES_PATH: &str = "/currencies";

pub const MIGRATION: (&str, &str) = (
    "core-currency-001-currency",
    include_str!("../migrations/001-currency.sql"),
);

pub const MIGRATION_COMMON_NAMES: (&str, &str) = (
    "core-currency-002-common-names",
    include_str!("../migrations/002-common-names.sql"),
);

pub const MIGRATION_USED: (&str, &str) = (
    "core-currency-003-used-currencies",
    include_str!("../migrations/003-used-currencies.sql"),
);

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/currency",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Module {
        id: "core/currency", layer: Layer::Core,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/tenancy", "base/authz", "base/settings", "base/ui", "base/agent_api", "base/bulk_data", "base/labels", "base/menu", "base/party_ids", "core/address", "core/company", "base/datetime", "base/locale"],
        migrations: &[MIGRATION, MIGRATION_COMMON_NAMES, MIGRATION_USED],
        services: &[
            Service { id: SERVICE, factory: |services| {
                let currencies = Arc::new(Currencies {
                    settings: services.get::<Settings>("base/settings.store")?,
                });
                operations::bind( currencies.clone())?;
                Ok(currencies)
            } },
            Service { id: PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, bilibi_database::Error>(Arc::new(web::Pages {
                currencies: services.get(SERVICE)?,
                settings: services.get("base/settings.store")?,
                addresses: services.get("core/address.addresses")?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            })))) },
        ],
    }
}

inventory::submit! { Contribution::new(VOCABULARY, "core/currency", provenance!(), &VocabularyContribution {
    domains: &[],
    verbs: &[],
    capabilities: &[
        CapabilityDefinition::tenant(VIEW),
        CapabilityDefinition::tenant(MANAGE),
        CapabilityDefinition::tenant(RATES_MANAGE),
    ],
    roles: &[
        RoleDefinition { code: "tenant_owner", name: "Tenant Owner", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[VIEW, MANAGE, RATES_MANAGE] },
    ],
    system_principals: &[],
}) }

// The ISO 4217 list, installed once by `bilibi-web seed-production`. A later
// version adds new codes and marks withdrawn ones under its own version.
inventory::submit! { Contribution::new(SEEDS, "core/currency.iso4217-v1", provenance!(), &Seed {
    version: "currencies-iso4217-v1",
    mode: SeedMode::Production,
    action: SeedAction::Sql(include_str!("../seeds/iso4217-v1.sql")),
}) }

// Common names (`RMB` for CNY). Its id sorts after `iso4217-v1`, so on a fresh
// database the rows exist when it runs.
inventory::submit! { Contribution::new(SEEDS, "core/currency.iso4217-v2-common-names", provenance!(), &Seed {
    version: "currencies-iso4217-v2",
    mode: SeedMode::Production,
    action: SeedAction::Sql(include_str!("../seeds/iso4217-v2.sql")),
}) }

fn code_or_null(value: &Value) -> bool {
    value.is_null()
        || value
            .as_str()
            .is_some_and(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()))
}
// The page and `core.currency.base.set` are the operator UI for the base
// currency: they refuse a withdrawn currency and mark the chosen one used,
// which a settings form would not know.
inventory::submit! { Contribution::new(DEFINITIONS, BASE_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Tenant, ScopeKind::Company], default: || Value::Null, nullable: true, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: code_or_null, message: "Use a three-letter currency code such as MYR." }),
    editor: None,
})) }
// My settings › Appearance and `core.currency.display.set` are the UI for an
// account's preferred display currency: they refuse withdrawn codes.
inventory::submit! { Contribution::new(DEFINITIONS, DISPLAY_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::User], default: || Value::Null, nullable: true, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: code_or_null, message: "Use a three-letter currency code such as MYR." }),
    editor: None,
})) }
inventory::submit! { Contribution::new(DEFINITIONS, MAX_AGE_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Tenant], default: || json!(7), nullable: false, encrypted: false,
    minimum: Some(0.0), maximum: Some(3650.0), validator: None,
    editor: Some(Editor { group: "Currencies", label: "Oldest usable exchange rate (days)", help: "Ignore rates older than this many days (0 for no limit).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }

inventory::submit! { Contribution::new(ROUTES, "core/currency.currencies", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: CURRENCIES_PATH, service: PAGES, operation: "currencies",
    access: Access::Capability(VIEW), framed: true,
}) }

inventory::submit! { Contribution::new(EMBEDS, "core/currency.appearance-display", provenance!(), &Embed {
    slot: "settings.appearance",
    context: EmbedContext::Record { kind: "settings.appearance" },
    service: PAGES,
    operation: "appearance_display",
    access: Access::SignedIn,
}) }

// Every write goes through the contracts agents call.
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("save_base", "core.currency.base.set"),
        ("use_suggestion", "core.currency.base.set"),
        ("save_company_base", "core.currency.base.set"),
        ("save_display_currency", DISPLAY_SET),
        ("create_rate", "core.currency.rates.set"),
        ("save_rate", "core.currency.rates.set"),
        ("delete_rate", "core.currency.rates.delete"),
    ],
    pending: Pending::None,
}) }

// One item: the page's tabs hold the base currency and the exchange rates.
bilibi_menu::contribute!(
    "core/currency",
    bilibi_menu::MenuItem::page("admin.currency", "Currencies", CURRENCIES_PATH)
        .under("admin")
        .icon("currency-dollar")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(55)
);
