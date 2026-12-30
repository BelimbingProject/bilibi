//! The History of the place pages.
use crate::{PAGES_SERVICE, UPDATE};
use bilibi_authz::history::{HistorySet, Shows};

bilibi_authz::page_history!(
    "core/geonames",
    PAGES_SERVICE,
    ["postcodes"],
    Shows::Sets(&[HistorySet::new(
        "geonames_postcode_override",
        "Postcode",
        &["country_iso", "postcode"],
        &[UPDATE]
    )])
);
bilibi_authz::page_history!(
    "core/geonames",
    PAGES_SERVICE,
    ["admin1"],
    Shows::None("Lists imported places, which nobody edits.")
);
bilibi_authz::page_history!(
    "core/geonames",
    PAGES_SERVICE,
    ["countries"],
    Shows::None("A country's local name is reference data, which the audit log does not record.")
);
