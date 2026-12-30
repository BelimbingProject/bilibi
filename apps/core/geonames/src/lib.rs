//! Global geographic reference data: countries, first-level divisions,
//! postcodes and cities. Migrations install a bundled country and Admin1
//! snapshot; cities and postcodes require an operator import. See `README.md`.
mod contributions;
mod corrections;
mod download;
mod history;
mod importer;
mod lookup;
mod model;
mod names;
mod operations;
mod query;
mod reference_data;
mod refresh;
mod web;

pub use contributions::{LIST, UPDATE, VIEW};
pub use lookup::{
    country_known, country_summary, format_ambiguous_admin1, normalize_iso, Admin1Resolution,
    CountryField, Geonames,
};
pub use model::*;
pub use query::*;

pub use contributions::{ADMIN1_PATH, COUNTRIES_PATH, POSTCODES_PATH};
pub(crate) use corrections::FieldError;
pub use corrections::{PostcodeDraft, PostcodeWriteError, Provenance};
pub use download::{DownloadFailure, DownloadStatus, FallbackCause};
pub use importer::ImportFailure;
pub use names::NameWriteError;
pub use reference_data::{
    default_cache_dir, Dataset, DatasetReport, ImportError, ImportOptions, ReferenceImport, Target,
    DEFAULT_BASE_URL, DEFAULT_POSTCODES_URL, IMPORT_SERVICE, USAGE,
};

use bilibi_database::MutationBoundary;
use bilibi_integration::Integration;
use bilibi_module_registry::{Layer, Module, Service};
use std::sync::Arc;

/// Whether `value` has the shape of a postal code: non-empty, starting and
/// ending with an ASCII letter or digit, and containing only ASCII letters,
/// digits, spaces or hyphens.
pub fn is_valid_postcode(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    let last = rest.last().copied().unwrap_or(first);
    first.is_ascii_alphanumeric()
        && last.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'-'))
}

/// The registry service id of the lookup API.
pub const SERVICE: &str = "core/geonames.lookup";
/// The registry service id of the three index screens.
pub const PAGES_SERVICE: &str = "core/geonames.pages";
pub const MIGRATION: (&str, &str) = (
    "core-geonames-001",
    include_str!("../migrations/001-geonames.sql"),
);
pub const MIGRATION_OVERRIDES: (&str, &str) = (
    "core-geonames-002",
    include_str!("../migrations/002-postcode-overrides.sql"),
);

inventory::submit! {
    Module {
        id: "core/geonames", layer: Layer::Core,
        dependencies: &["base/table_columns", "base/module_registry", "base/agent_api", "base/database", "base/authz", "base/grid", "base/integration", "base/tenancy", "base/ui", "base/menu", "base/datetime", "base/locale"],
        migrations: &[MIGRATION, MIGRATION_OVERRIDES, (
            "core-geonames-003-countries-admin1",
            include_str!("../migrations/003-countries-admin1.sql"),
        )],
        services: &[
            Service { id: SERVICE, factory: |services| {
                let geonames = Arc::new(Geonames::new(
                    services.get::<MutationBoundary>("base/database.mutations")?,
                ));
                operations::bind(geonames.clone())?;
                Ok(geonames)
            } },
            Service { id: IMPORT_SERVICE, factory: |services| {
                let importer = Arc::new(ReferenceImport::new(
                    services.get::<Integration>(bilibi_integration::SERVICE)?,
                ));
                refresh::bind(Arc::new(refresh::Refresh {
                    importer: importer.clone(),
                    background: services.get(bilibi_database::BACKGROUND)?,
                }))?;
                Ok(importer)
            } },
            Service { id: PAGES_SERVICE, factory: |services| {
                Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, bilibi_database::Error>(Arc::new(web::Pages {
                    geonames: services.get(SERVICE)?,
                    contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                    display: services.get("base/datetime.display")?,
                    locales: services.get("base/locale.locales")?,
                    views: services.get(bilibi_grid::PAGE_VIEWS)?,
                }))))
            } },
        ],
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "core/geonames.pages", bilibi_module_registry::Provenance { module: "core/geonames", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "core/geonames.pages",
    contracts: &[
        ("save-country-name", operations::COUNTRY),
        ("save-admin1-name", operations::ADMIN1),
        ("save-postcode", operations::POSTCODE_NEW),
        ("save-postcode", operations::POSTCODE_EDIT),
        ("save-postcode-place", operations::POSTCODE_EDIT),
        ("update-countries", refresh::COUNTRIES),
        ("update-admin1", refresh::ADMIN1),
        ("import-postcodes", refresh::POSTCODES),
        ("update-postcodes", refresh::POSTCODES),
    ],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_table_columns::owned_table! { "core/geonames",
    bilibi_table_columns::OwnedTable::new("geonames_countries")
        .named(bilibi_table_columns::NameSource::Column("country"))
        .labels(&[
            ("geoname_id", "GeoNames ID"),
            ("iso", "Two-letter code"),
            ("iso3", "Three-letter code"),
            ("iso_numeric", "Number code"),
            ("postal_code_format", "Postcode format"),
            ("postal_code_regex", "Postcode pattern"),
            ("tld", "Internet domain"),
        ])
}

bilibi_table_columns::owned_table! { "core/geonames",
    bilibi_table_columns::OwnedTable::new("geonames_admin1")
        .named(bilibi_table_columns::NameSource::Column("name"))
}
