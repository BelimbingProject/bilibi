//! Portal roles column cells, modal rendering, and list/column helpers for the
//! staff Customer portal page (`src/web.rs`).
use crate::{facade::Status, web::fields, PORTAL_ROLE};
use askama::Template;
use bilibi_authz::grants::PortalRoleInfo;
use bilibi_database::{Error, Result};
use bilibi_ui::{Badge, BadgeKind, BuiltinColumn, FlashMap, Html, Toggle};
use std::collections::HashMap;

pub(crate) fn request_builtins() -> Vec<BuiltinColumn> {
    let column = |field: bilibi_ui::RecordField| field.builtin().expect("request column");
    vec![
        column(fields::NAME),
        column(fields::EMAIL),
        column(fields::COMPANY_NAME),
        column(fields::REQUESTED),
    ]
}

pub(crate) fn account_builtins() -> Vec<BuiltinColumn> {
    let column = |field: bilibi_ui::RecordField| field.builtin().expect("account column");
    vec![
        column(fields::NAME),
        column(fields::EMAIL),
        column(fields::COMPANY),
        column(fields::ROLES),
        column(fields::ACCESS),
    ]
}

pub(crate) fn builtins() -> Vec<BuiltinColumn> {
    let column = |field: bilibi_ui::RecordField| field.builtin().expect("invitation column");
    let mut expires = column(fields::EXPIRES);
    expires.kind = bilibi_ui::ColumnType::Datetime;
    vec![
        column(fields::NAME),
        column(fields::EMAIL),
        column(fields::COMPANY),
        column(fields::STATUS),
        expires,
    ]
}

pub(crate) fn status_badge(status: Status) -> BadgeKind {
    match status {
        Status::Pending => BadgeKind::Warning,
        Status::Accepted => BadgeKind::Success,
        Status::Revoked | Status::Expired => BadgeKind::Neutral,
        Status::Undelivered | Status::Bounced => BadgeKind::Danger,
    }
}

pub(crate) fn summary(
    id: &str,
    errors: &std::collections::BTreeMap<String, Vec<String>>,
    labels: &[(&str, &str, &str)],
) -> bilibi_ui::ErrorSummary {
    let mut summary = bilibi_ui::ErrorSummary::new(id);
    for (key, target, label) in labels {
        for error in errors.get(*key).into_iter().flatten() {
            summary.push(*target, bilibi_ui::error_sentence(label, error));
        }
    }
    summary
}

pub(crate) fn optional_id<T>(
    value: Option<&String>,
    make: impl Fn(i64) -> Option<T>,
) -> Result<Option<T>> {
    match value.map(String::as_str).map(str::trim) {
        None | Some("") => Ok(None),
        Some(raw) => raw
            .parse::<i64>()
            .ok()
            .and_then(make)
            .map(Some)
            .ok_or(Error::Invalid),
    }
}

/// Renders the Roles cell badges for one customer account row.
pub(crate) fn role_badges(assigned: &[String], names: &HashMap<&str, &str>) -> Result<Html> {
    if assigned.is_empty() {
        return Ok(Html::text("—"));
    }
    let mut cell = Html::EMPTY;
    for (idx, code) in assigned.iter().enumerate() {
        if idx > 0 {
            cell.push(&Html::text(" "));
        }
        let label = names.get(code.as_str()).copied().unwrap_or(code.as_str());
        let badge = Html::render(&Badge {
            kind: BadgeKind::Neutral,
            dot: false,
            class: "",
            body: Html::text(label),
        })
        .map_err(|_| Error::Internal)?;
        cell.push(&badge);
    }
    Ok(cell)
}

pub(crate) struct RoleRow {
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) toggle: Html,
}

#[derive(Template)]
#[template(path = "portal_roles_modal.html")]
struct RolesModal<'a> {
    flash: FlashMap<'a>,
    account_name: &'a str,
    account_email: &'a str,
    base_name: &'a str,
    has_base: bool,
    extra_roles: Vec<RoleRow>,
}

/// Loads the customer account and renders the "Portal roles" modal when open.
pub(crate) async fn load_modal(
    access: &crate::facade::PortalService,
    db: &bilibi_database::Db,
    scope: &bilibi_tenancy::Scope,
    flash: FlashMap<'_>,
    roles_account: &mut Option<i64>,
    can_manage: bool,
) -> Result<Html> {
    let Some(account_id) = (*roles_account).filter(|_| can_manage) else {
        return Ok(Html::EMPTY);
    };
    let client = db.get().await?;
    let Some(account) = bilibi_user::customer_account(&**client, scope, account_id, false).await?
    else {
        *roles_account = None;
        return Ok(Html::EMPTY);
    };
    let all_roles = access.all_portal_roles();
    let assigned = access
        .account_roles(&**client, scope, &[account_id])
        .await?
        .remove(&account_id)
        .unwrap_or_default();
    render_modal(flash, &account, &all_roles, &assigned)
}

/// Resolves event metadata and display label for a portal role toggle event.
pub(crate) fn role_event_spec(
    access: &crate::facade::PortalService,
    action: &str,
    role: &str,
) -> (&'static str, &'static str, String) {
    let (event, contract, verb) = if action == "grant_portal_role" {
        (
            "grant_portal_role",
            crate::operations::ACCOUNT_ROLE_GRANT,
            "Assigned",
        )
    } else {
        (
            "revoke_portal_role",
            crate::operations::ACCOUNT_ROLE_REVOKE,
            "Removed",
        )
    };
    let label = access
        .extra_portal_roles()
        .into_iter()
        .find(|item| item.code == role)
        .map_or_else(|| role.to_owned(), |item| item.name);
    (event, contract, format!("{verb} {label}."))
}

pub(crate) fn contract_error(error: bilibi_agent_api::Error) -> Error {
    match error {
        bilibi_agent_api::Error::Backend(error) => error,
        bilibi_agent_api::Error::Forbidden => Error::Forbidden,
        bilibi_agent_api::Error::NotFound => Error::NotFound,
        bilibi_agent_api::Error::InvalidInput(_) => Error::Invalid,
        _ => Error::Internal,
    }
}

/// Renders the "Portal roles" modal for one customer account.
pub(crate) fn render_modal(
    flash: FlashMap<'_>,
    account: &bilibi_user::CustomerAccount,
    all_roles: &[PortalRoleInfo],
    assigned: &[String],
) -> Result<Html> {
    let base_name = all_roles
        .iter()
        .find(|role| role.code == PORTAL_ROLE)
        .map_or("Portal customer", |role| role.name.as_str());
    let has_base = assigned.iter().any(|code| code == PORTAL_ROLE);
    let mut extra_roles = Vec::new();
    for role in all_roles.iter().filter(|role| role.code != PORTAL_ROLE) {
        let on = assigned.iter().any(|code| code == &role.code);
        let toggle_id = format!("customer-role-toggle-{}", role.code);
        let toggle = Html::render(&Toggle {
            on,
            label: &role.name,
            id: &toggle_id,
            event: if on {
                "revoke_portal_role"
            } else {
                "grant_portal_role"
            },
            name: "role",
            value: &role.code,
            disabled: false,
        })
        .map_err(|_| Error::Internal)?;
        extra_roles.push(RoleRow {
            code: role.code.clone(),
            name: role.name.clone(),
            description: role.description.clone(),
            toggle,
        });
    }
    Html::render(&RolesModal {
        flash,
        account_name: &account.name,
        account_email: &account.email,
        base_name,
        has_base,
        extra_roles,
    })
    .map_err(|_| Error::Internal)
}
