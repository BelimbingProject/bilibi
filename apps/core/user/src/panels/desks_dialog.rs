//! Add-desks modal (`Add desks`) and bounded picker queries for the `Desks` panel.
use super::desks::escape_like;
use super::render;
use crate::desk_list::ACCOUNTS;
use bilibi_agent_api::Error as ContractError;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_security::Scope;
use bilibi_ui::{
    Attrs, Button, ButtonVariant, Choice, Form, Html, Modal, MultiSelect, NoticeKind, PanelNotice,
};
use std::collections::HashSet;
use tokio_postgres::GenericClient;

pub(super) const PICKER_LIMIT: usize = 50;

#[derive(Clone)]
pub(super) struct PickedItem {
    pub id: i64,
    pub label: String,
    pub detail: String,
}

pub(super) struct AddDialog<'a> {
    pub anchor: &'a str,
    pub company: bool,
    pub host_id: i64,
    pub picker_query: &'a str,
    pub selected: &'a [PickedItem],
    pub modal_error: Option<&'a str>,
    /// The add form's submit event.
    pub event: &'a str,
}

pub(super) async fn add_dialog(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    dialog: AddDialog<'_>,
) -> Result<Html> {
    let AddDialog {
        anchor,
        company,
        host_id,
        picker_query,
        selected,
        modal_error,
        event,
    } = dialog;
    let hits = search_candidates(client, scope, company, host_id, picker_query).await?;
    let noun = if company { "Staff" } else { "Companies" };
    let picker = MultiSelect::new(format!("{anchor}-picker"), "selected_ids")
        .label(noun)
        .placeholder(if company {
            "Search staff by name or email…"
        } else {
            "Search companies by name or code…"
        })
        .server_search(
            "desk_picker_search",
            "desk_picker_pick",
            "desk_picker_remove",
        )
        .query(picker_query)
        .selected(
            selected
                .iter()
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .results(
            hits.iter()
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .wrap_chips()
        .attrs(Attrs {
            autofocus: true,
            ..Attrs::default()
        });

    let mut body = Html::EMPTY;
    if let Some(message) = modal_error {
        body.push(&render(&PanelNotice {
            id: &format!("{anchor}-add-notice"),
            kind: NoticeKind::Error,
            dismiss_event: "desk_clear_modal_error",
            class: "mb-2",
            body: Html::text(message),
        })?);
    }

    let mut actions = render(&Button {
        id: &format!("{anchor}-add-cancel"),
        event: "desk_close_add",
        button_type: "button",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        id: &format!("{anchor}-add-submit"),
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Adding…",
        body: Html::text("Add desks"),
        ..Button::default()
    })?);

    body.push(&render(&Form {
        id: &format!("{anchor}-add-form"),
        event,
        body: render(&picker)?,
        actions,
        ..Form::default()
    })?);

    render(&Modal {
        id: &format!("{anchor}-add-dialog"),
        title: "Add desks",
        description: if company {
            "Assign desks in this company to the selected staff."
        } else {
            "Assign this person desks in the selected companies."
        },
        cancel_event: "desk_close_add",
        close_icon: true,
        body,
        ..Modal::default()
    })
}

async fn search_candidates(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: bool,
    host_id: i64,
    picker_query: &str,
) -> Result<Vec<PickedItem>> {
    if company {
        let trimmed = picker_query.trim();
        let pattern = (!trimmed.is_empty()).then(|| format!("%{}%", escape_like(trimmed)));
        let limit = PICKER_LIMIT as i64;
        let rows = client
            .query(
                &format!(
                    "SELECT u.id, COALESCE(p.name, u.name) AS display_name, COALESCE(u.work_email,i.email) {ACCOUNTS} \
                       AND (u.person_id IS NULL OR p.id IS NOT NULL) \
                       AND (u.person_id IS NULL OR NOT EXISTS ( \
                           SELECT 1 FROM user_desks d \
                           WHERE d.tenant_id = u.tenant_id AND d.company_id = $2 AND d.person_id = u.person_id)) \
                       AND ($3::text IS NULL OR COALESCE(p.name, u.name) ILIKE $3 OR u.name ILIKE $3 OR COALESCE(u.work_email,i.email) ILIKE $3) \
                     ORDER BY lower(COALESCE(p.name, u.name)), u.id \
                     LIMIT $4"
                ),
                &[&scope.tenant(), &host_id, &pattern, &limit],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| PickedItem {
                id: row.get(0),
                label: row.get(1),
                detail: row.get(2),
            })
            .collect())
    } else {
        let assigned: HashSet<i64> = client
            .query(
                "SELECT company_id FROM user_desks WHERE tenant_id = $1 AND person_id = $2",
                &[&scope.tenant(), &host_id],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let needle = picker_query.trim().to_ascii_lowercase();
        Ok(crate::desks::manageable_operating_companies(client, scope)
            .await?
            .into_iter()
            .filter(|entry| !assigned.contains(&entry.id))
            .filter(|entry| {
                needle.is_empty()
                    || entry.name.to_ascii_lowercase().contains(&needle)
                    || entry.code.to_ascii_lowercase().contains(&needle)
            })
            .take(PICKER_LIMIT)
            .map(|entry| PickedItem {
                id: entry.id,
                label: entry.name,
                detail: entry.code,
            })
            .collect())
    }
}

pub(super) async fn resolve_pick(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: bool,
    target_id: i64,
) -> Result<Option<PickedItem>> {
    if company {
        let row = client
            .query_opt(
                &format!(
                    "SELECT u.id, COALESCE(p.name, u.name) AS display_name, COALESCE(u.work_email,i.email) {ACCOUNTS} \
                       AND u.id = $2 AND (u.person_id IS NULL OR p.id IS NOT NULL)"
                ),
                &[&scope.tenant(), &target_id],
            )
            .await?;
        Ok(row.map(|row| PickedItem {
            id: row.get(0),
            label: row.get(1),
            detail: row.get(2),
        }))
    } else {
        let Ok(org_id) = OrganisationId::new(target_id) else {
            return Ok(None);
        };
        Ok(crate::desks::manageable_operating_companies(client, scope)
            .await?
            .into_iter()
            .find(|entry| entry.id == org_id.get())
            .map(|entry| PickedItem {
                id: entry.id,
                label: entry.name,
                detail: entry.code,
            }))
    }
}

/// Validates a staff account dropped onto a company's Desks panel, accepting
/// both linked and unlinked (`person_id IS NULL`) live staff accounts.
pub(super) async fn resolve_dropped_staff(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    user_id: i64,
    fallback_label: Option<&str>,
) -> Result<std::result::Result<PickedItem, String>> {
    let Some(row) = client
        .query_opt(
            "SELECT u.status, u.person_id, p.id AS live_person_id, \
                    COALESCE(p.name, u.name) AS display_name, COALESCE(u.work_email,i.email) \
             FROM users u \
             JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
             LEFT JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
             WHERE u.tenant_id = $1 AND u.id = $2 AND u.kind = 'staff' AND u.deleted_at IS NULL",
            &[&scope.tenant(), &user_id],
        )
        .await?
    else {
        return Ok(Err(
            "That person has no staff account in this workspace.".to_owned()
        ));
    };
    let status: String = row.get(0);
    if status == "invited" {
        return Ok(Err(
            "This person has not accepted their invitation yet. They can have a desk once they accept."
                .to_owned(),
        ));
    }
    if status != "active" && status != "disabled" {
        return Ok(Err(
            "That person has no staff account in this workspace.".to_owned()
        ));
    }
    let stored_person: Option<i64> = row.get(1);
    let live_person: Option<i64> = row.get(2);
    let display_name: String = row.get(3);
    let email: String = row.get(4);
    let name = if !display_name.trim().is_empty() {
        display_name
    } else {
        fallback_label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(&email)
            .to_owned()
    };
    if stored_person.is_some() && live_person.is_none() {
        return Ok(Err(format!("{name} has a retired contact record.")));
    }
    if let Some(person_id) = live_person {
        let already = client
            .query_opt(
                "SELECT 1 FROM user_desks WHERE tenant_id = $1 AND company_id = $2 AND person_id = $3",
                &[&scope.tenant(), &company_id, &person_id],
            )
            .await?
            .is_some();
        if already {
            return Ok(Err(format!("{name} already has a desk in this company.")));
        }
    }
    Ok(Ok(PickedItem {
        id: user_id,
        label: name,
        detail: email,
    }))
}

/// Whether assigning a desk to `user_id` is the signed-in caller taking their
/// own first reachable desk (including an unlinked account without a Person).
pub(super) async fn is_own_first_staff(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<bool> {
    if scope.user() == user_id && scope.actor().person().is_none() {
        return Ok(true);
    }
    let person_id: Option<i64> = client
        .query_opt(
            "SELECT person_id FROM users WHERE tenant_id = $1 AND id = $2 AND kind = 'staff' AND deleted_at IS NULL",
            &[&scope.tenant(), &user_id],
        )
        .await?
        .and_then(|row| row.get(0));
    match person_id {
        Some(person) => crate::desks::is_own_first(client, scope, person).await,
        None => Ok(false),
    }
}

pub(super) fn write_refusal(error: ContractError) -> String {
    match error {
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            bilibi_ui::forbidden("assign desks")
        }
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
            "That record is no longer available. Reload the page and try again.".into()
        }
        ContractError::Backend(error) => error.to_string(),
        other => other.to_string(),
    }
}
