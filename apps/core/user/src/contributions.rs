//! The shell consumes a contributed bell; Base UI never imports Core User.
//! `/notifications` is the bell's full list.
//! The account's self-service pages are discovered routes served by
//! `core/user.pages`; Web establishes the session before dispatching.
use bilibi_authz::{CapabilityDefinition as C, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_module_registry::{
    contributions::{
        Access, CredentialPath, Embed, EmbedContext, Method, PageSection, Route, CREDENTIAL_PATHS,
        EMBEDS, PAGE_SECTIONS, ROUTES,
    },
    Contribution, Provenance,
};
use bilibi_settings::{Definition, ScopeKind, Setting, Validator, DEFINITIONS};

/// Belimbing's durable account-administration keys. K9 asks `view` to read an account's links and
/// `update` for the link commands; K13/K16 bind the rest to their screens.
pub const LIST: &str = "admin.user.list";
pub const VIEW: &str = "admin.user.view";
pub const CREATE: &str = "admin.user.create";
pub const UPDATE: &str = "admin.user.update";
pub const DELETE: &str = "admin.user.delete";
pub const INVITE: &str = "admin.user.invite";
pub const DESK_MANAGE: &str = "admin.user.desk.manage";
pub use crate::two_factor::recovery::CAPABILITY as RESET_TWO_FACTOR;
const READ: &[&str] = &[LIST, VIEW];
const ALL: &[&str] = &[
    crate::alert_agent::SEND,
    LIST,
    VIEW,
    CREATE,
    UPDATE,
    DELETE,
    INVITE,
    DESK_MANAGE,
    RESET_TWO_FACTOR,
    crate::sso::config::MANAGE,
];
// An external identity's subject is masked wherever its recorded changes are shown.
inventory::submit! { Contribution::new(bilibi_audit::SENSITIVE_FIELDS, "core/user.external_identity", Provenance { module: "core/user", source: file!(), line: line!() }, &bilibi_audit::SensitiveFields {
    kind: crate::privacy::EXTERNAL_IDENTITY_KIND, fields: &["subject"],
}) }

// The two user-management roles, and the tenant owner's share.
inventory::submit! { Contribution::new(VOCABULARY, "core/user", Provenance { module: "core/user", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &["core"], verbs: &["invite", "two-factor-reset", "deliver", "send"],
    // Listing, reading, inviting accounts and managing desks are tenant setup (ADR 36).
    capabilities: &[C::tenant(LIST).setup(), C::tenant(VIEW).setup(), C::tenant(CREATE), C::tenant(UPDATE), C::tenant(DELETE), C::tenant(INVITE).setup(), C::tenant(DESK_MANAGE).setup(), C::tenant(RESET_TWO_FACTOR), C::platform(crate::reset::MANAGE_LIFETIME), C::tenant(crate::sso::config::MANAGE), C::tenant(crate::alert_agent::SEND).describe("Send a colleague an alert through an AI connection"), C::tenant(crate::alerts::DELIVER).describe("Send people their notifications by email or another channel they chose"), C::tenant(crate::alerts::EMAIL_DELIVER).describe("Send the approval, reminder and security emails about waiting work and accounts")],
    roles: &[
        RoleDefinition::job("user_viewer", "User Viewer", "Read-only access to user management.", READ),
        RoleDefinition::job("user_editor", "User Editor", "Read-write access to user management.", ALL),
        RoleDefinition::job("tenant_owner", "Tenant Owner", "Contributed system role; reconciled explicitly", ALL),
        // Runs the tenant's people and desks without owning it: list and read
        // accounts, update ordinary staff accounts and their Person links (the
        // picker is admin.person.list), and give or take a desk. No account
        // creation, invitation, deletion or credential key.
        RoleDefinition::extension("tenant_admin", &[LIST, VIEW, UPDATE, DESK_MANAGE, crate::alert_agent::SEND]),
        RoleDefinition::job("alert_sender", "Alert sender", "Sends alerts to colleagues through an AI connection.", &[crate::alert_agent::SEND]),
    ],
    system_principals: &[bilibi_authz::SystemPrincipalDefinition { name: crate::alerts::PRINCIPAL, capabilities: &[crate::alerts::DELIVER, crate::alerts::EMAIL_DELIVER] }],
}) }
inventory::submit! { Contribution::new(bilibi_authz::ORDINARY_JOBS, "core/user", Provenance { module: "core/user", source: file!(), line: line!() },
    &bilibi_authz::OrdinaryJobs(&["alert_sender"]),
) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/user.reset-password", Provenance { module: "core/user", source: file!(), line: line!() }, &CredentialPath { path: "/reset-password/{token}" }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/user.verify-email", Provenance { module: "core/user", source: file!(), line: line!() }, &CredentialPath { path: "/verify-email/{token}" }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/user.accept-invitation", Provenance { module: "core/user", source: file!(), line: line!() }, &CredentialPath { path: "/accept/{token}" }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/user.resend-invitation", Provenance { module: "core/user", source: file!(), line: line!() }, &CredentialPath { path: "/accept/{token}/resend" }) }
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/user.portal-reset-password", Provenance { module: "core/user", source: file!(), line: line!() }, &CredentialPath { path: "/portal/reset/{token}" }) }

// The `admin.user` menu entry for the tenant-wide `/users` index.
bilibi_menu::contribute!(
    "core/user",
    bilibi_menu::MenuItem::page("admin.user", "Users", "/users")
        .under("admin")
        .icon("users")
        .requires(bilibi_menu::Requirement::Capability(LIST))
        .order(30)
);

// What Core User puts in the Grid catalog:
// the `users` table, its link to the Person it names and the inbound
// many-link back to the accounts.
static GRID: bilibi_grid::GridContribution = bilibi_grid::GridContribution {
    record_fields: &[bilibi_grid::RecordFields { table: "users", fields: crate::record_fields::ALL }],
    tables: &[bilibi_grid::TableDecl::new("users", "Users", LIST,
        bilibi_grid::Source::tenant("SELECT u.id,u.name,COALESCE(u.work_email,i.email) AS email,CASE WHEN u.work_email IS NULL THEN i.email_verified_at WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at END AS email_verified_at,u.created_at,u.updated_at,u.person_id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.deleted_at IS NULL AND u.kind='staff'"), "id", &[
            bilibi_grid::Field::new("id", "ID", bilibi_grid::FieldType::Integer),
            bilibi_grid::Field::record(crate::record_fields::NAME),
            bilibi_grid::Field::record(crate::record_fields::EMAIL),
            bilibi_grid::Field::record(crate::record_fields::EMAIL_VERIFIED_AT),
            bilibi_grid::Field::record(crate::record_fields::CREATED_AT),
            bilibi_grid::Field::record(crate::record_fields::UPDATED_AT),
            bilibi_grid::Field::record(crate::record_fields::PERSON_ID).hidden(),
        ]).label_field("name").time_field("created_at").record_types(&["user"]).list_address("/users")],
    links: &[
        bilibi_grid::LinkDecl::on("person", "Person", bilibi_grid::LinkKind::One, "users", "person_id", "persons", "id"),
        bilibi_grid::LinkDecl::on("accounts", "Accounts", bilibi_grid::LinkKind::Many, "persons", "id", "users", "person_id"),
    ],
};
bilibi_grid::contribute!("core/user", "user.grid", &GRID);

fn profile_image_accepts(value: &serde_json::Value) -> bool {
    value.is_null()
        || value
            .as_i64()
            .is_some_and(|asset_id| asset_id.is_positive())
}
inventory::submit! {
    Contribution::new(DEFINITIONS, crate::PROFILE_IMAGE_KEY, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
        value_type: bilibi_settings::ValueType::Integer, scopes: &[ScopeKind::User], default: || serde_json::Value::Null,
        nullable: true, encrypted: false, minimum: Some(1.0), maximum: None,
        validator: Some(Validator { accepts: profile_image_accepts, message: "must name a stored profile image" }),
        editor: None,
    }))
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.invite", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/users/invite", service: "core/user.pages", operation: "invite", access: Access::Capability(INVITE), framed: true,
    })
}

fn invitation_days_accepts(value: &serde_json::Value) -> bool {
    value.as_i64().is_some_and(|days| (1..=60).contains(&days))
}
inventory::submit! {
    Contribution::new(DEFINITIONS, crate::INVITATION_DAYS_KEY, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
        value_type: bilibi_settings::ValueType::Integer, scopes: &[ScopeKind::Tenant], default: || serde_json::json!(7),
        nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(60.0),
        validator: Some(Validator { accepts: invitation_days_accepts, message: "must be from 1 to 60 days" }),
        editor: None,
    }))
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.detail", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/users/{id}", service: "core/user.pages", operation: "detail", access: Access::Capability(VIEW), framed: true,
    })
}

// The signed-in account's own name, email and landing page; the session alone names the account.
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.profile", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/settings/profile", service: crate::account_ui::PROFILE_SERVICE, operation: "profile", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.ownership", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/settings/ownership", service: "core/user.pages", operation: "ownership", access: Access::SignedIn, framed: true,
    })
}
// `ui.landing_menu_id`: the menu page a sign-in opens, at the
// account's own scope; the profile page validates it against the menu the
// account can reach, since the definition can only bound its shape.
fn landing_accepts(value: &serde_json::Value) -> bool {
    value
        .as_str()
        .is_some_and(|id| id.len() <= 255 && !id.contains(char::is_control))
}
inventory::submit! {
    Contribution::new(DEFINITIONS, crate::accounts::LANDING_KEY, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
        value_type: bilibi_settings::ValueType::String, scopes: &[ScopeKind::User], default: || serde_json::json!(""),
        nullable: false, encrypted: false, minimum: None, maximum: None,
        validator: Some(Validator { accepts: landing_accepts, message: "must name a menu page" }),
        editor: None,
    }))
}

inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.password", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/settings/password", service: "core/user.pages", operation: "password", access: Access::SignedIn, framed: true,
    })
}

// Authenticator two-factor (`crate::two_factor`): the account's own setup
// page, and the step-up prompt the host's `Access::StepUp` guard sends a
// browser to. Signed in only: each acts on the session's own account.
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.two_factor", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method: Method::Get, path: crate::TWO_FACTOR_PATH, service: "core/user.pages", operation: "two_factor", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.two_factor.setup", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method: Method::Get, path: crate::SETUP_PATH, service: "core/user.pages", operation: "setup_two_factor", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.two_factor.confirm", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method: Method::Get, path: crate::CONFIRM_PATH, service: "core/user.pages", operation: "confirm_access", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.appearance", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/settings/appearance", service: "core/user.pages", operation: "appearance", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/user.settings.notifications", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: crate::alerts::SETTINGS_PATH, service: "core/user.pages", operation: "notification_settings", access: Access::SignedIn, framed: true,
    })
}

// No capability: the page and its writes act only on the signed-in account.
inventory::submit! {
    Contribution::new(ROUTES, "core/user.notifications.index", Provenance { module: "core/user", source: file!(), line: line!() }, &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/notifications", service: "core/user.pages", operation: "notifications", access: Access::SignedIn, framed: true,
    })
}

// The account panels other owners' pages mount by embed id (`crate::panels`;
// `user.company-sso`, `user.person-accounts`, `user.company-desks`,
// `user.user-desks`, `user.dashboard-users`, `user.dashboard-people`).
// `user.company-sso` is gated by `admin.user.sso.manage`; the Person accounts
// panel by `admin.user.view`, whose link controls then prove
// `admin.user.update` per write. Both desk panels are gated by
// `admin.company.view` and prove `core.user.desk.set` per write.
// The dashboard embeds stay signed-in only: the entry's capability offers the
// widget and the panel shows an em dash without it (see `base/dashboard`).
macro_rules! embed {
    ($id:literal, $slot:literal, $context:expr, $operation:literal, $access:expr) => {
        inventory::submit! {
            Contribution::new(EMBEDS, $id, Provenance { module: "core/user", source: file!(), line: line!() }, &Embed {
                slot: $slot, context: $context, service: "core/user.pages", operation: $operation, access: $access,
            })
        }
    };
}
embed!(
    "user.company-sso",
    "company.administration.sso",
    EmbedContext::Record {
        kind: "core/company"
    },
    "company_sso",
    Access::Capability(crate::sso::config::MANAGE)
);
embed!(
    "user.person-accounts",
    "person.accounts",
    EmbedContext::Record {
        kind: "core/person"
    },
    "person_accounts",
    Access::Capability(VIEW)
);
embed!(
    "user.dashboard-missing-desks",
    "dashboard.missing-desks",
    EmbedContext::Dashboard,
    "dashboard_missing_desks",
    Access::SignedIn
);
bilibi_dashboard::contribute!(
    "core/user",
    bilibi_dashboard::Widget::new(
        "missing-desks",
        "Missing desks",
        "user.dashboard-missing-desks"
    )
    .section()
    .on_default_home()
    .requires(DESK_MANAGE)
    .refresh(15_000)
);
embed!(
    "user.dashboard-users",
    "dashboard.users",
    EmbedContext::Dashboard,
    "dashboard_users",
    Access::SignedIn
);
embed!(
    "user.dashboard-people",
    "dashboard.people",
    EmbedContext::Dashboard,
    "dashboard_people",
    Access::SignedIn
);
bilibi_dashboard::contribute!(
    "core/user",
    bilibi_dashboard::Widget::new("base-dashboard-user-stats", "Users", "user.dashboard-users")
        .order(20)
        .requires(LIST)
        .refresh(60_000)
);
bilibi_dashboard::contribute!(
    "core/user",
    bilibi_dashboard::Widget::new(
        "recent-users",
        "People in this workspace",
        "user.dashboard-people"
    )
    .section()
    .order(20)
    .requires(LIST)
    .refresh(60_000)
);

// The top-bar bell. Web renders and mounts every `EmbedContext::Shell`
// contribution itself, keyed by the slot's element id (`app-notifications`).
inventory::submit! {
    Contribution::new(EMBEDS, "core/user.notifications", Provenance { module: "core/user", source: file!(), line: line!() }, &Embed {
        slot: "shell.notifications", context: EmbedContext::Shell, service: "core/user.pages", operation: "bell", access: Access::SignedIn,
    })
}

embed!(
    "user.company-desks",
    "company.desks",
    EmbedContext::Record {
        kind: "core/company"
    },
    "company_desks",
    Access::Capability(bilibi_company::VIEW)
);
embed!(
    "user.user-desks",
    "user.desks",
    EmbedContext::Record { kind: "core/user" },
    "user_desks",
    Access::Capability(bilibi_company::VIEW)
);

// Staff dropped on a company's Desks panel open the same Add desks review as
// its button. The panel lives on the company record page, so the target has no
// page of its own to link from a source row.
bilibi_records::drop_target!(
    "core/user",
    bilibi_records::DropTarget {
        id: crate::panels::COMPANY_DESKS_TARGET,
        service: "core/user.pages",
        contract: "core.user.desk.set",
        capability: DESK_MANAGE,
        path: bilibi_records::DropTarget::NO_PAGE,
        label: "Add desks",
        accepts: &["user"],
        max: 1,
    }
);

macro_rules! settings_section {
    ($name:ident, $tab:literal, $anchor:literal, $title:literal $(, $keyword:literal)*) => {
        pub(crate) const $name: PageSection = PageSection {
            route: concat!("core/user.settings.", $tab),
            title: $title,
            anchor: $anchor,
            keywords: &[$($keyword),*],
            query: None,
        };
        inventory::submit! {
            Contribution::new(PAGE_SECTIONS, concat!("core/user.", $anchor), Provenance {
                module: "core/user", source: file!(), line: line!()
            }, &$name)
        }
    };
}

settings_section!(
    PROFILE_PICTURE,
    "profile",
    "profile-picture",
    "Picture",
    "profile picture",
    "avatar",
    "photo"
);
settings_section!(
    PROFILE_DETAILS,
    "profile",
    "profile-details",
    "Details",
    "profile details",
    "name",
    "email"
);
settings_section!(
    LANGUAGE,
    "appearance",
    "appearance-locale",
    "Language and region",
    "locale"
);
settings_section!(
    TIME_ZONE,
    "appearance",
    "appearance-timezone-mode",
    "Time zone display",
    "timezone"
);
