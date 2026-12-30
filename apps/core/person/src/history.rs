//! The History of the contact pages.
use crate::{web::SERVICE, UPDATE};
use bilibi_authz::history::{Editors, Shows};

bilibi_authz::page_history!(
    "core/person",
    SERVICE,
    ["detail"],
    Shows::Record {
        kinds: &["person"],
        id: "id",
        editors: Editors::AnyOf {
            keys: &[UPDATE],
            table: "persons",
        },
    }
);
bilibi_authz::page_history!(
    "core/person",
    SERVICE,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/person",
    SERVICE,
    ["create"],
    Shows::None("The record does not exist until the form is saved.")
);
