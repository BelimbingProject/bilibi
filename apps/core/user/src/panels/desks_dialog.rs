//! Add-access modal (`Add staff` / `Add companies`) and bounded picker queries
//! for the `Company access` panel.
use super::desks::escape_like;
use super::render;
use bilibi_database::Result;
use bilibi_party_ids::OrganisationId;
use bilibi_security::Scope;
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch};
use bilibi_ui::{
    Attrs, Button, ButtonVariant, Choice, Combobox, Form, Html, Modal, MultiSelect, NoticeKind,
    PanelNotice,
};
use std::collections::HashSet;
use tokio_postgres::GenericClient;

pub(super) const PICKER_LIMIT: usize = 50;

/// The picker's search line: the shared combobox in server-search mode, so a
/// typed query posts and the results come from the owner.
#[derive(askama::Template)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::combobox(combo=combo, server_search=true, query=query, pick_event=pick_event) %}{% endcall %}"#,
    ext = "html"
)]
struct StaffSearch<'a> {
    combo: &'a Combobox,
    query: &'a str,
    pick_event: &'a str,
}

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
    // The search is the shared combobox, in a form of its own so its debounced
    // query posts as the picker's search event without submitting the add form.
    let mut search_combo = Combobox::new(format!("{anchor}-picker"), "query")
        .label(noun)
        .placeholder(if company {
            "Search staff by name or email…"
        } else {
            "Search companies by name or code…"
        })
        .options(
            hits.iter()
                .filter(|item| !selected.iter().any(|picked| picked.id == item.id))
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .attrs(Attrs {
            autofocus: true,
            ..Attrs::default()
        });
    if company {
        search_combo = search_combo.hint("Only contacts linked to a staff account appear here.");
    }
    let search_id = format!("{anchor}-picker-search");
    let search = Form {
        id: &search_id,
        event: "desk_picker_search",
        change: true,
        body: render(&StaffSearch {
            combo: &search_combo,
            query: picker_query,
            pick_event: "desk_picker_pick",
        })?,
        ..Form::default()
    };
    // The selected records are the canonical chip row of the shared
    // multi-select; the combobox above is the one search field.
    let chips = MultiSelect::new(format!("{anchor}-chips"), "selected_ids")
        .aria_label(format!("Selected {noun}"))
        .options(
            selected
                .iter()
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .values(selected.iter().map(|item| item.id.to_string()).collect())
        .chips("desk_picker_remove")
        .chips_only()
        .wrap_chips();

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
    body.push(&render(&search)?);
    body.push(&render(&chips)?);

    let submit_label = if company {
        "Add staff"
    } else {
        "Add companies"
    };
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
        body: Html::text(submit_label),
        ..Button::default()
    })?);

    body.push(&render(&Form {
        id: &format!("{anchor}-add-form"),
        event,
        actions,
        ..Form::default()
    })?);

    render(&Modal {
        id: &format!("{anchor}-add-dialog"),
        title: submit_label,
        description: if company {
            "Grant staff access to work in this company."
        } else {
            "Grant this person access to work in the selected companies."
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
                "SELECT p.id, p.name, staff.email \
                 FROM persons p \
                 JOIN LATERAL ( \
                     SELECT i.email \
                     FROM users u \
                     JOIN user_identities i ON i.id = u.identity_id \
                     WHERE u.tenant_id = p.tenant_id AND u.person_id = p.id AND u.kind = 'staff' AND u.deleted_at IS NULL \
                     ORDER BY u.id LIMIT 1 \
                 ) staff ON true \
                 WHERE p.tenant_id = $1 AND p.retired_at IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM user_desks d WHERE d.tenant_id = p.tenant_id AND d.company_id = $2 AND d.person_id = p.id) \
                   AND ($3::text IS NULL OR p.name ILIKE $3 \
                     OR EXISTS ( \
                         SELECT 1 FROM users searcher \
                         JOIN user_identities identity ON identity.id = searcher.identity_id \
                         WHERE searcher.tenant_id = p.tenant_id AND searcher.person_id = p.id \
                           AND searcher.kind = 'staff' AND searcher.deleted_at IS NULL \
                           AND (searcher.name ILIKE $3 OR identity.email ILIKE $3))) \
                 ORDER BY lower(p.name), p.id \
                 LIMIT $4",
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
        Ok(bilibi_company::Directory
            .selectable(
                client,
                scope,
                crate::DESK_MANAGE,
                OrganisationSearch::text(picker_query).limit(PICKER_LIMIT + assigned.len()),
            )
            .await?
            .into_iter()
            .filter(|entry| !assigned.contains(&entry.id.get()))
            .take(PICKER_LIMIT)
            .map(|entry| PickedItem {
                id: entry.id.get(),
                label: entry.name,
                detail: String::new(),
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
                "SELECT p.id, p.name, staff.email \
                 FROM persons p \
                 JOIN LATERAL ( \
                     SELECT i.email \
                     FROM users u \
                     JOIN user_identities i ON i.id = u.identity_id \
                     WHERE u.tenant_id = p.tenant_id AND u.person_id = p.id AND u.kind = 'staff' AND u.deleted_at IS NULL \
                     ORDER BY u.id LIMIT 1 \
                 ) staff ON true \
                 WHERE p.tenant_id = $1 AND p.id = $2 AND p.retired_at IS NULL",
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
        Ok(bilibi_company::Directory
            .selectable(
                client,
                scope,
                crate::DESK_MANAGE,
                OrganisationSearch::among(&[org_id]),
            )
            .await?
            .into_iter()
            .next()
            .map(|entry| PickedItem {
                id: entry.id.get(),
                label: entry.name,
                detail: String::new(),
            }))
    }
}
