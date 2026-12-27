//! The bounded tenant-wide Users administration index: one read facade, [`list_users`], and the
//! `/users` page over it. Revocation calls Core User's invitation command.
//!
//! Visibility is the scope's tenant: every live staff account of the tenant,
//! with its explicit desks and visible roles. Accounts without desks remain
//! listed so an administrator can still reach them.
mod bulk_desks;
mod cells;
mod query;
mod web;

use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use std::time::SystemTime;
use tokio_postgres::GenericClient;

pub const SERVICE: &str = "core/user.administration-pages";
pub const PATH: &str = "/users";
/// Page sizes and bounds for this index.
pub const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];
pub const MAX_PAGE: u64 = 1_000_000;
pub const MAX_SEARCH_BYTES: usize = 255;
pub const MAX_ROLE_IDS: usize = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sort {
    Name,
    Email,
    Desks,
    CreatedAt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Membership {
    Active,
    Disabled,
    Invited,
}
impl Membership {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "active" => Self::Active,
            "disabled" => Self::Disabled,
            "invited" => Self::Invited,
            _ => return None,
        })
    }

    fn database_value(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Invited => "invited",
        }
    }
}
impl Sort {
    pub fn parse(key: &str) -> Option<Self> {
        Some(match key {
            "name" => Self::Name,
            "email" => Self::Email,
            "desks" => Self::Desks,
            "created_at" => Self::CreatedAt,
            _ => return None,
        })
    }
}

/// Strict normalized options; the web adapter bounds untrusted input first.
#[derive(Clone, Debug)]
pub struct Options {
    /// `None` disables search; at most [`MAX_SEARCH_BYTES`].
    pub search: Option<String>,
    /// OR semantics; at most [`MAX_ROLE_IDS`] unique positive ids.
    pub role_ids: Vec<i64>,
    pub membership: Option<Membership>,
    pub reset_requested: bool,
    pub sort: Sort,
    pub descending: bool,
    /// One-based, at most [`MAX_PAGE`].
    pub page: u64,
    /// One of [`PAGE_SIZES`].
    pub page_size: u64,
}

/// One UI-safe role summary of a listed account.
#[derive(Clone, Debug)]
pub struct Role {
    pub id: i64,
    pub name: String,
    pub code: Option<String>,
    pub is_system: bool,
}

/// One UI-safe entry with its live desk names and visible roles.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub created_at: SystemTime,
    pub desks: Option<String>,
    pub roles: Vec<Role>,
    pub membership: Membership,
    pub invitation: Option<i64>,
    /// The open invitation's email delivery, once the transport answered.
    pub invitation_delivery: Option<crate::InvitationDelivery>,
    pub reset_requested_at: Option<SystemTime>,
    pub two_factor_enabled: bool,
    pub can_reset: bool,
}

pub struct Page {
    pub entries: Vec<Entry>,
    pub total_entries: u64,
}

/// One statement, one page. Authorizes `admin.user.list` for the scope first;
/// the page's route guard has checked the same key, and a live event is
/// checked again here. `companies` are the companies the actor may see
/// (`bilibi_authz::grants::Grants::visible_companies`): a row shows its
/// system roles and the custom roles those companies own, as
/// `bilibi_authz::roles::list` does.
pub async fn list_users(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    options: &Options,
) -> Result<Page> {
    filtered_users(client, scope, companies, options, false).await
}

async fn filtered_users(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    options: &Options,
    without_desk: bool,
) -> Result<Page> {
    if options
        .search
        .as_ref()
        .is_some_and(|s| s.is_empty() || s.len() > MAX_SEARCH_BYTES)
        || options.role_ids.len() > MAX_ROLE_IDS
        || options.role_ids.iter().any(|id| *id <= 0)
        || options.page == 0
        || options.page > MAX_PAGE
        || !PAGE_SIZES.contains(&options.page_size)
    {
        return Err(Error::Invalid);
    }
    bilibi_authz::authorize_key(client, scope, crate::LIST).await?;
    query::list(client, scope, companies, options, without_desk).await
}

pub(crate) fn service(
    services: &bilibi_module_registry::Services,
) -> bilibi_module_registry::Result<bilibi_module_registry::Value> {
    Ok(std::sync::Arc::new(bilibi_ui::page::PageService::<
        Scope,
        Error,
    >(std::sync::Arc::new(
        web::Pages {
            users: services.get("core/user.accounts")?,
            grants: services.get("base/authz.grants")?,
            records: services.get(bilibi_records::SERVICE)?,
            views: services.get(bilibi_grid::PAGE_VIEWS)?,
            contracts: services.get(bilibi_agent_api::page::SERVICE)?,
            display: services.get("base/datetime.display")?,
            locales: services.get("base/locale.locales")?,
        },
    ))))
}

/// At most 100 unique positive ids, in the order given; anything else is dropped.
pub(super) fn normalize_role_ids<'a>(values: impl Iterator<Item = &'a str>) -> Vec<i64> {
    let mut ids = Vec::new();
    for value in values {
        let Some(id) = bilibi_ui::params::positive_id(Some(value.trim())) else {
            continue;
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
        if ids.len() == MAX_ROLE_IDS {
            break;
        }
    }
    ids
}

/// The typed text cut to 255 bytes on a character boundary.
pub(super) fn bounded_search(text: &str) -> String {
    let mut end = text.len().min(MAX_SEARCH_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

inventory::submit! {
    bilibi_module_registry::Contribution::new(
        bilibi_module_registry::contributions::ROUTES, "core/user.index",
        bilibi_module_registry::Provenance { module: "core/user", source: file!(), line: line!() },
        &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
            method: bilibi_module_registry::contributions::Method::Get, path: PATH, service: SERVICE, operation: "index",
            access: bilibi_module_registry::contributions::Access::Capability(crate::LIST), framed: true,
        })
}

// ADR 01 gap, listed so it stays visible: these pages still write through
// the facade rather than an operation contract (`base/agent_api` page).
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, SERVICE, bilibi_module_registry::Provenance { module: "core/user", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: SERVICE,
    contracts: &[("grid", "base.grid.view.save"), ("grid", "base.grid.view.delete"), ("reset_two_factor", crate::two_factor::recovery::RESET), ("revoke", crate::invitations_agent::REVOKE), ("resend", crate::invitations_agent::RESEND), ("delete", crate::account_agent::REMOVE_MEMBERSHIP), ("repair_desk", "core.user.desk.set"), ("assign_desks", "core.user.desk.set")],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }
