//! Tenant-admin UI for AI Connect per-role permission caps on `/settings/ai-connections`.
use crate::{
    role_caps::{set_role_cap_from_page, RoleCapEntry, CONFIRM_ROLE_CAP_EVENT},
    save_without_asking_ui::consequence,
};
use bilibi_agent_api::Error as AgentError;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{AgentPermission, Scope};
use bilibi_ui::{
    Alert, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Choice, EmptyState, FlexRow,
    FlexTable, Form, Html, IconButton, ListColumns, Modal, ModalWidth, RadioGroup, SectionHeading,
    StatusKind, TableEmpty,
};

#[derive(Clone, Debug)]
pub(crate) struct PendingRoleCap {
    pub code: String,
    pub name: String,
    pub level: String,
    pub error: Option<String>,
}

impl PendingRoleCap {
    pub(crate) fn open(entry: &RoleCapEntry) -> Self {
        Self {
            code: entry.code.clone(),
            name: entry.name.clone(),
            level: entry.cap.code().to_owned(),
            error: None,
        }
    }
}

pub(crate) enum SaveRoleCapOutcome {
    Saved,
    Retry,
    Forbidden,
}

pub(crate) fn columns() -> Result<ListColumns> {
    ListColumns::mount(
        "agent-role-caps",
        vec![
            BuiltinColumn::new("role", "Role"),
            BuiltinColumn::new("code", "Code"),
            BuiltinColumn::new("scope", "Type"),
            BuiltinColumn::new("cap", "Highest permission"),
        ],
    )
    .map_err(|_| Error::Internal)
}

pub(crate) fn render_section(
    columns: &ListColumns,
    entries: &[RoleCapEntry],
    tenant: &str,
) -> Result<Html> {
    let administration = format!("Tenant administration · {tenant}");
    let mut section = Html::render(&SectionHeading {
        id: "ai-tenant-administration-heading",
        title: &administration,
        class: "ui-before",
        ..SectionHeading::default()
    })
    .map_err(|_| Error::Internal)?;
    section.push(
        &Html::render(&SectionHeading {
            id: "ai-role-caps-heading",
            title: "AI permission limits by role",
            description: "Set the maximum permission an AI connection can use for each role in this tenant. If a user has multiple roles, the highest limit applies.",
            ..SectionHeading::default()
        })
        .map_err(|_| Error::Internal)?,
    );

    let rows = entries
        .iter()
        .map(|entry| {
            let cap_badge = Html::render(&Badge::status(BadgeKind::Plain, entry.cap.label()))
                .map_err(|_| Error::Internal)?;
            let mut rendered = FlexRow::new(&entry.code)
                .slot("role", Html::text(&entry.name))
                .slot("code", Html::text(&entry.code))
                .slot(
                    "scope",
                    Html::text(if entry.is_system {
                        "Built-in"
                    } else {
                        "Custom"
                    }),
                )
                .slot("cap", cap_badge);
            rendered.dom_id = Some(format!("role-cap-{}", entry.code));
            rendered.actions = Html::render(&IconButton {
                id: &format!("role-cap-change-{}", entry.code),
                event: "role_cap",
                name: "role_code",
                value: &entry.code,
                ..IconButton::new("pencil", "Change highest permission")
            })
            .map_err(|_| Error::Internal)?;
            Ok(rendered)
        })
        .collect::<Result<Vec<_>>>()?;

    let flex_columns = columns.flex_columns();
    let mut table = FlexTable::new("agent-role-caps", flex_columns, rows);
    table.event = "role_caps_grid";
    table.zoom = columns.zoom;
    table.suggestions = columns.flex_suggestions();
    table.add_query = &columns.add_query;
    table.actions = true;
    table.empty = Some(TableEmpty::State(
        EmptyState::missing("No roles found", "").id("role-caps-empty"),
    ));
    section.push(&Html::render(&table).map_err(|_| Error::Internal)?);
    Ok(section)
}

pub(crate) fn render_modal(pending: &PendingRoleCap) -> Result<Html> {
    let mut body = match &pending.error {
        Some(message) => Html::render(&Alert {
            kind: StatusKind::Error,
            id: "role-cap-error",
            body: Html::text(message),
            ..Alert::default()
        })
        .map_err(|_| Error::Internal)?,
        None => Html::EMPTY,
    };
    let mut group = RadioGroup::new(
        "role-cap-level".to_owned(),
        "level",
        [
            AgentPermission::Review,
            AgentPermission::SkipReview,
            AgentPermission::Full,
        ]
        .into_iter()
        .map(|level| Choice::new(level.label(), level.code()).detail(consequence(level)))
        .collect(),
    );
    group.label = "Highest permission".into();
    group.value = pending.level.clone();
    body.push(&Html::render(&group).map_err(|_| Error::Internal)?);

    let mut actions = Html::render(&Button {
        id: "role-cap-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Save"),
        ..Button::default()
    })
    .map_err(|_| Error::Internal)?;
    actions.push(
        &Html::render(&Button {
            id: "role-cap-cancel",
            button_type: "button",
            event: "cancel_role_cap",
            body: Html::text("Cancel"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?,
    );

    let form = Html::render(&Form {
        id: "role-cap-form",
        event: CONFIRM_ROLE_CAP_EVENT,
        change: false,
        class: "",
        body,
        actions,
    })
    .map_err(|_| Error::Internal)?;

    let title = format!("Highest permission for {}", pending.name);
    Html::render(&Modal {
        id: "role-cap-dialog",
        title: &title,
        cancel_event: "cancel_role_cap",
        width: ModalWidth::Narrow,
        description: "People with this role cannot raise an AI Connect app above this level. Lowering a cap takes effect immediately and permanently cancels pending permission raises it puts above the new cap. Restoring the cap does not reopen them.",
        role: "dialog",
        close_icon: true,
        flash: None,
        body: form,
    })
    .map_err(|_| Error::Internal)
}

pub(crate) async fn confirm(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    pending: &mut PendingRoleCap,
    level: &str,
) -> Result<SaveRoleCapOutcome> {
    let requested = match crate::permission_from_code(level) {
        Ok(level) => level,
        Err(_) => {
            pending.error = Some("Choose a permission level.".to_owned());
            return Ok(SaveRoleCapOutcome::Retry);
        }
    };
    pending.level = requested.code().to_owned();
    match set_role_cap_from_page(db, scope, credential, &pending.code, requested).await {
        Ok(()) => Ok(SaveRoleCapOutcome::Saved),
        Err(AgentError::Forbidden | AgentError::ChannelNotAllowed) => {
            Ok(SaveRoleCapOutcome::Forbidden)
        }
        Err(AgentError::InvalidInput(errors)) => {
            let message = errors
                .values()
                .flatten()
                .next()
                .cloned()
                .unwrap_or_else(|| "Role cap could not be saved.".to_owned());
            pending.error = Some(message);
            Ok(SaveRoleCapOutcome::Retry)
        }
        Err(AgentError::Backend(error)) => Err(error),
        Err(_) => {
            pending.error = Some("Role cap could not be saved.".to_owned());
            Ok(SaveRoleCapOutcome::Retry)
        }
    }
}
