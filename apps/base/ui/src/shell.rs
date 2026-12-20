//! Shared authenticated chrome. Owners supply already-authorized navigation and
//! account metadata; no identity or capability decision is made by a template.
//! Theme, time display and pins are the account's own (Core User); the
//! company shown is the one the session works in and the companies offered
//! are the ones the host says the person reaches (Web's `shell.rs`).
use crate::forms::{field_base_class, Field, InputKind};
use crate::Html;
use askama::Template;

#[derive(Clone, Debug)]
pub struct DisplayPreferences {
    pub theme: String,
    pub mode: String,
    pub timezone: String,
    /// The shell should save `local` time display if this device reports a
    /// zone. Set only while the person has no stored mode.
    pub capture_timezone: bool,
}
impl Default for DisplayPreferences {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            mode: "company".into(),
            timezone: "UTC".into(),
            capture_timezone: false,
        }
    }
}
impl DisplayPreferences {
    /// The theme toggles as (value, label, pressed).
    pub fn themes(&self) -> [(&'static str, &'static str, bool); 3] {
        [("light", "Light"), ("dark", "Dark"), ("system", "System")]
            .map(|(value, label)| (value, label, self.theme == value))
    }
    /// The time-display choices as (value, label, detail, pressed), in
    /// Company time names its zone.
    pub fn modes(&self) -> [(&'static str, &'static str, &str, bool); 3] {
        [
            ("company", "Company time", self.timezone.as_str()),
            ("local", "This device's local time", ""),
            ("utc", "Stored UTC", ""),
        ]
        .map(|(value, label, detail)| (value, label, detail, self.mode == value))
    }
    pub fn mode_label(&self) -> &str {
        match self.mode.as_str() {
            "utc" => "UTC",
            "local" => "Local",
            _ => "Company",
        }
    }
}

/// A visible menu node. Build it from Menu::visible_tree, never the full catalog.
#[derive(Clone, Debug)]
pub struct NavNode {
    pub id: String,
    pub label: String,
    pub icon: String,
    pub route: Option<String>,
    pub active: bool,
    pub children: Vec<NavNode>,
}
impl NavNode {
    fn contains_active(&self) -> bool {
        self.active || self.children.iter().any(Self::contains_active)
    }
    fn render(&self, tileable: bool, pinnable: bool, open: bool) -> askama::Result<Html> {
        let children = navigation_options(&self.children, tileable, pinnable, None)?;
        Html::render(&NavBranch {
            node: self,
            dom_id: self.id.replace('.', "-"),
            expanded: self.contains_active() || open,
            children,
            pinnable,
            tileable: tileable && self.route.as_deref() != Some("/workspace"),
        })
    }
}
pub fn navigation(nodes: &[NavNode], tileable: bool) -> askama::Result<Html> {
    // With no page of the menu active (the dashboard and other pages outside
    // it), open the group that holds the home modules, so they are one click
    // away. Core is that group.
    let open = if nodes.iter().any(NavNode::contains_active) {
        None
    } else {
        nodes.iter().position(|node| node.id == "core")
    };
    navigation_options(nodes, tileable, true, open)
}
/// The shell's own rows without sidebar-only pin/tile controls, for specimens.
pub fn navigation_unpinned(nodes: &[NavNode]) -> askama::Result<Html> {
    navigation_options(nodes, false, false, None)
}
fn navigation_options(
    nodes: &[NavNode],
    tileable: bool,
    pinnable: bool,
    open: Option<usize>,
) -> askama::Result<Html> {
    nodes
        .iter()
        .enumerate()
        .map(|(index, node)| node.render(tileable, pinnable, open == Some(index)))
        .collect()
}
#[derive(Template)]
#[template(path = "navigation.html")]
struct NavBranch<'a> {
    node: &'a NavNode,
    dom_id: String,
    expanded: bool,
    children: Html,
    tileable: bool,
    pinnable: bool,
}

/// One company the top bar's switcher offers: an explicit live desk the host
/// proved for the person. `current` marks the workplace of this request;
/// `archived` marks a desk whose company is read-only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanyChoice {
    pub id: i64,
    pub name: String,
    pub current: bool,
    pub archived: bool,
    pub image_url: Option<String>,
}

/// One live tenant membership the top bar's tenant switcher offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TenantChoice {
    pub id: i64,
    pub name: String,
    pub current: bool,
}

/// The tenant switcher is shown only when an ordinary session has more than
/// one live membership. Impersonated sessions receive an empty list. The host
/// supplies `csrf` for the form and `path` as the active page address to carry
/// across the switch.
pub fn tenant_bar(
    current: &str,
    tenants: &[TenantChoice],
    csrf: &str,
    path: &str,
) -> askama::Result<Html> {
    Html::render(&TenantBar {
        current,
        tenants,
        csrf,
        path,
    })
}

#[derive(Template)]
#[template(path = "tenant_bar.html")]
struct TenantBar<'a> {
    current: &'a str,
    tenants: &'a [TenantChoice],
    csrf: &'a str,
    path: &'a str,
}

/// Past this many companies the switcher adds a type-to-find box.
const COMPANY_FILTER_FROM: usize = 8;

/// The top bar's company switcher (`templates/company_bar.html`): the
/// company the session works in (`current`, `None` for no desk) and the
/// person's desks. With one desk or on a tenant-wide page (`tenant_wide`) when
/// a desk is active, it is a plain label; when `current` is `None` and no
/// switcher is shown, nothing is rendered. An archived company
/// (`current_archived`, `CompanyChoice::archived`) carries an "Archived"
/// badge: its records read, and nothing in it can be changed. The host
/// supplies `csrf` for the form and `path` as the address to return to after
/// a switch.
pub fn company_bar(
    current: Option<&str>,
    current_archived: bool,
    current_image_url: Option<&str>,
    companies: &[CompanyChoice],
    csrf: &str,
    path: &str,
    tenant_wide: bool,
) -> askama::Result<Html> {
    let filter = (companies.len() > COMPANY_FILTER_FROM).then(|| {
        // A plain text field: a search field would add the browser's own
        // clear "×" inside the narrow panel.
        Field::named("app-company-filter")
            .kind(InputKind::Text)
            .placeholder("Find a desk…")
            .aria_label("Find a desk")
            .autocomplete("off")
            .wrapper_class("mb-0")
            .class(field_base_class(false, "px-3"))
            .attr("data-company-filter", "")
            .attr("aria-controls", "app-company-options")
    });
    let current_image = Html::render(&crate::IdentityImage::company(current_image_url))?;
    let companies = companies
        .iter()
        .map(|company| {
            Ok(RenderedCompanyChoice {
                id: company.id,
                name: &company.name,
                current: company.current,
                archived: company.archived,
                image: Html::render(&crate::IdentityImage::company(company.image_url.as_deref()))?,
            })
        })
        .collect::<askama::Result<Vec<_>>>()?;
    Html::render(&CompanyBar {
        current,
        current_archived,
        current_image,
        companies: &companies,
        csrf,
        path,
        filter,
        tenant_wide,
    })
}
#[derive(Template)]
#[template(path = "company_bar.html")]
struct CompanyBar<'a> {
    current: Option<&'a str>,
    current_archived: bool,
    current_image: Html,
    companies: &'a [RenderedCompanyChoice<'a>],
    csrf: &'a str,
    path: &'a str,
    filter: Option<Field>,
    tenant_wide: bool,
}
struct RenderedCompanyChoice<'a> {
    id: i64,
    name: &'a str,
    current: bool,
    archived: bool,
    image: Html,
}

/// Display-only scope. The host must obtain operator standing from an explicit
/// proof; a tenant ID or administrator role never implies it.
pub struct ShellContext<'a> {
    /// Whose name the sidebar header carries: the installation's own, or Bilibi's.
    pub brand: &'a crate::Brand,
    pub user: &'a str,
    pub email: &'a str,
    pub tenant: &'a str,
    pub tenant_id: i64,
    pub user_id: i64,
    /// The company the session works in (`Scope::current_company`): the chosen,
    /// remembered or first live desk; `None` when no desk is selected.
    pub current_company: Option<String>,
    /// Its id, stamped on the shell root as `data-company-id` so the live
    /// socket binds to the company this page was rendered under
    /// (`assets/live.js` sends it when it opens `/live`).
    pub company_id: Option<i64>,
    /// The top bar's company label or switcher, from `company_bar`.
    pub company_bar: Html,
    /// The signed-in account's uploaded picture or initials fallback.
    pub user_image: Html,
    /// The previous sign-in summary and link to the account's active sessions.
    /// Empty while an operator is viewing as another account.
    pub session_security: Html,
    /// The installation-level tenant switcher, before the tenant's desk.
    pub tenant_bar: Html,
    pub platform_operator: bool,
    /// The operator tenant stands on no primary company yet: the status bar
    /// links to `/setup/platform-operator`.
    pub operator_company_missing: bool,
    /// The operator's name while this session views as `user`
    /// (`current_scope.impersonator`): draws the "Viewing as" strip with its
    /// exit, locks the display controls and pins, and names the operator in
    /// the account panel, so both acting identities stay on screen.
    pub impersonator: Option<&'a str>,
    pub csrf: &'a str,
    pub preferences: DisplayPreferences,
    pub navigation: Html,
    /// Core owns the bell. This slot permits its later embedded live panel.
    pub notifications: Html,
    /// The status bar's centre: the AI tag and its panel, Core Agent Access's
    /// `shell.ai` embed (`StatusbarTag`), empty when no module contributes it.
    pub ai: Html,
    pub diagnostics: Html,
    pub home: &'a str,
    pub served_routes: String,
    /// The account's pins as JSON (`[{id,label,url,icon,sort_order}]`), already
    /// limited to pages this deployment serves.
    pub pins: String,
    /// The distinct icon names of those pins. The shell renders each as a
    /// `<template data-pin-icon>` glyph, so `assets/shell.js` can draw a pin
    /// with the icon it was stored with. The page-header pin stores none, so
    /// its pin borrows the glyph of the sidebar row for its address, if any.
    pub pin_icons: Vec<String>,
    /// The application or working-build identity supplied by the host.
    pub version: Option<VersionBadge>,
    /// The saved instance role when it is not production (`Dev` or
    /// `Staging`), drawn as a status-bar badge beside the version. Production
    /// is the normal case and shows none.
    pub role_badge: Option<Html>,
    pub can_view_software: bool,
    /// The open page's controls in the top bar, left of the bell
    /// (`topbar_actions` slot), from `Page::topbar_actions`.
    pub topbar_actions: Html,
    /// The page search dialog (`page_search`) over the pages the person may
    /// open, opened by the top bar's search button or `/`.
    pub page_search: Html,
}
impl ShellContext<'_> {
    pub fn initials(&self) -> String {
        self.user
            .split_whitespace()
            .take(2)
            .filter_map(|part| part.chars().next())
            .collect::<String>()
            .to_uppercase()
    }
    pub fn feedback_kind(&self) -> crate::Field {
        crate::Field::named("kind")
            .id("app-feedback-kind")
            .label("Kind")
            .kind(crate::InputKind::Select)
            .value("friction")
            .options(vec![
                crate::Choice::new("Bug", "bug"),
                crate::Choice::new("Friction", "friction"),
                crate::Choice::new("Idea", "idea"),
            ])
    }
    pub fn feedback_summary(&self) -> crate::Field {
        crate::Field::named("summary")
            .id("app-feedback-summary")
            .label("Summary")
            .required()
    }
    pub fn feedback_details(&self) -> crate::Field {
        crate::Field::named("details")
            .id("app-feedback-details")
            .label("Details (optional)")
            .kind(crate::InputKind::Textarea)
    }
}

/// One component row in the status-bar build info popover (e.g. `Platform` / `6d68a07`).
pub struct VersionComponent {
    pub name: String,
    pub commit: String,
}

/// The status bar version. `text` is the short form; `title` describes the build.
/// A `built` instant is written after both, so each then ends where its time
/// begins (`build ` and `Nightly build, `).
pub struct VersionBadge {
    pub text: String,
    pub title: String,
    pub built: Option<BuildTime>,
    pub components: Vec<VersionComponent>,
}

/// When a build was made. The badge shows it as `mmdd-hh:mm` (`build`) or
/// `hh:mm` (`time`) and the tooltip as the one date and time format with its
/// zone; both follow the top-bar time zone, and the browser formats the
/// `local` mode (`assets/datetime.js`).
pub struct BuildTime {
    /// The `assets/datetime.js` format of the badge's own time: `build` for
    /// `mmdd-hh:mm`, `time` for `hh:mm`.
    pub format: &'static str,
    /// The badge's short time in the company zone and in UTC.
    pub short_company: String,
    pub short_utc: String,
    pub instant: crate::flex_table::Instant,
}

#[derive(Template)]
#[template(path = "shell.html")]
pub struct AppShell<'a> {
    pub context: &'a ShellContext<'a>,
    pub live: bool,
    pub body_digest: &'a str,
    pub body: &'a str,
}

#[derive(Template)]
#[template(path = "framed.html")]
pub struct Framed<'a> {
    pub body: &'a str,
    pub live: bool,
    pub body_digest: &'a str,
    pub tenant_id: i64,
    pub user_id: i64,
    /// The company the page was rendered under (`data-company-id`), as the
    /// full shell stamps it.
    pub company_id: Option<i64>,
    pub preferences: &'a DisplayPreferences,
    pub csrf: &'a str,
    pub impersonating: bool,
}

/// A signed-in review without workspace navigation. It keeps the guarded live
/// root and the account's display preferences, but draws only the wordmark,
/// the installation banner and the review card.
#[derive(Template)]
#[template(path = "standalone_review.html")]
pub struct StandaloneReview<'a> {
    pub body: &'a str,
    pub brand: &'a crate::Brand,
    pub live: bool,
    pub body_digest: &'a str,
    pub tenant_id: i64,
    pub user_id: i64,
    pub company_id: Option<i64>,
    pub preferences: &'a DisplayPreferences,
    pub csrf: &'a str,
    pub impersonating: bool,
}

/// An explicit navigation into another tenant using the same checked POST as
/// the top-bar switcher. The destination must be a registered workspace page.
#[derive(Template)]
#[template(path = "tenant_switch_button.html")]
pub struct TenantSwitchButton<'a> {
    pub id: &'a str,
    pub csrf: &'a str,
    pub tenant: i64,
    pub destination: &'a str,
    /// A role chosen in the destination tenant, never the source page's record.
    pub role: Option<i64>,
    pub label: &'a str,
}

/// Primary "+ Feedback" button that opens the shell's shared feedback dialog
/// (`data-feedback-open`) without a server round-trip.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::create_button(noun="Feedback", id=id, class=class, button_type="button", feedback_open=true) %}{% endcall %}"#,
    ext = "html"
)]
pub struct FeedbackButton<'a> {
    pub id: &'a str,
    pub class: &'a str,
}
