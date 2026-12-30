//! The History of Authz's own pages.
use crate::{
    history::{Editors, HistorySet, Shows},
    restrictions, roles, step_up_web,
};

const PAGES: &str = "base/authz.pages";

crate::page_history!(
    "base/authz",
    PAGES,
    ["role"],
    Shows::Record {
        kinds: &["authz.role", "authz.role_capability"],
        id: "id",
        editors: Editors::AnyOf {
            keys: &[roles::UPDATE],
            table: "roles",
        },
    }
);
crate::page_history!(
    "base/authz",
    PAGES,
    ["roles"],
    Shows::None("Each role opens a page with its own History.")
);
crate::page_history!(
    "base/authz",
    PAGES,
    ["role-create"],
    Shows::None("The role does not exist until the form is saved.")
);
crate::page_history!(
    "base/authz",
    PAGES,
    ["decision-logs"],
    Shows::None("A log of access checks, which nobody edits.")
);
crate::page_history!(
    "base/authz",
    PAGES,
    ["field-restrictions"],
    Shows::Sets(&[HistorySet::new(
        "authz.field_restriction",
        "Field restriction",
        &["table_id", "field_id"],
        &[restrictions::MANAGE]
    )])
);
crate::page_history!(
    "base/authz",
    PAGES,
    ["step-up"],
    Shows::Sets(&[
        step_up(
            "2FA on protected actions",
            &[("scope", "tenant"), ("key", bilibi_step_up::POLICY_KEY)]
        ),
        step_up(
            "Minutes before asking again",
            &[("scope", "tenant"), ("key", bilibi_step_up::WINDOW_KEY)]
        ),
        step_up(
            "Hours before always asking again",
            &[("scope", "tenant"), ("key", bilibi_step_up::CAP_KEY)]
        ),
    ])
);
const fn step_up(
    title: &'static str,
    setting: &'static [(&'static str, &'static str)],
) -> HistorySet {
    HistorySet::new("base/settings", title, &[], &[step_up_web::MANAGE]).holding(setting)
}
