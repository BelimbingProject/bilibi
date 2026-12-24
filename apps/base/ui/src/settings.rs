//! Personal settings navigation. Every page uses the
//! same layout and typed active tab, including the pages owned by
//! `core/agent` and `base/search`.
use crate::Tab;

/// The active section of the signed-in account's settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsTab {
    Profile,
    Password,
    TwoFactor,
    Notifications,
    Appearance,
    Search,
    Customisations,
    AiConnections,
    CalendarFeed,
    Sessions,
    Ownership,
}

/// One navigation source for every personal settings page: its tab, id, label
/// and address.
const PAGES: [(SettingsTab, &str, &str, &str); 11] = [
    (
        SettingsTab::Profile,
        "settings-nav-profile",
        "Profile",
        "/settings/profile",
    ),
    (
        SettingsTab::Password,
        "settings-nav-password",
        "Password",
        "/settings/password",
    ),
    (
        SettingsTab::TwoFactor,
        "settings-nav-two-factor",
        "2FA",
        "/settings/two-factor",
    ),
    (
        SettingsTab::Notifications,
        "settings-nav-notifications",
        "Notifications",
        "/settings/notifications",
    ),
    (
        SettingsTab::Appearance,
        "settings-nav-appearance",
        "Theme",
        "/settings/appearance",
    ),
    (
        SettingsTab::Search,
        "settings-nav-search",
        "Search",
        "/settings/search",
    ),
    (
        SettingsTab::Customisations,
        "settings-nav-customisations",
        "Customisations",
        "/settings/customisations",
    ),
    (
        SettingsTab::AiConnections,
        "settings-nav-ai-connections",
        "AI Connect",
        "/settings/ai-connections",
    ),
    (
        SettingsTab::CalendarFeed,
        "settings-nav-calendar-feed",
        "Calendar",
        "/settings/calendar-feed",
    ),
    (
        SettingsTab::Sessions,
        "settings-nav-sessions",
        "Sessions",
        "/settings/sessions",
    ),
    (
        SettingsTab::Ownership,
        "settings-nav-ownership",
        "Ownership",
        "/settings/ownership",
    ),
];

/// Where the personal settings pages live, as the page search names it.
pub const SETTINGS_LOCATION: [&str; 2] = ["Account", "My settings"];

impl SettingsTab {
    pub fn tabs(&self, show_ownership: bool) -> Vec<Tab<'static>> {
        PAGES
            .into_iter()
            .filter(|(section, _, _, _)| *section != SettingsTab::Ownership || show_ownership)
            .map(|(section, id, label, href)| Tab {
                id,
                ..Tab::link(href, label, *self == section)
            })
            .collect()
    }
    /// Every personal settings page as (label, address), in tab order.
    pub fn pages() -> [(&'static str, &'static str); 11] {
        PAGES.map(|(_, _, label, href)| (label, href))
    }
}
